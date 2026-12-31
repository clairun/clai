import { useVisibleWorkspaceRead } from '../hooks/useVisibleWorkspaceRead';
import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import ReactDOM from 'react-dom';
import { useLocation, useNavigate, useOutletContext, useParams } from 'react-router';
import type { FleetOutletContext } from '../layouts/FleetLayout';
import { workspaceDeleteAgent } from '../api/client';
import WorkspaceSettingsModal from '../components/Settings/WorkspaceSettingsModal';
import WorkspaceTaskTranscriptPanel from '../components/WorkspaceTaskTranscriptPanel';
import QuoteSelectionButton from '../components/QuoteSelectionButton';
import WorkspaceFilePreviewPanel from '../components/WorkspaceFilePreviewPanel';
import CrewList from '../components/Agents/CrewList';
import TaskList from '../components/Agents/TaskList';
import AgentFacepile from '../components/Agents/AgentFacepile';
import { useStableRoster } from '../components/Agents/useStableRoster';
import { useOpenTask, type TaskView } from './useOpenTask';
import { useTaskList } from './useTaskList';
import { useTask, useTaskStore } from '../workspace/taskStore';
import * as assistantClient from '../assistant/client';
import useAssistantStore, { activeRunStartedAt, isRunActive, type RunRetry } from '../assistant/sessionStore';
import AskUserPanel from '../components/AskUserPanel/AskUserPanel';
import { restorePendingAsk } from '../assistant/pendingAsks';
import { hydrateSession, useSessionChatActions } from '../assistant/sessionChat';
import { useSessionMessageCount } from '../assistant/useSessionMessageCount';
import ChatMessageList from '../components/AssistantChat/ChatMessageList';
import CompactionStatus, { CompactionTimerBar } from '../components/AssistantChat/CompactionStatus';
import RunFailureBanner from '../components/RunFailureBanner/RunFailureBanner';
import {
  WorkspaceFileContext,
  type ActivateFile,
  type WorkspaceFileLocation,
} from '../components/Chat/WorkspaceFileContext';
import { useChatFileActivation } from '../hooks/useChatFileActivation';
import { useDefaultAppOpens } from '../hooks/useDefaultAppOpens';
import { resolveSessionOwner, rosterAgent } from '../components/AssistantChat/messageSender';
import { runFailure, type RunFailure } from '../assistant/runErrors';
import { mainIdentity } from '../components/Agents/agentIdentity';
import InlineApprovalCard from '../components/InlineApprovalCard';
import InlinePathGrantCard from '../components/InlinePathGrantCard';
import InlineNetworkAccessCard from '../components/InlineNetworkAccessCard';
import VirtualizedList from '../components/common/VirtualizedList';
import { useFleetActivityStore } from '../stores/fleetActivityStore';
import {
  getOrCreateWorkspaceSession,
  getWorkspaceDetails,
  importWorkspaceFiles,
  listWorkspaceDir,
  openWorkspacePath,
  deleteWorkspacePath,
  moveWorkspacePath,
  runWorkspaceNow,
  searchWorkspaceArtifacts,
  setWorkspaceSchedulePaused,
  setWorkspaceTitle,
} from '../workspace/client';
import type {
  AssistantMessage,
  AssistantRun,
  ToolInvocation,
  WorkspaceAgentResponse,
  WorkspaceDirEntry,
  WorkspaceFileEntry,
  WorkspaceDetails,
  WorkspaceTaskResponse,
} from '../generated/bindings';
import { createSingleFlight, type RefreshSource } from '../utils/singleFlight';
import { takePendingForkPrompt } from '../utils/workspaceUiEvents';
import {
  formatRelativeTime,
  isTaskActive,
  isTaskRunning,
  toNumber,
  type NumericTimestamp,
} from '../utils/taskDisplay';
import { shouldCancelRunOnKey } from '../utils/cancelRunHotkey';
import { fixedRightAlignedMenuStyle, sameFloatingMenuStyle } from '../utils/floatingMenu';
import { formatCount } from '../utils/formatCount';
import { openGlobalSettings } from '../utils/globalSettings';
import { formatScheduleCadence, formatScheduleDetail, formatTimeUntil } from '../utils/scheduleFormat';
import styles from './Workspace.module.css';
import { AgentsIcon, ArtifactsIcon, MemoriesIcon, TasksIcon, UsageIcon } from './workspaceHeaderIcons';
import { useWindowUi } from '../windowUi';
import { useCtrlShiftShortcut } from '../hooks/useCtrlShiftShortcut';

const DEFAULT_WORKSPACE_ID = 'default';
const REFRESH_INTERVAL_MS = 5000;
// The workspace page is the one caller that wants the filesystem walk: it
// re-walks on every poll so memories created by a running agent surface
// without the user having to re-enter the workspace, and so the artifact
// count stays current. Artifact entries themselves are not returned — the
// panel lazy-loads each directory level via workspace_list_dir — so the
// per-tick cost is a memory walk plus a recursive artifact count.
const DETAILS_WITH_FILES = {
  includeFiles: true,
};
// Two menu items of 12px text plus vertical padding, 1px gap, wrapper
// padding, and border measure about 69px. Rounded up so the flip starts
// slightly early; `maxHeight` caps the menu in shorter windows either way.
const ARTIFACT_ADD_MENU_HEIGHT = 76;
const ARTIFACT_ADD_MENU_GAP = 4;
const ARTIFACT_ADD_MENU_MARGIN = 8;
const ARTIFACT_ADD_MENU_MIN_WIDTH = 116;

type ActivePanel = 'agents' | 'tasks' | 'memories' | 'artifacts' | null;
// A header counter (or its shortcut) opens its panel, switching from any other;
// on the panel already showing it closes the drawer.
const togglePanel = (panel: ActivePanel) => (current: ActivePanel) => (current === panel ? null : panel);
type PreviewEntry = { kind: 'memory' | 'artifact'; entry: WorkspaceFileEntry; line?: number; navigationId?: number };
// What a chat file link was activated from (see `captureChatView`).
type ChatView = { user: WorkspaceUiState | undefined; preview: PreviewEntry | null | undefined };
type ArtifactImportKind = 'files' | 'folders';

// A minimal entry for a workspace-relative path the page has no listing for;
// the preview panel derives its viewer from the path.
const fileEntryForPath = (path: string): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path.slice(path.lastIndexOf('/') + 1),
  viewer: '',
  size: null,
  updatedAt: null,
  preview: null,
});
// The per-workspace "view state": which drawer chip is open plus its
// contextual slide-out (open artifact/memory preview, or task transcript).
// Kept per workspaceId so switching workspaces neither leaks the previous
// workspace's open artifact (which would fail to load here) nor forgets what
// was open when you come back.
type WorkspaceUiState = {
  activePanel: ActivePanel;
  previewEntry: PreviewEntry | null;
  viewingTask: WorkspaceTaskResponse | null;
  // The logs a nested task was opened from, oldest first, for Back.
  previousTasks: readonly WorkspaceTaskResponse[];
  // The Agents drawer's inline "Add to crew" picker; the drawer header carries
  // the toggle, so the flag lives with the drawer, not inside the list.
  crewPickerOpen: boolean;
};
// Stable fallbacks for store-derived values, so re-renders without session
// data don't hand new `[]`/`{}` identities to memoized children each time.
const EMPTY_MESSAGES: AssistantMessage[] = [];
const EMPTY_TOOL_CALLS: ToolInvocation[] = [];
const EMPTY_QUEUED_IDS: string[] = [];
const EMPTY_STREAMING: Record<string, string> = {};
const EMPTY_TASKS: readonly WorkspaceTaskResponse[] = [];

const EMPTY_WORKSPACE_UI: WorkspaceUiState = {
  activePanel: null,
  previewEntry: null,
  viewingTask: null,
  previousTasks: EMPTY_TASKS,
  crewPickerOpen: false,
};
type SettingsSelection = { kind: 'general' } | { kind: 'agent'; agentId: string };
type VirtualizedListProps<T> = {
  items: T[];
  itemKey: (item: T, index: number) => string;
  renderItem: (item: T, index: number) => React.ReactNode;
  className?: string;
  estimateSize?: number;
  overscan?: number;
  gap?: number;
};

const WorkspaceVirtualizedList = VirtualizedList as <T>(
  props: VirtualizedListProps<T>
) => React.ReactElement | null;

const errorMessage = (error: unknown, fallback: string): string => {
  if (typeof error === 'string') return error;
  if (error instanceof Error && error.message) return error.message;
  return fallback;
};

const artifactAddMenuStyle = (trigger: HTMLElement): React.CSSProperties =>
  fixedRightAlignedMenuStyle(trigger, {
    estimatedHeight: ARTIFACT_ADD_MENU_HEIGHT,
    gap: ARTIFACT_ADD_MENU_GAP,
    margin: ARTIFACT_ADD_MENU_MARGIN,
    minWidth: ARTIFACT_ADD_MENU_MIN_WIDTH,
  });

const formatTimestamp = (timestamp: NumericTimestamp): string => {
  const value = toNumber(timestamp);
  if (!value) return 'Never';
  return new Date(value).toLocaleString([], {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
};

const getLastRunInfo = (runs: AssistantRun[] | null | undefined): AssistantRun | null => {
  if (!runs || runs.length === 0) return null;
  const last = [...runs].sort(
    (a, b) => (toNumber(b.startedAt) || 0) - (toNumber(a.startedAt) || 0)
  )[0];
  return last ?? null;
};

const RUN_STATUS_LABEL: Partial<Record<AssistantRun['status'], string>> = {
  completed: 'Completed',
  completed_with_warnings: 'Warnings',
  failed: 'Failed',
  running: 'Running',
  queued: 'Queued',
  cancelled: 'Cancelled',
};

const ACTIVE_RUN_STATUSES: AssistantRun['status'][] = ['queued', 'running', 'waiting_for_tool'];

interface WorkspaceFileEntryListProps {
  entries: WorkspaceFileEntry[];
  emptyMessage: string;
  onSelect?: (entry: WorkspaceFileEntry) => void;
}

const WorkspaceFileEntryList = ({
  entries,
  emptyMessage,
  onSelect,
}: WorkspaceFileEntryListProps) => {
  const itemKey = useCallback((entry: WorkspaceFileEntry) => entry.path, []);
  const renderEntry = useCallback(
    (entry: WorkspaceFileEntry) => (
      <button type="button" className={styles.drawerListItem} onClick={() => onSelect?.(entry)}>
        <div className={styles.drawerListName}>{entry.name}</div>
        <div className={styles.drawerListMeta}>
          {entry.path}
          {entry.updatedAt ? ` · ${formatTimestamp(entry.updatedAt)}` : ''}
        </div>
      </button>
    ),
    [onSelect]
  );

  if (!entries || entries.length === 0) {
    return <div className={styles.drawerEmpty}>{emptyMessage}</div>;
  }

  return (
    <WorkspaceVirtualizedList
      items={entries}
      itemKey={itemKey}
      renderItem={renderEntry}
      className={styles.drawerVirtualList}
      estimateSize={58}
      overscan={500}
      gap={6}
    />
  );
};

// ── Artifact file-tree browser ────────────────────────────────────────────
// Artifacts can number in the tens of thousands, so the panel never loads the
// whole tree. It lazy-loads one directory level at a time via
// `workspace_list_dir`: the root on open, then each folder's children when the
// user expands it. Search bypasses the tree entirely and asks the backend
// (`workspace_search_artifacts`) so it can span folders that were never opened.

// A flattened, depth-tagged row for the virtualized tree view. `entry` is the
// directory listing entry (file or directory); `loading` rows are transient
// placeholders shown while a just-expanded folder's children are in flight.
type ArtifactRow =
  | { kind: 'entry'; key: string; depth: number; entry: WorkspaceDirEntry }
  | { kind: 'loading'; key: string; depth: number };

// Convert a directory-listing file entry into the WorkspaceFileEntry shape the
// preview/onSelect plumbing expects.
const dirEntryToFileEntry = (entry: WorkspaceDirEntry): WorkspaceFileEntry => ({
  path: entry.path,
  relativePath: entry.path,
  name: entry.name,
  viewer: entry.viewer ?? '',
  size: entry.size,
  updatedAt: entry.updatedAt,
  preview: null,
});

// Walk the loaded directory levels into a flat, depth-tagged row list,
// descending only into folders the user has expanded. A folder that's expanded
// but not yet loaded emits a single loading placeholder row.
const flattenLoadedTree = (
  childrenByPath: Map<string, WorkspaceDirEntry[]>,
  expanded: Set<string>
): ArtifactRow[] => {
  const out: ArtifactRow[] = [];
  const walk = (parentPath: string, depth: number) => {
    const children = childrenByPath.get(parentPath);
    if (!children) return;
    for (const entry of children) {
      out.push({ kind: 'entry', key: entry.path, depth, entry });
      if (entry.kind === 'directory' && expanded.has(entry.path)) {
        if (childrenByPath.has(entry.path)) {
          walk(entry.path, depth + 1);
        } else {
          out.push({ kind: 'loading', key: `${entry.path}::loading`, depth: depth + 1 });
        }
      }
    }
  };
  walk('', 0);
  return out;
};

const ChevronIcon = ({ open }: { open: boolean }) => (
  <svg
    className={`${styles.fileTreeChevron} ${open ? styles.fileTreeChevronOpen : ''}`}
    width="10"
    height="10"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="2.5"
    strokeLinecap="round"
    strokeLinejoin="round"
    aria-hidden="true"
  >
    <polyline points="9 6 15 12 9 18" />
  </svg>
);

const FolderGlyph = () => (
  <svg
    width="14"
    height="14"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="2"
    strokeLinecap="round"
    strokeLinejoin="round"
    aria-hidden="true"
  >
    <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
  </svg>
);

const FileGlyph = () => (
  <svg
    width="14"
    height="14"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="2"
    strokeLinecap="round"
    strokeLinejoin="round"
    aria-hidden="true"
  >
    <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
    <polyline points="14 2 14 8 20 8" />
  </svg>
);

const TrashGlyph = () => (
  <svg
    width="13"
    height="13"
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="2"
    strokeLinecap="round"
    strokeLinejoin="round"
    aria-hidden="true"
  >
    <polyline points="3 6 5 6 21 6" />
    <path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" />
  </svg>
);

interface ArtifactTreeRowProps {
  row: ArtifactRow;
  isExpanded: boolean;
  workspaceId: string;
  onToggle: (path: string) => void;
  onSelect?: (entry: WorkspaceFileEntry) => void;
  onDelete?: (entry: WorkspaceDirEntry) => void;
  draggingArtifact?: ArtifactDragPayload | null;
  dropTargetPath?: string | null;
  onDragStarted?: (drag: ArtifactDragPayload) => void;
  onDragEnded?: () => void;
  onFolderDragOver?: (
    entry: WorkspaceDirEntry,
    event: React.DragEvent<HTMLDivElement>
  ) => void;
  onFolderDragLeave?: (
    entry: WorkspaceDirEntry,
    event: React.DragEvent<HTMLDivElement>
  ) => void;
  onFolderDrop?: (entry: WorkspaceDirEntry, event: React.DragEvent<HTMLDivElement>) => void;
}

interface ArtifactDragPayload {
  workspaceId: string;
  path: string;
  kind: string;
  name: string;
}

const ARTIFACT_DND_MIME = 'application/x-clai-artifact';
const ARTIFACT_FOLDER_HOVER_EXPAND_MS = 2000;

const artifactParentPath = (path: string): string =>
  path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '';

const parseArtifactDragPayload = (raw: string): ArtifactDragPayload | null => {
  try {
    const parsed = JSON.parse(raw) as Partial<ArtifactDragPayload>;
    if (
      typeof parsed.workspaceId === 'string' &&
      typeof parsed.path === 'string' &&
      typeof parsed.kind === 'string' &&
      typeof parsed.name === 'string'
    ) {
      return {
        workspaceId: parsed.workspaceId,
        path: parsed.path,
        kind: parsed.kind,
        name: parsed.name,
      };
    }
  } catch {
    // Ignore malformed drag payloads from outside CLAI.
  }
  return null;
};

const canMoveArtifactToFolder = (
  drag: ArtifactDragPayload | null | undefined,
  workspaceId: string,
  destPath: string
): drag is ArtifactDragPayload => {
  if (!drag || drag.workspaceId !== workspaceId) return false;
  if (artifactParentPath(drag.path) === destPath) return false;
  if (drag.kind === 'directory' && (drag.path === destPath || destPath.startsWith(`${drag.path}/`))) {
    return false;
  }
  return true;
};

const ArtifactTreeRow = ({
  row,
  isExpanded,
  workspaceId,
  onToggle,
  onSelect,
  onDelete,
  draggingArtifact,
  dropTargetPath,
  onDragStarted,
  onDragEnded,
  onFolderDragOver,
  onFolderDragLeave,
  onFolderDrop,
}: ArtifactTreeRowProps) => {
  // Two-click delete (Insomnia-style): the first click ARMS the button (turns
  // red), the second click deletes. No blocking dialog — in the Tauri webview
  // window.confirm returns a Promise and never asks, and a popup per delete is
  // annoying when clearing several files. Arming auto-expires after a few
  // seconds and mouse-leave disarms, so a stray click can't linger.
  const [deleteArmed, setDeleteArmed] = useState(false);
  const disarmTimerRef = useRef<number | null>(null);
  const disarmDelete = useCallback(() => {
    if (disarmTimerRef.current !== null) {
      window.clearTimeout(disarmTimerRef.current);
      disarmTimerRef.current = null;
    }
    setDeleteArmed(false);
  }, []);
  useEffect(
    () => () => {
      if (disarmTimerRef.current !== null) window.clearTimeout(disarmTimerRef.current);
    },
    []
  );

  if (row.kind === 'loading') {
    return (
      <div
        className={`${styles.fileTreeRow} ${styles.fileTreeRowFile}`}
        style={{ paddingInlineStart: 8 + row.depth * 14 }}
      >
        <span className={styles.fileTreeChevronSlot} />
        <span className={styles.fileTreeName}>Loading…</span>
      </div>
    );
  }

  const { entry, depth } = row;
  const isFolder = entry.kind === 'directory';
  const isMoveDropTarget =
    isFolder && dropTargetPath === entry.path && canMoveArtifactToFolder(draggingArtifact, workspaceId, entry.path);
  const handleClick = () => {
    if (isFolder) onToggle(entry.path);
    else onSelect?.(dirEntryToFileEntry(entry));
  };
  return (
    <div
      className={styles.fileTreeRowWrap}
      onMouseLeave={disarmDelete}
      draggable
      onDragStart={(event) => {
        // Payload for cross-workspace copy: dropped onto a rail row in
        // WorkspaceRail. A custom MIME keeps it distinct from OS file drops.
        const payload = { workspaceId, path: entry.path, kind: entry.kind, name: entry.name };
        event.dataTransfer.setData(ARTIFACT_DND_MIME, JSON.stringify(payload));
        event.dataTransfer.effectAllowed = 'copyMove';
        onDragStarted?.(payload);
        // Drag ghost = the row itself (name + icon), not the whole wrapper —
        // otherwise the hover-only delete/trash button bleeds into the image.
        const rowEl = event.currentTarget.querySelector('button');
        if (rowEl) event.dataTransfer.setDragImage(rowEl, 16, 12);
      }}
      onDragEnd={onDragEnded}
      onDragEnter={isFolder ? (event) => onFolderDragOver?.(entry, event) : undefined}
      onDragOver={isFolder ? (event) => onFolderDragOver?.(entry, event) : undefined}
      onDragLeave={isFolder ? (event) => onFolderDragLeave?.(entry, event) : undefined}
      onDrop={isFolder ? (event) => onFolderDrop?.(entry, event) : undefined}
    >
      <button
        type="button"
        className={`${styles.fileTreeRow} ${isFolder ? styles.fileTreeRowFolder : styles.fileTreeRowFile}${
          isMoveDropTarget ? ` ${styles.fileTreeRowDropTarget}` : ''
        }`}
        style={{ paddingInlineStart: 8 + depth * 14 }}
        onClick={handleClick}
        title={entry.path}
        aria-expanded={isFolder ? isExpanded : undefined}
      >
        <span className={styles.fileTreeChevronSlot}>
          {isFolder && <ChevronIcon open={isExpanded} />}
        </span>
        <span className={styles.fileTreeIcon}>{isFolder ? <FolderGlyph /> : <FileGlyph />}</span>
        <span className={styles.fileTreeName}>{entry.name}</span>
        <span className={styles.fileTreeMeta}>
          {isFolder
            ? // Direct entries, not a recursive file count, and saturating —
              // see `count_direct_children` in `commands/workspace.rs`.
              formatChildCount(Number(entry.childCount ?? 0))
            : entry.updatedAt
              ? formatTimestamp(entry.updatedAt)
              : ''}
        </span>
      </button>
      {onDelete && (
        <button
          type="button"
          className={`${styles.fileTreeDelete} ${deleteArmed ? styles.fileTreeDeleteArmed : ''}`}
          onClick={(event) => {
            event.stopPropagation();
            if (!deleteArmed) {
              setDeleteArmed(true);
              disarmTimerRef.current = window.setTimeout(() => {
                disarmTimerRef.current = null;
                setDeleteArmed(false);
              }, 3000);
              return;
            }
            disarmDelete();
            onDelete(entry);
          }}
          title={
            deleteArmed
              ? isFolder
                ? // Deliberately not a count: `childCount` is the folder's
                  // direct entries, so quoting it here would understate what
                  // a recursive delete is about to remove.
                  `Click again to delete \u201c${entry.name}\u201d and everything inside it`
                : `Click again to delete \u201c${entry.name}\u201d`
              : `Delete ${entry.name}`
          }
          aria-label={deleteArmed ? `Click again to delete ${entry.name}` : `Delete ${entry.name}`}
        >
          <TrashGlyph />
        </button>
      )}
    </div>
  );
};

interface ArtifactsListProps {
  workspaceId: string;
  totalCount: number;
  /** `totalCount` is a lower bound — the backend walk stopped on its entry
   *  budget, so it is rendered as "N+". */
  totalCountCapped: boolean;
  /** Latest mtime (unix ms) across the artifact tree — changes on
   *  content-only edits and renames, which leave `totalCount` unchanged. */
  latestModifiedAt: number;
  onSelect?: (entry: WorkspaceFileEntry) => void;
  /** Called after a file/folder is deleted, with its workspace-relative path,
   *  so the parent can close a preview showing the (now-gone) file. */
  onDeleted?: (path: string) => void;
  /** Called after a file/folder moves within the same workspace. */
  onMoved?: (oldPath: string) => void;
}

const ARTIFACT_SEARCH_DEBOUNCE_MS = 250;

// How often the open artifact folders are re-read. Deliberately the same
// cadence as the workspace details poll so the panel feels equally live.
//
// Each pass costs one `readdir` per expanded folder, plus one more per child
// directory to size it (capped at MAX_CHILD_COUNT entries each). That is
// linear in the folders on screen and their immediate children, rather than
// in the size of the tree. Keep it that way: anything recursive on this path
// is multiplied by the number of visible folders and repeated every few
// seconds.
const ARTIFACT_REFRESH_MS = REFRESH_INTERVAL_MS;

// Mirror `MAX_CHILD_COUNT` in src-tauri/src/commands/workspace.rs: a folder's
// `childCount` stops at that cap, so a value reaching it means "at least this
// many".
//
// The recursive artifact count has no mirrored constant on purpose. Its walk
// spends a budget of directory *entries* while the count tallies only files,
// so it can stop early with a count far below the ceiling — comparing against
// a number here would report a truncated walk as exact. The backend says so
// itself, via `artifactCountCapped`.
const MAX_CHILD_COUNT = 1_000;

// A saturated count is a lower bound, not a measurement. Every place that
// shows one of these numbers passes `formatCount` its `capped` flag, so no
// display can silently present a capped value as exact. `capped` is a
// caller's decision because the two counts learn it differently: a folder's
// `childCount` stops exactly at its cap, while the recursive walk reports its
// own truncation.
const formatChildCount = (childCount: number): string =>
  formatCount(childCount, childCount >= MAX_CHILD_COUNT);

// Lazy directory-tree browser. Loads the root level on open and each folder's
// children on first expand, caching them by path. The 5s details poll surfaces
// new artifacts by bumping `totalCount`, which we use to silently refresh the
// already-loaded levels so a running agent's output appears without reopening.
const ArtifactsList = ({
  workspaceId,
  totalCount,
  totalCountCapped,
  latestModifiedAt,
  onSelect,
  onDeleted,
  onMoved,
}: ArtifactsListProps) => {
  const [query, setQuery] = useState('');
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());
  const [childrenByPath, setChildrenByPath] = useState<Map<string, WorkspaceDirEntry[]>>(
    () => new Map()
  );
  const loadingRef = useRef<Set<string>>(new Set());
  const autoExpandedRef = useRef(false);
  const [draggingArtifact, setDraggingArtifact] = useState<ArtifactDragPayload | null>(null);
  const [dropTargetPath, setDropTargetPath] = useState<string | null>(null);
  const hoverExpandTimerRef = useRef<number | null>(null);
  const hoverExpandPathRef = useRef<string | null>(null);

  const [searchResults, setSearchResults] = useState<WorkspaceFileEntry[] | null>(null);
  const [searching, setSearching] = useState(false);
  const trimmedQuery = query.trim();

  const clearHoverExpandTimer = useCallback(() => {
    if (hoverExpandTimerRef.current !== null) {
      window.clearTimeout(hoverExpandTimerRef.current);
      hoverExpandTimerRef.current = null;
    }
    hoverExpandPathRef.current = null;
  }, []);

  // Mirror of `childrenByPath` so callbacks/effects can read the latest
  // value without subscribing to it (avoids re-firing the workspace-change
  // effect and the artifact-tree refresh effect on every map update).
  const childrenByPathRef = useRef(childrenByPath);
  useEffect(() => {
    childrenByPathRef.current = childrenByPath;
  });

  const expandedRef = useRef(expanded);
  useEffect(() => {
    expandedRef.current = expanded;
  });

  useEffect(() => () => clearHoverExpandTimer(), [clearHoverExpandTimer]);

  // Load (or reload) a single directory level. `force` bypasses the cache so the
  // poll-driven refresh can pick up newly created files. The cache check
  // reads the latest `childrenByPath` via the ref so this callback no longer
  // needs the map in its dep array.
  const loadDir = useCallback(
    async (path: string, force = false) => {
      if (loadingRef.current.has(path)) return;
      if (!force && childrenByPathRef.current.has(path)) return;
      loadingRef.current.add(path);
      try {
        const entries = await listWorkspaceDir(workspaceId, path);
        setChildrenByPath((prev) => {
          const next = new Map(prev);
          next.set(path, entries);
          return next;
        });
      } catch (error) {
        console.error(`Failed to list workspace dir "${path}":`, error);
      } finally {
        loadingRef.current.delete(path);
      }
    },
    [workspaceId]
  );

  // Reset and load the root when the workspace changes. `loadDir` is keyed
  // on `workspaceId` and a ref-mirrored `childrenByPath`, so its identity
  // is stable across load-driven map updates and adding it to deps doesn't
  // loop.
  useEffect(() => {
    autoExpandedRef.current = false;
    loadingRef.current = new Set();
    clearHoverExpandTimer();
    /* eslint-disable react-hooks/set-state-in-effect -- Resets file-tree drag/tree state and triggers a root reload when the workspace switches; the lint cannot model a 'reset then async-load' effect that runs once per workspaceId. */
    setDraggingArtifact(null);
    setDropTargetPath(null);
    setExpanded(new Set());
    setChildrenByPath(new Map());
    /* eslint-enable react-hooks/set-state-in-effect */
    void loadDir('', true);
  }, [workspaceId, loadDir, clearHoverExpandTimer]);

  // When the artifact tree changes, refresh every directory level we've
  // already loaded so the open tree stays live. Keyed on the count (files
  // created/removed) AND the tree's latest mtime — a content-only edit or a
  // rename leaves the count unchanged but must still refresh the listed
  // timestamps. Bounded by how many folders the user has expanded, not by
  // total artifact count. `childrenByPath` is read via the ref so this
  // effect doesn't re-fire on every load-driven map update; `loadDir` is
  // stable now that its only real dep is `workspaceId`.
  useEffect(() => {
    if (childrenByPathRef.current.size === 0) return;
    for (const path of childrenByPathRef.current.keys()) {
      void loadDir(path, true);
    }
  }, [totalCount, latestModifiedAt, loadDir]);

  // Safety net for large workspaces. Both signals above saturate: the backend
  // walk stops on its entry budget, so past that neither the count nor
  // the tree mtime is guaranteed to move when a file changes. What this panel
  // actually shows is only the folders the user has expanded, so re-read
  // exactly those on the same cadence — one `readdir` per open folder, which
  // is independent of how big the workspace is. This effect runs only while
  // the artifacts panel is mounted (i.e. open).
  useEffect(() => {
    const id = window.setInterval(() => {
      for (const path of childrenByPathRef.current.keys()) {
        void loadDir(path, true);
      }
    }, ARTIFACT_REFRESH_MS);
    return () => window.clearInterval(id);
  }, [loadDir]);

  // Auto-expand a sole top-level folder once, so repo-rooted artifacts like
  // `work/<repo>/...` reveal their first level without an extra click.
  useEffect(() => {
    if (autoExpandedRef.current) return;
    const root = childrenByPath.get('');
    if (!root) return;
    autoExpandedRef.current = true;
    if (root.length === 1 && root[0]!.kind === 'directory') {
      const only = root[0]!.path;
      // eslint-disable-next-line react-hooks/set-state-in-effect -- Auto-expands the single top-level directory on first root load so the user lands inside the workspace folder; guarded by autoExpandedRef and gated on the root shape, which makes it a one-shot effect rather than a prop-resync.
      setExpanded(new Set([only]));
      void loadDir(only);
    }
  }, [childrenByPath, loadDir]);

  // Debounced server-side search. Empty query → tree view.
  useEffect(() => {
    if (!trimmedQuery) {
      // eslint-disable-next-line react-hooks/set-state-in-effect -- Debounced server-side search bootstrap; async invoke + cancellation token + setTimeout is outside the lint's set-state model, and the empty-query early-return branch makes a 'resync from prop' formulation incomplete.
      setSearchResults(null);
      setSearching(false);
      return;
    }
    let cancelled = false;
    setSearching(true);
    const handle = window.setTimeout(() => {
      searchWorkspaceArtifacts(workspaceId, trimmedQuery)
        .then((results) => {
          if (!cancelled) setSearchResults(results);
        })
        .catch((error) => {
          console.error('Failed to search workspace artifacts:', error);
          if (!cancelled) setSearchResults([]);
        })
        .finally(() => {
          if (!cancelled) setSearching(false);
        });
    }, ARTIFACT_SEARCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(handle);
    };
  }, [workspaceId, trimmedQuery]);

  const handleToggle = useCallback(
    (path: string) => {
      setExpanded((prev) => {
        const next = new Set(prev);
        if (next.has(path)) {
          next.delete(path);
        } else {
          next.add(path);
          void loadDir(path);
        }
        return next;
      });
    },
    [loadDir]
  );

  // Delete a file or folder (recursive), then refresh the parent directory
  // level so the row disappears. Confirmation happens in the row itself (the
  // armed two-click trash button) — in the Tauri webview window.confirm
  // returns a Promise and never asks.
  const handleDelete = useCallback(
    async (entry: WorkspaceDirEntry) => {
      const isFolder = entry.kind === 'directory';
      try {
        await deleteWorkspacePath(workspaceId, entry.path);
        onDeleted?.(entry.path);
        // Drop the deleted subtree from the expanded set so a same-named
        // folder recreated later doesn't inherit a stale open state.
        if (isFolder) {
          setExpanded((prev) => {
            const next = new Set<string>();
            const prefix = `${entry.path}/`;
            for (const p of prev) {
              if (p !== entry.path && !p.startsWith(prefix)) next.add(p);
            }
            return next;
          });
        }
        const parent = entry.path.includes('/')
          ? entry.path.slice(0, entry.path.lastIndexOf('/'))
          : '';
        await loadDir(parent, true);
      } catch (error) {
        console.error(`Failed to delete "${entry.path}":`, error);
        window.alert(`Failed to delete \u201c${entry.name}\u201d: ${String(error)}`);
      }
    },
    [workspaceId, loadDir, onDeleted]
  );

  const handleDragEnded = useCallback(() => {
    clearHoverExpandTimer();
    setDraggingArtifact(null);
    setDropTargetPath(null);
  }, [clearHoverExpandTimer]);

  const scheduleFolderHoverExpand = useCallback(
    (path: string) => {
      if (expandedRef.current.has(path) || hoverExpandPathRef.current === path) return;
      clearHoverExpandTimer();
      hoverExpandPathRef.current = path;
      hoverExpandTimerRef.current = window.setTimeout(() => {
        hoverExpandTimerRef.current = null;
        hoverExpandPathRef.current = null;
        setExpanded((prev) => {
          if (prev.has(path)) return prev;
          const next = new Set(prev);
          next.add(path);
          return next;
        });
        void loadDir(path);
      }, ARTIFACT_FOLDER_HOVER_EXPAND_MS);
    },
    [clearHoverExpandTimer, loadDir]
  );

  const handleFolderDragOver = useCallback(
    (entry: WorkspaceDirEntry, event: React.DragEvent<HTMLDivElement>) => {
      if (!canMoveArtifactToFolder(draggingArtifact, workspaceId, entry.path)) {
        setDropTargetPath((current) => (current === entry.path ? null : current));
        if (hoverExpandPathRef.current === entry.path) clearHoverExpandTimer();
        return;
      }

      event.preventDefault();
      event.stopPropagation();
      event.dataTransfer.dropEffect = 'move';
      setDropTargetPath((current) => (current === entry.path ? current : entry.path));
      scheduleFolderHoverExpand(entry.path);
    },
    [clearHoverExpandTimer, draggingArtifact, scheduleFolderHoverExpand, workspaceId]
  );

  const handleFolderDragLeave = useCallback(
    (entry: WorkspaceDirEntry, event: React.DragEvent<HTMLDivElement>) => {
      const related = event.relatedTarget as Node | null;
      if (related && event.currentTarget.contains(related)) return;
      setDropTargetPath((current) => (current === entry.path ? null : current));
      if (hoverExpandPathRef.current === entry.path) clearHoverExpandTimer();
    },
    [clearHoverExpandTimer]
  );

  const handleFolderDrop = useCallback(
    async (entry: WorkspaceDirEntry, event: React.DragEvent<HTMLDivElement>) => {
      const transferPayload = parseArtifactDragPayload(event.dataTransfer.getData(ARTIFACT_DND_MIME));
      const drag = draggingArtifact ?? transferPayload;
      clearHoverExpandTimer();
      setDropTargetPath(null);

      if (!canMoveArtifactToFolder(drag, workspaceId, entry.path)) return;

      event.preventDefault();
      event.stopPropagation();

      try {
        await moveWorkspacePath(workspaceId, drag.path, entry.path);
        onMoved?.(drag.path);

        if (drag.kind === 'directory') {
          const prefix = `${drag.path}/`;
          setExpanded((prev) => {
            const next = new Set<string>();
            for (const path of prev) {
              if (path !== drag.path && !path.startsWith(prefix)) next.add(path);
            }
            return next;
          });
          setChildrenByPath((prev) => {
            const next = new Map(prev);
            for (const path of next.keys()) {
              if (path === drag.path || path.startsWith(prefix)) next.delete(path);
            }
            return next;
          });
        }

        const refreshPaths = new Set([artifactParentPath(drag.path), entry.path]);
        await Promise.all(Array.from(refreshPaths).map((path) => loadDir(path, true)));
      } catch (error) {
        console.error(`Failed to move "${drag.path}" into "${entry.path}":`, error);
        window.alert(`Failed to move \u201c${drag.name}\u201d: ${String(error)}`);
      } finally {
        setDraggingArtifact(null);
      }
    },
    [clearHoverExpandTimer, draggingArtifact, loadDir, onMoved, workspaceId]
  );

  const visibleRows = useMemo(
    () => flattenLoadedTree(childrenByPath, expanded),
    [childrenByPath, expanded]
  );

  const itemKey = useCallback((row: ArtifactRow) => row.key, []);
  const renderItem = useCallback(
    (row: ArtifactRow) => (
      <ArtifactTreeRow
        row={row}
        isExpanded={row.kind === 'entry' && expanded.has(row.entry.path)}
        workspaceId={workspaceId}
        onToggle={handleToggle}
        onSelect={onSelect}
        onDelete={handleDelete}
        draggingArtifact={draggingArtifact}
        dropTargetPath={dropTargetPath}
        onDragStarted={setDraggingArtifact}
        onDragEnded={handleDragEnded}
        onFolderDragOver={handleFolderDragOver}
        onFolderDragLeave={handleFolderDragLeave}
        onFolderDrop={handleFolderDrop}
      />
    ),
    [
      draggingArtifact,
      dropTargetPath,
      expanded,
      handleDelete,
      handleDragEnded,
      handleFolderDragLeave,
      handleFolderDragOver,
      handleFolderDrop,
      handleToggle,
      onSelect,
      workspaceId,
    ]
  );

  return (
    <div className={styles.searchableList}>
      {(totalCount > 0 || totalCountCapped) && (
        <input
          type="text"
          className={styles.searchInput}
          value={query}
          onChange={(event: React.ChangeEvent<HTMLInputElement>) => setQuery(event.target.value)}
          placeholder={`Search artifacts (${formatCount(totalCount, totalCountCapped)})`}
          aria-label="Search artifacts"
        />
      )}
      {trimmedQuery ? (
        searching && searchResults === null ? (
          <div className={styles.drawerEmpty}>Searching…</div>
        ) : (
          <WorkspaceFileEntryList
            entries={searchResults || []}
            emptyMessage={`No artifacts match "${query}".`}
            onSelect={onSelect}
          />
        )
      ) : visibleRows.length > 0 ? (
        <WorkspaceVirtualizedList
          items={visibleRows}
          itemKey={itemKey}
          renderItem={renderItem}
          className={styles.drawerVirtualList}
          estimateSize={28}
          overscan={400}
          gap={0}
        />
      ) : totalCount === 0 && !totalCountCapped ? (
        // A capped zero is not an empty workspace: the walk can spend its
        // whole entry budget on directories without reaching a file, so the
        // tree below is the only thing that knows. Claiming "no artifacts"
        // there contradicts the header's own "0+" chip.
        <div className={styles.drawerEmpty}>No artifacts in this workspace yet.</div>
      ) : (
        <div className={styles.drawerEmpty}>Loading…</div>
      )}
    </div>
  );
};

/**
 * Compact workspace header with breadcrumb navigation, status, and inline metrics.
 */
const WorkspaceHeader = ({
  details,
  workspaceId,
  listTitle,
  isGenericWorkspace,
  messageCount,
  memories,
  artifactCount,
  artifactCountCapped,
  activePanel,
  setActivePanel,
  onRunNow,
  onTogglePause,
  onStop,
  onTitleSaved,
  onLauncherWarning,
  activeRunId,
  hasActiveRun,
  runNowBusy,
  pauseBusy,
  stopBusy,
  otherAttention,
  onShowAttention,
}: {
  details: WorkspaceDetails | null;
  workspaceId: string;
  // Title from the rail's workspace list, shown until `details` land.
  listTitle: string | undefined;
  isGenericWorkspace: boolean;
  // Total messages in the conversation (including not-yet-loaded history),
  // not just the loaded window.
  messageCount: number;
  memories: WorkspaceFileEntry[];
  artifactCount: number;
  // The count is a lower bound: the walk stopped on its entry budget.
  artifactCountCapped: boolean;
  activePanel: ActivePanel;
  setActivePanel: React.Dispatch<React.SetStateAction<ActivePanel>>;
  onTitleSaved: (title: string) => void;
  onLauncherWarning: (warning: string | null) => void;
  onRunNow: () => void | Promise<void>;
  onTogglePause: (paused: boolean) => void | Promise<void>;
  onStop: (runId: string | null) => void | Promise<void>;
  activeRunId: string | null;
  hasActiveRun: boolean;
  runNowBusy: boolean;
  pauseBusy: boolean;
  stopBusy: boolean;
  otherAttention: number;
  onShowAttention: () => void;
}) => {
  const { railHidden, toggleRail } = useWindowUi();
  const runNowSkipped = useFleetActivityStore((state) => state.runNowSkipped.includes(workspaceId));
  const isAgent = details?.kind === 'agent';
  const lastRun = getLastRunInfo(details?.runs);
  const nextRunText = formatTimeUntil(details?.nextRunInSeconds);
  const scheduleCadence = formatScheduleCadence(details?.scheduleKind);
  const scheduleDetail = formatScheduleDetail(details?.scheduleKind);
  const scheduleEnabled = !!details?.scheduleEnabled;
  const schedulePaused = !!details?.schedulePaused;
  const scheduleError = details?.scheduleError;
  const scheduleState = scheduleError ? 'Invalid schedule' : schedulePaused ? 'Paused' : 'Periodic';
  // Running or queued tasks disable Run-now; tasks waiting for subtasks do not.
  const hasRunningTask = (details?.tasks || []).some(isTaskRunning);
  // Count includes the main (default) agent — the manager is now a
  // first-class entry in the workspace's agent list.
  const assignedAgentCount = (details?.assignedAgents || []).length;
  const taskCount = Number(details?.taskTotal ?? 0);
  const activeTaskCount = (details?.tasks || []).filter(isTaskActive).length;

  // ── Inline title rename ────────────────────────────────────────────
  // Click the title to edit it in place; Enter/blur commits, Escape
  // cancels. The generic workspace has no real title to rename.
  const currentTitle =
    details?.title || listTitle || (isGenericWorkspace ? 'Workspace' : workspaceId);
  const canEditTitle = !isGenericWorkspace && !!details;
  const [isEditingTitle, setIsEditingTitle] = useState(false);
  const [draftTitle, setDraftTitle] = useState('');
  const [savingTitle, setSavingTitle] = useState(false);
  const titleInputRef = useRef<HTMLInputElement>(null);
  // Escape unmounts the input, whose trailing blur would otherwise commit the
  // edited value. This flag makes the blur a no-op for that one transition.
  const skipBlurCommitRef = useRef(false);

  useEffect(() => {
    if (isEditingTitle) {
      titleInputRef.current?.focus();
      titleInputRef.current?.select();
    }
  }, [isEditingTitle]);

  const beginEditTitle = () => {
    if (!canEditTitle) return;
    skipBlurCommitRef.current = false;
    setDraftTitle(details?.title || '');
    setIsEditingTitle(true);
  };

  const cancelEditTitle = () => {
    skipBlurCommitRef.current = true;
    setIsEditingTitle(false);
    setDraftTitle('');
  };

  const commitTitle = async () => {
    if (skipBlurCommitRef.current) {
      skipBlurCommitRef.current = false;
      return;
    }
    if (savingTitle) return;
    const trimmed = draftTitle.trim();
    // Empty, too long, or unchanged → close without a write.
    if (!trimmed || trimmed.length > 100 || trimmed === (details?.title || '').trim()) {
      cancelEditTitle();
      return;
    }
    setSavingTitle(true);
    try {
      const launcherWarning = await setWorkspaceTitle(workspaceId, trimmed);
      onTitleSaved(trimmed);
      onLauncherWarning(launcherWarning);
      setIsEditingTitle(false);
      setDraftTitle('');
    } catch {
      // Leave the field open so the user can retry or press Escape.
    } finally {
      setSavingTitle(false);
    }
  };

  const renderCounter = (
    panel: Exclude<ActivePanel, null>,
    count: string,
    label: string,
    icon: React.ReactNode,
    activeCount = 0,
    // Drawn before the count in the full layout; the agents chip puts its
    // faces here. The compact layout shows `icon` instead.
    leading: React.ReactNode = null
  ) => {
    const isActive = activePanel === panel;
    return (
      <button
        type="button"
        className={`${styles.metricButton} ${isActive ? styles.metricButtonActive : ''}`}
        onClick={() => setActivePanel(togglePanel(panel))}
        aria-pressed={isActive}
        title={activeCount > 0 ? `${activeCount} ${label} in flight` : `Toggle ${label} panel${panel === 'artifacts' ? ' (Ctrl/Cmd+Shift+A)' : ''}`}
      >
        <span className={styles.metricIcon}>{icon}</span>
        {leading && <span className={styles.metricLeading}>{leading}</span>}
        {activeCount > 0 && (
          <span
            className={`${styles.statusDot} ${styles.status_running} ${styles.metricLeadingDot}`}
            aria-hidden="true"
          />
        )}
        {details ? count : '…'} <span className={styles.metricLabel}>{label}</span>
        {activeCount > 0 && (
          <span className={styles.metricActiveSuffix}> · {activeCount} active</span>
        )}
      </button>
    );
  };

  const messagesStat = (
    <span className={`${styles.metric} ${styles.headerInfo}`}>
      {details ? formatCount(messageCount) : '…'} msgs
    </span>
  );
  // A stat and the separator before it wrap as one unit.
  const withSeparator = (stat: React.ReactNode, className = '') => (
    <span className={`${styles.metricGroup} ${className}`}>
      <span className={styles.metricSeparator}>{'\u00B7'}</span>
      {stat}
    </span>
  );

  return (
    <div className={styles.headerContainer}>
      <div className={styles.header}>
        <div className={styles.headerLeft}>
          <button type="button" className={styles.headerAction} onClick={toggleRail} aria-label={railHidden ? 'Show workspaces' : 'Hide workspaces'} aria-controls={railHidden ? undefined : 'workspace-rail'} aria-expanded={!railHidden} title="Toggle workspaces (Ctrl+Shift+F)">
            <img src="/icon.svg" alt="" width="20" height="20" />
          </button>
          {isEditingTitle ? (
            <input
              ref={titleInputRef}
              type="text"
              className={styles.titleInput}
              value={draftTitle}
              maxLength={100}
              disabled={savingTitle}
              onChange={(e) => setDraftTitle(e.target.value)}
              onBlur={() => void commitTitle()}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  void commitTitle();
                } else if (e.key === 'Escape') {
                  e.preventDefault();
                  cancelEditTitle();
                }
              }}
              aria-label="Workspace title"
            />
          ) : (
            <h1
              className={`${styles.title} ${canEditTitle ? styles.titleEditable : ''}`}
              onClick={beginEditTitle}
              title={canEditTitle ? 'Click to rename' : undefined}
              role={canEditTitle ? 'button' : undefined}
              tabIndex={canEditTitle ? 0 : undefined}
              onKeyDown={
                canEditTitle
                  ? (e) => {
                      if (e.key === 'Enter' || e.key === ' ') {
                        e.preventDefault();
                        beginEditTitle();
                      }
                    }
                  : undefined
              }
            >
              {currentTitle}
            </h1>
          )}
          {scheduleEnabled && (
            <span
              className={`${styles.schedulePill} ${scheduleError || schedulePaused ? styles.schedulePillPaused : styles.schedulePillActive}`}
              title={[scheduleState, scheduleDetail, scheduleError].filter(Boolean).join(' · ')}
            >
              <span className={styles.scheduleState}>{scheduleState}</span>
              {scheduleCadence && (
                <span className={styles.scheduleCadence}> · {scheduleCadence}</span>
              )}
            </span>
          )}
          {hasActiveRun && (
            <button
              type="button"
              className={styles.stopBtn}
              onClick={() => onStop?.(activeRunId)}
              disabled={!onStop || !activeRunId || stopBusy}
              title={stopBusy ? 'Stopping…' : 'Stop current run (Ctrl+C)'}
              aria-label="Stop current run"
            >
              <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                <rect x="6" y="6" width="12" height="12" rx="2" />
              </svg>
            </button>
          )}
          {scheduleEnabled && !schedulePaused && !hasActiveRun && (
            <button
              type="button"
              className={styles.runNowBtn}
              onClick={onRunNow}
              disabled={!onRunNow || hasRunningTask || runNowBusy}
              title={hasRunningTask ? 'Already running' : runNowBusy ? 'Starting…' : 'Run now'}
              aria-label="Run now"
            >
              <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                <path d="M8 5v14l11-7z" />
              </svg>
            </button>
          )}
          {runNowSkipped && <span role="status">Run now skipped: session busy</span>}
          {scheduleEnabled && !schedulePaused && (
            <button
              type="button"
              className={styles.pauseBtn}
              onClick={() => onTogglePause?.(true)}
              disabled={!onTogglePause || pauseBusy}
              title={
                pauseBusy
                  ? 'Updating…'
                  : hasActiveRun
                    ? 'Pause schedule (current run will keep going — use Stop to cancel it)'
                    : hasRunningTask
                      ? 'Pause schedule (current run will finish)'
                      : 'Pause schedule'
              }
              aria-label="Pause schedule"
            >
              <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                <rect x="6" y="5" width="4" height="14" rx="1" />
                <rect x="14" y="5" width="4" height="14" rx="1" />
              </svg>
            </button>
          )}
          {scheduleEnabled && schedulePaused && (
            <button
              type="button"
              className={styles.resumeBtn}
              onClick={() => onTogglePause?.(false)}
              disabled={!onTogglePause || pauseBusy}
              title={pauseBusy ? 'Updating…' : 'Resume schedule'}
              aria-label="Resume schedule"
            >
              <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                <path d="M8 5v14l11-7z" />
              </svg>
            </button>
          )}
        </div>
        <div className={styles.headerRight}>
          {otherAttention > 0 && <button type="button" className={styles.attentionChip} onClick={onShowAttention}>{otherAttention} other workspace{otherAttention === 1 ? '' : 's'} {otherAttention === 1 ? 'needs' : 'need'} you</button>}
          {isAgent && lastRun && (
            <>
              <span className={`${styles.metricGroup} ${styles.headerInfo}`}>
                <span className={`${styles.statusDot} ${styles[`status_${lastRun.status}`]}`} />
                <span className={styles.metric}>
                  {RUN_STATUS_LABEL[lastRun.status] || lastRun.status}
                </span>
              </span>
              {withSeparator(
                <span className={styles.metric}>
                  Last: {formatRelativeTime(lastRun.completedAt || lastRun.startedAt)}
                </span>,
                styles.headerInfo
              )}
              {nextRunText &&
                withSeparator(<span className={styles.metric}>Next: {nextRunText}</span>, styles.headerInfo)}
            </>
          )}
          {isAgent && lastRun ? withSeparator(messagesStat, styles.headerInfo) : messagesStat}
          {withSeparator(
            renderCounter(
              'agents',
              formatCount(assignedAgentCount),
              'agents',
              <AgentsIcon />,
              0,
              assignedAgentCount > 0 ? (
                <AgentFacepile agents={details?.assignedAgents || []} tasks={details?.tasks || []} />
              ) : null
            )
          )}
          {withSeparator(renderCounter('tasks', formatCount(taskCount), 'tasks', <TasksIcon />, activeTaskCount))}
          {withSeparator(renderCounter('memories', formatCount(memories.length), 'memories', <MemoriesIcon />))}
          {withSeparator(
            renderCounter(
              'artifacts',
              formatCount(artifactCount, artifactCountCapped),
              'artifacts',
              <ArtifactsIcon />
            )
          )}
          {withSeparator(
            <button
              type="button"
              className={styles.metricButton}
              onClick={() => openGlobalSettings({ tab: 'usage' })}
              aria-label="Usage"
              title="Open usage for this workspace"
            >
              <span className={styles.metricIcon}><UsageIcon /></span>
              <span className={styles.metricLabel}>usage</span>
            </button>
          )}
        </div>
      </div>
    </div>
  );
};

// Chat is the workspace's primary surface. Memories, artifacts, tasks, and
// member agents live in the drawer (toggled from the header counters) and
// open in modals when inspected — the chat is never hidden.
interface ChatFirstLayoutProps {
  sessionId: string | null;
  workspaceId: string;
  messages: AssistantMessage[];
  // Initial-entry load is in flight with no messages yet — render a loading
  // placeholder rather than the empty state (which would wrongly claim the
  // conversation is empty before its history finishes loading).
  isHydrating: boolean;
  toolCalls: ToolInvocation[];
  isStreaming: boolean;
  failure: RunFailure | null;
  runStartedAt: number | null;
  runRetry: RunRetry | null;
  queuedMessageIds: string[];
  onDeleteQueuedMessage: (messageId: string) => void;
  onEditQueuedMessage: (messageId: string, text: string) => Promise<void>;
  hasOlderMessages: boolean;
  isLoadingOlderMessages: boolean;
  onLoadOlderMessages: () => void;
  // Crew and open-task handler for the chat's delegated-task cards. Both must
  // keep a stable identity across details polls; see `chatRoster` below.
  taskRoster: readonly WorkspaceAgentResponse[];
  onOpenTask: (taskId: string) => void;
  /** A deliberate click or keyboard activation of a file link in chat. */
  onActivateFile: ActivateFile;
  /** The latest polled tasks, read when a request card draws its asker. */
  loadedTasks: () => readonly WorkspaceTaskResponse[];
  /** The workspace's provider selection as a string, so the compaction pause is re-read when it changes. */
  compactionRouteKey: string;
}

const ChatFirstLayout = ({
  sessionId,
  workspaceId,
  messages,
  isHydrating,
  toolCalls,
  isStreaming,
  failure,
  runStartedAt,
  runRetry,
  queuedMessageIds,
  onDeleteQueuedMessage,
  onEditQueuedMessage,
  hasOlderMessages,
  isLoadingOlderMessages,
  onLoadOlderMessages,
  taskRoster,
  onOpenTask,
  onActivateFile,
  loadedTasks,
  compactionRouteKey,
}: ChatFirstLayoutProps) => {
  // The workspace chat is always the Main's session, so its in-flight footer
  // wears the Main's face. Keyed on the roster, which keeps one reference
  // across polls (`useStableRoster`): the footer is memoized on this prop.
  const mainFace = useMemo(() => mainIdentity(taskRoster.find((agent) => agent.isDefault)), [taskRoster]);
  // The running timer's compaction bar. Memoized: the footer memoizes on it.
  const compactionTimerBar = useMemo(
    () => (sessionId ? <CompactionTimerBar sessionId={sessionId} /> : null),
    [sessionId]
  );
  // Streaming deltas are the highest-frequency store updates (many per
  // second). Subscribing here — instead of in the Workspace page shell —
  // scopes each delta's re-render to the chat area only.
  const streamingText = useAssistantStore((state) =>
    (sessionId && state.streamingText[sessionId]) || EMPTY_STREAMING
  );
  const { composerElement } = useWindowUi();
  const cardRef = useRef<HTMLDivElement | null>(null);
  const owner = useMemo(() => resolveSessionOwner(taskRoster), [taskRoster]);
  // The chat's questions are its owner's; approvals and grants name their agent.
  const asker = useMemo(() => rosterAgent(owner?.workspaceAgentId, taskRoster), [owner, taskRoster]);

  // The card can recenter without resizing. Observe its parent too, whose
  // content box changes as the side panel animates or the window resizes.
  useLayoutEffect(() => {
    const node = cardRef.current;
    if (!node || !composerElement || typeof ResizeObserver === 'undefined') return undefined;

    const style = composerElement.style;
    let raf: number | null = null;
    const publish = () => {
      raf = null;
      const rect = node.getBoundingClientRect();
      // When the pane is too narrow the card slides left out of it (its
      // left edge clips under the workspace rail — see .chatFirstContent),
      // but the input bar must stay inside the pane. Publish the VISIBLE
      // strip instead of the raw card rect, floored at the CSS
      // --chat-min-width (420px) or the whole pane when that is narrower.
      const pane = node.parentElement?.getBoundingClientRect() ?? rect;
      const visibleLeft = Math.max(rect.left, pane.left);
      const width = Math.max(rect.right - visibleLeft, Math.min(420, pane.width));
      style.setProperty('--chat-card-center', `${visibleLeft + width / 2}px`);
      style.setProperty('--chat-card-width', `${width}px`);
    };
    const schedule = () => {
      if (raf == null) raf = window.requestAnimationFrame(publish);
    };

    publish();
    const observer = new ResizeObserver(schedule);
    observer.observe(node);
    if (node.parentElement) observer.observe(node.parentElement);

    return () => {
      observer.disconnect();
      if (raf != null) window.cancelAnimationFrame(raf);
      style.removeProperty('--chat-card-center');
      style.removeProperty('--chat-card-width');
    };
  }, [composerElement]);

  return (
    <div className={styles.chatFirstContent} ref={cardRef}>
      {messages.length > 0 ? (
        <>
          {/* Keyed by workspace: this component instance is reused across
            workspace→workspace navigations, so without the key the list
            carries over the previous workspace's scroll position (and its
            measured-height cache) instead of opening at the bottom. */}
          <ChatMessageList
            key={workspaceId}
            workspaceId={workspaceId}
            messages={messages}
            toolCalls={toolCalls}
            streamingText={streamingText}
            isStreaming={isStreaming}
            runFailure={failure}
            runStartedAt={runStartedAt}
            runRetry={runRetry}
            runningStatus={compactionTimerBar}
            runningIdentity={mainFace}
            queuedMessageIds={queuedMessageIds}
            onDeleteQueuedMessage={onDeleteQueuedMessage}
            onEditQueuedMessage={onEditQueuedMessage}
            hasOlderMessages={hasOlderMessages}
            isLoadingOlderMessages={isLoadingOlderMessages}
            onLoadOlderMessages={onLoadOlderMessages}
            taskRoster={taskRoster}
            onOpenTask={onOpenTask}
            onActivateFile={onActivateFile}
            owner={owner}
            isWorkspaceConversation
          />
          {sessionId && (
            <CompactionStatus
              workspaceId={workspaceId}
              sessionId={sessionId}
              routeKey={compactionRouteKey}
              timerShown={isStreaming}
            />
          )}
          <AskUserPanel sessionId={sessionId} asker={asker} />
        </>
      ) : isHydrating ? (
        <div className={styles.chatFirstLoading} aria-live="polite" aria-busy="true">
          <span className={styles.chatFirstLoadingDot} />
          <span className={styles.chatFirstLoadingText}>Loading conversation…</span>
        </div>
      ) : failure ? (
        <div className={styles.chatFirstEmpty}>
          <RunFailureBanner failure={failure} />
        </div>
      ) : (
        <div className={styles.chatFirstEmpty}>
          <div className={styles.chatFirstEmptyIcon}>
            <svg
              width="40"
              height="40"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.5"
              strokeLinecap="round"
              strokeLinejoin="round"
            >
              <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
            </svg>
          </div>
          <p className={styles.chatFirstEmptyTitle}>Start a conversation</p>
          <p className={styles.chatFirstEmptyText}>
            Type a message in the terminal below to begin. This workspace can search the web, create
            documents, and use any attached MCP servers.
          </p>
        </div>
      )}
      {/* Outside the branches above: a task can ask before the chat has a
          message, and its card must survive the first one arriving. Not while
          loading: the roster that names who asks is not here yet. */}
      {!isHydrating && (
        <>
          <InlineApprovalCard workspaceId={workspaceId} roster={taskRoster} loadedTasks={loadedTasks} />
          <InlinePathGrantCard workspaceId={workspaceId} roster={taskRoster} loadedTasks={loadedTasks} />
          <InlineNetworkAccessCard workspaceId={workspaceId} roster={taskRoster} loadedTasks={loadedTasks} />
        </>
      )}
    </div>
  );
};

// State kept per workspace. The page instance is reused across workspaces, so
// each value lives in its workspace's slot, and the setter is bound to the
// workspace of the render that created it: a late write from a left workspace
// lands in that workspace's slot and never shows in, blocks or overwrites
// another. Values survive a switch and show again on returning.
function useByWorkspace<T>(workspaceId: string, empty: T) {
  const [byId, setById] = useState<ReadonlyMap<string, T>>(() => new Map());
  const set = useCallback(
    (value: T) =>
      setById((prev) => {
        if ((prev.get(workspaceId) ?? empty) === value) return prev;
        const next = new Map(prev);
        if (value === empty) next.delete(workspaceId);
        else next.set(workspaceId, value);
        return next;
      }),
    [empty, workspaceId]
  );
  return [byId.get(workspaceId) ?? empty, set] as const;
}

const Workspace = () => {
  const params = useParams();
  // Provided by FleetLayout's <Outlet>; lets us refresh the workspace rail
  // immediately after changes (e.g. a title rename) instead of waiting for
  // its 5s poll. Optional-chained so the page is resilient if ever rendered
  // outside that layout.
  const { loadWorkspaces, workspaces, workspacesError, attentionCounts, showAttention } = useOutletContext<FleetOutletContext>() ?? {};
  const workspaceId = params.workspaceId || DEFAULT_WORKSPACE_ID;
  const isGenericWorkspace = workspaceId === DEFAULT_WORKSPACE_ID;
  const [rawDetails, setDetails] = useState<WorkspaceDetails | null>(null);
  // The Workspace instance is REUSED across workspace→workspace navigation, so
  // after the URL changes `rawDetails` briefly still holds the PREVIOUS
  // workspace's data until the new details round-trip resolves. `details` is
  // null until they belong to the current workspace, so the switch shows
  // loading placeholders instead of the previous workspace's data.
  const details = rawDetails?.workspaceId === workspaceId ? rawDetails : null;
  const detailsReady = !!details;
  // Late replies and optimistic updates check this so a workspace the user
  // has left cannot write into the current one.
  const currentWorkspaceIdRef = useRef(workspaceId);
  useLayoutEffect(() => {
    currentWorkspaceIdRef.current = workspaceId;
  }, [workspaceId]);
  // Whether the crew can be edited here: agent-kind workspaces and the default
  // one have a fixed roster. Drives the drawer's "+ Add" and the list alike.
  const crewManageable = !!details && details.kind !== 'agent' && !isGenericWorkspace;
  // True only during the initial-entry load; the periodic
  // poll refreshes without flipping it. Read by the chat panel so the first
  // hydration window renders a loading placeholder instead of the misleading
  // "Start a conversation" empty state (the conversation arrives in a
  // second round-trip after the details load, so messages are briefly
  // empty even on a conversation that has history).
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useByWorkspace(workspaceId, '');
  const [launcherWarning, setLauncherWarning] = useByWorkspace(workspaceId, '');
  // Failures opening a file from a chat link. Kept apart from `error`, which
  // every details refresh clears, so the user sees it until dismissed.
  const [fileOpenError, setFileOpenError] = useByWorkspace(workspaceId, '');
  // The drawer chip that's open plus its contextual slide-out panel. The
  // Workspace component instance is REUSED across workspace→workspace
  // navigations (both routes resolve to the same element), so a plain useState
  // would leak one workspace's open artifact into the next — where it fails to
  // load because the file lives elsewhere. Keying by workspaceId fixes that and
  // restores whatever was open when you return to a workspace.
  //   - activePanel:  null = chat-only; 'agents'|'tasks'|'memories'|'artifacts'
  //   - previewEntry: { kind: 'memory' | 'artifact', entry } — file preview
  //   - viewingTask:  task object — task transcript log
  // Only one slide-out may be open at a time; opening one clears the other.
  const [uiByWorkspace, setUiByWorkspace] = useState<Record<string, WorkspaceUiState>>({});
  const { activePanel, previewEntry, viewingTask, previousTasks, crewPickerOpen } =
    uiByWorkspace[workspaceId] ?? EMPTY_WORKSPACE_UI;

  const patchWorkspaceUi = useCallback(
    (patch: Partial<WorkspaceUiState>) => {
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId] ?? EMPTY_WORKSPACE_UI;
        return { ...prev, [workspaceId]: { ...current, ...patch } };
      });
    },
    [workspaceId]
  );

  // Side panels are contextual to the open drawer chip — switching to a panel
  // that doesn't own the slide-out content clears it. Folding that invariant
  // into the setter keeps it atomic (no stale flash between renders).
  const setActivePanel = useCallback<React.Dispatch<React.SetStateAction<ActivePanel>>>(
    (action) => {
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId] ?? EMPTY_WORKSPACE_UI;
        const next = typeof action === 'function' ? action(current.activePanel) : action;
        return {
          ...prev,
          [workspaceId]: {
            activePanel: next,
            previewEntry: next === 'memories' || next === 'artifacts' ? current.previewEntry : null,
            viewingTask: next === 'tasks' ? current.viewingTask : null,
            previousTasks: next === 'tasks' ? current.previousTasks : EMPTY_TASKS,
            crewPickerOpen: next === 'agents' ? current.crewPickerOpen : false,
          },
        };
      });
    },
    [workspaceId]
  );

  const openPreviewEntry = useCallback(
    (next: PreviewEntry) => {
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId] ?? EMPTY_WORKSPACE_UI;
        return {
          ...prev,
          [workspaceId]: {
            ...current,
            previewEntry: { ...next, navigationId: (current.previewEntry?.navigationId ?? 0) + 1 },
            viewingTask: null,
          },
        };
      });
    },
    [workspaceId]
  );

  const closePreview = useCallback(
    () => patchWorkspaceUi({ previewEntry: null }),
    [patchWorkspaceUi]
  );
  const closeTaskTranscript = useCallback(
    () => patchWorkspaceUi({ viewingTask: null, previousTasks: EMPTY_TASKS }),
    [patchWorkspaceUi]
  );

  // When an artifact is deleted from the tree, close the preview if it was
  // showing the deleted file (or a file inside a deleted folder).
  const handleArtifactDeleted = useCallback(
    (deletedPath: string) => {
      const open = previewEntry?.entry?.path;
      if (!open) return;
      if (open === deletedPath || open.startsWith(`${deletedPath}/`)) {
        patchWorkspaceUi({ previewEntry: null });
      }
    },
    [previewEntry, patchWorkspaceUi]
  );

  // When an artifact moves inside the tree, close a preview still pointing at
  // the old location.
  const handleArtifactMoved = useCallback(
    (oldPath: string) => {
      const open = previewEntry?.entry?.path;
      if (!open) return;
      if (open === oldPath || open.startsWith(`${oldPath}/`)) {
        patchWorkspaceUi({ previewEntry: null });
      }
    },
    [previewEntry, patchWorkspaceUi]
  );


  const isSidePanelOpen = !!previewEntry || !!viewingTask;

  // ── Workspace Settings modal (replaces the legacy AgentFormModal
  //    workspace-mode hack). Selection drives which section/agent the
  //    modal opens to: gear icon -> General, drawer Edit -> agent:<id>.
  //    Adding to the crew happens in the drawer itself (CrewList). ───────
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsSelection, setSettingsSelection] = useState<SettingsSelection | null>(null);
  const [agentBusy, setAgentBusy] = useByWorkspace(workspaceId, '');
  const [agentError, setAgentError] = useByWorkspace(workspaceId, '');
  const [artifactAddMenu, setArtifactAddMenu] = useState<{
    style: React.CSSProperties;
  } | null>(null);
  const [artifactImportBusy, setArtifactImportBusy] = useByWorkspace(workspaceId, false);
  const artifactAddMenuOpen = !!artifactAddMenu;
  const artifactAddTriggerRef = useRef<HTMLButtonElement | null>(null);
  const artifactAddMenuRef = useRef<HTMLDivElement | null>(null);

  const closeArtifactAddMenu = useCallback(() => {
    if (artifactAddMenuRef.current?.contains(document.activeElement)) {
      artifactAddTriggerRef.current?.focus();
    }
    setArtifactAddMenu(null);
  }, []);

  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- Closes a transient header menu when its owning drawer is no longer visible.
    if (activePanel !== 'artifacts') setArtifactAddMenu(null);
  }, [activePanel]);

  useEffect(() => {
    if (!artifactAddMenuOpen) return;
    artifactAddMenuRef.current
      ?.querySelector<HTMLElement>('[role="menuitem"]:not([disabled])')
      ?.focus();
  }, [artifactAddMenuOpen]);

  useEffect(() => {
    if (!artifactAddMenuOpen) return;
    const close = () => closeArtifactAddMenu();
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') closeArtifactAddMenu();
    };
    const onScroll = (e: Event) => {
      const trigger = artifactAddTriggerRef.current;
      const target = e.target;
      if (!trigger || target === document || !(target instanceof Node)) {
        close();
        return;
      }
      if (target.contains(trigger)) close();
    };
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('resize', close);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('resize', close);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [artifactAddMenuOpen, closeArtifactAddMenu]);

  useLayoutEffect(() => {
    const trigger = artifactAddTriggerRef.current;
    if (!artifactAddMenu || !trigger) return;
    if (!trigger.isConnected) {
      setArtifactAddMenu(null);
      return;
    }
    const rect = trigger.getBoundingClientRect();
    if (!rect.width && !rect.height) return;
    const style = artifactAddMenuStyle(trigger);
    if (!sameFloatingMenuStyle(style, artifactAddMenu.style)) {
      setArtifactAddMenu({ style });
    }
  }, [artifactAddMenu, activePanel]);

  const sessionId = details?.session?.id || null;
  // Narrow store subscriptions: each value the page shell renders gets its
  // own selector, so this (very large) component body only re-runs when one
  // of these actually changes. Subscribing to the whole `sessions[sessionId]`
  // object re-rendered the entire page on every session mutation. Streaming
  // text deltas are deliberately NOT subscribed here — ChatFirstLayout owns
  // that subscription so per-token updates re-render only the chat area.
  // Selectors return raw store references (stable across unrelated
  // mutations); fallbacks are applied below.
  const storeMessages = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId]?.messages : undefined
  );
  const authoritativeMessageCount = useSessionMessageCount(workspaceId, sessionId);
  const storeToolCalls = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId]?.toolCalls : undefined
  );
  const isStreaming = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId]?.isStreaming || false : false
  );
  const runStartedAt = useAssistantStore((state) =>
    sessionId ? activeRunStartedAt(state.sessions[sessionId]) : null
  );
  const runRetry = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId]?.runRetry ?? null : null
  );
  const storeQueuedMessageIds = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId]?.queuedMessageIds : undefined
  );
  const hasOlderMessages = useAssistantStore((state) =>
    sessionId ? !!state.sessions[sessionId]?.hasOlderMessages : false
  );
  const isLoadingOlderMessages = useAssistantStore((state) =>
    sessionId ? !!state.sessions[sessionId]?.isLoadingOlderMessages : false
  );
  const storeRuns = useAssistantStore((state) =>
    sessionId ? state.sessions[sessionId]?.runs : undefined
  );
  const lastLoadedSessionUpdatedAtRef = useRef<NumericTimestamp>(null);

  const [refreshDetails] = useState(createSingleFlight);
  const loadDetails = useCallback(
    (source: RefreshSource = 'explicit') => refreshDetails(workspaceId, async () => {
      try {
        const nextDetails = await getWorkspaceDetails(workspaceId, DETAILS_WITH_FILES);
        if (currentWorkspaceIdRef.current !== workspaceId) return;
        useTaskStore.getState().seedTasks(workspaceId, nextDetails.tasks);
        setDetails(nextDetails);
        setError('');

        if (nextDetails?.session) {
          useAssistantStore.getState().invalidateMessageCount(nextDetails.session.id);
          const store = useAssistantStore.getState();
          store.setActiveSessionForTab(`workspace:${workspaceId}`, nextDetails.session.id);

          const existingSession = store.sessions[nextDetails.session.id];
          const needsInitialHydration = !existingSession;
          const hasUnloadedUpdate =
            nextDetails.session.updatedAt &&
            lastLoadedSessionUpdatedAtRef.current !== nextDetails.session.updatedAt;
          // Re-reading mid-stream would drop the message being streamed, so a
          // streaming session only hydrates once the server shows no active
          // run — which also recovers from a missed terminal run event.
          const streamingRuns =
            hasUnloadedUpdate && existingSession?.isStreaming
              ? await assistantClient.listRuns(workspaceId, nextDetails.session.id)
              : null;
          if (currentWorkspaceIdRef.current !== workspaceId) return;
          const shouldHydrateSession =
            needsInitialHydration ||
            (hasUnloadedUpdate && !streamingRuns?.some(isRunActive));

          if (shouldHydrateSession) {
            const hydrated = await hydrateSession(workspaceId, nextDetails.session, {
              queuedMessageIds: nextDetails.queuedMessageIds || [],
              runs: streamingRuns ?? undefined,
              isCurrent: () => currentWorkspaceIdRef.current === workspaceId,
            });
            if (!hydrated) return;
            lastLoadedSessionUpdatedAtRef.current = nextDetails.session.updatedAt || null;
            if (needsInitialHydration) {
              void restorePendingAsk(workspaceId, nextDetails.session.id);
            }
          }
        }
      } catch (err) {
        setError(errorMessage(err, 'Failed to load workspace.'));
      }
    }, source),
    [refreshDetails, setError, workspaceId]
  );

  // Delete the file currently open in the preview panel (artifacts only —
  // memory files are protected). Confirmation is the armed two-click on the
  // panel's own delete button. Deletes, closes the panel, and refreshes the
  // workspace details so the artifact tree/count update promptly. The button
  // says "Delete file": the backend refuses a folder rather than removing it
  // recursively, as it may be when the preview could not read the path.
  const handlePreviewDelete = useCallback(async () => {
    const entry = previewEntry?.entry;
    if (!entry?.path) return;
    try {
      await deleteWorkspacePath(workspaceId, entry.path, { fileOnly: true });
      patchWorkspaceUi({ previewEntry: null });
      await loadDetails();
    } catch (error) {
      console.error(`Failed to delete "${entry.path}":`, error);
      window.alert(`Failed to delete \u201c${entry.name}\u201d: ${String(error)}`);
    }
  }, [previewEntry, workspaceId, patchWorkspaceUi, loadDetails]);

  // ── Workspace Settings modal openers ───────────────────────────────────
  const openSettings = useCallback(
    (selection?: SettingsSelection | null) => {
      setSettingsSelection(selection ?? null);
      setSettingsOpen(true);
      setAgentError('');
    },
    [setAgentError]
  );

  const openAgentEdit = useCallback(
    (workspaceAgentId: string) => {
      openSettings({ kind: 'agent', agentId: workspaceAgentId });
    },
    [openSettings]
  );

  const setCrewPickerOpen = useCallback(
    (open: boolean | ((current: boolean) => boolean)) => {
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId] ?? EMPTY_WORKSPACE_UI;
        const next = typeof open === 'function' ? open(current.crewPickerOpen) : open;
        return { ...prev, [workspaceId]: { ...current, crewPickerOpen: next } };
      });
    },
    [workspaceId]
  );
  const toggleCrewPicker = useCallback(() => setCrewPickerOpen((open) => !open), [setCrewPickerOpen]);
  const openCrewPicker = useCallback(() => setCrewPickerOpen(true), [setCrewPickerOpen]);

  const handleSettingsClose = useCallback(() => {
    setSettingsOpen(false);
  }, []);

  const handleSettingsChanged = useCallback(async () => {
    await loadDetails();
  }, [loadDetails]);

  // Schedule controls — Run / Pause / Resume. Mirror Fleet.jsx so the
  // workspace page can drive the periodic schedule without the user having
  // to jump back to the Fleet view.
  const [runNowBusy, setRunNowBusy] = useByWorkspace(workspaceId, false);
  // Reflect an inline title rename immediately on the page, then refresh the
  // Fleet rail so its row updates at once rather than on the next 5s poll.
  const handleTitleSaved = useCallback(
    (title: string) => {
      setDetails((current) =>
        current?.workspaceId === workspaceId ? { ...current, title } : current
      );
      void loadWorkspaces?.();
    },
    [loadWorkspaces, workspaceId]
  );

  const handleRunNow = useCallback(async () => {
    if (runNowBusy) return;
    useFleetActivityStore.getState().dismissRunNowSkipped(workspaceId);
    setRunNowBusy(true);
    try {
      await runWorkspaceNow(workspaceId);
      setError('');
      await loadDetails();
    } catch (err) {
      setError(errorMessage(err, 'Failed to start run.'));
    } finally {
      setRunNowBusy(false);
    }
  }, [loadDetails, runNowBusy, setError, setRunNowBusy, workspaceId]);

  // Track the run id we asked to cancel so the Stop button stays in a
  // "stopping…" state until the details confirm the run flipped to a
  // terminal state. `assistant_cancel_run` only *signals* the cancel
  // token — the engine flips RunStatus on its next checkpoint — so
  // clearing busy on resolve would re-arm the button while the run is
  // still streaming.
  const [cancellingRunId, setCancellingRunId] = useByWorkspace<string | null>(workspaceId, null);
  const handleStop = useCallback(
    async (runId: string | null) => {
      if (!runId || cancellingRunId) return;
      setCancellingRunId(runId);
      try {
        await assistantClient.cancelRun(workspaceId, runId);
        setError('');
        await loadDetails();
      } catch (err) {
        setError(errorMessage(err, 'Failed to stop run.'));
        setCancellingRunId(null);
      }
    },
    [cancellingRunId, loadDetails, setCancellingRunId, setError, workspaceId]
  );

  const [pauseBusy, setPauseBusy] = useByWorkspace(workspaceId, false);
  const handleTogglePause = useCallback(
    async (nextPaused: boolean) => {
      if (pauseBusy) return;
      setPauseBusy(true);
      // Optimistically flip the pause flag so the button swaps
      // immediately — the next details poll will reconcile if the backend
      // disagrees.
      setDetails((current) =>
        current?.workspaceId === workspaceId ? { ...current, schedulePaused: nextPaused } : current
      );
      try {
        await setWorkspaceSchedulePaused(workspaceId, nextPaused);
        setError('');
        await loadDetails();
      } catch (err) {
        setError(errorMessage(err, 'Failed to update pause state.'));
        setDetails((current) =>
        current?.workspaceId === workspaceId ? { ...current, schedulePaused: !nextPaused } : current
      );
      } finally {
        setPauseBusy(false);
      }
    },
    [loadDetails, pauseBusy, setError, setPauseBusy, workspaceId]
  );

  const handleAgentRemove = useCallback(
    async (workspaceAgentId: string) => {
      if (agentBusy) return;
      setAgentBusy(`remove:${workspaceAgentId}`);
      setAgentError('');
      try {
        await workspaceDeleteAgent(workspaceId, workspaceAgentId);
        await loadDetails();
      } catch (err) {
        setAgentError(errorMessage(err, 'Failed to remove agent.'));
      } finally {
        setAgentBusy('');
      }
    },
    [agentBusy, loadDetails, setAgentBusy, setAgentError, workspaceId]
  );

  useEffect(() => {
    lastLoadedSessionUpdatedAtRef.current = null;
    let active = true;
    // eslint-disable-next-line react-hooks/set-state-in-effect -- Show the placeholder until this workspace entry's refresh settles.
    setIsLoading(true);
    void loadDetails().finally(() => {
      if (active) setIsLoading(false);
    });
    const interval = window.setInterval(() => loadDetails('interval'), REFRESH_INTERVAL_MS);
    return () => {
      active = false;
      window.clearInterval(interval);
    };
  }, [loadDetails]);

  const memories = useMemo(() => details?.memories || [], [details?.memories]);
  // `viewingTask` is a snapshot from when the panel opened; follow the store's
  // copy (polls and `task_updated`) so status and session stay live. The
  // snapshot covers a task the store has not seen yet.
  const storedViewingTask = useTask(workspaceId, viewingTask?.id);
  const liveViewingTask = viewingTask ? (storedViewingTask ?? viewingTask) : null;
  const artifactCount = Number(details?.artifactCount ?? 0);
  const artifactCountCapped = details?.artifactCountCapped ?? false;

  // Open another workspace file in the preview — used when a link inside a
  // previewed file points at a sibling (an index page linking to a report, a
  // doc linking to another .md). Resolve against the memory list to keep the
  // right kind/label; otherwise synthesize a minimal entry so any in-root file
  // still opens (the panel derives its viewer from path). Artifacts have no
  // list to resolve against — the panel lazy-loads its tree one directory at a
  // time — so a link to one always takes the synthesized path.
  // A file under `.clai/memory/` is a memory even when the list does not carry
  // it, so it never gets the artifact-only delete button.
  // Stable identity: feeds WorkspaceFileContext; a new value re-embeds every chat chart.
  const memoriesRef = useRef(memories);
  useEffect(() => {
    memoriesRef.current = memories;
  });
  const previewEntryForPath = useCallback((path: string): PreviewEntry => {
    const memoryMatch = memoriesRef.current.find((item) => item.path === path);
    if (memoryMatch) return { kind: 'memory', entry: memoryMatch };
    const kind = path.startsWith('.clai/memory/') ? 'memory' : 'artifact';
    return { kind, entry: fileEntryForPath(path) };
  }, []);
  // Also opens files linked from chat, where no drawer may be open: the
  // preview only shows under the memories/artifacts drawer, so open the one
  // that owns the file unless one of them already is.
  const previewNavigation = useCallback(
    (current: WorkspaceUiState, path: string, line?: number): WorkspaceUiState => {
      const next = { ...previewEntryForPath(path), line, navigationId: (current.previewEntry?.navigationId ?? 0) + 1 };
      const showsPreview = current.activePanel === 'memories' || current.activePanel === 'artifacts';
      return {
        ...current,
        activePanel: showsPreview ? current.activePanel : next.kind === 'memory' ? 'memories' : 'artifacts',
        previewEntry: next,
        viewingTask: null,
        previousTasks: EMPTY_TASKS,
        crewPickerOpen: false,
      };
    },
    [previewEntryForPath]
  );
  const navigatePreviewFile = useCallback(
    (path: string, line?: number) => {
      setUiByWorkspace((prev) => ({
        ...prev,
        [workspaceId]: previewNavigation(prev[workspaceId] ?? EMPTY_WORKSPACE_UI, path, line),
      }));
    },
    [previewNavigation, workspaceId]
  );
  // "Open in default app" from the preview, kept here so a request in flight
  // or its failure survives closing the preview and switching workspace.
  const defaultAppOpens = useDefaultAppOpens();
  const previewPath = previewEntry?.entry.path;
  // Any change to this workspace's view state is the user moving on, which a
  // late answer to a chat link must not undo.
  const workspaceUiRef = useRef<WorkspaceUiState | undefined>(undefined);
  useLayoutEffect(() => {
    workspaceUiRef.current = uiByWorkspace[workspaceId];
  });
  // App updates preserve the user's last navigation so they don't cancel
  // pending chat links. Discarded state updates leave only weak entries.
  const appViews = useRef(new WeakMap<WorkspaceUiState, WorkspaceUiState>());
  const userView = useCallback(
    (view: WorkspaceUiState) => appViews.current.get(view) ?? view,
    []
  );
  // What a chat link was activated from: where the user was, and the preview
  // on screen, which an in-place refresh replaces without the user moving.
  const captureChatView = useCallback(
    (): ChatView => {
      const view = workspaceUiRef.current;
      return { user: view && userView(view), preview: view?.previewEntry };
    },
    [userView]
  );
  // Every check below runs in the state updater, after any change already
  // queued but not shown yet, such as a link clicked in an HTML preview.
  const openChatPreview = useCallback(
    (path: string, line?: number, asked?: ChatView) => {
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId];
        if (asked && (current && userView(current)) !== asked.user) return prev;
        return { ...prev, [workspaceId]: previewNavigation(current ?? EMPTY_WORKSPACE_UI, path, line) };
      });
    },
    [previewNavigation, userView, workspaceId]
  );
  // Replaces the preview of `path` that `asked` showed, if it is still shown.
  // Without `refresh` it closes it: a failed chat open shows it is stale, and
  // reading it again could show a refused file. A refresh also needs the
  // user still where they were; a close does not, so a stale preview never
  // stays up.
  const replaceChatPreview = useCallback(
    (path: string, asked: ChatView, refresh?: (shown: PreviewEntry) => PreviewEntry) => {
      const shown = asked.preview;
      if (shown?.entry.path !== path) return;
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId];
        if (!current || current.previewEntry !== shown) return prev;
        if (refresh && userView(current) !== asked.user) return prev;
        const next = { ...current, previewEntry: refresh ? refresh(shown) : null };
        appViews.current.set(next, userView(current));
        return { ...prev, [workspaceId]: next };
      });
    },
    [userView, workspaceId]
  );
  // An older chat link to the previewed file answered with a preview after
  // newer links that left the view as it was: read the file again, at the
  // linked line. The navigation id follows the preview on screen, so every
  // refresh is a new read.
  const refreshChatPreview = useCallback(
    (path: string, line: number | undefined, asked: ChatView) =>
      replaceChatPreview(path, asked, (shown) => ({
        ...previewEntryForPath(path),
        line,
        navigationId: (shown.navigationId ?? 0) + 1,
      })),
    [previewEntryForPath, replaceChatPreview]
  );
  // The chat's own file links: supported files preview here, the rest open
  // in the OS default app. Task logs and previews keep `navigatePreviewFile`.
  const activateChatFileRoute = useChatFileActivation({
    workspaceId,
    captureView: captureChatView,
    openPreview: openChatPreview,
    refreshPreview: refreshChatPreview,
    onError: setFileOpenError,
    onOpenFailed: replaceChatPreview,
  });
  // Bumped when a chat link to the previewed file is activated: the panel
  // drops an armed Delete at once, before the backend answers, without
  // reading the file.
  const [previewDisarms, setPreviewDisarms] = useState(0);
  const activateChatFile = useCallback<ActivateFile>(
    (activation) => {
      if (activation.path === workspaceUiRef.current?.previewEntry?.entry.path) {
        setPreviewDisarms((count) => count + 1);
      }
      activateChatFileRoute(activation);
    },
    [activateChatFileRoute]
  );
  // Lets markdown anywhere on the page (chat, task logs, previews) open
  // workspace files and resolve absolute paths inside the workspace.
  const rootPath = details?.rootPath ?? undefined;
  const workspaceFiles = useMemo<WorkspaceFileLocation>(
    () => ({ workspaceId, basePath: '', rootPath, openFile: navigatePreviewFile }),
    [workspaceId, rootPath, navigatePreviewFile]
  );

  const messages = storeMessages || EMPTY_MESSAGES;
  // While the initial entry load is in flight and no messages have arrived
  // yet, the conversation is unknown — not provably empty. Suppress the
  // "Start a conversation" empty state until loading settles so an existing
  // conversation doesn't flash the empty placeholder before its history lands.
  const isHydrating = messages.length === 0 && (isLoading || !detailsReady);
  // Before the scalar count arrives, the loaded window is the best available answer.
  const totalMessageCount = authoritativeMessageCount ?? messages.length;
  const toolCalls = storeToolCalls || EMPTY_TOOL_CALLS;
  // Store is the live source once the session is hydrated; the workspace
  // details cover the first render before hydration.
  const queuedMessageIds =
    storeQueuedMessageIds ?? details?.queuedMessageIds ?? EMPTY_QUEUED_IDS;
  const {
    onDeleteQueuedMessage: handleDeleteQueuedMessage,
    onEditQueuedMessage: handleEditQueuedMessage,
    onLoadOlderMessages: handleLoadOlderMessages,
  } = useSessionChatActions(workspaceId, sessionId);

  const forkPromptStartedRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    if (!details || forkPromptStartedRef.current.has(workspaceId)) return;

    const prompt = takePendingForkPrompt(workspaceId);
    if (!prompt) return;

    forkPromptStartedRef.current.add(workspaceId);
    let cancelled = false;

    const startForkPrompt = async () => {
      try {
        const binding = await getOrCreateWorkspaceSession(workspaceId);
        const connectionId = binding.providerConnectionId;
        if (!connectionId) {
          throw new Error(
            'Add an enabled assistant provider connection before sending the fork prompt.'
          );
        }

        const store = useAssistantStore.getState();
        store.initSession(binding.session);
        store.setActiveSessionForTab(`workspace:${workspaceId}`, binding.session.id);

        const result = await assistantClient.sendMessage(workspaceId, binding.session.id, prompt, connectionId);
        if (cancelled) return;

        store.addMessage(binding.session.id, result.message);
        store.invalidateMessageCount(binding.session.id);
        if (result.queued) {
          store.markMessageQueued(binding.session.id, result.message.id);
        }
        await loadDetails();
      } catch (err) {
        if (!cancelled) {
          setError(errorMessage(err, 'Failed to start the fork prompt.'));
        }
      }
    };

    void startForkPrompt();
    return () => {
      cancelled = true;
    };
  }, [loadDetails, details, setError, workspaceId]);

  const { tasks, hasOlder, loadingOlder, loadOlder } = useTaskList(workspaceId, details);
  // The open log and its breadcrumb read the task store, which the list's older
  // pages stay out of: hand it the task and its listed ancestors.
  const openTaskTranscript = (task: WorkspaceTaskResponse) => {
    const lineage: WorkspaceTaskResponse[] = [];
    let next: WorkspaceTaskResponse | undefined = task;
    while (next && !lineage.includes(next)) {
      lineage.push(next);
      const parentId: string | null = next.parentTaskId;
      next = tasks.find((entry) => entry.id === parentId);
    }
    useTaskStore.getState().seedTasks(workspaceId, lineage);
    patchWorkspaceUi({ previewEntry: null, viewingTask: task, previousTasks: EMPTY_TASKS });
  };

  // The chat's delegated-task cards are frozen at the moment of their tool
  // call — the tasks drawer owns what is happening now. So the chat gets no
  // live task data: handing it a fresh array every 5s poll would repaint
  // cards that cannot change.
  //
  // The roster it does need (faces, names) keeps one reference across polls
  // that changed nothing about a face — see `useStableRoster` — and the tasks
  // a click or a request card has to resolve are read from a ref instead of a
  // prop.
  const chatRoster = useStableRoster(details?.assignedAgents);

  const tasksRef = useRef<readonly WorkspaceTaskResponse[]>(EMPTY_TASKS);
  useEffect(() => {
    tasksRef.current = details?.tasks || EMPTY_TASKS;
  }, [details]);

  const loadedTasks = useCallback(() => tasksRef.current, []);
  const showTasksPanel = useCallback(() => setActivePanel('tasks'), [setActivePanel]);
  useCtrlShiftShortcut('KeyA', useCallback(() => setActivePanel(togglePanel('artifacts')), [setActivePanel]));
  // One updater, reading and writing this workspace's own view in a single
  // functional update: an answer that arrives late decides against the view it
  // will actually land in, not against a copy that may have moved on.
  const updateViewingTask = useCallback(
    (update: (current: TaskView) => { viewingTask: WorkspaceTaskResponse | null } | null) => {
      setUiByWorkspace((prev) => {
        const current = prev[workspaceId] ?? EMPTY_WORKSPACE_UI;
        const patch = update(current);
        if (!patch) return prev;
        // showTasksPanel already recorded the click. Filling in its transcript
        // must not supersede a file link clicked while the task was loading.
        const next = { ...current, ...patch };
        appViews.current.set(next, userView(current));
        return { ...prev, [workspaceId]: next };
      });
    },
    [userView, workspaceId]
  );
  const handleTaskNotFound = useCallback(() => setError('Task not found.'), [setError]);
  const openTaskById = useOpenTask({
    workspaceId,
    loadedTasks,
    showTasksPanel,
    updateViewingTask,
    onNotFound: handleTaskNotFound,
  });
  // From the chat: nothing to go Back to.
  const openTask = useCallback(
    (taskId: string) => {
      patchWorkspaceUi({ previousTasks: EMPTY_TASKS });
      openTaskById(taskId);
    },
    [openTaskById, patchWorkspaceUi]
  );
  // A task opened from elsewhere (a Fleet stage card) rides in on the route state, once.
  const location = useLocation();
  const navigate = useNavigate();
  const routedTaskId = (location.state as { openTaskId?: string } | null)?.openTaskId;
  useEffect(() => {
    if (!routedTaskId) return;
    // eslint-disable-next-line react-hooks/set-state-in-effect -- consumes the route state, an external one-shot input, and clears it.
    openTask(routedTaskId);
    navigate(location.pathname, { replace: true });
  }, [routedTaskId, openTask, navigate, location.pathname]);
  // From inside a task's log: Back returns to it.
  const openNestedTask = useCallback(
    (taskId: string) => {
      if (viewingTask) patchWorkspaceUi({ previousTasks: [...previousTasks, viewingTask] });
      openTaskById(taskId);
    },
    [openTaskById, patchWorkspaceUi, previousTasks, viewingTask]
  );
  const backToPreviousTask = useCallback(() => {
    const previous = previousTasks[previousTasks.length - 1];
    if (previous) {
      patchWorkspaceUi({ viewingTask: previous, previousTasks: previousTasks.slice(0, -1) });
    }
  }, [patchWorkspaceUi, previousTasks]);
  // The manager session's currently-in-flight run, if any. Drives the
  // header Stop button + hides Run-now while a run is mid-stream.
  // `details.runs` holds only the newest run and the newest non-terminal
  // run (if older), so the first non-terminal entry is the one to cancel.
  const activeRun =
    (details?.runs || []).find((run) => ACTIVE_RUN_STATUSES.includes(run.status)) || null;
  const hasActiveRun = !!activeRun;
  // Ctrl+C cancels the in-flight run (terminal-style interrupt). The guard
  // logic lives in shouldCancelRunOnKey so it stays unit-tested: a real text
  // selection still copies, Ctrl+C inside the integrated terminal reaches the
  // PTY, and macOS Cmd+C is never intercepted.
  useEffect(() => {
    if (!hasActiveRun) return;
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      const sel = window.getSelection();
      const cancel = shouldCancelRunOnKey({
        ctrlKey: e.ctrlKey,
        metaKey: e.metaKey,
        altKey: e.altKey,
        shiftKey: e.shiftKey,
        key: e.key,
        hasActiveRun,
        hasTextSelection: !!sel && !sel.isCollapsed && sel.toString().length > 0,
        targetInTerminal: !!target?.closest('.xterm'),
      });
      if (!cancel) return;
      e.preventDefault();
      void handleStop(activeRun?.id || null);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [hasActiveRun, activeRun?.id, handleStop]);
  // Surface the most recent run's failure in the chat. Derived from the
  // newest run, so it clears automatically when the next run starts. Without
  // this, a failed turn (e.g. a provider usage/token limit) shows nothing.
  const failure = runFailure(getLastRunInfo(storeRuns || details?.runs));
  useVisibleWorkspaceRead(workspaceId, isStreaming);
  // Clear the "stopping…" lock once the cancelled run leaves the active
  // set. The cancel propagation is async (engine checkpoints), so we
  // can't clear on the cancel call returning, nor before the details load
  // on returning to the workspace.
  useEffect(() => {
    if (!cancellingRunId || !details) return;
    const stillActive = (details.runs || []).some(
      (run) => run.id === cancellingRunId && ACTIVE_RUN_STATUSES.includes(run.status)
    );
    if (!stillActive) setCancellingRunId(null);
  }, [details, cancellingRunId, setCancellingRunId]);
  const stopBusy = cancellingRunId !== null;

  // Drawer header actions for the artifacts panel: hand the workspace
  // folder to the user's editor/terminal (Settings → Applications), and
  // import files picked in the native dialog.
  const handleOpenWorkspaceIn = useCallback(
    async (target: 'editor' | 'terminal' | 'system') => {
      try {
        await openWorkspacePath(workspaceId, null, target);
      } catch (err) {
        setError(errorMessage(err, `Failed to open the workspace in the ${target}.`));
      }
    },
    [setError, workspaceId]
  );

  // Select an artifact: binary/rich files (viewer === 'external') can't be
  // rendered in the text preview, so launch the OS default app instead of
  // opening a panel that would error on non-UTF-8 content.
  const handleSelectArtifact = useCallback(
    (entry: WorkspaceFileEntry) => {
      if (entry.viewer === 'external') {
        openWorkspacePath(workspaceId, entry.relativePath, 'system').catch((err) => {
          setError(errorMessage(err, `Failed to open ${entry.name} with the system app.`));
        });
        return;
      }
      openPreviewEntry({ kind: 'artifact', entry });
    },
    [workspaceId, openPreviewEntry, setError]
  );

  const handleAddArtifacts = useCallback(
    async (kind: ArtifactImportKind) => {
      if (artifactImportBusy) return;
      closeArtifactAddMenu();
      setArtifactImportBusy(true);
      let shouldRefresh = false;
      let importErrorMessage: string | null = null;
      try {
        shouldRefresh = true;
        const imported = await importWorkspaceFiles(workspaceId, kind);
        if (imported.length === 0) {
          shouldRefresh = false;
          return;
        }
        setError('');
      } catch (err) {
        importErrorMessage = errorMessage(
          err,
          kind === 'folders' ? 'Failed to add folders.' : 'Failed to add files.'
        );
        setError(importErrorMessage);
      } finally {
        if (shouldRefresh) {
          try {
            await loadDetails();
          } catch (err) {
            if (!importErrorMessage) setError(errorMessage(err, 'Failed to refresh workspace.'));
          }
          if (importErrorMessage) setError(importErrorMessage);
        }
        setArtifactImportBusy(false);
      }
    },
    [
      artifactImportBusy,
      closeArtifactAddMenu,
      workspaceId,
      loadDetails,
      setArtifactImportBusy,
      setError,
    ]
  );

  const page = (
    <div className={styles.workspacePage}>
      <WorkspaceHeader
        details={details}
        workspaceId={workspaceId}
        listTitle={workspaces?.find((entry) => entry.id === workspaceId)?.title}
        isGenericWorkspace={isGenericWorkspace}
        messageCount={totalMessageCount}
        memories={memories}
        artifactCount={artifactCount}
        artifactCountCapped={artifactCountCapped}
        activePanel={activePanel}
        setActivePanel={setActivePanel}
        onTitleSaved={handleTitleSaved}
        onLauncherWarning={(warning) => setLauncherWarning(warning || '')}
        onRunNow={handleRunNow}
        onTogglePause={handleTogglePause}
        onStop={handleStop}
        activeRunId={activeRun?.id || null}
        hasActiveRun={hasActiveRun}
        runNowBusy={runNowBusy}
        pauseBusy={pauseBusy}
        stopBusy={stopBusy}
        otherAttention={Object.entries(attentionCounts ?? {}).filter(([id, count]) => id !== workspaceId && id !== '__null' && count > 0).length}
        onShowAttention={showAttention ?? (() => {})}
      />

      {error && <div className={styles.errorBanner}>{error}</div>}
      {fileOpenError && (
        <div className={`${styles.errorBanner} ${styles.dismissibleBanner}`} role="alert">
          <span>{fileOpenError}</span>
          <button
            type="button"
            className={styles.bannerDismiss}
            onClick={() => setFileOpenError('')}
            aria-label="Dismiss file error"
          >
            ×
          </button>
        </div>
      )}
      {launcherWarning && <div className={styles.errorBanner} role="alert">{launcherWarning}</div>}


      <div className={styles.workspaceBody}>
        {/* Keyed by workspace so a switch applies the new workspace's panel
            padding at once instead of animating from the previous one's. */}
        <div
          key={workspaceId}
          className={`${styles.workspaceMain} ${
            isSidePanelOpen
              ? styles.workspaceMainWithPreview
              : activePanel
                ? styles.workspaceMainWithDrawer
                : ''
          }`}
        >
          <ChatFirstLayout
            sessionId={sessionId}
            workspaceId={workspaceId}
            messages={messages}
            isHydrating={isHydrating}
            toolCalls={toolCalls}
            isStreaming={isStreaming}
            failure={failure}
            runStartedAt={runStartedAt}
            runRetry={runRetry}
            queuedMessageIds={queuedMessageIds}
            onDeleteQueuedMessage={handleDeleteQueuedMessage}
            onEditQueuedMessage={handleEditQueuedMessage}
            hasOlderMessages={hasOlderMessages}
            isLoadingOlderMessages={isLoadingOlderMessages}
            onLoadOlderMessages={handleLoadOlderMessages}
            taskRoster={chatRoster}
            onOpenTask={openTask}
            onActivateFile={activateChatFile}
            loadedTasks={loadedTasks}
            compactionRouteKey={details?.providerConnectionIds.join(',') ?? ''}
          />
        </div>

        {activePanel && previewEntry && (
          <WorkspaceFilePreviewPanel
            workspaceId={workspaceId}
            kind={previewEntry.kind}
            entry={previewEntry.entry}
            line={previewEntry.line}
            navigationId={previewEntry.navigationId}
            disarmKey={previewDisarms}
            onClose={closePreview}
            onNavigate={navigatePreviewFile}
            onDelete={previewEntry.kind === 'artifact' ? handlePreviewDelete : undefined}
            defaultAppOpen={previewPath ? defaultAppOpens.statusOf(workspaceId, previewPath) : undefined}
            onOpenInDefaultApp={previewPath ? () => void defaultAppOpens.open(workspaceId, previewPath) : undefined}
          />
        )}

        {activePanel === 'tasks' && liveViewingTask && (
          <WorkspaceTaskTranscriptPanel
            workspaceId={workspaceId}
            task={liveViewingTask}
            roster={chatRoster}
            onClose={closeTaskTranscript}
            onOpenTask={openNestedTask}
            onBack={previousTasks.length > 0 ? backToPreviousTask : undefined}
          />
        )}

        {activePanel && (
          <aside className={styles.workspaceDrawer} aria-label={`${activePanel} drawer`}>
            <div className={styles.workspaceDrawerHeader}>
              <span className={styles.workspaceDrawerTitle}>
                {activePanel.charAt(0).toUpperCase() + activePanel.slice(1)}
              </span>
              <div className={styles.workspaceDrawerActions}>
                {activePanel === 'artifacts' && (
                  <>
                    <span className={styles.artifactAddMenuAnchor}>
                      <button
                        type="button"
                        ref={artifactAddTriggerRef}
                        className={styles.workspaceDrawerIconAction}
                        onClick={(e) => {
                          if (artifactImportBusy) return;
                          if (artifactAddMenuOpen) {
                            closeArtifactAddMenu();
                            return;
                          }
                          setArtifactAddMenu({ style: artifactAddMenuStyle(e.currentTarget) });
                        }}
                        aria-disabled={artifactImportBusy || undefined}
                        title={
                          artifactImportBusy ? 'Adding…' : 'Add files or folders to the workspace'
                        }
                        aria-label="Add files or folders to the workspace"
                        aria-haspopup="menu"
                        aria-expanded={artifactAddMenuOpen}
                      >
                        <svg
                          width="15"
                          height="15"
                          viewBox="0 0 24 24"
                          fill="none"
                          stroke="currentColor"
                          strokeWidth="2"
                          strokeLinecap="round"
                          strokeLinejoin="round"
                          aria-hidden="true"
                        >
                          <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
                          <polyline points="14 2 14 8 20 8" />
                          <line x1="12" y1="12" x2="12" y2="18" />
                          <line x1="9" y1="15" x2="15" y2="15" />
                        </svg>
                      </button>
                      {artifactAddMenu &&
                        ReactDOM.createPortal(
                          <>
                            <button
                              type="button"
                              className={styles.artifactAddBackdrop}
                              aria-hidden="true"
                              tabIndex={-1}
                              onMouseDown={(e) => e.preventDefault()}
                              onClick={() => closeArtifactAddMenu()}
                            />
                            <div
                              className={styles.artifactAddMenu}
                              role="menu"
                              ref={artifactAddMenuRef}
                              style={artifactAddMenu.style}
                              onKeyDown={(e) => {
                                if (e.code !== 'Tab') return;
                                const items = Array.from(
                                  e.currentTarget.querySelectorAll<HTMLElement>(
                                    '[role="menuitem"]:not([disabled])'
                                  )
                                );
                                const at = items.indexOf(document.activeElement as HTMLElement);
                                const leaving = e.shiftKey
                                  ? at <= 0
                                  : at < 0 || at >= items.length - 1;
                                if (!leaving) return;
                                e.preventDefault();
                                closeArtifactAddMenu();
                              }}
                            >
                              <button
                                type="button"
                                className={styles.artifactAddMenuItem}
                                role="menuitem"
                                disabled={artifactImportBusy}
                                onClick={() => handleAddArtifacts('files')}
                              >
                                Files…
                              </button>
                              <button
                                type="button"
                                className={styles.artifactAddMenuItem}
                                role="menuitem"
                                disabled={artifactImportBusy}
                                onClick={() => handleAddArtifacts('folders')}
                              >
                                Folders…
                              </button>
                            </div>
                          </>,
                          document.body
                        )}
                    </span>
                    <button
                      type="button"
                      className={styles.workspaceDrawerIconAction}
                      onClick={() => handleOpenWorkspaceIn('system')}
                      title="Open the workspace folder in your file browser"
                      aria-label="Open the workspace folder in your file browser"
                    >
                      <svg
                        width="15"
                        height="15"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        strokeWidth="2"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                        aria-hidden="true"
                      >
                        <path d="M4 20h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13c0 1.1.9 2 2 2Z" />
                      </svg>
                    </button>
                    <button
                      type="button"
                      className={styles.workspaceDrawerIconAction}
                      onClick={() => handleOpenWorkspaceIn('editor')}
                      title="Open the workspace in your editor"
                      aria-label="Open the workspace in your editor"
                    >
                      <svg
                        width="15"
                        height="15"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        strokeWidth="2"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                        aria-hidden="true"
                      >
                        <polyline points="16 18 22 12 16 6" />
                        <polyline points="8 6 2 12 8 18" />
                      </svg>
                    </button>
                    <button
                      type="button"
                      className={styles.workspaceDrawerIconAction}
                      onClick={() => handleOpenWorkspaceIn('terminal')}
                      title="Open a terminal at the workspace folder"
                      aria-label="Open a terminal at the workspace folder"
                    >
                      <svg
                        width="15"
                        height="15"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        strokeWidth="2"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                        aria-hidden="true"
                      >
                        <polyline points="4 17 10 11 4 5" />
                        <line x1="12" y1="19" x2="20" y2="19" />
                      </svg>
                    </button>
                  </>
                )}
                {activePanel === 'agents' && crewManageable && (
                    <button
                      type="button"
                      className={styles.workspaceDrawerAction}
                      onClick={toggleCrewPicker}
                      disabled={!!agentBusy}
                      aria-expanded={crewPickerOpen}
                    >
                      {crewPickerOpen ? 'Done' : '+ Add'}
                    </button>
                  )}
                <button
                  type="button"
                  className={styles.workspaceDrawerClose}
                  onClick={() => setActivePanel(null)}
                  title="Close panel"
                  aria-label="Close panel"
                >
                  ×
                </button>
              </div>
            </div>

            <div className={styles.workspaceDrawerBody}>
              {!details && (
                <div className={styles.drawerEmpty} aria-busy="true">
                  Loading…
                </div>
              )}

              {details && activePanel === 'agents' && (
                <CrewList
                  workspaceId={workspaceId}
                  agents={details.assignedAgents}
                  // The poll's tasks only, as in the header.
                  tasks={tasks.filter((task) => details.tasks.some(({ id }) => id === task.id))}
                  manageable={crewManageable}
                  busy={agentBusy}
                  error={agentError}
                  pickerOpen={crewPickerOpen}
                  onOpenPicker={openCrewPicker}
                  onOpenEdit={openAgentEdit}
                  onRemove={handleAgentRemove}
                  onChanged={() => loadDetails()}
                />
              )}

              {details && activePanel === 'tasks' && (
                <TaskList
                  tasks={tasks}
                  roster={details.assignedAgents}
                  onViewTask={openTaskTranscript}
                  onLoadOlder={hasOlder ? loadOlder : undefined}
                  loadingOlder={loadingOlder}
                />
              )}

              {details && activePanel === 'memories' && (
                <WorkspaceFileEntryList
                  entries={memories}
                  emptyMessage="The workspace hasn't stored anything in memory yet."
                  onSelect={(entry) => openPreviewEntry({ kind: 'memory', entry })}
                />
              )}

              {details && activePanel === 'artifacts' && (
                <ArtifactsList
                  workspaceId={workspaceId}
                  totalCount={artifactCount}
                  totalCountCapped={artifactCountCapped}
                  latestModifiedAt={Number(details.artifactLatestModifiedAt ?? 0)}
                  onSelect={handleSelectArtifact}
                  onDeleted={handleArtifactDeleted}
                  onMoved={handleArtifactMoved}
                />
              )}
            </div>
          </aside>
        )}
      </div>

      <QuoteSelectionButton key={workspaceId} />

      <WorkspaceSettingsModal
        isOpen={settingsOpen}
        onClose={handleSettingsClose}
        workspaceId={workspaceId}
        details={details}
        workspaceList={{ workspaces, workspacesError, loadWorkspaces }}
        initialSelection={settingsSelection}
        onChanged={handleSettingsChanged}
        onLauncherWarning={(warning) => setLauncherWarning(warning || '')}
      />
    </div>
  );

  return <WorkspaceFileContext.Provider value={workspaceFiles}>{page}</WorkspaceFileContext.Provider>;
};

export default Workspace;
