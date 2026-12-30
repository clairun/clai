/**
 * Workspace Client
 *
 * Thin wrapper around Tauri invoke calls for workspace operations.
 */

import { invoke } from '@tauri-apps/api/core';
import type {
  ContentPart,
  WorkspaceAgentResponse,
  WorkspaceDirEntry,
  WorkspaceFileBytes,
  WorkspaceFileContent,
  WorkspaceFileEntry,
  WorkspaceListEntry,
  WorkspaceDetails,
  WorkspaceDetailsOptions,
  WorkspaceSessionBinding,
  WorkspaceTaskResponse,
  WorkspaceTaskSendResponse,
} from '../generated/bindings';

export async function getWorkspaceDetails(
  workspaceId: string,
  options: WorkspaceDetailsOptions
): Promise<WorkspaceDetails> {
  return invoke('workspace_get_details', { workspaceId, options });
}

export async function getOrCreateWorkspaceSession(
  workspaceId: string = 'default'
): Promise<WorkspaceSessionBinding> {
  return invoke('workspace_get_or_create_session', { workspaceId });
}

/**
 * List a single directory level of the artifact tree. Called lazily by the
 * artifacts panel — once for the root, then per folder as the user expands it —
 * so a workspace with tens of thousands of artifacts never has to be walked or
 * held in memory all at once. `path` is relative to the workspace root; omit it
 * (or pass '') for the root level.
 */
export async function listWorkspaceDir(
  workspaceId: string,
  path?: string
): Promise<WorkspaceDirEntry[]> {
  return invoke('workspace_list_dir', {
    request: { workspaceId, path: path || null },
  });
}

/**
 * Search the entire artifact tree server-side for files whose relative path
 * matches the query (case-insensitive). Needed because the panel only lazy-
 * loads the directory levels the user has expanded, so client-side filtering
 * could never span unopened folders.
 */
export async function searchWorkspaceArtifacts(
  workspaceId: string,
  query: string
): Promise<WorkspaceFileEntry[]> {
  return invoke('workspace_search_artifacts', {
    request: { workspaceId, query },
  });
}

/**
 * Read a workspace file as UTF-8 text, cut at its first 200,000 bytes. With
 * `completeHtml`, when the requested name or the file it resolves to is
 * `.html`/`.htm`, the backend returns the whole document up to 10,000,000
 * bytes and errors beyond that; other files read as without it.
 */
export async function readWorkspaceFile(
  workspaceId: string,
  path: string,
  options: { completeHtml?: boolean } = {},
): Promise<WorkspaceFileContent> {
  return invoke('workspace_read_file', {
    request: options.completeHtml ? { workspaceId, path, completeHtml: true } : { workspaceId, path },
  });
}

/**
 * Read a workspace file as base64-encoded bytes plus a best-effort MIME
 * type. Used by the HTML-preview bundler to inline local resources
 * (stylesheets, scripts, images, fonts) that a report references by
 * relative path. Resolution is confined to the workspace root server-side.
 */
export async function readWorkspaceFileBase64(
  workspaceId: string,
  path: string
): Promise<WorkspaceFileBytes> {
  return invoke('workspace_read_file_base64', {
    request: { workspaceId, path },
  });
}

/**
 * Persist a pasted/attached image under the workspace's image store and return
 * a ready-to-attach `ContentPart` (image) referencing the stored file.
 * `dataBase64` must be the raw base64 bytes (no `data:` URL prefix).
 */
export async function storeWorkspaceImage(
  workspaceId: string,
  dataBase64: string,
  mediaType: string,
  filename: string | null = null,
): Promise<ContentPart> {
  return invoke('workspace_store_image', {
    request: { workspaceId, dataBase64, mediaType, filename },
  });
}

export async function pickAndStoreWorkspaceImage(
  workspaceId: string,
): Promise<ContentPart | null> {
  // The native file dialog runs in the backend so the chosen path never
  // crosses the renderer trust boundary. Returns null if the user cancels.
  return invoke('workspace_pick_and_store_image', { workspaceId });
}

/** An image picked in the native dialog, not stored yet. */
export interface PickedImage {
  dataBase64: string;
  mediaType: string;
  filename: string | null;
}

/** Pick an image for a workspace that does not exist yet; store it with `storeWorkspaceImage`. */
export async function pickImage(): Promise<PickedImage | null> {
  return invoke('workspace_pick_image');
}

/** Delete an artifact file or folder (recursive) from the workspace. Backend
 *  refuses the root and protected dirs (.clai/.git/target/…). With `fileOnly`
 *  the backend refuses anything but a file, so a path that turned out to be a
 *  folder is never removed recursively; without it the request omits the
 *  field, as it always did. */
export async function deleteWorkspacePath(
  workspaceId: string,
  path: string,
  options: { fileOnly?: boolean } = {}
): Promise<void> {
  return invoke('workspace_delete_path', {
    request: { workspaceId, path, ...(options.fileOnly ? { fileOnly: true } : {}) },
  });
}

/** Copy a file/folder from one workspace into another (drag-and-drop). Returns
 *  the created name at the destination root. */
export async function copyWorkspacePath(
  sourceWorkspaceId: string,
  path: string,
  destWorkspaceId: string
): Promise<string> {
  return invoke('workspace_copy_path', {
    request: { sourceWorkspaceId, path, destWorkspaceId },
  });
}

/** Move a file/folder into another folder in the same workspace. Returns the
 *  final workspace-relative path after collision-free naming. */
export async function moveWorkspacePath(
  workspaceId: string,
  path: string,
  destDirPath: string
): Promise<string> {
  return invoke('workspace_move_path', {
    request: { workspaceId, path, destDirPath },
  });
}

export async function downloadWorkspaceFile(
  workspaceId: string,
  path: string,
  destination: string
): Promise<string> {
  return invoke('workspace_download_file', {
    request: { workspaceId, path, destination },
  });
}

/** Open a workspace file in the configured editor, system app or terminal,
 *  or the workspace folder when `relPath` is null. With `system`, and with
 *  `editor` when no editor is chosen, a given path must be a regular file. */
export async function openWorkspacePath(
  workspaceId: string,
  relPath: string | null,
  target: 'editor' | 'system' | 'terminal'
): Promise<void> {
  return invoke('open_workspace_path', { workspaceId, relPath, target });
}

/** How `openWorkspaceArtifact` was asked: a deliberate click on a file link
 *  in chat (`chat`) or the artifact panel's "Open in default app" (`manual`). */
export type WorkspaceArtifactOpenMode = 'chat' | 'manual';

/** `preview`: the file has an in-app viewer and was not opened elsewhere.
 *  `opened`: the file was handed to the OS default app. */
export type WorkspaceArtifactOpenResult = 'preview' | 'opened';

/**
 * Hand a workspace artifact to the OS default app, or, in `chat` mode, report
 * that it should be previewed in the app instead. The backend validates the
 * file and refuses launchable types; a refusal or launch failure rejects with
 * a message to show the user.
 */
export async function openWorkspaceArtifact(
  workspaceId: string,
  path: string,
  mode: WorkspaceArtifactOpenMode
): Promise<WorkspaceArtifactOpenResult> {
  return invoke('open_workspace_artifact', { workspaceId, path, mode });
}

export type WorkspaceImportKind = 'files' | 'folders';

/** Open a backend-owned native picker and copy selected files/folders into the workspace root. */
export async function importWorkspaceFiles(
  workspaceId: string,
  importKind: WorkspaceImportKind
): Promise<string[]> {
  return invoke('workspace_import_files', { workspaceId, importKind, destRelPath: null });
}

/** Persist the workspace's MCP selection.
 *  `mcpServerIds` is the effective (enabled) set that runs connect to;
 *  `disabledMcpServerIds` remembers attached-but-toggled-off servers so the
 *  context-bar toggle survives app restarts. */
export async function updateWorkspaceSessionMcp(
  workspaceId: string,
  mcpServerIds: string[],
  disabledMcpServerIds: string[] = []
): Promise<void> {
  return invoke('workspace_update_session_mcp', {
    request: { workspaceId, mcpServerIds, disabledMcpServerIds },
  });
}

export async function setWorkspaceProvider(
  workspaceId: string,
  providerConnectionId: string
): Promise<void> {
  return invoke('workspace_set_provider', { workspaceId, providerConnectionId });
}

export async function listWorkspaceAgents(workspaceId: string): Promise<WorkspaceAgentResponse[]> {
  return invoke('workspace_list_agents', { workspaceId });
}

// assignWorkspaceAgent / unassignWorkspaceAgent: removed. Agents are
// workspace-local; use workspaceCreateAgent / workspaceDeleteAgent from
// `../api/client.js` instead.

/**
 * One task by id, or null when it no longer exists.
 *
 * Workspace details carry only the 50 most recently touched tasks, so anything a
 * chat transcript points at from further back has to be fetched on demand.
 */
export async function getWorkspaceTask(
  workspaceId: string,
  taskId: string
): Promise<WorkspaceTaskResponse | null> {
  return invoke('workspace_task_by_id', {
    request: { workspaceId, taskId },
  });
}

/** The page of the task list that follows `last`; empty at the end. */
export async function getWorkspaceTasksBefore(
  last: WorkspaceTaskResponse
): Promise<WorkspaceTaskResponse[]> {
  const { workspaceId, id: taskId, updatedAt, createdAt } = last;
  return invoke('workspace_tasks_before', {
    request: { workspaceId, taskId, updatedAt, createdAt },
  });
}

/**
 * Stop a task's current cycle. Resolves with the task as it now is:
 * `stopping` until its run winds down, `stopped` when no run was active, and
 * unchanged (not an error) when it had already ended.
 */
export async function stopWorkspaceTask(
  workspaceId: string,
  taskId: string
): Promise<WorkspaceTaskResponse> {
  return invoke('workspace_stop_task', {
    request: { workspaceId, taskId },
  });
}

/**
 * Send the user's text to a task; queue for its current run or start a new cycle.
 */
export async function sendWorkspaceTaskMessage(
  workspaceId: string,
  taskId: string,
  message: string
): Promise<WorkspaceTaskSendResponse> {
  return invoke('workspace_send_task_message', {
    request: { workspaceId, taskId, message },
  });
}

export async function createWorkspace(title?: string | null): Promise<string> {
  return invoke('workspace_create', { title: title || null });
}

/**
 * Fork a workspace's durable setup and files into a new workspace. Runtime
 * state (runs/tasks/queued approvals) starts fresh. Returns the new workspace id.
 */
export async function forkWorkspace(
  workspaceId: string,
  prompt?: string | null,
  title?: string | null,
): Promise<string> {
  return invoke('workspace_fork', {
    request: {
      workspaceId,
      prompt: prompt || null,
      title: title || null,
    },
  });
}

/** Connect or disconnect two workspaces, whichever of the two is given first. */
export async function setWorkspacesConnected(
  workspaceId: string,
  otherWorkspaceId: string,
  connected: boolean,
): Promise<void> {
  return invoke('workspace_set_connected', { workspaceId, otherWorkspaceId, connected });
}

/** Pause or resume work from connected workspaces. The connections stay. */
export async function setRefusesWorkspaceWork(
  workspaceId: string,
  refuses: boolean,
): Promise<void> {
  return invoke('workspace_set_refuses_work', { workspaceId, refuses });
}

/** Save what connected workspaces' agents are told this one does; blank text clears it. */
export async function setWorkspaceServiceDescription(
  workspaceId: string,
  description: string,
): Promise<void> {
  return invoke('workspace_set_service_description', { workspaceId, description });
}

export async function listWorkspaces(): Promise<WorkspaceListEntry[]> {
  return invoke('workspace_list');
}

export async function deleteWorkspace(workspaceId: string): Promise<void> {
  return invoke('workspace_delete', { workspaceId });
}

export async function runWorkspaceNow(workspaceId: string): Promise<void> {
  return invoke('workspace_run_now', { workspaceId });
}

export async function setWorkspaceSchedulePaused(
  workspaceId: string,
  paused: boolean
): Promise<void> {
  return invoke('workspace_set_schedule_paused', { workspaceId, paused });
}

/**
 * Star or unstar a workspace — the rail pins starred workspaces in a
 * dedicated "Starred" section. Does not bump `updatedAt`, so toggling the
 * star never reorders the recency-sorted list. A returned string warns that
 * the saved change could not be reflected in the Linux app launcher.
 */
export async function setWorkspaceStarred(
  workspaceId: string,
  starred: boolean
): Promise<string | null> {
  return invoke('workspace_set_starred', { workspaceId, starred });
}

/** Whether the agent scheduler is globally paused (the "pause all" overlay). */
export async function getSchedulerPaused(): Promise<boolean> {
  return invoke('get_scheduler_paused');
}

/** Globally pause/resume the agent scheduler ("pause all workspaces"). */
export async function setSchedulerPaused(paused: boolean): Promise<void> {
  return invoke('set_scheduler_paused', { paused });
}

/** Returns a launcher warning after a saved rename, or null on full success. */
export async function setWorkspaceTitle(workspaceId: string, title: string): Promise<string | null> {
  return invoke('workspace_set_title', { workspaceId, title });
}

/**
 * Record that the user opened (is viewing) a workspace, clearing the rail's
 * "unread" indicator. Does not bump `updatedAt`, so it never reorders the
 * recency-sorted workspace list.
 */
export async function markWorkspaceOpened(workspaceId: string): Promise<void> {
  return invoke('workspace_mark_opened', { workspaceId });
}

export async function isWorkspaceUnread(workspaceId: string): Promise<boolean> {
  return invoke('workspace_is_unread', { workspaceId });
}
