//! Workspace state persistence commands.
//!
//! These commands handle saving and loading the workspace state
//! (tabs, commands, layout) to/from SQLite.

use crate::agents::types::AgentInstance;
use crate::assistant::repository;
use crate::assistant::types::{AssistantRun, AssistantSession, ContentPart, SessionContext};
use crate::assistant::workspace_agents::{
    load_workspace_agent_rows, workspace_agent_display_names, WorkspaceAgentRow,
};
use crate::assistant::workspace_tasks_repo::{self, WorkspaceTaskResponse};
use crate::config::global_agents::AgentSource;
use crate::config::workspace_config::{AgentAvatarRef, WorkspaceAssignment};
use crate::config::{
    workspace_config, AppConfig, ExecutionCapabilityConfig, FilesystemCapabilityConfig,
    FilesystemPathGrant, GrantOrigin, WorkspaceAgent, WorkspaceConfig,
};
use crate::core::methods::Core;
use crate::db::DbPool;
use crate::fs_removal::remove_dir_all_forcing_permissions;
use crate::workspace_index::{WorkspaceIndex, WorkspaceLocator};
use crate::AppState;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use crate::assistant::sandbox::filesystem::{normalize_path, CLI_PROJECT_CONFIG_DIRS};
use std::sync::RwLock;
use tauri::{AppHandle, Emitter, Manager, State, Window};
use ts_rs::TS;

const DEFAULT_WORKSPACE_ID: &str = "default";
const MAX_ENTRY_COUNT: usize = 500;
pub(crate) const MAX_FILE_CONTENT_BYTES: usize = 200_000;

/// Upper bound on a single resource inlined into an HTML preview bundle, and
/// on an HTML document read whole with `completeHtml`. Larger assets (e.g.
/// multi-megabyte videos) are left as broken links rather than ballooning
/// the `srcDoc` string and stalling the webview.
const MAX_PREVIEW_ASSET_BYTES: usize = 10_000_000;
const SKIPPED_ARTIFACT_DIRS: &[&str] = &[
    ".cache",
    ".cargo",
    ".clai",
    ".git",
    ".npm",
    ".rustup",
    ".venv",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
    "venv",
];

pub(crate) fn is_skipped_artifact_dir_name(name: &str) -> bool {
    SKIPPED_ARTIFACT_DIRS.contains(&name)
}

/// Ceiling on the recursive artifact walk, in **directory entries examined**.
///
/// The walk is O(tree) and runs on every 5s details poll, but its output
/// feeds only a header count chip and a change-tick for the artifacts panel.
/// Measured on a workspace holding cloned repos: 28.4k files (after the skip
/// list) cost ~70ms per walk, i.e. ~1.4% of a core sustained. Workspaces here
/// reach 500k+ files, where the same walk is ~1.2s every 5 seconds — roughly a
/// quarter of a core per open workspace, plus every inode dragged through the
/// page cache.
///
/// The budget is spent per entry the walk looks at, not per file it counts.
/// A file-only budget bounded nothing on a file-sparse tree: directories were
/// free, so a wide-and-deep tree of empty (or symlink-only) directories was
/// still walked to exhaustion on every poll, which is the cost this ceiling
/// exists to bound. Charging every entry also bounds the number of `read_dir`
/// calls, since descending into a directory spends an entry first.
///
/// One exemption survives: a skip-listed directory is not charged, so the
/// dirents *examined* are `budget * (1 + SKIPPED_ARTIFACT_DIRS.len())` in the
/// worst case rather than `budget` — a directory can hold at most one entry
/// per skip-listed name, and the number of directories visited is itself
/// charged. Each reject costs one `readdir` record and a name comparison, no
/// syscall. Add one classification per frame still on the stack when the
/// budget runs out, per [`ArtifactWalk::walk`].
///
/// Two consequences, both deliberate:
///
/// * The file count saturates and becomes a *lower bound*. It can saturate
///   below this number, because directories spend budget without adding to
///   it, so the UI cannot infer saturation by comparing against the ceiling —
///   [`ArtifactTreeStats::capped`] says so explicitly and the UI renders such
///   a value as "12,000+" rather than as an exact figure.
/// * The mtime collected alongside it is partial, so a change beyond the cap
///   may not bump it. The artifacts panel does not rely on that: it re-reads
///   the directories the user has actually expanded on its own cadence, which
///   is exact and costs one `readdir` per open folder regardless of tree size.
const MAX_ARTIFACT_WALK_ENTRIES: i64 = 25_000;

/// Ceiling on a single folder's `child_count`, in entries.
///
/// [`MAX_ARTIFACT_WALK_ENTRIES`] bounds one walk; it does not bound how many
/// walks a refresh performs. `workspace_list_dir` sizes every child directory and the
/// panel re-lists every expanded folder on a timer, so before this cap a
/// refresh was `child_dirs * folder_size` of `readdir` work on a repeating
/// schedule, with neither factor bounded.
///
/// This caps the second factor only. A refresh still costs
/// `child_dirs * (MAX_CHILD_COUNT + SKIPPED_ARTIFACT_DIRS.len())` dirents and
/// is therefore still linear in the number of child directories — it is a
/// large constant-factor reduction, not a bound. Bounding the other factor
/// would mean not sizing every child on a timer, which would cost the live
/// counts the panel exists to show.
///
/// The number is rendered in a narrow column beside a folder name, where
/// precision past a few hundred tells the reader nothing, so saturating is
/// close to free. A saturated value renders as "1,000+", never as an exact
/// figure. The specific value is a judgement call, not a measurement: low
/// enough that a folder with a couple of dozen children stays comparable to
/// the header walk this file already performs, high enough to be exact for
/// any folder a person would scroll.
///
/// This governs *sizing* the children of a listed directory. It does not
/// bound listing the directory itself: `workspace_list_dir` still reads its
/// target in full and calls `fs::metadata` per file, so opening one enormous
/// folder is still proportional to that folder.
const MAX_CHILD_COUNT: i64 = 1_000;

// ===============================================================================
// DTO types — request/response shapes for workspace commands
// ===============================================================================

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceFileEntry {
    pub path: String,
    pub relative_path: String,
    pub name: String,
    pub viewer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// One entry in a single directory level of the artifact tree, returned by
/// `workspace_list_dir`. Unlike `WorkspaceFileEntry` (always a file), this can
/// be either a file or a directory; directories carry a shallow `child_count`
/// so the UI can show how many entries a folder holds without descending
/// into it.
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceDirEntry {
    pub path: String,
    pub name: String,
    /// "file" or "directory".
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    /// Number of entries directly inside the directory; `None` for files.
    ///
    /// Not recursive, and saturates at 1,000 — a value of exactly 1,000 means
    /// "at least this many", so render it as "1,000+" rather than as a
    /// measurement.
    ///
    /// It counts directory entries, not the rows `workspace_list_dir` would
    /// return for the same directory. Entries that get no row (symlinks, for
    /// instance) are still counted, so this can exceed the number of children
    /// the panel lists. Do not use it to predict or validate a listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_count: Option<i64>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceDetails {
    pub workspace_id: String,
    pub kind: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub assigned_agents: Vec<WorkspaceAgentResponse>,
    #[serde(default)]
    pub tasks: Vec<WorkspaceTaskResponse>,
    /// Every task the workspace holds, not only the ones in `tasks`.
    pub task_total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_workspace_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
    #[serde(default)]
    pub provider_connection_ids: Vec<String>,
    #[serde(default)]
    pub provider_connection_names: Vec<String>,
    #[serde(default)]
    pub selected_mcp_server_ids: Vec<String>,
    /// Attached-but-toggled-off MCP servers for the workspace conversation,
    /// sourced from the manager row's `disabled` ref flags in the workspace
    /// config (the canonical store). Disjoint from
    /// `selected_mcp_server_ids`, which is the effective enabled set.
    #[serde(default)]
    pub disabled_mcp_server_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<AssistantSession>,
    /// The newest run and the active run, if different; never the full history.
    #[serde(default)]
    pub runs: Vec<AssistantRun>,
    #[serde(default)]
    pub memories: Vec<WorkspaceFileEntry>,
    /// True recursive artifact count for the workspace root, independent of
    /// any list cap. The artifacts panel lazy-loads its tree one directory
    /// level at a time via `workspace_list_dir`, so this is the only artifact
    /// figure the payload carries — there is no entry list to count.
    #[serde(default)]
    pub artifact_count: i64,
    /// Set when the walk stopped on its entry budget, so `artifact_count` is a
    /// lower bound and `artifact_latest_modified_at` is partial. The header
    /// chip cannot infer this from the count alone: the budget is spent on
    /// directory entries while the count tallies only files, so a file-sparse
    /// workspace saturates well below the ceiling.
    #[serde(default)]
    pub artifact_count_capped: bool,
    /// Latest mtime (unix ms) across the artifact tree: files, non-skipped
    /// directories, **and the workspace root itself**. The artifacts panel
    /// keys its tree refresh on this, so it has to move for mutations the
    /// count cannot see — a content-only edit, or a rename that keeps the
    /// count identical. Folding the root's own mtime is what catches a
    /// rename directly in the root; the price is that a bare `touch .` on
    /// the root also reads as a change. Not `0` for an empty workspace any
    /// more — an empty root still has an mtime. `0` only when the root
    /// cannot be read at all.
    #[serde(default)]
    pub artifact_latest_modified_at: i64,
    /// Ids of user messages still pending in the queue (written while a
    /// run was active, not yet picked up). The chat renders these with a
    /// "Queued" chip + remove affordance; live updates flow through the
    /// `QueuedMessagesDelivered` / `MessageDeleted` events.
    #[serde(default)]
    pub queued_message_ids: Vec<String>,
    // Agent schedule info (only for agent workspaces)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    // Periodic-workspace surface — read from the workspace's default manager
    // agent so the Workspace page can render the same run / pause / resume
    // controls the Fleet card has. Mirrors WorkspaceListEntry.
    pub schedule_enabled: bool,
    pub schedule_paused: bool,
    /// The workspace's schedule mode (interval vs cron). Empty when the
    /// workspace isn't scheduled. The frontend reads this to render the
    /// "every Nm" / "Cron: …" label and to populate the workspace
    /// settings modal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_kind: Option<crate::config::workspace_config::ScheduleKind>,
    /// Why the schedule cannot plan a next run. Empty when it is valid or
    /// off; set even while it is paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_in_seconds: Option<u64>,
}

/// The one expensive extra the details payload can carry: `includeFiles`
/// buys a memory walk plus a recursive artifact count.
///
/// Required, not defaulted, and the whole `options` argument is required too.
/// A missing flag must fail the call rather than fall back to `false`: the
/// cheap answer is an empty memory list and a zero artifact count, which no
/// caller can tell apart from an empty workspace.
#[derive(Debug, Clone, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceDetailsOptions {
    pub include_files: bool,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceAgentResponse {
    pub id: String,
    pub workspace_id: String,
    pub agent_definition_id: String,
    pub display_name: String,
    pub enabled: bool,
    pub is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_description: Option<String>,
    #[serde(default)]
    pub provider_connection_ids: Vec<String>,
    #[serde(default)]
    pub skill_ids: Vec<String>,
    /// MCP server IDs selected for this agent. Surfaced so the Fleet
    /// chat input (which routes messages to the workspace's default
    /// agent) can spin up a session with the right tool wiring.
    #[serde(default)]
    pub selected_mcp_server_ids: Vec<String>,
    /// Execution-capability config (shell mode, allow/block prefixes,
    /// filesystem access, web access). Same rationale as
    /// `selected_mcp_server_ids` — needed to start a usable session
    /// from the Fleet view.
    #[serde(default)]
    #[ts(type = "unknown")]
    pub execution: ExecutionCapabilityConfig,
    /// The picked face, from the shared definition. `None` for the Main
    /// (fixed face) and for definitions saved before faces existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<AgentAvatarRef>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceSessionBinding {
    pub session: AssistantSession,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_connection_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceFileContent {
    pub path: String,
    pub viewer: String,
    pub content: String,
}

/// A workspace file returned as base64-encoded bytes plus a best-effort
/// MIME type. Used by the HTML-artifact preview bundler to inline local
/// resources (stylesheets, scripts, images, fonts) so a multi-file report
/// renders correctly inside the unique-origin preview iframe.
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceFileBytes {
    pub path: String,
    pub mime: String,
    pub base64: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceReadFileRequest {
    pub workspace_id: String,
    pub path: String,
    /// `workspace_read_file` only: return a file the preview renders as HTML
    /// (see [`previews_as_html`]) whole, up to [`MAX_PREVIEW_ASSET_BYTES`],
    /// instead of its first [`MAX_FILE_CONTENT_BYTES`]. A truncated document
    /// can lose the scripts and markup the preview needs to render it. Any
    /// other file is read as if the flag were absent, so a caller can set it
    /// on every request.
    #[serde(default)]
    pub complete_html: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDownloadRequest {
    pub workspace_id: String,
    pub path: String,
    pub destination: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTaskActionRequest {
    pub workspace_id: String,
    pub task_id: String,
}

/// The last task the caller lists, with the timestamps it holds for it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTasksBeforeRequest {
    pub workspace_id: String,
    pub task_id: String,
    pub updated_at: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTaskMessageRequest {
    pub workspace_id: String,
    pub task_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceForkRequest {
    pub workspace_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkspaceDescriptor {
    workspace_id: String,
    kind: String,
    title: String,
    agent_id: Option<String>,
    pub(crate) root_path: Option<PathBuf>,
    provider_connection_ids: Vec<String>,
    selected_mcp_server_ids: Vec<String>,
    disabled_mcp_server_ids: Vec<String>,
}

#[derive(Debug, Clone)]
struct WorkspaceProviderSelection {
    ids: Vec<String>,
    names: Vec<String>,
    preferred_connection_id: Option<String>,
}

// ===============================================================================
// Small utilities — time, config loaders, path normalization
// ===============================================================================

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn resolve_workspace_id(state: &AppState, workspace_id: Option<String>) -> Result<String, String> {
    let requested = workspace_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(id) = requested {
        if id != DEFAULT_WORKSPACE_ID || state.workspace_root(&id).is_some() {
            return Ok(id);
        }
    }

    state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .locators_sorted()
        .first()
        .map(|locator| locator.id.clone())
        .ok_or_else(|| "No workspace is available.".to_string())
}

fn app_config(state: &AppState) -> Result<AppConfig, String> {
    Ok(state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .get())
}

fn load_workspace_config_for_id(
    state: &AppState,
    workspace_id: &str,
) -> Result<(PathBuf, WorkspaceConfig), String> {
    let root = state
        .workspace_root(workspace_id)
        .ok_or_else(|| format!("Workspace not found: {}", workspace_id))?;
    let config = workspace_config::load(&root).map_err(|e| e.to_string())?;
    Ok((root, config))
}

// ===============================================================================
// Artifact tree — directory walking, MIME inference, viewer routing
// ===============================================================================

pub(crate) fn viewer_for_path(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if ext == "canvas" {
        return "canvas".to_string();
    }

    if file_name.ends_with(".dashboard.json") {
        return "dashboard".to_string();
    }

    if ext == "md" || ext == "markdown" {
        return "markdown".to_string();
    }

    if ext == "html" || ext == "htm" {
        return "html".to_string();
    }

    // Vega-Lite specs are JSON, but the frontend renders them as charts
    // (see `VegaChart`); checked before the generic JSON branch.
    if file_name.ends_with(".vl.json") {
        return "vega-lite".to_string();
    }

    if ext == "json" {
        return "json".to_string();
    }

    if ext == "pdf" {
        return "pdf".to_string();
    }

    // Binary / rich formats the in-app preview can't render as UTF-8 text.
    // The frontend treats "external" by launching the OS default app for the
    // file (see `open_workspace_path` target "system") instead of opening the
    // text preview panel, which would otherwise fail with a UTF-8 error.
    if is_external_viewer_ext(&ext) {
        return "external".to_string();
    }

    "text".to_string()
}

/// Extensions whose files are opened with the OS default application rather
/// than the in-app text preview. Kept deliberately broad across documents,
/// archives, media, and binaries — anything a dev workspace might hold that
/// is not UTF-8 text.
fn is_external_viewer_ext(ext: &str) -> bool {
    matches!(
        ext,
        // Documents
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            | "rtf" | "epub"
        // Images (no inline image preview yet — open externally)
            | "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tiff" | "tif" | "avif"
        // Audio / video
            | "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac"
            | "mp4" | "mov" | "mkv" | "webm" | "avi" | "wmv" | "m4v"
        // Archives
            | "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst"
        // Binaries / other
            | "exe" | "dll" | "so" | "dylib" | "bin" | "o" | "a"
            | "wasm" | "class" | "jar"
            | "sqlite" | "db" | "parquet"
            | "woff" | "woff2" | "ttf" | "otf" | "eot"
    )
}

/// Best-effort MIME type from a file extension, used to build `data:` URIs
/// when inlining preview resources. Falls back to `application/octet-stream`
/// for unknown extensions — browsers still load most binary assets from a
/// generic data URI, and unknown text resources are read as UTF-8 elsewhere.
fn mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn sort_workspace_entries(entries: &mut [WorkspaceFileEntry]) {
    entries.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.path.cmp(&right.path))
    });
}

fn file_updated_at(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_millis() as i64)
}

fn build_file_entry(root: &Path, path: &Path) -> Option<WorkspaceFileEntry> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }

    let relative_path = path.strip_prefix(root).ok()?.to_string_lossy().to_string();
    Some(WorkspaceFileEntry {
        path: relative_path.clone(),
        relative_path,
        name: path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string(),
        viewer: viewer_for_path(path),
        size: Some(metadata.len()),
        updated_at: file_updated_at(&metadata),
        preview: None,
    })
}

fn should_skip_artifact_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|value| value.to_str())
        .map(is_skipped_artifact_dir_name)
        .unwrap_or(false)
}

/// Whether the artifacts panel hides the directory `path` in the workspace
/// `root`: a skip-listed name at any depth, or an empty CLI configuration
/// directory at the root.
fn is_hidden_artifact_dir(root: &Path, path: &Path) -> bool {
    should_skip_artifact_dir(path) || is_empty_root_cli_config_dir(root, path)
}

/// Whether `path` is one of the provider CLI configuration directories the
/// sandbox creates at the workspace `root` to protect it, and still empty.
/// Only the root's qualify: a `.claude/` deeper down belongs to a project the
/// user keeps there. One that holds anything, or cannot be read, is not.
fn is_empty_root_cli_config_dir(root: &Path, path: &Path) -> bool {
    path.parent() == Some(root)
        && path
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(|name| CLI_PROJECT_CONFIG_DIRS.contains(&name))
        && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

fn collect_files(
    current: &Path,
    root: &Path,
    entries: &mut Vec<WorkspaceFileEntry>,
    skip_clai: bool,
) -> Result<(), String> {
    if entries.len() >= MAX_ENTRY_COUNT {
        return Ok(());
    }

    let read_dir = match fs::read_dir(current) {
        Ok(value) => value,
        Err(error) => return Err(format!("Failed to read {}: {}", current.display(), error)),
    };

    for entry in read_dir {
        if entries.len() >= MAX_ENTRY_COUNT {
            break;
        }

        let entry =
            entry.map_err(|error| format!("Failed to inspect directory entry: {}", error))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("Failed to inspect {}: {}", path.display(), error))?;

        if file_type.is_dir() {
            if skip_clai && should_skip_artifact_dir(&path) {
                continue;
            }
            collect_files(&path, root, entries, skip_clai)?;
            continue;
        }

        if let Some(file) = build_file_entry(root, &path) {
            entries.push(file);
        }
    }

    Ok(())
}

/// Number of entries directly inside `dir`, saturating at
/// [`MAX_CHILD_COUNT`].
///
/// This is deliberately **not** recursive. `workspace_list_dir` calls it once
/// per child directory, and the panel re-lists every expanded folder on a
/// timer, so anything recursive here is multiplied by the number of child
/// directories *and* repeated every few seconds. A recursive count made an
/// idle refresh cost `child_dirs * MAX_ARTIFACT_WALK_ENTRIES`.
///
/// It counts directory entries, not rendered rows. The one exception is a
/// skipped directory ([`should_skip_artifact_dir`]), which is excluded so a
/// folder holding nothing but `node_modules` reads as empty rather than
/// advertising content the panel refuses to show.
///
/// That exception is the one thing that could break the cap, and it is safe
/// only because it is keyed on names. `take` sits after the filter, so
/// rejected entries do not spend budget; a filter that could reject
/// unboundedly many entries — symlinks, say — would let a directory full of
/// rejects be read to exhaustion on every refresh despite the cap. A
/// directory can hold at most one entry per name in
/// [`SKIPPED_ARTIFACT_DIRS`], so at most that many rejects exist and the
/// dirents actually read are bounded by
/// `cap + SKIPPED_ARTIFACT_DIRS.len()`. Do not add a filter here without
/// that property.
///
/// A symlink is consequently counted even though `workspace_list_dir` renders
/// no row for it, so a folder holding symlinks can report more than it lists.
/// That is the accepted price of the bound.
fn count_direct_children(dir: &Path) -> i64 {
    count_direct_children_to_cap(dir, MAX_CHILD_COUNT)
}

/// [`count_direct_children`] with an explicit ceiling, so tests can exercise
/// the cap without materialising [`MAX_CHILD_COUNT`] files on disk. Mirrors
/// the [`artifact_tree_stats_to_budget`] seam.
fn count_direct_children_to_cap(dir: &Path, cap: i64) -> i64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => !should_skip_artifact_dir(&entry.path()),
            _ => true,
        })
        // `take` short-circuits the iterator, so this stops reading the
        // directory rather than reading all of it and reporting less.
        .take(cap.max(0) as usize)
        .count() as i64
}

/// Modification time of `entry` in epoch-ms, or `0` when it can't be read.
///
/// `0` is a deliberate identity value: every caller folds this into a `max`,
/// so an unreadable entry contributes nothing rather than poisoning the
/// result. Do not "improve" it to a negative sentinel.
///
/// `DirEntry::metadata` does not traverse the entry when it is a symlink, so
/// this reports the link's own mtime rather than its target's — consistent
/// with the rest of this walk, which never resolves symlinks.
fn entry_modified_at_ms(entry: &fs::DirEntry) -> i64 {
    entry
        .metadata()
        .ok()
        .and_then(|meta| file_updated_at(&meta))
        .unwrap_or(0)
}

/// What one artifact walk found.
///
/// Named rather than a tuple because the two numbers are only meaningful
/// alongside `capped`: a caller that reads `file_count` without it cannot tell
/// a measurement from a lower bound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ArtifactTreeStats {
    /// Files under the walked root, excluding skip-listed trees and symlinks.
    /// A lower bound when `capped`.
    file_count: i64,
    /// Newest mtime (unix ms) seen; partial when `capped`. `0` only when
    /// nothing at all could be read.
    latest_modified_at: i64,
    /// The walk spent its entry budget, so both numbers above are partial.
    ///
    /// Conservatively true when the tree happens to hold exactly `budget`
    /// entries and the walk therefore finished on its last one: reporting
    /// "N+" for exactly N is honest, whereas reporting an exact figure for a
    /// truncated walk is not.
    capped: bool,
}

/// One directory entry, classified by [`ArtifactWalk::classify`].
///
/// Every variant is charged to the budget. The uncharged case is `None` from
/// `classify`, which has no variant here on purpose: an exemption should be
/// impossible to confuse with an entry the walk looked at.
enum ArtifactEntry {
    /// A directory to descend into, folding its mtime. Carries the path
    /// [`ArtifactWalk::classify`] already built to test it against the skip
    /// list, so the walk does not allocate it twice.
    Directory { entry: fs::DirEntry, path: PathBuf },
    /// A file to count, folding its mtime.
    File(fs::DirEntry),
    /// Charged, but neither counted nor allowed to move the mtime.
    Ignored,
}

/// Running state of one artifact walk, carrying the budget so it is shared
/// across the whole recursion rather than re-applied per directory.
struct ArtifactWalk {
    /// Entries this walk may still examine — see
    /// [`MAX_ARTIFACT_WALK_ENTRIES`] for why the budget is in entries and not
    /// in files.
    budget: i64,
    entries_seen: i64,
    file_count: i64,
    latest_modified_at: i64,
}

impl ArtifactWalk {
    fn new(budget: i64) -> Self {
        Self {
            budget,
            entries_seen: 0,
            file_count: 0,
            latest_modified_at: 0,
        }
    }

    fn exhausted(&self) -> bool {
        self.entries_seen >= self.budget
    }

    fn fold_mtime(&mut self, entry: &fs::DirEntry) {
        self.latest_modified_at = self.latest_modified_at.max(entry_modified_at_ms(entry));
    }

    /// Classifies one `read_dir` item, charging nothing.
    ///
    /// `None` is the single exemption from the budget: a skip-listed
    /// directory. Deciding that here, ahead of the charge, is what keeps the
    /// exemption from looking like an entry the walk merely forgot to charge —
    /// which is the bug the entry budget exists to prevent.
    ///
    /// The exemption stays bounded because a directory holds at most one entry
    /// per name in [`SKIPPED_ARTIFACT_DIRS`], so at most that many free
    /// rejects exist per directory — the same property `count_direct_children`
    /// relies on. Do not widen it without that: a rule that can reject
    /// unboundedly many entries would let one directory be read to exhaustion
    /// on every poll despite the budget.
    fn classify(entry: Result<fs::DirEntry, std::io::Error>) -> Option<ArtifactEntry> {
        // An entry we cannot read, or cannot classify, is still an entry: it
        // cost the same `readdir` record, so it is charged and ignored rather
        // than exempted.
        let Ok(entry) = entry else {
            return Some(ArtifactEntry::Ignored);
        };
        let Ok(file_type) = entry.file_type() else {
            return Some(ArtifactEntry::Ignored);
        };
        if file_type.is_dir() {
            // Skipped trees contribute nothing — not even the dir's own mtime,
            // or internal churn in e.g. `.git` would read as an artifact
            // change.
            let path = entry.path();
            if should_skip_artifact_dir(&path) {
                return None;
            }
            return Some(ArtifactEntry::Directory { entry, path });
        }
        if file_type.is_file() {
            return Some(ArtifactEntry::File(entry));
        }
        // A symlink, socket or fifo: not an entry the artifacts panel renders
        // a row for, so it neither counts nor moves the mtime.
        Some(ArtifactEntry::Ignored)
    }

    /// Walks `dir` depth-first until the budget is spent.
    ///
    /// The traversal order is whatever `read_dir` yields, so *which* entries
    /// land under the budget is unspecified — that is fine for a count, and
    /// the mtime it collects is correspondingly partial.
    ///
    /// The budget check sits after the classification, so once the budget runs
    /// out each active frame still classifies one entry before returning: one
    /// `file_type`, plus a `path` for a directory. Nothing beyond that — no
    /// `metadata`, no mtime, no recursion.
    fn walk(&mut self, dir: &Path) {
        if self.exhausted() {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let Some(entry) = Self::classify(entry) else {
                continue;
            };
            if self.exhausted() {
                return;
            }
            // The one charge point. Everything past it may decline to *count*
            // an entry, but nothing may decline to charge for having looked at
            // one.
            self.entries_seen += 1;
            match entry {
                ArtifactEntry::Directory { entry, path } => {
                    self.fold_mtime(&entry);
                    self.walk(&path);
                }
                ArtifactEntry::File(entry) => {
                    self.fold_mtime(&entry);
                    self.file_count += 1;
                }
                ArtifactEntry::Ignored => {}
            }
        }
    }

    fn finish(self) -> ArtifactTreeStats {
        ArtifactTreeStats {
            file_count: self.file_count,
            latest_modified_at: self.latest_modified_at,
            capped: self.exhausted(),
        }
    }
}

/// Recursive stats for the artifact tree, applying the same skip-list as
/// `workspace_list_dir` so the header counter matches what the panel can
/// actually surface (excludes `.clai`, `node_modules`, `target`, `.git`, …).
///
/// The mtime max spans files, directories, and `dir` itself: an in-place edit
/// bumps the file's mtime, while a rename or move bumps the containing
/// directory's. Folding `dir`'s own mtime is what covers a rename directly
/// inside `dir` — that changes neither the count nor any descendant's mtime,
/// so without it a root-level `mv a.txt b.txt` left the artifacts panel
/// showing the old name until something else changed.
///
/// Classification comes from `DirEntry::file_type`, which never follows
/// symlinks (and on Linux is answered from the `readdir` record, though std
/// only guarantees that on Windows and *most* Unix platforms — elsewhere it
/// costs an `lstat`). That matters twice:
///
/// * A symlink is neither counted nor descended into, matching
///   `workspace_list_dir` and `workspace_search_artifacts`, which classify
///   with `file_type` too and so emit no row for one. Resolving them here let
///   the header counter disagree with the panel below it.
///   (Note `collect_files` is *not* an example: it routes non-directories
///   through `build_file_entry`, which calls the symlink-following
///   `fs::metadata`, so it does surface symlinked files. It feeds the
///   memories panel, not the artifact counter.)
/// * A link pointing at one of its own ancestors can therefore not be walked
///   in a circle. Following it terminated only when the kernel's symlink-
///   resolution limit rejected the path, at ~40 hops — long enough to report
///   a count many times the real one and re-walk the whole subtree every 5s.
///
/// Non-symlink directory cycles (e.g. a bind mount aliasing an ancestor) are
/// not defended against explicitly: the path grows on every hop, so the walk
/// still terminates when `read_dir` fails with `ENAMETOOLONG`. That bounds
/// depth at `PATH_MAX`, which no reachable stack depth here can overflow.
fn artifact_tree_stats(dir: &Path) -> ArtifactTreeStats {
    artifact_tree_stats_to_budget(dir, MAX_ARTIFACT_WALK_ENTRIES)
}

/// [`artifact_tree_stats`] with an explicit entry budget, so tests can
/// exercise the cap without materialising [`MAX_ARTIFACT_WALK_ENTRIES`]
/// entries on disk. Mirrors the [`count_direct_children_to_cap`] seam.
fn artifact_tree_stats_to_budget(dir: &Path, budget: i64) -> ArtifactTreeStats {
    let mut walk = ArtifactWalk::new(budget);
    walk.walk(dir);
    let mut stats = walk.finish();
    // Only `dir`'s own mtime is missing from the walk: every *descendant*
    // directory is folded in by the loop that yielded it.
    let own_modified_at = fs::metadata(dir)
        .ok()
        .and_then(|meta| file_updated_at(&meta))
        .unwrap_or(0);
    stats.latest_modified_at = stats.latest_modified_at.max(own_modified_at);
    stats
}

fn ensure_agent_workspace_root(root: &Path) -> Result<(), String> {
    let memory_root = root.join(".clai").join("memory").join("journal");
    fs::create_dir_all(&memory_root).map_err(|error| {
        format!(
            "Failed to prepare agent workspace {}: {}",
            root.display(),
            error
        )
    })
}

fn should_skip_fork_copy_path(relative_path: &Path) -> bool {
    let mut components = relative_path.components();
    let Some(Component::Normal(first)) = components.next() else {
        return false;
    };
    if first != ".clai" {
        return false;
    }

    let Some(Component::Normal(second)) = components.next() else {
        return false;
    };
    if components.next().is_some() {
        return false;
    }

    let name = second.to_string_lossy();
    name == "config.json"
        || name == "config.json.tmp"
        // The copy of the pre-agent-library config belongs to the workspace
        // that was migrated, not to a fork of it.
        || name == workspace_config::LEGACY_BACKUP_FILE
        || name.starts_with("data.sqlite")
        || name == "images"
}

fn copy_workspace_durable_files(source_root: &Path, target_root: &Path) -> Result<(), String> {
    fn copy_dir(source_root: &Path, current: &Path, target_root: &Path) -> Result<(), String> {
        let entries = fs::read_dir(current)
            .map_err(|error| format!("Failed to read {}: {}", current.display(), error))?;

        for entry in entries {
            let entry =
                entry.map_err(|error| format!("Failed to inspect directory entry: {}", error))?;
            let source_path = entry.path();
            let relative_path = source_path
                .strip_prefix(source_root)
                .map_err(|error| format!("Failed to resolve fork path: {}", error))?;

            if should_skip_fork_copy_path(relative_path) {
                continue;
            }

            let metadata = fs::symlink_metadata(&source_path).map_err(|error| {
                format!("Failed to inspect {}: {}", source_path.display(), error)
            })?;
            if metadata.file_type().is_symlink() {
                tracing::debug!(
                    path = %source_path.display(),
                    "Skipping symlink while forking workspace"
                );
                continue;
            }

            let target_path = target_root.join(relative_path);
            if metadata.is_dir() {
                fs::create_dir_all(&target_path).map_err(|error| {
                    format!("Failed to create {}: {}", target_path.display(), error)
                })?;
                copy_dir(source_root, &source_path, target_root)?;
            } else if metadata.is_file() {
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        format!("Failed to create {}: {}", parent.display(), error)
                    })?;
                }
                fs::copy(&source_path, &target_path).map_err(|error| {
                    format!(
                        "Failed to copy {} to {}: {}",
                        source_path.display(),
                        target_path.display(),
                        error
                    )
                })?;
            }
        }

        Ok(())
    }

    copy_dir(source_root, source_root, target_root)
}

fn write_fork_marker(
    target_root: &Path,
    source_id: &str,
    source_title: &str,
    new_id: &str,
    prompt: Option<&str>,
) -> Result<(), String> {
    let memory_dir = target_root.join(".clai").join("memory");
    fs::create_dir_all(&memory_dir)
        .map_err(|error| format!("Failed to create fork memory directory: {}", error))?;
    let mut content = format!(
        "# Fork Context\n\n\
         This workspace was forked from `{}` (`{}`) at {}.\n\n\
         The new workspace id is `{}`. Copied memories and artifacts are historical context; \
         if they mention the source workspace id or path, translate them to this workspace only when still applicable.\n",
        source_title,
        source_id,
        chrono::Utc::now().to_rfc3339(),
        new_id
    );
    if let Some(prompt) = prompt.map(str::trim).filter(|value| !value.is_empty()) {
        content.push_str("\n## Fork Prompt\n\n");
        content.push_str(prompt);
        content.push('\n');
    }

    fs::write(memory_dir.join("fork.md"), content)
        .map_err(|error| format!("Failed to write fork marker: {}", error))
}

pub(crate) fn resolve_workspace_descriptor(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<WorkspaceDescriptor, String> {
    let workspace_id = resolve_workspace_id(state, workspace_id)?;
    let (root_path, config) = load_workspace_config_for_id(state, &workspace_id)?;
    // Resolved, not stored: a workspace conversation runs under the same
    // project context and grants as every other agent here.
    let (config, roster) = state.resolve_roster_for(config)?;
    let manager = roster
        .iter()
        .find(|resolved| matches!(resolved.source, AgentSource::Main))
        .map(|resolved| &resolved.agent);
    // Both partitions come from the manager row's refs: `disabled: true`
    // marks a server attached to the conversation but toggled off in the
    // context bar; everything else is the effective enabled set.
    let selected_mcp_server_ids = manager
        .map(|agent| workspace_config::enabled_mcp_ids(&agent.selected_mcp_servers))
        .unwrap_or_default();
    let disabled_mcp_server_ids = manager
        .map(|agent| workspace_config::disabled_mcp_ids(&agent.selected_mcp_servers))
        .unwrap_or_default();

    Ok(WorkspaceDescriptor {
        workspace_id,
        kind: "general".to_string(),
        title: config.title,
        agent_id: None,
        root_path: Some(root_path),
        provider_connection_ids: manager
            .map(|agent| agent.provider_connection_ids.clone())
            .unwrap_or_default(),
        selected_mcp_server_ids,
        disabled_mcp_server_ids,
    })
}

// ===============================================================================
// Agent resolution helpers — provider selection, agent rows, agent responses
// ===============================================================================

fn resolve_workspace_provider_selection(
    state: &AppState,
    descriptor: &WorkspaceDescriptor,
) -> Result<WorkspaceProviderSelection, String> {
    let connections = app_config(state)?.provider_connections;
    let enabled_connections: Vec<_> = connections
        .into_iter()
        .filter(|connection| connection.enabled)
        .collect();

    if descriptor.agent_id.is_some() {
        let filtered: Vec<_> = enabled_connections
            .into_iter()
            .filter(|connection| descriptor.provider_connection_ids.contains(&connection.id))
            .collect();

        return Ok(WorkspaceProviderSelection {
            ids: filtered
                .iter()
                .map(|connection| connection.id.clone())
                .collect(),
            names: filtered
                .iter()
                .map(|connection| connection.name.clone())
                .collect(),
            preferred_connection_id: filtered.first().map(|connection| connection.id.clone()),
        });
    }

    let preferred_connection_id = descriptor
        .provider_connection_ids
        .first()
        .cloned()
        .filter(|id| enabled_connections.iter().any(|c| c.id == *id))
        .or_else(|| enabled_connections.first().map(|c| c.id.clone()));

    // Surface the preferred (actually-used) connection first so the terminal
    // provider picker, which seeds its selection from the first id, reflects
    // what interactive sends and scheduled runs actually use.
    let mut ordered = enabled_connections;
    if let Some(pref) = preferred_connection_id.as_ref() {
        if let Some(pos) = ordered.iter().position(|c| &c.id == pref) {
            let connection = ordered.remove(pos);
            ordered.insert(0, connection);
        }
    }

    Ok(WorkspaceProviderSelection {
        ids: ordered
            .iter()
            .map(|connection| connection.id.clone())
            .collect(),
        names: ordered
            .iter()
            .map(|connection| connection.name.clone())
            .collect(),
        preferred_connection_id,
    })
}

/// The connection the workspace session uses now, as [`get_or_create_session`]
/// reports it.
pub(crate) fn workspace_preferred_connection_id(
    state: &AppState,
    workspace_id: &str,
) -> Result<Option<String>, String> {
    let descriptor = resolve_workspace_descriptor(state, Some(workspace_id.to_string()))?;
    Ok(resolve_workspace_provider_selection(state, &descriptor)?.preferred_connection_id)
}

fn workspace_default_agent_id(
    state: &AppState,
    workspace_id: &str,
) -> Result<Option<String>, String> {
    let (_root, config) = load_workspace_config_for_id(state, workspace_id)?;
    Ok(config.main_agent.as_ref().map(|agent| agent.id.clone()))
}

fn workspace_agent_response_from_row(
    row: WorkspaceAgentRow,
    default_workspace_agent_id: Option<&str>,
) -> WorkspaceAgentResponse {
    let display_name = row.display_name().to_string();

    let agent_name = if row.name.trim().is_empty() {
        None
    } else {
        Some(row.name.clone())
    };
    let agent_description = if row.description.trim().is_empty() {
        None
    } else {
        Some(row.description.clone())
    };

    WorkspaceAgentResponse {
        id: row.id.clone(),
        workspace_id: row.workspace_id,
        agent_definition_id: row.agent_definition_id,
        display_name,
        enabled: row.enabled,
        is_default: default_workspace_agent_id == Some(row.id.as_str()),
        agent_name,
        agent_description,
        provider_connection_ids: row.provider_connection_ids,
        skill_ids: row.selected_skill_ids,
        selected_mcp_server_ids: row.selected_mcp_server_ids,
        execution: row.execution,
        avatar: row.avatar,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn list_workspace_agent_responses(
    state: &AppState,
    workspace_id: &str,
) -> Result<(Vec<WorkspaceAgentResponse>, Option<String>), String> {
    let rows = load_workspace_agent_rows(state, workspace_id)?;
    let default_workspace_agent_id = workspace_default_agent_id(state, workspace_id)?;

    // Phase 1.4: no more join with the global agent catalog — every field
    // the response needs lives inline on the workspace_agents row.
    let responses = rows
        .into_iter()
        .map(|row| workspace_agent_response_from_row(row, default_workspace_agent_id.as_deref()))
        .collect();

    Ok((responses, default_workspace_agent_id))
}

const TASK_PAGE_SIZE: i64 = 50;

fn task_responses(
    state: &AppState,
    workspace_id: &str,
    rows: Vec<workspace_tasks_repo::WorkspaceTaskRow>,
) -> Vec<WorkspaceTaskResponse> {
    let agent_names = workspace_agent_display_names(state, workspace_id);
    rows.into_iter()
        .map(|task| task.into_response(workspace_id, &agent_names))
        .collect()
}

// assign_workspace_agent_row: removed. Workspace agents are created directly
// by commands::workspace_agents::create_main_agent or seeded by
// workspace_create's empty-Manager INSERT.

/// Find the canonical session for this workspace's manager in its selected DB.
async fn find_workspace_session(
    pool: &DbPool,
    state: &AppState,
    descriptor: &WorkspaceDescriptor,
) -> Result<Option<AssistantSession>, String> {
    let Some(manager_id) =
        workspace_default_agent_id(state, &descriptor.workspace_id).unwrap_or(None)
    else {
        return Ok(None);
    };
    repository::find_manager_session(pool, &manager_id).await
}

fn resolve_workspace_file_path(root: &Path, relative_path: &str) -> Result<PathBuf, String> {
    let root = root.canonicalize().map_err(|error| {
        format!(
            "Failed to resolve workspace root {}: {error}",
            root.display()
        )
    })?;
    let candidate = normalize_path(root.join(relative_path));
    if !candidate.starts_with(&root) {
        return Err(format!(
            "Path {} is outside the workspace root",
            candidate.display()
        ));
    }
    let resolved = candidate
        .canonicalize()
        .map_err(|_| format!("File not found: {}", candidate.display()))?;
    if !resolved.starts_with(&root) {
        return Err(format!(
            "Path {} resolves outside the workspace root",
            candidate.display()
        ));
    }
    if !resolved.is_file() {
        return Err(format!("Not a file: {}", resolved.display()));
    }
    Ok(resolved)
}

// ===============================================================================
// Details aggregation — workspace_get_details
// ===============================================================================

/// The memory entries and artifact counters the details payload reports.
///
/// Both are skipped wholesale for a caller that did not ask for them
/// (`includeFiles: false` — the settings modal and the context bar; the
/// workspace page's 5s poll is the caller that *does* ask) and for a
/// workspace with no filesystem root; spelling that empty result once here is
/// what keeps the two conditions from drifting apart — they were two nested
/// `if`s with the same `(vec![], default())` arm written twice.
///
/// Memories are returned as entries (their panel renders the flat list), so
/// they are subject to `collect_files`' [`MAX_ENTRY_COUNT`] cap. Artifacts are
/// *not* walked into entries — the panel lazy-loads each directory level via
/// `workspace_list_dir`, so only the recursive count for the header counter is
/// computed here. That keeps the periodic 5s poll bounded, and it is why the
/// artifact count is not truncated at 500 the way an entry list would be.
fn details_files(
    root_path: Option<&Path>,
    options: &WorkspaceDetailsOptions,
) -> Result<(Vec<WorkspaceFileEntry>, ArtifactTreeStats), String> {
    let Some(root_path) = root_path.filter(|_| options.include_files) else {
        return Ok((Vec::new(), ArtifactTreeStats::default()));
    };

    let memory_root = root_path.join(".clai").join("memory");
    let mut memories = Vec::new();
    if memory_root.exists() {
        collect_files(&memory_root, root_path, &mut memories, false)?;
    }
    sort_workspace_entries(&mut memories);

    Ok((memories, artifact_tree_stats(root_path)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetDetails {
    workspace_id: Option<String>,
    options: WorkspaceDetailsOptions,
}

pub async fn details(core: Core, params: GetDetails) -> Result<WorkspaceDetails, String> {
    let GetDetails {
        workspace_id,
        options,
    } = params;
    let state = &core.state;
    let descriptor = resolve_workspace_descriptor(state, workspace_id)?;
    if let Some(root_path) = &descriptor.root_path {
        ensure_agent_workspace_root(root_path)?;
    }
    let workspace_pool = state.workspace_db(&descriptor.workspace_id).await?;

    let provider_selection = resolve_workspace_provider_selection(state, &descriptor)?;

    let session = find_workspace_session(&workspace_pool, state, &descriptor).await?;
    // Bounded to the newest and active run: the header polls this.
    let runs = match &session {
        Some(session) => repository::current_runs(&workspace_pool, &session.id).await?,
        None => Vec::new(),
    };
    // Cheap single-table query, so it rides along even on lightweight polls —
    // the "Queued" chips stay accurate without the file walk.
    let queued_message_ids = if let Some(session) = &session {
        crate::assistant::signals::list_open_message_ids(&workspace_pool, &session.id).await?
    } else {
        Vec::new()
    };

    let (memories, artifact_stats) = details_files(descriptor.root_path.as_deref(), &options)?;

    let (assigned_agents, default_workspace_agent_id) =
        list_workspace_agent_responses(state, &descriptor.workspace_id)?;
    let recent = workspace_tasks_repo::list_recent_tasks(&workspace_pool, TASK_PAGE_SIZE).await?;
    let tasks = task_responses(state, &descriptor.workspace_id, recent);
    let task_total = workspace_tasks_repo::count_tasks(&workspace_pool).await?;

    // Workspace-level schedule (no longer per-agent). The scheduled tick
    // invokes the default agent.
    let enabled: Option<bool> = None;
    let schedule = state
        .workspace_root(&descriptor.workspace_id)
        .and_then(|root| workspace_config::load(&root).ok())
        .map(|config| config.schedule.surface())
        .unwrap_or_default();
    let next_run_in_seconds = match default_workspace_agent_id.as_deref() {
        Some(manager_id) if schedule.wants_countdown() => {
            let instance_id = AgentInstance::instance_id_for(manager_id);
            let scheduler = state.scheduler.lock().await;
            scheduler
                .get_instance(&instance_id)
                .map(|instance| instance.seconds_until_next_run())
        }
        _ => None,
    };

    Ok(WorkspaceDetails {
        workspace_id: descriptor.workspace_id,
        kind: descriptor.kind,
        title: descriptor.title,
        agent_id: descriptor.agent_id,
        assigned_agents,
        tasks,
        task_total,
        default_workspace_agent_id,
        root_path: descriptor.root_path.map(|path| path.display().to_string()),
        provider_connection_ids: provider_selection.ids,
        provider_connection_names: provider_selection.names,
        selected_mcp_server_ids: descriptor.selected_mcp_server_ids,
        disabled_mcp_server_ids: descriptor.disabled_mcp_server_ids,
        session,
        runs,
        memories,
        artifact_count: artifact_stats.file_count,
        artifact_count_capped: artifact_stats.capped,
        artifact_latest_modified_at: artifact_stats.latest_modified_at,
        queued_message_ids,
        enabled,
        schedule_enabled: schedule.enabled,
        schedule_paused: schedule.paused,
        schedule_kind: schedule.kind,
        schedule_error: schedule.error,
        next_run_in_seconds,
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceListDirRequest {
    pub workspace_id: String,
    /// Directory to list, relative to the workspace root. `None`/empty = root.
    #[serde(default)]
    pub path: Option<String>,
}

// ===============================================================================
// List & search — workspace_list_dir, workspace_search_artifacts
// ===============================================================================

/// List a single directory level of the artifact tree. The artifacts panel
/// calls this lazily — once for the root, then again per folder as the user
/// expands it — so the whole tree never has to be walked or held in memory at
/// once. Hides the skip-listed directories, like the rest of the artifact
/// surface, and the root's empty CLI configuration directories
/// ([`is_hidden_artifact_dir`]); those hold no files, so the search and the
/// header count need no rule of their own.
pub fn list_dir(
    core: Core,
    request: WorkspaceListDirRequest,
) -> Result<Vec<WorkspaceDirEntry>, String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(root_path)?;

    let rel = request.path.unwrap_or_default();
    let target = normalize_path(root_path.join(&rel));
    if !target.starts_with(root_path) {
        return Err(format!(
            "Path {} is outside the workspace root",
            target.display()
        ));
    }
    if !target.is_dir() {
        return Err(format!("Not a directory: {}", rel));
    }

    list_dir_entries(root_path, &target)
}

/// The entries of `target`, a directory inside the workspace `root_path`, as
/// the artifacts panel renders them: hidden directories left out, folders
/// first, then files, each group sorted by name.
fn list_dir_entries(root_path: &Path, target: &Path) -> Result<Vec<WorkspaceDirEntry>, String> {
    let read_dir = fs::read_dir(target)
        .map_err(|error| format!("Failed to read {}: {}", target.display(), error))?;
    let mut entries: Vec<WorkspaceDirEntry> = Vec::new();
    for entry in read_dir {
        let entry =
            entry.map_err(|error| format!("Failed to inspect directory entry: {}", error))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("Failed to inspect {}: {}", path.display(), error))?;
        let relative_path = match path.strip_prefix(root_path) {
            Ok(value) => value.to_string_lossy().to_string(),
            Err(_) => continue,
        };
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();

        if file_type.is_dir() {
            if is_hidden_artifact_dir(root_path, &path) {
                continue;
            }
            entries.push(WorkspaceDirEntry {
                path: relative_path,
                name,
                kind: "directory".to_string(),
                viewer: None,
                size: None,
                updated_at: None,
                child_count: Some(count_direct_children(&path)),
            });
        } else if file_type.is_file() {
            let metadata = fs::metadata(&path).ok();
            entries.push(WorkspaceDirEntry {
                path: relative_path,
                name,
                kind: "file".to_string(),
                viewer: Some(viewer_for_path(&path)),
                size: metadata.as_ref().map(|value| value.len()),
                updated_at: metadata.as_ref().and_then(file_updated_at),
                child_count: None,
            });
        }
    }

    // Folders first, then files; each group sorted by name (case-insensitive).
    entries.sort_by(|a, b| {
        let a_dir = a.kind == "directory";
        let b_dir = b.kind == "directory";
        if a_dir != b_dir {
            return if a_dir {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        a.name.to_lowercase().cmp(&b.name.to_lowercase())
    });

    Ok(entries)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSearchArtifactsRequest {
    pub workspace_id: String,
    pub query: String,
}

/// Upper bound on results returned by `workspace_search_artifacts`. The walk
/// stops early once this many matches are collected; the command logs a
/// warning so a silently-truncated result set is visible in the logs.
const ARTIFACT_SEARCH_CAP: usize = 1000;

fn search_artifact_files(
    current: &Path,
    root: &Path,
    needle: &str,
    matches: &mut Vec<WorkspaceFileEntry>,
) {
    if matches.len() >= ARTIFACT_SEARCH_CAP {
        return;
    }
    let Ok(read_dir) = fs::read_dir(current) else {
        return;
    };
    for entry in read_dir.flatten() {
        if matches.len() >= ARTIFACT_SEARCH_CAP {
            break;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if should_skip_artifact_dir(&path) {
                continue;
            }
            search_artifact_files(&path, root, needle, matches);
        } else if file_type.is_file() {
            let matches_name = path
                .strip_prefix(root)
                .ok()
                .map(|relative| relative.to_string_lossy().to_lowercase().contains(needle))
                .unwrap_or(false);
            if matches_name {
                if let Some(file) = build_file_entry(root, &path) {
                    matches.push(file);
                }
            }
        }
    }
}

/// Walk the whole artifact tree server-side and return file entries whose
/// relative path matches `query` (case-insensitive substring). Backs the
/// artifacts panel search box: since the panel only lazy-loads the directory
/// levels the user has opened, client-side filtering could only ever see those
/// — this command searches everything regardless of what's expanded.
pub fn search_artifacts(
    core: Core,
    request: WorkspaceSearchArtifactsRequest,
) -> Result<Vec<WorkspaceFileEntry>, String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(root_path)?;

    let needle = request.query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }

    let mut matches = Vec::new();
    search_artifact_files(root_path, root_path, &needle, &mut matches);
    if matches.len() >= ARTIFACT_SEARCH_CAP {
        tracing::warn!(
            query = %request.query,
            cap = ARTIFACT_SEARCH_CAP,
            "artifact search results truncated"
        );
    }
    sort_workspace_entries(&mut matches);
    Ok(matches)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetOrCreateSession {
    workspace_id: Option<String>,
}

pub async fn get_or_create_session(
    core: Core,
    params: GetOrCreateSession,
) -> Result<WorkspaceSessionBinding, String> {
    let state = &core.state;
    let descriptor = resolve_workspace_descriptor(state, params.workspace_id)?;
    if let Some(root_path) = &descriptor.root_path {
        ensure_agent_workspace_root(root_path)?;
    }

    let workspace_pool = state.workspace_db(&descriptor.workspace_id).await?;
    let provider_selection = resolve_workspace_provider_selection(state, &descriptor)?;
    let provider_connection_id = provider_selection.preferred_connection_id;
    // One manager session per (workspace, manager); user chats and scheduled
    // ticks share it. Task delegations get their own task sessions
    // (`tools::workspace_tasks`). Without a Main there is nothing to look up
    // by, so each call starts a fresh unowned session.
    let session = match workspace_default_agent_id(state, &descriptor.workspace_id)? {
        Some(manager_id) => {
            repository::find_or_create_manager_session(&workspace_pool, &manager_id).await?
        }
        None => repository::create_session(&workspace_pool, SessionContext::default()).await?,
    };

    Ok(WorkspaceSessionBinding {
        session,
        provider_connection_id,
    })
}

// ===============================================================================
// Read & write — read, read-base64, download, write, delete
// ===============================================================================

pub fn read_file(
    core: Core,
    request: WorkspaceReadFileRequest,
) -> Result<WorkspaceFileContent, String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;

    ensure_agent_workspace_root(root_path)?;
    read_workspace_text(root_path, request)
}

fn read_workspace_text(
    root_path: &Path,
    request: WorkspaceReadFileRequest,
) -> Result<WorkspaceFileContent, String> {
    let Ok(resolved) = resolve_workspace_file_path(root_path, &request.path) else {
        return Err(format!("File not found: {}", request.path));
    };
    let viewer = viewer_for_path(&resolved);
    let complete = request.complete_html && previews_as_html(&request.path, &viewer);
    let limit = if complete {
        MAX_PREVIEW_ASSET_BYTES
    } else {
        MAX_FILE_CONTENT_BYTES
    };
    let read = read_file_bounded(&resolved, limit)?;
    if complete && read.exceeded {
        return Err(format!(
            "{} is too large to preview completely (more than {} bytes)",
            resolved.display(),
            limit
        ));
    }
    let content = String::from_utf8(read.bytes)
        .map_err(|_| format!("{} does not contain UTF-8 text", resolved.display()))?;

    Ok(WorkspaceFileContent {
        path: request.path,
        viewer,
        content,
    })
}

/// Whether the file preview panel renders the file it requested as
/// `requested`, whose resolved file has `viewer`, as live HTML. Mirrors the
/// panel's `looksLikeMarkdown`, `looksLikeVegaLite` and `looksLikeHtml` and
/// their precedence: a symlink alias is classified by both names, and
/// Markdown or Vega-Lite on either side wins over HTML, so a document the
/// panel never runs as HTML is never read whole for it.
fn previews_as_html(requested: &str, viewer: &str) -> bool {
    let lower = requested.to_lowercase();
    let markdown = viewer == "markdown" || lower.ends_with(".md") || lower.ends_with(".markdown");
    // The panel's `isVegaLiteSpecPath`: `/\.vl\.json$/i` after
    // `replace(/[?#].*$/, '')`, which cuts only at a `?` or `#` with no JS
    // line terminator after it, i.e. one on the last line.
    let last_line = requested
        .rsplit(['\n', '\r', '\u{2028}', '\u{2029}'])
        .next()
        .unwrap_or_default();
    let spec_path = last_line.split(['?', '#']).next().unwrap_or_default();
    let vega_lite = viewer == "vega-lite"
        || spec_path
            .len()
            .checked_sub(".vl.json".len())
            .is_some_and(|start| spec_path.as_bytes()[start..].eq_ignore_ascii_case(b".vl.json"));
    let html = viewer == "html" || lower.ends_with(".html") || lower.ends_with(".htm");
    html && !markdown && !vega_lite
}

/// The first bytes of a file, read without loading more than one byte past
/// the limit.
struct BoundedRead {
    /// At most `limit` bytes from the start of the file.
    bytes: Vec<u8>,
    /// The file held more than `limit` bytes.
    exceeded: bool,
}

fn read_file_bounded(path: &Path, limit: usize) -> Result<BoundedRead, String> {
    let read_error =
        |error: std::io::Error| format!("Failed to read {}: {}", path.display(), error);
    let file = fs::File::open(path).map_err(read_error)?;
    let limit = limit as u64;
    let capacity = file
        .metadata()
        .map_or(0, |metadata| metadata.len())
        .min(limit + 1);
    let mut bytes = Vec::with_capacity(capacity as usize);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    let exceeded = bytes.len() as u64 > limit;
    bytes.truncate(limit as usize);
    Ok(BoundedRead { bytes, exceeded })
}

/// Read an arbitrary workspace file as base64-encoded bytes plus a
/// best-effort MIME type.
///
/// Backs the HTML-artifact preview bundler: when a report references local
/// siblings (`<link href="assets/x.css">`, `<img src>`, fonts, …) the
/// frontend resolves each path relative to the HTML file and pulls the bytes
/// through here to inline them. Resolution is constrained to the workspace
/// root by `resolve_workspace_file_path`, so this cannot read outside it, and
/// oversized assets are rejected to keep the preview bundle bounded.
pub fn read_file_base64(
    core: Core,
    request: WorkspaceReadFileRequest,
) -> Result<WorkspaceFileBytes, String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;

    ensure_agent_workspace_root(root_path)?;
    read_workspace_bytes(root_path, request)
}

fn read_workspace_bytes(
    root_path: &Path,
    request: WorkspaceReadFileRequest,
) -> Result<WorkspaceFileBytes, String> {
    use base64::Engine as _;

    let resolved = resolve_workspace_file_path(root_path, &request.path)?;
    let read = read_file_bounded(&resolved, MAX_PREVIEW_ASSET_BYTES)?;
    if read.exceeded {
        return Err(format!(
            "{} is too large to inline (more than {} bytes)",
            resolved.display(),
            MAX_PREVIEW_ASSET_BYTES
        ));
    }

    Ok(WorkspaceFileBytes {
        path: request.path,
        mime: mime_for_path(&resolved).to_string(),
        base64: base64::engine::general_purpose::STANDARD.encode(&read.bytes),
    })
}

/// Copy a workspace file to a destination path chosen by the user.
///
/// The frontend is responsible for showing a save dialog via `@tauri-apps/plugin-dialog`
/// and passing the chosen path here.
pub fn download_file(core: Core, request: WorkspaceDownloadRequest) -> Result<String, String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;

    ensure_agent_workspace_root(root_path)?;
    let dest = PathBuf::from(&request.destination);
    match resolve_workspace_file_path(root_path, &request.path) {
        Ok(source) => {
            fs::copy(&source, &dest).map_err(|e| format!("Failed to save file: {}", e))?;
            Ok(dest.to_string_lossy().to_string())
        }
        Err(_) => Err(format!("File not found: {}", request.path)),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDeletePathRequest {
    pub workspace_id: String,
    /// Path to delete, relative to the workspace root.
    pub path: String,
    /// The preview's "Delete file": remove only a regular file or a symlink,
    /// never a folder. Absent (the artifacts tree) deletes folders too.
    #[serde(default)]
    pub file_only: bool,
}

/// Validate + resolve a delete target relative to `root_path`.
///
/// Mirrors the containment rules of [`resolve_copy_source`]: rejects the root
/// itself, traversal/non-normal components, and a protected directory
/// (`SKIPPED_ARTIFACT_DIRS`) at ANY depth — not just the first component, so
/// `sub/.git` is refused as well. It then resolves the target's PARENT with
/// `canonicalize` and requires it to stay within the canonical workspace root,
/// so an intermediate symlink pointing outside the workspace cannot be used to
/// delete foreign data.
///
/// The FINAL component is deliberately *not* dereferenced: deleting a symlink
/// must stay possible, and must remove only the link, never its target.
///
/// `rel` is used exactly as given: file names may start or end with
/// whitespace, and trimming would delete a sibling such as `notes.md` when
/// ` notes.md` was asked for. A blank path is refused as the root.
fn resolve_deletable_path(root_path: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.trim().is_empty() {
        return Err("Cannot delete the workspace root.".to_string());
    }

    let relative = Path::new(rel);
    let mut has_name = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                has_name = true;
                if is_protected_from_deletion(name) {
                    return Err(format!("Refusing to delete a protected path: {}", rel));
                }
            }
            Component::CurDir => {}
            // `..`, absolute prefixes, root: refuse before touching the fs.
            _ => return Err(format!("Path {} is outside the workspace root", rel)),
        }
    }
    if !has_name {
        return Err("Cannot delete the workspace root.".to_string());
    }

    let requested = normalize_path(root_path.join(relative));
    if !requested.starts_with(root_path) {
        return Err(format!("Path {} is outside the workspace root", rel));
    }
    if requested == *root_path {
        return Err("Cannot delete the workspace root.".to_string());
    }

    let canon_root = root_path
        .canonicalize()
        .map_err(|error| format!("Failed to resolve the workspace root: {}", error))?;
    let parent = requested
        .parent()
        .ok_or_else(|| format!("Path {} is outside the workspace root", rel))?;
    let canon_parent = parent
        .canonicalize()
        .map_err(|error| format!("Path not found: {}: {}", rel, error))?;
    if !canon_parent.starts_with(&canon_root) {
        return Err(format!("Path {} is outside the workspace root", rel));
    }
    // A symlinked parent (`alias -> .clai`) can reach a protected directory
    // the requested components never name, so check where it resolves too.
    let protected_parent = canon_parent
        .strip_prefix(&canon_root)
        .map_err(|_| format!("Path {} is outside the workspace root", rel))?
        .components()
        .any(|component| is_protected_from_deletion(component.as_os_str()));
    if protected_parent {
        return Err(format!("Refusing to delete a protected path: {}", rel));
    }

    let name = requested
        .file_name()
        .ok_or_else(|| format!("Path {} is outside the workspace root", rel))?;
    let target = canon_parent.join(name);
    if target == canon_root {
        return Err("Cannot delete the workspace root.".to_string());
    }

    Ok(target)
}

/// A path component that makes a delete refused: a skipped artifact directory
/// by its exact name, or CLAI's private `.clai` in any letter case, since a
/// case-insensitive filesystem resolves `.CLAI` to `.clai`.
fn is_protected_from_deletion(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case(".clai") || name.to_str().is_some_and(is_skipped_artifact_dir_name)
}

/// Delete a single artifact file or folder (recursive) from the workspace.
///
/// Guards (see [`resolve_deletable_path`]): the path is resolved through
/// intermediate symlinks and must stay inside the canonical workspace root,
/// must not be the root itself, and must not name a protected directory
/// (`SKIPPED_ARTIFACT_DIRS`) at any depth. Folders are removed recursively; a
/// symlink is unlinked without following it. With `file_only`, anything but
/// a regular file or a symlink is refused, so a folder is never removed.
pub fn delete_path(core: Core, request: WorkspaceDeletePathRequest) -> Result<(), String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(root_path)?;

    delete_artifact_within_workspace_root(root_path, &request.path, request.file_only)
}

fn delete_artifact_within_workspace_root(
    root_path: &Path,
    rel: &str,
    file_only: bool,
) -> Result<(), String> {
    let target = resolve_deletable_path(root_path, rel)?;

    let metadata = fs::symlink_metadata(&target)
        .map_err(|error| format!("Path not found: {}: {}", rel, error))?;
    let file_type = metadata.file_type();
    if file_only && !(file_type.is_file() || file_type.is_symlink()) {
        return Err(format!("Cannot delete {}: it is not a file", rel));
    }
    if file_type.is_dir() {
        remove_dir_all_forcing_permissions(&target)
            .map_err(|error| format!("Failed to delete {}: {}", rel, error))?;
    } else {
        fs::remove_file(&target).map_err(|error| format!("Failed to delete {}: {}", rel, error))?;
    }

    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceCopyPathRequest {
    pub source_workspace_id: String,
    /// Path to copy, relative to the SOURCE workspace root.
    pub path: String,
    pub dest_workspace_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMovePathRequest {
    pub workspace_id: String,
    /// Path to move, relative to the workspace root.
    pub path: String,
    /// Destination directory, relative to the same workspace root.
    pub dest_dir_path: String,
}

/// Copy a file or folder from one workspace into another (drag-and-drop from
/// the artifacts drawer). Always a copy — never a move, so the source can't be
/// destroyed by a drag. The item lands at the destination workspace ROOT under
/// a collision-free name; folders are copied recursively. Returns the created
/// name (relative to the destination root).
pub async fn copy_path(core: Core, request: WorkspaceCopyPathRequest) -> Result<String, String> {
    let source_desc =
        resolve_workspace_descriptor(&core.state, Some(request.source_workspace_id.clone()))?;
    let source_root = source_desc
        .root_path
        .as_ref()
        .ok_or_else(|| "The source workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(source_root)?;

    let dest_desc =
        resolve_workspace_descriptor(&core.state, Some(request.dest_workspace_id.clone()))?;
    let dest_root = dest_desc
        .root_path
        .as_ref()
        .ok_or_else(|| "The destination workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(dest_root)?;

    let (source, is_dir, name) = resolve_copy_source(source_root, &request.path)?;

    // The traversal + copy is unbounded (a folder can be arbitrarily large),
    // so run it off the async executor thread.
    let dest_root = dest_root.clone();
    let name_for_copy = name.clone();
    let created = tokio::task::spawn_blocking(move || {
        copy_artifact_to_unique_destination(&source, &dest_root, &name_for_copy, is_dir)
    })
    .await
    .map_err(|error| format!("Copy task did not complete: {}", error))??;

    Ok(created
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(&name)
        .to_string())
}

/// Move a file or folder into another folder within the same workspace. The
/// source lands under a collision-free name and the returned path is relative
/// to the workspace root.
pub async fn move_path(core: Core, request: WorkspaceMovePathRequest) -> Result<String, String> {
    let descriptor = resolve_workspace_descriptor(&core.state, Some(request.workspace_id.clone()))?;
    let root_path = descriptor
        .root_path
        .as_ref()
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(root_path)?;

    move_artifact_within_workspace_root(root_path, &request.path, &request.dest_dir_path).await
}

async fn move_artifact_within_workspace_root(
    root_path: &Path,
    path: &str,
    dest_dir_path: &str,
) -> Result<String, String> {
    let (source, is_dir, name) = resolve_copy_source(root_path, path)?;
    let dest_dir = resolve_artifact_destination_dir(root_path, dest_dir_path)?;
    ensure_move_destination_allowed(&source, &dest_dir, is_dir)?;

    let canon_root = root_path
        .canonicalize()
        .map_err(|error| format!("Failed to resolve the workspace root: {}", error))?;

    let source_for_move = source.clone();
    let dest_dir_for_move = dest_dir.clone();
    let name_for_move = name.clone();
    let moved = tokio::task::spawn_blocking(move || {
        move_artifact_to_unique_destination(&source_for_move, &dest_dir_for_move, &name_for_move)
    })
    .await
    .map_err(|error| format!("Move task did not complete: {}", error))??;

    workspace_relative_path(&canon_root, &moved)
}

/// Validate + resolve a copy *source* path relative to `source_root`.
///
/// Rejects: the root itself, traversal/non-normal components, a protected dir
/// (`SKIPPED_ARTIFACT_DIRS`) at ANY depth (not just the first component), and a
/// symlink item. Resolves intermediate symlinks via `canonicalize` and
/// requires the canonical path to stay within the canonical root, so a
/// symlinked parent component can't escape the workspace. Returns
/// `(canonical source, is_dir, display name)`.
fn resolve_copy_source(source_root: &Path, rel: &str) -> Result<(PathBuf, bool, String), String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Err("Cannot copy the workspace root.".to_string());
    }
    let relative = Path::new(rel);
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                if name
                    .to_str()
                    .map(|n| SKIPPED_ARTIFACT_DIRS.contains(&n))
                    .unwrap_or(false)
                {
                    return Err(format!("Refusing to copy a protected path: {}", rel));
                }
            }
            Component::CurDir => {}
            // `..`, absolute prefixes, root: refuse before touching the fs.
            _ => return Err(format!("Path {} is outside the workspace root", rel)),
        }
    }

    let requested = normalize_path(source_root.join(relative));
    if !requested.starts_with(source_root) {
        return Err(format!("Path {} is outside the workspace root", rel));
    }
    if requested == *source_root {
        return Err("Cannot copy the workspace root.".to_string());
    }

    let link_meta = fs::symlink_metadata(&requested)
        .map_err(|error| format!("Path not found: {}: {}", rel, error))?;
    if link_meta.file_type().is_symlink() {
        return Err(format!("Refusing to copy a symlink: {}", rel));
    }

    // Resolve intermediate symlinks and re-check containment.
    let canon_root = source_root
        .canonicalize()
        .map_err(|error| format!("Failed to resolve the source workspace root: {}", error))?;
    let canon_source = requested
        .canonicalize()
        .map_err(|error| format!("Failed to resolve {}: {}", rel, error))?;
    if !canon_source.starts_with(&canon_root) {
        return Err(format!("Path {} resolves outside the workspace root", rel));
    }

    let name = requested
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| format!("`{}` has no file name.", rel))?
        .to_string();

    Ok((canon_source, link_meta.file_type().is_dir(), name))
}

/// Validate + resolve a move destination directory relative to `workspace_root`.
fn resolve_artifact_destination_dir(workspace_root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    let relative = Path::new(rel);
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                if name
                    .to_str()
                    .map(|n| SKIPPED_ARTIFACT_DIRS.contains(&n))
                    .unwrap_or(false)
                {
                    return Err(format!("Refusing to move into a protected path: {}", rel));
                }
            }
            Component::CurDir => {}
            _ => return Err(format!("Path {} is outside the workspace root", rel)),
        }
    }

    let requested = normalize_path(workspace_root.join(relative));
    if !requested.starts_with(workspace_root) {
        return Err(format!("Path {} is outside the workspace root", rel));
    }

    let link_meta = fs::symlink_metadata(&requested)
        .map_err(|error| format!("Destination folder not found: {}: {}", rel, error))?;
    if link_meta.file_type().is_symlink() {
        return Err(format!("Refusing to move into a symlink: {}", rel));
    }
    if !link_meta.file_type().is_dir() {
        return Err(format!("Destination is not a folder: {}", rel));
    }

    let canon_root = workspace_root
        .canonicalize()
        .map_err(|error| format!("Failed to resolve the workspace root: {}", error))?;
    let canon_dest = requested
        .canonicalize()
        .map_err(|error| format!("Failed to resolve destination {}: {}", rel, error))?;
    if !canon_dest.starts_with(&canon_root) {
        return Err(format!(
            "Destination {} resolves outside the workspace root",
            rel
        ));
    }

    Ok(canon_dest)
}

fn ensure_move_destination_allowed(
    source: &Path,
    dest_dir: &Path,
    is_dir: bool,
) -> Result<(), String> {
    if is_dir && dest_dir.starts_with(source) {
        return Err("Cannot move a folder into itself or one of its subfolders.".to_string());
    }
    Ok(())
}

/// Copy `source` (file or dir) into `dest_dir` under a collision-free name
/// (`foo` → `foo (1)` → …). Files reuse the exclusive-create import helper;
/// dirs are created exclusively then filled by [`copy_dir_recursive`].
pub(crate) fn copy_artifact_to_unique_destination(
    source: &Path,
    dest_dir: &Path,
    name: &str,
    is_dir: bool,
) -> Result<std::path::PathBuf, String> {
    if !is_dir {
        return crate::commands::system_apps::copy_to_unique_destination(source, dest_dir, name);
    }
    for n in 0u32.. {
        let candidate = crate::commands::system_apps::destination_candidate(dest_dir, name, n);
        match fs::create_dir(&candidate) {
            Ok(()) => {
                if let Err(error) = copy_dir_recursive(source, &candidate) {
                    let _ = fs::remove_dir_all(&candidate);
                    return Err(error);
                }
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Failed to create `{}`: {}",
                    candidate.display(),
                    error
                ));
            }
        }
    }
    unreachable!("u32 exhausted finding a unique directory name")
}

fn move_artifact_to_unique_destination(
    source: &Path,
    dest_dir: &Path,
    name: &str,
) -> Result<PathBuf, String> {
    if source
        .parent()
        .map(|parent| parent == dest_dir)
        .unwrap_or(false)
    {
        return Ok(source.to_path_buf());
    }

    for n in 0u32.. {
        let candidate = crate::commands::system_apps::destination_candidate(dest_dir, name, n);
        if candidate == source {
            return Ok(source.to_path_buf());
        }

        match rename_no_replace(source, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Failed to move `{}` to `{}`: {}",
                    source.display(),
                    candidate.display(),
                    error
                ));
            }
        }
    }
    unreachable!("u32 exhausted finding a unique move name")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn path_to_cstring(path: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Path contains an interior NUL byte: {}", path.display()),
        )
    })
}

#[cfg(target_os = "linux")]
fn rename_no_replace(source: &Path, dest: &Path) -> std::io::Result<()> {
    let source = path_to_cstring(source)?;
    let dest = path_to_cstring(dest)?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            dest.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn rename_no_replace(source: &Path, dest: &Path) -> std::io::Result<()> {
    let source = path_to_cstring(source)?;
    let dest = path_to_cstring(dest)?;
    let rc = unsafe { libc::renamex_np(source.as_ptr(), dest.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_no_replace(source: &Path, dest: &Path) -> std::io::Result<()> {
    let source = path_to_windows_wide(source)?;
    let dest = path_to_windows_wide(dest)?;
    let rc = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(source.as_ptr(), dest.as_ptr(), 0)
    };
    if rc != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn path_to_windows_wide(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Path contains an interior NUL byte: {}", path.display()),
        ));
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn rename_no_replace(_source: &Path, _dest: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Other,
        "atomic no-overwrite rename is not supported on this platform",
    ))
}

fn workspace_relative_path(root: &Path, path: &Path) -> Result<String, String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| format!("Path {} is outside the workspace root", path.display()))?;
    let rel = rel
        .to_str()
        .ok_or_else(|| format!("Path {} is not valid UTF-8", path.display()))?;
    Ok(rel.replace(std::path::MAIN_SEPARATOR, "/"))
}

/// Recursively copy `src` into the (already-created) `dst`. Symlinks are
/// skipped (avoids loops and escaping the workspace tree), and protected/heavy
/// dirs (`.git`, `node_modules`, `target`, …) are skipped so a folder copy
/// doesn't drag in VCS/build state.
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    for entry in
        fs::read_dir(src).map_err(|e| format!("Failed to read `{}`: {}", src.display(), e))?
    {
        let entry = entry.map_err(|e| format!("Failed to read `{}`: {}", src.display(), e))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Failed to stat `{}`: {}", entry.path().display(), e))?;
        if file_type.is_symlink() {
            continue;
        }
        let from = entry.path();
        if file_type.is_dir() && should_skip_artifact_dir(&from) {
            continue;
        }
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir(&to)
                .map_err(|e| format!("Failed to create `{}`: {}", to.display(), e))?;
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to)
                .map_err(|e| format!("Failed to copy `{}`: {}", from.display(), e))?;
        } else {
            continue;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceStoreImageRequest {
    pub workspace_id: String,
    /// Base64-encoded image bytes (no `data:` URL prefix).
    pub data_base64: String,
    /// Source MIME type (e.g. `image/png`); normalized server-side.
    pub media_type: String,
    #[serde(default)]
    pub filename: Option<String>,
}

// ===============================================================================
// Image attachment — store image, pick-and-store image
// ===============================================================================

/// Resolve the agent-workspace root path used for image storage.
///
/// Both image-attach commands need to: resolve a workspace descriptor, ensure
/// the descriptor exposes a filesystem root, and refuse non-agent workspaces.
/// Centralising that preamble keeps the call sites focused on their specific
/// inputs (base64 clipboard bytes vs. an OS-picked file).
fn resolve_agent_workspace_root(state: &AppState, workspace_id: &str) -> Result<PathBuf, String> {
    let descriptor = resolve_workspace_descriptor(state, Some(workspace_id.to_string()))?;
    let root_path = descriptor
        .root_path
        .ok_or_else(|| "This workspace does not expose a filesystem root".to_string())?;
    ensure_agent_workspace_root(&root_path)?;
    Ok(root_path)
}

/// Persist `bytes` under the workspace's image store and return a
/// ready-to-attach [`ContentPart::Image`] reference (the bytes live on disk;
/// the part carries only a relative path so it stays small in `content_json`
/// and gives CLI transports a real file to read at send time).
///
/// Both image-attach commands reduce to: acquire bytes + media type + filename,
/// then call this. Centralising the disk write and the `ContentPart::Image`
/// literal keeps `width: None` / `height: None` in sync between paths.
fn store_workspace_image(
    root: &Path,
    bytes: &[u8],
    media_type: &str,
    filename: Option<String>,
) -> Result<ContentPart, String> {
    let stored = crate::assistant::image_store::store_image(root, bytes, media_type, filename)?;
    Ok(ContentPart::Image {
        id: stored.id,
        path: stored.path,
        media_type: stored.media_type,
        filename: stored.filename,
        width: None,
        height: None,
    })
}

/// Persist a pasted/attached image under the workspace's image store and
/// return a ready-to-attach [`ContentPart::Image`] reference.
///
/// The bytes live on disk (see [`crate::assistant::image_store`]); the returned
/// part only carries a relative path, so it stays small in `content_json` and
/// gives CLI transports a real file to read at send time.
pub fn store_image(core: Core, request: WorkspaceStoreImageRequest) -> Result<ContentPart, String> {
    let root_path = resolve_agent_workspace_root(&core.state, &request.workspace_id)?;

    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(request.data_base64.trim())
        .map_err(|error| format!("Invalid base64 image data: {}", error))?;

    store_workspace_image(
        root_path.as_path(),
        &bytes,
        &request.media_type,
        request.filename,
    )
}

/// Guess an image MIME type from a file extension.
///
/// The native file dialog returns a path, not clipboard bytes, so there is no
/// MIME to read — derive it from the extension. Returns `None` for anything the
/// image store would reject anyway, so the caller surfaces a clear error.
fn image_media_type_from_extension(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

/// An image file the user chose in the native dialog, read but not stored.
struct PickedImage {
    bytes: Vec<u8>,
    media_type: &'static str,
    filename: Option<String>,
}

/// Open the native image dialog and read the chosen file; `None` if cancelled.
///
/// The dialog runs in the backend, so the chosen path comes from a genuine
/// OS user selection — never a renderer-supplied string. A compromised
/// renderer can `invoke` the commands below, but cannot dictate which file is
/// read (it can only pop the picker), so it can't exfiltrate arbitrary
/// files (e.g. `~/.ssh/id_rsa`). The commands are async, so
/// `blocking_pick_file` runs off the main thread (required by the plugin).
async fn pick_image(app: &AppHandle, window: &Window) -> Result<Option<PickedImage>, String> {
    use tauri_plugin_dialog::DialogExt;

    let picked = app
        .dialog()
        .file()
        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
        .set_parent(window)
        .blocking_pick_file();

    let Some(file_path) = picked else {
        return Ok(None); // user cancelled — no attachment, no error
    };
    let source = file_path
        .into_path()
        .map_err(|error| format!("Invalid file path: {}", error))?;
    read_image_file(&source).await.map(Some)
}

/// Read an image file, refusing one over the image store's size limit before
/// reading it, so the error shows when the image is picked.
async fn read_image_file(source: &Path) -> Result<PickedImage, String> {
    use crate::assistant::image_store::MAX_IMAGE_BYTES;

    let media_type = image_media_type_from_extension(source)
        .ok_or_else(|| "Unsupported image type. Use PNG, JPEG, GIF, or WebP.".to_string())?;
    let filename = source
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_string());

    let read_error = |error: std::io::Error| format!("Could not read image file: {}", error);
    let size = tokio::fs::metadata(source).await.map_err(read_error)?.len();
    if size > MAX_IMAGE_BYTES as u64 {
        return Err(format!(
            "Image is too large ({} bytes, max {})",
            size, MAX_IMAGE_BYTES
        ));
    }
    let bytes = tokio::fs::read(source).await.map_err(read_error)?;

    Ok(PickedImage {
        bytes,
        media_type,
        filename,
    })
}

/// Persist an image chosen via the native file dialog and return a
/// ready-to-attach [`ContentPart::Image`].
///
/// This is the reliable cross-platform attach path: clipboard image paste is
/// unreliable in the Linux WebKitGTK webview, so the composer also offers a
/// file picker that routes here. Reuses the same image store (size cap, MIME
/// allowlist, workspace-root sandbox) as the paste path.
#[tauri::command]
pub async fn workspace_pick_and_store_image(
    window: Window,
    workspace_id: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<ContentPart>, String> {
    let root_path = resolve_agent_workspace_root(state.inner(), &workspace_id)?;
    let Some(image) = pick_image(&app, &window).await? else {
        return Ok(None);
    };
    Ok(Some(store_workspace_image(
        root_path.as_path(),
        &image.bytes,
        image.media_type,
        image.filename,
    )?))
}

/// A picked image for `workspace_store_image`, shaped like its request.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedImageResponse {
    pub data_base64: String,
    pub media_type: String,
    pub filename: Option<String>,
}

/// Pick an image for a prompt whose workspace does not exist yet (the Fleet's
/// new-workspace prompt). The frontend stores it with `workspace_store_image`
/// once the workspace is created.
#[tauri::command]
pub async fn workspace_pick_image(
    app: AppHandle,
    window: Window,
) -> Result<Option<PickedImageResponse>, String> {
    use base64::Engine as _;
    Ok(pick_image(&app, &window)
        .await?
        .map(|image| PickedImageResponse {
            data_base64: base64::engine::general_purpose::STANDARD.encode(&image.bytes),
            media_type: image.media_type.to_string(),
            filename: image.filename,
        }))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceUpdateMcpRequest {
    pub workspace_id: String,
    pub mcp_server_ids: Vec<String>,
    /// Attached servers the user toggled off. Defaults to empty so older
    /// frontends that only send `mcp_server_ids` keep working.
    #[serde(default)]
    pub disabled_mcp_server_ids: Vec<String>,
}

/// Split an MCP update request into the effective (enabled) list and the
/// disabled list, enforcing that the two are disjoint: a server listed as
/// disabled is removed from the enabled set no matter what the caller sent.
fn sanitize_mcp_selection(request: &WorkspaceUpdateMcpRequest) -> (Vec<String>, Vec<String>) {
    let disabled: Vec<String> = request.disabled_mcp_server_ids.clone();
    let enabled: Vec<String> = request
        .mcp_server_ids
        .iter()
        .filter(|id| !disabled.contains(id))
        .cloned()
        .collect();
    (enabled, disabled)
}

// ===============================================================================
// MCP & provider selection — session MCP toggles, default provider
// ===============================================================================

/// Returned by methods that write the Main's settings when there is no Main.
const NO_MAIN_AGENT: &str = "Set up a main agent for this workspace first.";

/// Update the workspace conversation's MCP selection.
///
/// The selection lives on the Main's `selected_mcp_servers`: every attached
/// server, with toggled-off ones carrying `disabled: true`. Runs read it when
/// they start, so no session is touched here.
pub fn update_session_mcp(core: Core, request: WorkspaceUpdateMcpRequest) -> Result<(), String> {
    let (enabled_mcp_ids, disabled_mcp_ids) = sanitize_mcp_selection(&request);
    let state = &core.state;
    state.update_workspace_config(&request.workspace_id, |config| {
        let main = config
            .main_agent
            .as_mut()
            .ok_or_else(|| NO_MAIN_AGENT.to_string())?;
        main.selected_mcp_servers = enabled_mcp_ids
            .iter()
            .map(|id| workspace_config::McpRef {
                id: id.clone(),
                disabled: false,
            })
            .chain(disabled_mcp_ids.iter().map(|id| workspace_config::McpRef {
                id: id.clone(),
                disabled: true,
            }))
            .collect();
        let now = chrono::Utc::now().timestamp_millis();
        main.touch(now);
        config.updated_at = now;
        Ok(())
    })?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetProvider {
    workspace_id: String,
    provider_connection_id: String,
}

/// Set the manager agent's provider connection.
pub fn set_provider(core: Core, params: SetProvider) -> Result<(), String> {
    let state = &core.state;
    state.update_workspace_config(&params.workspace_id, |config| {
        let main = config
            .main_agent
            .as_mut()
            .ok_or_else(|| NO_MAIN_AGENT.to_string())?;
        main.provider_connection_ids = vec![params.provider_connection_id];
        let now = chrono::Utc::now().timestamp_millis();
        main.touch(now);
        config.updated_at = now;
        Ok(())
    })?;
    Ok(())
}

// ===============================================================================
// Agent & task helpers — list agents, set default, acknowledge task
// ===============================================================================

/// The parameters of a method that needs nothing but a workspace.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneWorkspace {
    workspace_id: String,
}

pub fn list_agents(
    core: Core,
    params: OneWorkspace,
) -> Result<Vec<WorkspaceAgentResponse>, String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(params.workspace_id))?;
    let (agents, _) = list_workspace_agent_responses(&core.state, &workspace_id)?;
    Ok(agents)
}

// workspace_set_default_agent: removed. A workspace has exactly one Main, and
// it is edited in place — a shared teammate cannot become one workspace's Main
// without dragging its other workspaces along.

/// Fetch a single task by id. The details payload's task list is capped, so a
/// workspace with hundreds of tasks can still be asked for an older one by id.
/// A task that no longer exists is `Ok(None)`, not an error: the caller is a
/// click on a chat card, and a task deleted since leaves the reader on the
/// drawer's list rather than on an error.
pub async fn task_by_id(
    core: Core,
    request: WorkspaceTaskActionRequest,
) -> Result<Option<WorkspaceTaskResponse>, String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(request.workspace_id))?;
    let pool = core.state.workspace_db(&workspace_id).await?;
    let agent_names = workspace_agent_display_names(&core.state, &workspace_id);
    Ok(workspace_tasks_repo::load_task(&pool, &request.task_id)
        .await?
        .map(|task| task.into_response(&workspace_id, &agent_names)))
}

/// The page of the task list that follows the given task; empty at the end.
pub async fn tasks_before(
    core: Core,
    request: WorkspaceTasksBeforeRequest,
) -> Result<Vec<WorkspaceTaskResponse>, String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(request.workspace_id))?;
    let pool = core.state.workspace_db(&workspace_id).await?;
    let rows = workspace_tasks_repo::list_tasks_before(
        &pool,
        request.updated_at,
        request.created_at,
        &request.task_id,
        TASK_PAGE_SIZE,
    )
    .await?;
    Ok(task_responses(&core.state, &workspace_id, rows))
}

/// Stop a task's current cycle. Returns the task as it now is: `stopping`
/// until its run winds down, `stopped` at once when no run was active, and
/// unchanged — not an error — when it already ended.
pub async fn stop_task(
    core: Core,
    request: WorkspaceTaskActionRequest,
) -> Result<WorkspaceTaskResponse, String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(request.workspace_id))?;
    let pool = core.state.workspace_db(&workspace_id).await?;
    let deps = crate::assistant::engine::AssistantDeps {
        workspace_id: workspace_id.clone(),
        pool,
        state: core.state.clone(),
        host: core.host,
    };
    let task = crate::assistant::tools::workspace_tasks::stop_task(&deps, &request.task_id)
        .await?
        .into_task();
    let agent_names = workspace_agent_display_names(&core.state, &workspace_id);
    Ok(task.into_response(&workspace_id, &agent_names))
}

/// Send the user's message to a task: queue for its current run or resume
/// it as a new cycle.
pub async fn send_task_message(
    core: Core,
    request: WorkspaceTaskMessageRequest,
) -> Result<crate::assistant::workspace_tasks_repo::WorkspaceTaskSendResponse, String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(request.workspace_id))?;
    let pool = core.state.workspace_db(&workspace_id).await?;
    let deps = crate::assistant::engine::AssistantDeps {
        workspace_id,
        pool,
        state: core.state,
        host: core.host,
    };
    crate::assistant::tools::workspace_tasks::send_task_message(
        &deps,
        &request.task_id,
        &request.message,
        crate::assistant::types::MessageOrigin::User,
    )
    .await
}

// =============================================================================
// Workspace CRUD — create, list, delete general workspaces
// =============================================================================

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceListEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub enabled: bool,
    pub message_count: i64,
    pub running_task_count: i64,
    // Periodic-workspace surface — copied from the workspace's default
    // manager agent so a card can render its cadence pill without a
    // separate details fetch. NOT a sort key: the rail orders purely by
    // `updated_at` (see `WorkspaceRail.tsx`, and the test asserting that
    // scheduled workspaces do not jump the queue).
    pub schedule_enabled: bool,
    pub schedule_paused: bool,
    /// Schedule mode (interval vs cron). Empty when the workspace is
    /// not scheduled. The Fleet card reads this to render the cadence
    /// label (`every 5m` for Interval, `0 9 * * 1-5` for Cron).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_kind: Option<crate::config::workspace_config::ScheduleKind>,
    /// Why the schedule cannot plan a next run. Empty when it is valid or
    /// off; set even while it is paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_error: Option<String>,
    // Seconds until the next scheduled run for this workspace's manager
    // agent, read live from the in-memory scheduler. None when the
    // scheduler has no entry for the manager (e.g. workspace was created
    // this session — the scheduler is only populated at startup).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_in_seconds: Option<u64>,
    /// A run completed in this workspace after the user last opened it —
    /// the rail renders an "unread" dot until `workspace_mark_opened`
    /// clears it.
    pub unread: bool,
    /// User starred this workspace — the rail pins it in the "Starred"
    /// section. Derived from `WorkspaceConfig::starred_at > 0`.
    pub starred: bool,
    /// The workspaces this one lists. Two are connected while each lists the
    /// other.
    pub connected_workspace_ids: Vec<String>,
    /// The user paused work from connected workspaces.
    pub refuses_workspace_work: bool,
    /// What the agents of connected workspaces are told this one does. Empty
    /// when there is none.
    pub service_description: String,
    pub updated_at: i64,
    /// Why the workspace's database could not be opened. The rail
    /// still lists the workspace, so one damaged database does not hide the
    /// others; its counts are zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub unavailable: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateWorkspace {
    pub title: Option<String>,
}

/// Create a new general workspace with a UUID and filesystem root.
///
/// Per the workspace-local-agents refactor, every new workspace gets an
/// **empty Manager** agent: no system prompt, no skills, no MCP servers, no
/// provider connection, default execution policy. The user must configure
/// at least a provider before chatting.
pub(crate) async fn create_workspace(
    title: Option<String>,
    state: &AppState,
) -> Result<String, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let manager_id = uuid::Uuid::new_v4().to_string();
    let now = now_millis();
    let display_title = title.unwrap_or_else(|| "New Workspace".to_string());

    let root = state.workspace_create_target()?.join(&id);
    let memory_dir = root.join(".clai").join("memory").join("journal");
    fs::create_dir_all(&memory_dir)
        .map_err(|e| format!("Failed to create workspace directory: {}", e))?;

    let mut config = WorkspaceConfig::new(id.clone(), display_title.clone(), now, manager_id);
    // Pre-wire the workspace's main agent to an existing provider so the user
    // can start chatting / scheduling without a detour to Settings.
    config.attach_default_provider(&app_config(state)?.provider_connections, now);
    workspace_config::save(&root, &config).map_err(|e| e.to_string())?;
    let workspace_pool = crate::db::init_workspace_db(&root, &[]).await?;
    state
        .workspace_index
        .write()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .insert_config(root.clone(), &config);
    state
        .workspace_index
        .write()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .attach_pool(id.clone(), workspace_pool);

    tracing::info!(workspace_id = %id, title = %display_title, "Created new general workspace");

    Ok(id)
}

// ===============================================================================
// Fork — agent re-id, schedule reset, durable copy
// ===============================================================================

/// The grants a fork may inherit.
///
/// Two kinds are deliberately dropped. In-run approvals are exceptions the user
/// granted to one agent, in one workspace, for one job — re-granting them
/// silently in a new workspace would widen access nobody asked to widen. Paths
/// inside the source workspace root are equally wrong: the fork has its own
/// root, and inheriting the old one would leave it reading the workspace it was
/// copied from.
fn forkable_grants(grants: &[FilesystemPathGrant], source_root: &Path) -> Vec<FilesystemPathGrant> {
    use crate::assistant::sandbox::filesystem::{resolve, resolve_configured_path};
    let Ok(source_identity) = resolve(source_root) else {
        return Vec::new();
    };
    grants
        .iter()
        .filter(|grant| !matches!(grant.origin, Some(GrantOrigin::Approval { .. })))
        .filter(|grant| {
            let Ok(configured) = resolve_configured_path(&grant.path) else {
                return false;
            };
            !configured.starts_with(source_root)
                && resolve(&configured).is_ok_and(|path| !path.starts_with(&source_identity))
        })
        .cloned()
        .collect()
}

/// Fork a workspace into a brand-new workspace.
///
/// Copies the durable setup and files: agents (with fresh ids), skills, MCP
/// servers, provider selection, execution policy / permissions, memories, and
/// artifacts. Runtime state is deliberately reset: the fork gets a fresh empty
/// SQLite DB, no runs, no queued messages, no tasks, and its schedule starts
/// disabled so it never auto-runs immediately after creation.
pub(crate) async fn fork_workspace(
    request: WorkspaceForkRequest,
    state: &AppState,
) -> Result<String, String> {
    let source_id = resolve_workspace_id(state, Some(request.workspace_id))?;
    let (source_root, source_config) = load_workspace_config_for_id(state, &source_id)?;

    let now = now_millis();
    let new_id = uuid::Uuid::new_v4().to_string();

    // The Main is copied — behavior and policy — under a fresh local id, so the
    // fork's history and the source's can never be confused for each other.
    let main_agent = source_config
        .main_agent
        .as_ref()
        .map(|agent| WorkspaceAgent {
            id: uuid::Uuid::new_v4().to_string(),
            created_at: now,
            updated_at: now,
            execution: ExecutionCapabilityConfig {
                filesystem: FilesystemCapabilityConfig {
                    extra_paths: forkable_grants(
                        &agent.execution.filesystem.extra_paths,
                        &source_root,
                    ),
                },
                ..agent.execution.clone()
            },
            ..agent.clone()
        });

    // Teammates are shared definitions: the fork re-assigns the same ones under
    // fresh local identities instead of copying anybody's behavior.
    let assignments: Vec<WorkspaceAssignment> = source_config
        .assignments
        .iter()
        .map(|assignment| WorkspaceAssignment {
            id: uuid::Uuid::new_v4().to_string(),
            filesystem_grants: forkable_grants(&assignment.filesystem_grants, &source_root),
            created_at: now,
            updated_at: now,
            ..assignment.clone()
        })
        .collect();

    // Preserve the cadence but never auto-run a fresh fork.
    let mut schedule = source_config.schedule.clone();
    schedule.enabled = false;
    schedule.paused = false;
    schedule.next_run_at_unix_ms = None;

    let requested_title = request
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let fork_title = requested_title
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} (Fork)", source_config.title));

    let forked = WorkspaceConfig {
        id: new_id.clone(),
        title: fork_title.clone(),
        created_at: now,
        updated_at: now,
        // A fresh fork has no runs — don't inherit the source's
        // unread/seen state.
        last_run_completed_at: 0,
        last_opened_at: 0,
        // A star marks the SOURCE workspace as important; the fork starts
        // life unstarred like any other new workspace.
        starred_at: 0,
        schedule,
        main_agent,
        assignments,
        filesystem_grants: forkable_grants(&source_config.filesystem_grants, &source_root),
        // The user connects and describes each workspace himself, and a new
        // one takes work.
        connected_workspace_ids: Vec::new(),
        refuses_workspace_work: false,
        service_description: String::new(),
        // Carries version (+ any future top-level config fields) over unchanged.
        ..source_config.clone()
    };

    // Mirror workspace_create's filesystem + index + pool plumbing.
    let root = state.workspace_create_target()?.join(&new_id);
    let memory_dir = root.join(".clai").join("memory").join("journal");
    fs::create_dir_all(&memory_dir)
        .map_err(|e| format!("Failed to create workspace directory: {}", e))?;

    workspace_config::save(&root, &forked).map_err(|e| e.to_string())?;
    let workspace_pool = crate::db::init_workspace_db(&root, &[]).await?;
    copy_workspace_durable_files(&source_root, &root)?;
    workspace_config::save(&root, &forked).map_err(|e| e.to_string())?;
    write_fork_marker(
        &root,
        &source_id,
        &source_config.title,
        &new_id,
        request.prompt.as_deref(),
    )?;

    state
        .workspace_index
        .write()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .insert_config(root.clone(), &forked);
    state
        .workspace_index
        .write()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .attach_pool(new_id.clone(), workspace_pool);

    tracing::info!(
        source_workspace_id = %source_id,
        workspace_id = %new_id,
        assignments = forked.assignments.len(),
        title = %fork_title,
        "Forked workspace into a new workspace"
    );

    Ok(new_id)
}

/// List all file-backed workspaces.
pub(crate) async fn list_workspaces(state: &AppState) -> Result<Vec<WorkspaceListEntry>, String> {
    let mut entries = Vec::new();
    let locators = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .locators_sorted();

    // Snapshot the scheduler once so each card can show a live "next run
    // in Xm" countdown without N lock acquisitions. Keyed by agent_id —
    // for workspaces, that's the manager workspace_agent's row id
    // (init.rs:populate_scheduler_from_workspace_agents registers with
    // workspace_agents.id as both the definition id and instance agent_id).
    let scheduler_seconds: HashMap<String, u64> = {
        let scheduler = state.scheduler.lock().await;
        scheduler
            .all_instances()
            .map(|instance| (instance.agent_id.clone(), instance.seconds_until_next_run()))
            .collect()
    };

    for locator in locators {
        let id = locator.id.clone();
        // No `config.json` access in this loop: everything a rail card needs
        // is already on the in-memory locator. Reaching for the config here
        // cost five full read+parse cycles per workspace on every 5s poll.
        // Only a database that cannot be opened makes the workspace
        // unavailable. A count that fails on an open database reads as zero,
        // so a passing read error does not take an open workspace off screen.
        let (message_count, running_task_count, unavailable) = match state.workspace_db(&id).await {
            Ok(workspace_pool) => (
                count_session_messages(&workspace_pool, &locator.default_agent_id).await,
                running_task_count(&workspace_pool)
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(workspace_id = %id, error = %error, "Workspace list");
                        0
                    }),
                None,
            ),
            Err(error) => (0, 0, Some(error)),
        };
        let unread = locator_is_unread(&locator);
        let schedule = locator.schedule;
        let next_run_in_seconds = schedule
            .wants_countdown()
            .then(|| scheduler_seconds.get(&locator.default_agent_id).copied())
            .flatten();

        entries.push(WorkspaceListEntry {
            id,
            kind: "general".to_string(),
            title: locator.title,
            agent_id: None,
            enabled: true,
            message_count,
            running_task_count,
            schedule_enabled: schedule.enabled,
            schedule_paused: schedule.paused,
            schedule_kind: schedule.kind,
            schedule_error: schedule.error,
            next_run_in_seconds,
            unread,
            starred: locator.starred_at > 0,
            connected_workspace_ids: locator.connected_workspace_ids,
            refuses_workspace_work: locator.refuses_workspace_work,
            service_description: locator.service_description,
            updated_at: locator.updated_at,
            unavailable,
        });
    }

    // Sort all entries by updated_at descending
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));

    Ok(entries)
}

/// Trigger an immediate run of the workspace's manager agent. Takes a
/// workspace id (rather than the manager agent's id) so the Fleet UI's
/// workspace cards — which don't carry the manager agent id in the list
/// payload — can wire a "run now" action without an extra lookup.
pub async fn run_now(core: Core, params: OneWorkspace) -> Result<(), String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(params.workspace_id))?;
    let (_root, config) = load_workspace_config_for_id(&core.state, &workspace_id)?;
    let manager = config
        .main_agent
        .as_ref()
        .ok_or_else(|| "Manager agent not found.".to_string())?;
    let manager_id = manager.id.clone();

    // The scheduler only registers agents whose schedule is enabled. An
    // explicit enabled/disabled check up front gives a clearer error than
    // the generic "no scheduler instance" message that `force_ready`
    // returns for unscheduled agents.
    //
    // Paused workspaces are *not* blocked here: `force_ready` sets a
    // one-shot `manual_run_pending` flag on the disabled instance, the
    // runner picks it up once, and `complete_agent` clears the flag so
    // the schedule stays paused afterward. Manual invocation is
    // intentionally orthogonal to auto-tick pause.
    if !manager.enabled {
        return Err("Manager agent is disabled. Enable it first.".to_string());
    }

    let mut scheduler = core.state.scheduler.lock().await;
    if scheduler.force_ready(&manager_id) {
        Ok(())
    } else {
        Err("Agent is currently running or is not scheduled.".to_string())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSchedule {
    workspace_id: String,
    kind: Option<workspace_config::ScheduleKind>,
}

/// Set the workspace's schedule (enable / disable + mode).
///
/// `kind = None` disables the schedule entirely; `kind = Some(Interval)`
/// or `kind = Some(Cron)` enables it with the chosen mode. The Cron
/// expression and timezone are validated server-side via
/// [`agents::schedule::compute_next_run_at`] before the config is saved,
/// so a malformed cron string returns a structured error to the FE
/// instead of silently breaking the scheduler. The persisted
/// `next_run_at_unix_ms` is recomputed against the new mode so the
/// schedule is exact ("next run at ...") from the user's perspective.
pub async fn set_schedule(core: Core, params: SetSchedule) -> Result<(), String> {
    let state = &core.state;
    let workspace_id = resolve_workspace_id(state, Some(params.workspace_id))?;
    // Held through the save, so a run cannot end between it and the apply.
    let mut scheduler = state.scheduler.lock().await;
    let ((), config) = state.update_workspace_config(&workspace_id, |config| {
        match params.kind {
            None => {
                // Disabling clears the pause + next-run anchor so a future
                // re-enable starts from a fresh schedule.
                config.schedule.enabled = false;
                config.schedule.paused = false;
                config.schedule.next_run_at_unix_ms = None;
            }
            Some(new_kind) => {
                // Validate before saving — surfaces "invalid cron" /
                // "unknown timezone" / "interval=0" as a clean error to the UI.
                let now = now_millis();
                let next = crate::agents::schedule::compute_next_run_at(&new_kind, now)?;
                config.schedule.enabled = true;
                config.schedule.kind = new_kind;
                config.schedule.next_run_at_unix_ms = Some(next);
            }
        }
        config.updated_at = now_millis();
        Ok(())
    })?;
    crate::agents::init::apply_workspace_schedule(&mut scheduler, &config);

    Ok(())
}

#[derive(Deserialize)]
pub struct PreviewSchedule {
    kind: workspace_config::ScheduleKind,
    count: Option<usize>,
}

/// Preview the next `n` fire times for a candidate schedule without
/// persisting it. Used by the workspace settings modal so the user can
/// see what "0 9 * * 1-5 America/New_York" actually means before saving.
///
/// Returns the next fire times as Unix-ms (UTC); the FE formats them
/// in the user's locale. For interval mode there's only one meaningful
/// "next" (now + N minutes), so the result is a single-element vec.
pub fn preview_schedule(params: PreviewSchedule) -> Result<Vec<i64>, String> {
    use crate::config::workspace_config::ScheduleKind;
    let PreviewSchedule { kind, count } = params;
    let now = now_millis();
    let n = count.unwrap_or(3).clamp(1, 10);
    match &kind {
        ScheduleKind::Interval { .. } => {
            // For interval mode the next-N preview is just repeated
            // increments — `now + N*interval` is informative enough
            // and avoids implying the cadence is anchored to wall-clock
            // boundaries (it isn't; it anchors to completion).
            Ok(vec![crate::agents::schedule::compute_next_run_at(
                &kind, now,
            )?])
        }
        ScheduleKind::Cron { .. } => crate::agents::schedule::upcoming_cron_runs(&kind, now, n),
    }
}

/// Best-effort detection of the host's IANA timezone for use as the
/// default value when the user first switches to cron mode. Falls back
/// to `"UTC"` if the platform can't resolve.
#[tauri::command]
pub fn workspace_host_timezone() -> String {
    crate::agents::schedule::host_timezone()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSchedulePaused {
    workspace_id: String,
    paused: bool,
}

/// Pause or resume the workspace's periodic schedule.
///
/// Pausing keeps `schedule.enabled` true (interval is preserved) but
/// disables the live scheduler instance so the runner skips it until
/// resumed.
pub async fn set_schedule_paused(core: Core, params: SetSchedulePaused) -> Result<(), String> {
    let state = &core.state;
    let workspace_id = resolve_workspace_id(state, Some(params.workspace_id))?;
    // Held through the save, so a run cannot end between it and the apply.
    let mut scheduler = state.scheduler.lock().await;
    let ((), config) = state.update_workspace_config(&workspace_id, |config| {
        if !config.schedule.enabled {
            return Err("Workspace is not periodic.".to_string());
        }
        config.schedule.paused = params.paused;
        config.updated_at = now_millis();
        Ok(())
    })?;
    crate::agents::init::apply_workspace_schedule(&mut scheduler, &config);

    Ok(())
}

/// Globally pause or resume the agent scheduler ("pause all workspaces").
///
/// A persisted overlay on top of per-workspace pause: while paused, NO
/// workspace's scheduled tick runs, regardless of its individual
/// `schedule.paused` state. That per-workspace state is preserved and takes
/// effect again on resume. In-flight runs are not interrupted — only new
/// ticks are suppressed. The choice is persisted to `AppConfig` so it survives
/// an app restart (restored in `populate_scheduler_from_workspace_agents`).
#[tauri::command]
pub async fn set_scheduler_paused(
    paused: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    // Persist first so the choice survives a restart even if the process dies
    // right after; the in-memory scheduler flip below is idempotent.
    {
        let config_manager = state
            .config_manager
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        config_manager
            .update(|config| config.scheduler_paused = paused)
            .map_err(|e| format!("Failed to persist scheduler pause state: {}", e))?;
    }

    let mut scheduler = state.scheduler.lock().await;
    if paused {
        scheduler.pause("Paused by user".to_string());
    } else {
        scheduler.resume();
    }

    drop(scheduler);
    app.emit("scheduler://paused", paused)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Whether the agent scheduler is globally paused (the "pause all" overlay).
/// Reads the persisted user intent so the UI can render the paused banner on
/// load.
#[tauri::command]
pub fn get_scheduler_paused(state: State<'_, AppState>) -> Result<bool, String> {
    let config_manager = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?;
    Ok(config_manager.get().scheduler_paused)
}

/// Put a workspace back in the index after its deletion failed — unless the
/// partial wipe already destroyed it.
///
/// `remove_dir_all` is not atomic and deletes children before the root, so it
/// can take `.clai/config.json` with it and still fail. A locator whose
/// config cannot be read poisons every walk of the index that rewrites each
/// config — the MCP server and skill-source sweeps fail on the first one they
/// cannot read. Such a leftover is left out, and stays out: the next startup
/// scan cannot load it either, so it records a `load_failure` that only
/// `clai open` reports, and the directory sits on disk with no workspace
/// in the rail. The `warn!` below is the only other signal there is.
fn restore_after_failed_delete(
    workspace_index: &RwLock<WorkspaceIndex>,
    locator: &WorkspaceLocator,
) -> bool {
    if let Err(config_error) = workspace_config::load(&locator.root_path) {
        tracing::warn!(
            workspace_id = %locator.id,
            path = %locator.root_path.display(),
            "Partially deleted workspace left behind, keeping it out of the index: {}",
            config_error
        );
        return false;
    }
    match workspace_index.write() {
        Ok(mut index) => {
            index.insert_locator(locator.clone());
            true
        }
        // The index is poisoned, so the entry stays lost until restart —
        // at which point the scan finds the surviving directory anyway.
        Err(lock_error) => {
            tracing::error!(
                workspace_id = %locator.id,
                "Workspace index lock error while restoring a failed deletion: {}",
                lock_error
            );
            false
        }
    }
}

/// A workspace wipe that failed: what to tell the user, and whether the
/// workspace went back into the index. Only a restored workspace is still
/// live — the caller keys the disposal of its runtime state on that.
struct FailedWipe {
    message: String,
    restored: bool,
}

/// Delete a workspace's on-disk root, putting its index entry back if the
/// removal fails.
///
/// `workspace_delete` pulls the locator out of the index before touching the
/// disk: that is what closes the cached sqlx pool and hands us the root path.
/// But the removal can still fail — a file owned by another user, an
/// immutable attribute, a busy mount — and the workspace then vanished from
/// the rail while its directory was still on disk, reappearing on the next
/// restart because the index is rebuilt by scanning. Restoring the locator
/// keeps the in-memory index honest about what is still there, so the user
/// can deal with the obstacle and retry.
///
/// Only a workspace that survived the failed wipe is restored — see
/// [`restore_after_failed_delete`].
fn remove_workspace_root(
    workspace_index: &RwLock<WorkspaceIndex>,
    locator: &WorkspaceLocator,
) -> Result<(), FailedWipe> {
    if !locator.root_path.exists() {
        return Ok(());
    }
    let Err(error) = remove_dir_all_forcing_permissions(&locator.root_path) else {
        return Ok(());
    };

    Err(FailedWipe {
        restored: restore_after_failed_delete(workspace_index, locator),
        message: format!(
            "Failed to delete workspace directory {}: {}",
            locator.root_path.display(),
            error
        ),
    })
}

/// Delete a general workspace — removes metadata, session data, filesystem
/// root, and any in-memory state scoped to it (scheduler definitions /
/// instances, pending permission and path-grant queues). Without this
/// last step, deleting a scheduled workspace at runtime would leave the
/// scheduler firing on a vanished config until the next app restart.
#[tauri::command]
pub async fn workspace_delete(
    app: AppHandle,
    workspace_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let workspace_id = resolve_workspace_id(state.inner(), Some(workspace_id))?;
    let (result, removed) = delete_workspace_and_check_removed(state.inner(), &workspace_id).await;
    if removed {
        crate::assistant::tools::ask_user::purge_workspace(&workspace_id);
        if let Some(hub) = app.try_state::<crate::attention_notifications::AttentionNotifications>()
        {
            hub.clear_deleted(&app, &workspace_id).await;
        }
        #[cfg(target_os = "linux")]
        if let Err(error) = crate::linux_launchers::sync_workspace(state.inner(), &workspace_id) {
            tracing::warn!(%error, %workspace_id, "Failed to remove workspace launcher");
        }
        if let Err(error) = app.emit(
            "workspace://deleted",
            serde_json::json!({"workspaceId": workspace_id}),
        ) {
            tracing::warn!(%error, "Failed to broadcast workspace deletion");
        }
    }
    result
}

async fn delete_workspace_and_check_removed(
    state: &AppState,
    workspace_id: &str,
) -> (Result<(), String>, bool) {
    let existed = state.workspace_root(workspace_id).is_some();
    let result = delete_workspace(state, workspace_id.to_string()).await;
    let removed = existed && state.workspace_root(workspace_id).is_none();
    (result, removed)
}

async fn delete_workspace(state: &AppState, workspace_id: String) -> Result<(), String> {
    let workspace_id = resolve_workspace_id(state, Some(workspace_id))?;

    let root = state
        .workspace_root(&workspace_id)
        .ok_or("Workspace not found")?;
    let _reports = crate::assistant::usage::report::before_delete(&root).await?;
    let workspace_pool = state.workspace_db(&workspace_id).await?;
    if repository::workspace_has_active_run(&workspace_pool).await? {
        return Err(format!(
            "Workspace {} has an active run. Cancel or wait for it to finish before deleting the workspace.",
            workspace_id
        ));
    }

    // Remove from the workspace index first; the returned locator carries
    // the on-disk root we still need below for both config-loading and
    // recursive removal.
    let locator = {
        let mut index = state
            .workspace_index
            .write()
            .map_err(|e| format!("Workspace index lock error: {e}"))?;
        if index.root(&workspace_id).as_ref() != Some(&root) {
            return Err("Workspace changed during deletion".into());
        }
        index
            .remove_workspace(&workspace_id)
            .ok_or_else(|| format!("Workspace {workspace_id} not found."))?
    };
    // Dropping the index's pool handle does not close its connections, and
    // Windows refuses to delete an open `data.sqlite`.
    crate::db::close_pool(&workspace_pool).await;

    // Wipe the on-disk root: `.clai/config.json`, `data.sqlite`,
    // `memory/`, plus any artifact files written into the workspace
    // directory.
    let wipe = remove_workspace_root(&state.workspace_index, &locator);
    if let Err(failure) = &wipe {
        if failure.restored {
            // The workspace is back in the index and still usable, so its
            // scheduler entries and pending queues must stay as they are.
            return Err(failure.message.clone());
        }
        // Not restored: the workspace is out of the index for good and the
        // user cannot reach it any more, so its runtime state has to go even
        // though the directory survived. Scheduler instances left behind
        // would fail their agent lookup on every fire and be retried every
        // five minutes until restart.
    }

    // Drop the workspace's scheduler entries. Keyed by workspace id, so this
    // works even when the config is unreadable. A run already in flight
    // finishes, but no further ticks are scheduled.
    let instances_cleared = state.scheduler.lock().await.remove_workspace(&workspace_id);

    // Drain in-memory queues for this workspace. The purge helpers cancel
    // runs before dropping pending senders, so workspace deletion cannot be
    // mistaken for an interactive-request supersede.
    let purged_approvals = state
        .pending_approvals
        .purge_workspace_canceling_runs(&workspace_id, |run_id| {
            let _ = crate::assistant::runtime::cancel_run(run_id);
        })
        .await;
    let purged_path_grants = state
        .pending_path_grants
        .purge_workspace_canceling_runs(&workspace_id, |run_id| {
            let _ = crate::assistant::runtime::cancel_run(run_id);
        })
        .await;
    let purged_network_requests = state
        .pending_network_requests
        .purge_workspace_canceling_runs(&workspace_id, |run_id| {
            let _ = crate::assistant::runtime::cancel_run(run_id);
        })
        .await;
    let mut purged_run_ids: Vec<String> = purged_approvals
        .iter()
        .chain(purged_path_grants.iter())
        .chain(purged_network_requests.iter())
        .cloned()
        .collect();
    purged_run_ids.sort();
    purged_run_ids.dedup();

    tracing::info!(
        workspace_id = %workspace_id,
        instances_cleared,
        approvals_purged = purged_approvals.len(),
        path_grants_purged = purged_path_grants.len(),
        network_requests_purged = purged_network_requests.len(),
        runs_cancelled = purged_run_ids.len(),
        wiped = wipe.is_ok(),
        "Deleted general workspace"
    );

    wipe.map_err(|failure| failure.message)
}

// ===============================================================================
// Metadata — title, starred, opened, attention summary
// ===============================================================================

/// Rename a workspace.
#[tauri::command]
pub async fn workspace_set_title(
    app: AppHandle,
    workspace_id: String,
    title: String,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err("Workspace name cannot be empty.".to_string());
    }
    if trimmed.chars().count() > 100 {
        return Err("Workspace name must be 100 characters or less.".to_string());
    }

    let workspace_id = resolve_workspace_id(state.inner(), Some(workspace_id))?;
    state.update_workspace_config(&workspace_id, |config| {
        config.title = trimmed.to_string();
        config.updated_at = now_millis();
        Ok(())
    })?;
    crate::window_core::retitle_workspace(&app, &workspace_id, trimmed);
    #[cfg(target_os = "linux")]
    let warning = crate::linux_launchers::warning(
        &workspace_id,
        "Workspace title",
        crate::linux_launchers::sync_workspace(state.inner(), &workspace_id),
    );
    #[cfg(not(target_os = "linux"))]
    let warning = None;

    Ok(warning)
}

/// Record that the user opened (is viewing) a workspace, clearing its
/// "unread" indicator in the rail. Touches only `last_opened_at` — NOT
/// `updated_at` — so looking at a workspace never reorders the
/// recency-sorted list.
pub fn mark_opened(core: Core, params: OneWorkspace) -> Result<(), String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(params.workspace_id))?;
    // Atomic RMW: this method is called on run-ends-while-viewing, i.e. at
    // the same instant the runner persists the schedule's next-run
    // anchor — a bare load→save here clobbered that anchor and made the
    // schedule re-fire on every app restart.
    core.state
        .update_workspace_config(&workspace_id, |config| {
            config.last_opened_at = now_millis();
            Ok(())
        })?;

    Ok(())
}

fn locator_is_unread(locator: &WorkspaceLocator) -> bool {
    locator.last_run_completed_at > 0 && locator.last_run_completed_at > locator.last_opened_at
}

/// Cheap read for visible views to reconcile completions after missed native
/// minimize/restore events. Uses the same index fields as `workspace_list`.
pub fn is_unread(core: Core, params: OneWorkspace) -> Result<bool, String> {
    let workspace_id = resolve_workspace_id(&core.state, Some(params.workspace_id))?;
    let locator = core
        .state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {}", e))?
        .locator(&workspace_id)
        .ok_or_else(|| format!("Workspace not found: {}", workspace_id))?;
    Ok(locator_is_unread(&locator))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetStarred {
    workspace_id: String,
    starred: bool,
}

/// Star or unstar a workspace (the rail pins starred workspaces in a
/// dedicated section). Persists a timestamp (0 = unstarred). Deliberately
/// does NOT bump `updated_at`, so starring never reorders the
/// recency-sorted workspace list.
pub fn set_starred(core: Core, params: SetStarred) -> Result<Option<String>, String> {
    let state = &core.state;
    let workspace_id = resolve_workspace_id(state, Some(params.workspace_id))?;
    state.update_workspace_config(&workspace_id, |config| {
        config.starred_at = if params.starred { now_millis() } else { 0 };
        Ok(())
    })?;
    #[cfg(target_os = "linux")]
    let warning = crate::linux_launchers::warning(
        &workspace_id,
        "Workspace star",
        crate::linux_launchers::sync_workspace(state, &workspace_id),
    );
    #[cfg(not(target_os = "linux"))]
    let warning = None;

    Ok(warning)
}

async fn running_task_count(pool: &DbPool) -> Result<i64, String> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM workspace_tasks WHERE status = 'running' AND run_id IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Failed to count running workspace tasks: {}", e))
}

/// Count messages on the same canonical session used by the workspace view.
async fn count_session_messages(pool: &DbPool, manager_id: &str) -> i64 {
    let Ok(Some(session)) = repository::find_manager_session(pool, manager_id).await else {
        return 0;
    };
    repository::count_session_messages(pool, &session.id)
        .await
        .map(|n| n as i64)
        .unwrap_or(0)
}

// ===============================================================================
// Tests
// ===============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::dispatcher;
    use crate::assistant::host_tests::TestHost;
    use crate::assistant::tools::workspace_tasks;
    use crate::assistant::types::{MessageOrigin, RunStatus, RunTrigger};
    use crate::assistant::workspace_agents::workspace_agent_rows_from;
    use crate::commands::path_grants::approval_destination_tests::{
        Fixture, ASSIGNMENT_ID, DEFINITION_ID, MAIN_ID, OTHER_WORKSPACE_ID, WORKSPACE_ID,
    };
    use crate::config::global_agents::ResolvedAgent;
    use crate::config::workspace_config::ScheduleSurface;
    use crate::core::methods::tests::call;
    use serde_json::{json, Value};

    const WS: &str = "ws-1";
    const MGR: &str = "mgr-1";

    #[cfg(unix)]
    #[test]
    fn fork_grants_exclude_resolved_source_paths_and_unresolvable_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source");
        let other = root.join("other");
        fs::create_dir_all(source.join("docs")).unwrap();
        fs::create_dir(&other).unwrap();
        let source_alias = root.join("source-alias");
        let doc_alias = root.join("doc-alias");
        let stale = root.join("stale");
        std::os::unix::fs::symlink(&source, &source_alias).unwrap();
        std::os::unix::fs::symlink(source.join("docs"), &doc_alias).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), &stale).unwrap();
        let grants =
            [&source, &source_alias, &doc_alias, &stale, &other].map(|path| FilesystemPathGrant {
                path: path.display().to_string(),
                access: crate::config::FilesystemPathAccess::ReadWrite,
                origin: None,
            });
        assert_eq!(forkable_grants(&grants, &source), vec![grants[4].clone()]);
        assert_eq!(
            forkable_grants(&grants, &source_alias),
            vec![grants[4].clone()]
        );
    }

    fn locator(id: &str, root: &Path) -> WorkspaceLocator {
        WorkspaceLocator {
            id: id.to_string(),
            root_path: root.to_path_buf(),
            title: "Doomed".to_string(),
            updated_at: 7,
            last_run_completed_at: 0,
            last_opened_at: 0,
            starred_at: 0,
            default_agent_id: "agent-1".to_string(),
            schedule: ScheduleSurface::default(),
            connected_workspace_ids: Vec::new(),
            refuses_workspace_work: false,
            service_description: String::new(),
        }
    }

    #[test]
    fn remove_workspace_root_deletes_the_tree_and_leaves_the_index_alone() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("ws");
        fs::create_dir_all(root.join("memory")).unwrap();
        fs::write(root.join("memory/state.md"), "x").unwrap();

        let index = RwLock::new(WorkspaceIndex::default());
        let loc = locator("ws-1", &root);

        assert!(remove_workspace_root(&index, &loc).is_ok());
        assert!(!root.exists());
        // The caller removed the entry before calling us; a success must
        // not put it back.
        assert!(index.read().unwrap().locator("ws-1").is_none());
    }

    fn write_config(root: &Path) {
        let config = WorkspaceConfig::new(
            "ws-1".to_string(),
            "Doomed".to_string(),
            7,
            "agent-1".to_string(),
        );
        workspace_config::save(root, &config).unwrap();
    }

    // A workspace whose directory survived the failed wipe has to go back in
    // the index — that is the whole point: it is still on disk, so hiding it
    // only means it reappears at the next restart, when the index is rebuilt
    // by scanning.
    #[test]
    fn restore_after_failed_delete_puts_a_surviving_workspace_back() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("ws");
        fs::create_dir_all(&root).unwrap();
        write_config(&root);

        let index = RwLock::new(WorkspaceIndex::default());
        assert!(restore_after_failed_delete(&index, &locator("ws-1", &root)));

        let index = index.read().unwrap();
        let restored = index
            .locator("ws-1")
            .expect("a workspace still on disk must stay in the index");
        assert_eq!(restored.root_path, root);
        assert_eq!(restored.title, "Doomed");
        // Restored into the sorted view too, otherwise `workspace_list`
        // still hides it from the rail.
        assert_eq!(
            index
                .locators_sorted()
                .iter()
                .map(|l| l.id.clone())
                .collect::<Vec<_>>(),
            vec!["ws-1".to_string()]
        );
    }

    // Restoring a locator whose config the wipe already deleted would break
    // far more than this delete; see `restore_after_failed_delete`.
    #[test]
    fn restore_after_failed_delete_skips_a_workspace_whose_config_is_gone() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("ws");
        fs::create_dir_all(root.join("memory")).unwrap();

        let index = RwLock::new(WorkspaceIndex::default());
        assert!(!restore_after_failed_delete(
            &index,
            &locator("ws-1", &root)
        ));

        assert!(
            index.read().unwrap().locator("ws-1").is_none(),
            "an unloadable leftover must not be put back in the index"
        );
    }

    // `remove_dir_all` deletes children before the root, so a wipe stopped by
    // a read-only *parent* — the one obstacle the chmod pass cannot clear,
    // since it only relaxes what is inside the tree — has already taken
    // `.clai/config.json` with it. Restoring that locator would break far
    // more than this delete; see `restore_after_failed_delete`.
    #[cfg(unix)]
    #[test]
    fn remove_workspace_root_does_not_restore_a_workspace_whose_config_is_gone() {
        use std::os::unix::fs::PermissionsExt;

        let parent = crate::fs_removal::ForcedTempDir::new();
        let holder = parent.path().join("holder");
        let root = holder.join("ws");
        fs::create_dir_all(&root).unwrap();
        write_config(&root);
        fs::set_permissions(&holder, fs::Permissions::from_mode(0o555)).unwrap();

        if fs::create_dir(holder.join("probe")).is_ok() {
            // Running as root: the mode bits are advisory and nothing fails.
            return;
        }

        let index = RwLock::new(WorkspaceIndex::default());
        let failure = remove_workspace_root(&index, &locator("ws-1", &root)).unwrap_err();
        assert!(
            root.exists(),
            "the root itself survives: {}",
            failure.message
        );
        assert!(
            workspace_config::load(&root).is_err(),
            "the wipe got as far as the config before failing"
        );
        assert!(
            index.read().unwrap().locator("ws-1").is_none(),
            "an unloadable leftover must not be put back in the index"
        );
        // `workspace_delete` keys the disposal of the workspace's scheduler
        // instances on this: unreachable workspace, so its runtime state has
        // to go with it.
        assert!(!failure.restored);
    }

    // A root that is already gone is a deletion that already happened, not
    // a failure to report or an entry to resurrect.
    #[test]
    fn remove_workspace_root_treats_a_missing_root_as_deleted() {
        let parent = tempfile::tempdir().unwrap();
        let index = RwLock::new(WorkspaceIndex::default());
        let loc = locator("ws-1", &parent.path().join("already-gone"));

        assert!(remove_workspace_root(&index, &loc).is_ok());
        assert!(index.read().unwrap().locator("ws-1").is_none());
    }

    // Pin the skip list for `copy_workspace_durable_files`. Image
    // attachments live under `.clai/images/` and are big binaries
    // already correctly owned by the *source* workspace's store —
    // copying them into a forked workspace's store just doubles
    // disk usage and risks one store losing track of a file the
    // other still references.
    #[test]
    fn fork_copy_skips_workspace_local_image_store() {
        use std::path::Path;

        // The image store is a top-level child of `.clai/`, so the
        // skip is matched at that depth. The caller only ever hands
        // us paths of the shape `.clai/<name>`, never `.clai/.../...`.
        assert!(should_skip_fork_copy_path(Path::new(".clai/images")));
        // Pre-existing skips must still hold.
        assert!(should_skip_fork_copy_path(Path::new(".clai/config.json")));
        assert!(should_skip_fork_copy_path(Path::new(
            ".clai/config.json.tmp"
        )));
        assert!(should_skip_fork_copy_path(Path::new(".clai/data.sqlite")));
        assert!(should_skip_fork_copy_path(Path::new(
            ".clai/data.sqlite-wal"
        )));
        // The copy of the pre-agent-library config records what the *source*
        // workspace had before migrating; a fork never had those agents.
        assert!(should_skip_fork_copy_path(Path::new(
            ".clai/config.pre-agent-library.json"
        )));
        // Unrelated top-level children of `.clai/` are still copied
        // (e.g. user-installed skills, terminals, agent templates).
        assert!(!should_skip_fork_copy_path(Path::new(".clai/skills")));
        assert!(!should_skip_fork_copy_path(Path::new(".clai/agents")));
        // Paths outside `.clai/` are not its concern.
        assert!(!should_skip_fork_copy_path(Path::new("images")));
        assert!(!should_skip_fork_copy_path(Path::new("src/main.rs")));
    }

    #[test]
    fn resolve_deletable_path_guards_dbs_and_traversal() {
        // Canonicalize the root: on Windows canonicalize() prepends the `\\?\`
        // prefix, and resolve_deletable_path returns canonical paths.
        let dir = tempfile::tempdir().unwrap();
        let root = dir
            .path()
            .canonicalize()
            .expect("canonicalize tempdir root");
        for rel in [
            ".clai",
            ".git",
            "target",
            "node_modules",
            "work/repo/src",
            "images",
            "sub/.git",
        ] {
            std::fs::create_dir_all(root.join(rel)).unwrap();
        }
        write_file(&root.join(".clai/data.sqlite"), "db");
        write_file(&root.join(".git/config"), "cfg");
        write_file(&root.join("report.md"), "r");
        write_file(&root.join("work/repo/src/main.rs"), "fn main() {}");
        write_file(&root.join("images/pic.png"), "png");
        write_file(&root.join("sub/.git/config"), "cfg");

        // Protected dirs are refused, at the first component …
        for rel in [
            ".clai",
            ".clai/data.sqlite",
            ".git/config",
            "target/debug",
            "node_modules/x",
        ] {
            let err = resolve_deletable_path(&root, rel).unwrap_err();
            assert!(err.contains("Refusing to delete a protected path"), "{err}");
        }
        // … and at ANY depth, matching the copy/move resolvers.
        let err = resolve_deletable_path(&root, "sub/.git").unwrap_err();
        assert!(err.contains("Refusing to delete a protected path"), "{err}");
        let err = resolve_deletable_path(&root, "sub/.git/config").unwrap_err();
        assert!(err.contains("Refusing to delete a protected path"), "{err}");

        // Empty / traversal / non-normal components are refused too.
        assert_eq!(
            resolve_deletable_path(&root, "").unwrap_err(),
            "Cannot delete the workspace root."
        );
        assert_eq!(
            resolve_deletable_path(&root, "   ").unwrap_err(),
            "Cannot delete the workspace root."
        );
        assert_eq!(
            resolve_deletable_path(&root, ".").unwrap_err(),
            "Cannot delete the workspace root."
        );
        for rel in ["../escape", "sub/../../escape"] {
            let err = resolve_deletable_path(&root, rel).unwrap_err();
            assert!(err.contains("outside the workspace root"), "{err}");
        }
        let err = resolve_deletable_path(&root, "/abs").unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");

        // Ordinary artifacts stay deletable and resolve inside the root.
        for rel in ["report.md", "work/repo/src/main.rs", "images/pic.png"] {
            let resolved = resolve_deletable_path(&root, rel).expect(rel);
            assert_eq!(resolved, root.join(rel));
        }

        // A missing path is reported as not found, not as a containment error.
        let err = resolve_deletable_path(&root, "nope/gone.txt").unwrap_err();
        assert!(err.contains("Path not found"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_deletable_path_refuses_a_symlinked_parent_that_escapes_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        let victim = outside.join("victim.txt");
        write_file(&victim, "precious");

        // `link` is an intermediate component that leaves the workspace: the
        // lexical check passes but the canonical parent lands outside.
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();

        let err = resolve_deletable_path(&root, "link/victim.txt").unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");
        assert!(victim.exists(), "the outside file must survive");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_deletable_path_allows_deleting_the_symlink_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        let target_file = outside.join("victim.txt");
        write_file(&target_file, "precious");
        std::os::unix::fs::symlink(&target_file, root.join("link")).unwrap();

        // The final component is never dereferenced, so the link resolves to
        // its own location inside the root …
        let resolved = resolve_deletable_path(&root, "link").expect("symlink item resolves");
        assert_eq!(resolved, root.join("link"));

        // … and deleting it removes only the link, never its target.
        let meta = std::fs::symlink_metadata(&resolved).unwrap();
        assert!(meta.file_type().is_symlink());
        assert!(!meta.is_dir(), "a symlink must not be treated as a dir");
        std::fs::remove_file(&resolved).unwrap();
        assert!(root.join("link").symlink_metadata().is_err());
        assert!(target_file.exists(), "the link target must survive");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_deletable_path_refuses_a_symlinked_root_child_used_as_a_directory() {
        // Same escape, one level deeper: `nested/link` -> outside.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        write_file(&outside.join("victim.txt"), "precious");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("nested/link")).unwrap();

        let err = resolve_deletable_path(&root, "nested/link/victim.txt").unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");
        assert!(outside.join("victim.txt").exists());
    }

    #[test]
    fn resolve_deletable_path_resolves_nested_files_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join("sub/deep/note.md"), "hi");

        let file = resolve_deletable_path(&root, "sub/deep/note.md").unwrap();
        assert_eq!(file, root.join("sub/deep/note.md"));
        std::fs::remove_file(&file).unwrap();
        assert!(!root.join("sub/deep/note.md").exists());

        let folder = resolve_deletable_path(&root, "sub/deep").unwrap();
        assert_eq!(folder, root.join("sub/deep"));
        remove_dir_all_forcing_permissions(&folder).unwrap();
        assert!(!root.join("sub/deep").exists());
        assert!(root.join("sub").exists(), "only the target is removed");
    }

    #[test]
    fn delete_removes_exactly_the_named_path_not_a_trimmed_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join("notes.md"), "keep");
        write_file(&root.join(" notes.md"), "delete");
        write_file(&root.join("docs/keep.md"), "keep");
        write_file(&root.join(" docs/old.md"), "delete");
        write_file(&root.join("sub/report.md"), "keep");
        write_file(&root.join("sub/  report.md"), "delete");

        for rel in [" notes.md", " docs", "sub/  report.md"] {
            delete_artifact_within_workspace_root(&root, rel, false).expect(rel);
            assert!(root.join(rel).symlink_metadata().is_err(), "{rel} remains");
        }
        for (rel, body) in [
            ("notes.md", "keep"),
            ("docs/keep.md", "keep"),
            ("sub/report.md", "keep"),
        ] {
            assert_eq!(fs::read_to_string(root.join(rel)).unwrap(), body, "{rel}");
        }

        // A missing exact name is not found, even when its trimmed form exists.
        for rel in [" docs/keep.md", " sub"] {
            let err = delete_artifact_within_workspace_root(&root, rel, false).unwrap_err();
            assert!(err.contains("Path not found"), "{rel}: {err}");
        }
        assert!(root.join("docs/keep.md").exists() && root.join("sub/report.md").exists());

        // A blank path still names the root and deletes nothing.
        for rel in ["", "   ", "\t\n"] {
            assert_eq!(
                delete_artifact_within_workspace_root(&root, rel, false).unwrap_err(),
                "Cannot delete the workspace root."
            );
        }
        assert!(root.join("notes.md").exists() && root.join("docs").exists());
    }

    /// Windows drops trailing spaces from file names and forbids control
    /// characters, so only Unix can hold both `notes.md` and `notes.md `.
    #[cfg(unix)]
    #[test]
    fn delete_keeps_trailing_and_control_whitespace_in_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join("notes.md"), "keep");
        write_file(&root.join("notes.md "), "delete");
        write_file(&root.join("\tnotes.md"), "delete");
        write_file(&root.join("docs/keep.md"), "keep");
        write_file(&root.join("docs\n/old.md"), "delete");

        for rel in ["notes.md ", "\tnotes.md", "docs\n"] {
            delete_artifact_within_workspace_root(&root, rel, false).expect(rel);
            assert!(
                root.join(rel).symlink_metadata().is_err(),
                "{rel:?} remains"
            );
        }
        for rel in ["notes.md", "docs/keep.md"] {
            assert_eq!(fs::read_to_string(root.join(rel)).unwrap(), "keep", "{rel}");
        }

        // A missing exact name is not found, even when its trimmed form exists.
        let err = delete_artifact_within_workspace_root(&root, "docs ", false).unwrap_err();
        assert!(err.contains("Path not found"), "{err}");
        assert!(root.join("docs/keep.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn delete_refuses_a_protected_directory_reached_through_a_symlinked_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join(".Clai/memory/notes.md"), "private");
        write_file(&root.join("work/.git/config"), "cfg");
        std::os::unix::fs::symlink(root.join(".Clai"), root.join("alias")).unwrap();
        std::os::unix::fs::symlink(root.join("work/.git"), root.join("git-alias")).unwrap();

        for rel in ["alias/memory", "alias/memory/notes.md", "git-alias/config"] {
            for file_only in [false, true] {
                let err = delete_artifact_within_workspace_root(&root, rel, file_only).unwrap_err();
                assert!(err.contains("protected path"), "{rel}: {err}");
            }
        }
        assert_eq!(read(&root, ".Clai/memory/notes.md"), "private");
        assert_eq!(read(&root, "work/.git/config"), "cfg");

        // The link itself is not protected: deleting it leaves `.Clai` alone.
        delete_artifact_within_workspace_root(&root, "alias", true).unwrap();
        assert!(root.join("alias").symlink_metadata().is_err());
        assert_eq!(read(&root, ".Clai/memory/notes.md"), "private");
    }

    #[test]
    fn delete_refuses_private_state_in_any_letter_case() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join(".CLAI/memory/notes.md"), "private");
        write_file(&root.join("sub/.cLaI"), "private");
        write_file(&root.join("Target/old.md"), "delete");

        for rel in [
            ".CLAI",
            ".CLAI/memory",
            ".CLAI/memory/notes.md",
            "sub/.cLaI",
        ] {
            for file_only in [false, true] {
                let err = delete_artifact_within_workspace_root(&root, rel, file_only).unwrap_err();
                assert!(err.contains("protected path"), "{rel}: {err}");
            }
        }
        assert_eq!(read(&root, ".CLAI/memory/notes.md"), "private");
        assert_eq!(read(&root, "sub/.cLaI"), "private");

        // Other protected names stay exact: `Target` is not `target`.
        delete_artifact_within_workspace_root(&root, "Target/old.md", true).unwrap();
        assert!(!root.join("Target/old.md").exists());
    }

    #[test]
    fn only_the_tree_deletes_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join("docs/deep/keep.md"), "keep");
        write_file(&root.join("keep.md"), "keep");
        write_file(&root.join("docs/report.md"), "delete");

        let err = delete_artifact_within_workspace_root(&root, "docs", true).unwrap_err();
        assert!(err.contains("not a file"), "{err}");
        assert_eq!(read(&root, "docs/deep/keep.md"), "keep");

        delete_artifact_within_workspace_root(&root, "docs/report.md", true).unwrap();
        assert!(!root.join("docs/report.md").exists());
        assert_eq!(read(&root, "docs/deep/keep.md"), "keep");

        // The artifacts tree still removes the folder recursively.
        delete_artifact_within_workspace_root(&root, "docs", false).unwrap();
        assert!(root.join("docs").symlink_metadata().is_err());
        assert_eq!(read(&root, "keep.md"), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn deleting_a_final_symlink_keeps_its_target_in_both_modes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_file(&root.join("notes.md"), "keep");
        write_file(&root.join("docs/keep.md"), "keep");

        for file_only in [false, true] {
            for (link, target) in [("link.md", "notes.md"), ("dir-link", "docs")] {
                std::os::unix::fs::symlink(root.join(target), root.join(link)).unwrap();
                delete_artifact_within_workspace_root(&root, link, file_only).expect(link);
                assert!(root.join(link).symlink_metadata().is_err(), "{link}");
            }
            assert_eq!(read(&root, "notes.md"), "keep");
            assert_eq!(read(&root, "docs/keep.md"), "keep");
        }
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel)).unwrap()
    }

    #[test]
    fn viewer_for_path_classifies_binary_as_external() {
        use std::path::Path;
        assert_eq!(viewer_for_path(Path::new("photo.PNG")), "external");
        assert_eq!(viewer_for_path(Path::new("archive.zip")), "external");
        assert_eq!(viewer_for_path(Path::new("data.sqlite")), "external");
        // Text/known viewers are unchanged.
        assert_eq!(viewer_for_path(Path::new("notes.md")), "markdown");
        assert_eq!(viewer_for_path(Path::new("main.rs")), "text");
        assert_eq!(viewer_for_path(Path::new("data.json")), "json");
    }

    #[test]
    fn viewer_for_path_routes_vega_lite_specs_to_the_chart_viewer() {
        use std::path::Path;
        assert_eq!(viewer_for_path(Path::new("charts/q3.vl.json")), "vega-lite");
        assert_eq!(viewer_for_path(Path::new("Q3.VL.JSON")), "vega-lite");
        // Only the `.vl.json` double extension is a chart; plain JSON is unchanged.
        assert_eq!(viewer_for_path(Path::new("charts/q3.json")), "json");
        assert_eq!(viewer_for_path(Path::new("vl.json")), "json");
    }

    #[test]
    fn copy_artifact_handles_files_dirs_collisions_and_skips() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();

        // A file copies, and a second copy of the same name gets suffixed.
        std::fs::write(src.path().join("note.md"), b"hello").unwrap();
        let a = copy_artifact_to_unique_destination(
            &src.path().join("note.md"),
            dst.path(),
            "note.md",
            false,
        )
        .unwrap();
        assert_eq!(a.file_name().unwrap(), "note.md");
        let b = copy_artifact_to_unique_destination(
            &src.path().join("note.md"),
            dst.path(),
            "note.md",
            false,
        )
        .unwrap();
        assert_eq!(b.file_name().unwrap(), "note (1).md");
        assert_eq!(std::fs::read(dst.path().join("note.md")).unwrap(), b"hello");

        // A directory copies recursively, but symlinks and protected dirs
        // (.git) are skipped.
        let tree = src.path().join("proj");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::write(tree.join("a.txt"), b"a").unwrap();
        std::fs::write(tree.join("sub/b.txt"), b"b").unwrap();
        std::fs::write(tree.join(".git/config"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hostname", tree.join("link")).unwrap();

        let out = copy_artifact_to_unique_destination(&tree, dst.path(), "proj", true).unwrap();
        assert_eq!(out.file_name().unwrap(), "proj");
        assert_eq!(std::fs::read(out.join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(out.join("sub/b.txt")).unwrap(), b"b");
        assert!(!out.join(".git").exists(), ".git must be skipped");
        #[cfg(unix)]
        assert!(!out.join("link").exists(), "symlink must be skipped");
    }

    #[test]
    fn resolve_copy_source_guards_traversal_and_protected() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("proj/.git")).unwrap();
        std::fs::write(root.path().join("proj/.git/config"), b"x").unwrap();
        std::fs::write(root.path().join("proj/a.txt"), b"a").unwrap();

        let (src, is_dir, name) = resolve_copy_source(root.path(), "proj/a.txt").unwrap();
        assert!(!is_dir);
        assert_eq!(name, "a.txt");
        assert!(src.ends_with("a.txt"));

        // Protected dir at a non-leading component must be rejected (not just
        // the first-component delete policy).
        assert!(resolve_copy_source(root.path(), "proj/.git/config").is_err());
        // Traversal / non-normal components rejected before touching the fs.
        assert!(resolve_copy_source(root.path(), "../etc/hosts").is_err());
        assert!(resolve_copy_source(root.path(), "proj/../../etc").is_err());
        // Empty / root rejected.
        assert!(resolve_copy_source(root.path(), "   ").is_err());
    }

    #[test]
    fn resolve_artifact_destination_dir_guards_traversal_protected_and_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("proj/out")).unwrap();
        std::fs::create_dir_all(root.path().join("proj/.git/inner")).unwrap();
        std::fs::write(root.path().join("proj/file.txt"), b"x").unwrap();

        let root_dest = resolve_artifact_destination_dir(root.path(), "").unwrap();
        assert_eq!(root_dest, root.path().canonicalize().unwrap());

        let nested = resolve_artifact_destination_dir(root.path(), "proj/out").unwrap();
        assert_eq!(nested, root.path().join("proj/out").canonicalize().unwrap());

        assert!(resolve_artifact_destination_dir(root.path(), "../outside").is_err());
        assert!(resolve_artifact_destination_dir(root.path(), "proj/.git").is_err());
        assert!(resolve_artifact_destination_dir(root.path(), "proj/.git/inner").is_err());
        assert!(resolve_artifact_destination_dir(root.path(), "proj/file.txt").is_err());
    }

    #[tokio::test]
    async fn read_image_file_refuses_an_image_over_the_limit() {
        use crate::assistant::image_store::MAX_IMAGE_BYTES;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_IMAGE_BYTES as u64).unwrap();
        let image = read_image_file(&path).await.unwrap();
        assert_eq!(image.bytes.len(), MAX_IMAGE_BYTES);
        assert_eq!(image.filename.as_deref(), Some("shot.png"));

        file.set_len(MAX_IMAGE_BYTES as u64 + 1).unwrap();
        let error = read_image_file(&path).await.err().unwrap();
        assert!(error.starts_with("Image is too large"), "{error}");
    }

    #[tokio::test]
    async fn move_artifact_within_workspace_root_moves_and_returns_relative_path() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::create_dir_all(root.path().join("dest")).unwrap();
        std::fs::write(root.path().join("src/note.md"), b"new").unwrap();
        std::fs::write(root.path().join("dest/note.md"), b"existing").unwrap();

        let moved = move_artifact_within_workspace_root(root.path(), "src/note.md", "dest")
            .await
            .unwrap();

        assert_eq!(moved, "dest/note (1).md");
        assert!(!root.path().join("src/note.md").exists());
        assert_eq!(
            std::fs::read(root.path().join("dest/note.md")).unwrap(),
            b"existing"
        );
        assert_eq!(
            std::fs::read(root.path().join("dest/note (1).md")).unwrap(),
            b"new"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn rename_no_replace_rejects_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.txt");
        let dest = root.path().join("dest.txt");
        std::fs::write(&source, b"source").unwrap();
        std::fs::write(&dest, b"dest").unwrap();

        let error = rename_no_replace(&source, &dest).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&source).unwrap(), b"source");
        assert_eq!(std::fs::read(&dest).unwrap(), b"dest");
    }

    #[test]
    fn move_artifact_handles_collisions_and_current_parent_noop() {
        let root = tempfile::tempdir().unwrap();
        let source_parent = root.path().join("src");
        let dest = root.path().join("dest");
        std::fs::create_dir_all(&source_parent).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(source_parent.join("note.md"), b"new").unwrap();
        std::fs::write(dest.join("note.md"), b"existing").unwrap();

        let moved =
            move_artifact_to_unique_destination(&source_parent.join("note.md"), &dest, "note.md")
                .unwrap();
        assert_eq!(moved.file_name().unwrap(), "note (1).md");
        assert!(!source_parent.join("note.md").exists());
        assert_eq!(std::fs::read(dest.join("note.md")).unwrap(), b"existing");
        assert_eq!(std::fs::read(dest.join("note (1).md")).unwrap(), b"new");

        std::fs::write(dest.join("same-parent.txt"), b"same").unwrap();
        let same_parent = move_artifact_to_unique_destination(
            &dest.join("same-parent.txt"),
            &dest,
            "same-parent.txt",
        )
        .unwrap();
        assert_eq!(same_parent, dest.join("same-parent.txt"));
        assert_eq!(
            std::fs::read(dest.join("same-parent.txt")).unwrap(),
            b"same"
        );
    }

    #[test]
    fn move_artifact_rejects_folder_into_self_or_descendant() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("proj/child")).unwrap();
        let source = root.path().join("proj").canonicalize().unwrap();
        let child = root.path().join("proj/child").canonicalize().unwrap();
        let parent = root.path().canonicalize().unwrap();

        assert!(ensure_move_destination_allowed(&source, &source, true).is_err());
        assert!(ensure_move_destination_allowed(&source, &child, true).is_err());
        assert!(ensure_move_destination_allowed(&source, &parent, true).is_ok());
        assert!(ensure_move_destination_allowed(&source, &child, false).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_copy_source_rejects_symlink_item_and_escaping_parent() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"s").unwrap();

        // A top-level symlink item pointing outside is rejected as a symlink.
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("link"))
            .unwrap();
        assert!(resolve_copy_source(root.path(), "link").is_err());

        // An intermediate symlinked directory that escapes the root is rejected
        // by canonical containment (the final component is a real file).
        std::os::unix::fs::symlink(outside.path(), root.path().join("outdir")).unwrap();
        assert!(resolve_copy_source(root.path(), "outdir/secret").is_err());
    }

    #[test]
    fn sanitize_mcp_selection_keeps_lists_disjoint() {
        let request = WorkspaceUpdateMcpRequest {
            workspace_id: WS.to_string(),
            mcp_server_ids: vec!["a".into(), "b".into(), "c".into()],
            disabled_mcp_server_ids: vec!["b".into(), "d".into()],
        };
        let (enabled, disabled) = sanitize_mcp_selection(&request);
        assert_eq!(enabled, vec!["a".to_string(), "c".to_string()]);
        assert_eq!(disabled, vec!["b".to_string(), "d".to_string()]);
    }

    #[test]
    fn sanitize_mcp_selection_defaults_to_no_disabled() {
        // Older frontends omit disabledMcpServerIds; serde defaults it to
        // empty and the enabled list must pass through untouched.
        let request: WorkspaceUpdateMcpRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": WS,
            "mcpServerIds": ["a", "b"],
        }))
        .unwrap();
        let (enabled, disabled) = sanitize_mcp_selection(&request);
        assert_eq!(enabled, vec!["a".to_string(), "b".to_string()]);
        assert!(disabled.is_empty());
    }

    #[test]
    fn workspace_config_mcp_disabled_flag_backward_compatible() {
        // Manager refs written before the `disabled` flag existed must parse
        // as enabled, and a `disabled: true` ref must round-trip.
        let mut config = workspace_config::WorkspaceConfig::new(
            WS.to_string(),
            "Test".to_string(),
            1,
            MGR.to_string(),
        );
        config
            .main_agent
            .as_mut()
            .expect("main agent")
            .selected_mcp_servers = vec![
            workspace_config::McpRef {
                id: "srv-a".to_string(),
                disabled: false,
            },
            workspace_config::McpRef {
                id: "srv-b".to_string(),
                disabled: true,
            },
        ];
        let json = serde_json::to_value(&config).unwrap();
        assert!(json["mainAgent"]["selectedMcpServers"][0]
            .get("disabled")
            .is_none());
        let back: workspace_config::WorkspaceConfig = serde_json::from_value(json).unwrap();
        let refs = &back.main_agent.expect("main agent").selected_mcp_servers;
        assert_eq!(workspace_config::enabled_mcp_ids(refs), vec!["srv-a"]);
        assert_eq!(workspace_config::disabled_mcp_ids(refs), vec!["srv-b"]);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_file_reads_reject_symlinks_that_escape_the_root() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_file(&outside.path().join("secret.json"), "classified");
        symlink(outside.path(), workspace.path().join("linked-data")).unwrap();
        symlink(
            outside.path().join("secret.json"),
            workspace.path().join("linked-file.json"),
        )
        .unwrap();

        for path in ["linked-data/secret.json", "linked-file.json"] {
            let error = resolve_workspace_file_path(workspace.path(), path).unwrap_err();
            assert!(
                error.contains("resolves outside the workspace root"),
                "{error}"
            );
        }

        write_file(&workspace.path().join("real/data.json"), "inside");
        symlink(
            workspace.path().join("real"),
            workspace.path().join("linked-inside"),
        )
        .unwrap();
        assert_eq!(
            resolve_workspace_file_path(workspace.path(), "linked-inside/data.json").unwrap(),
            workspace
                .path()
                .join("real/data.json")
                .canonicalize()
                .unwrap()
        );
    }

    // ---------------------------------------------------------------------
    // workspace_read_file / workspace_read_file_base64
    // ---------------------------------------------------------------------

    fn read_request(path: &str, complete_html: bool) -> WorkspaceReadFileRequest {
        WorkspaceReadFileRequest {
            workspace_id: "ws".to_string(),
            path: path.to_string(),
            complete_html,
        }
    }

    fn write_bytes(root: &Path, path: &str, bytes: &[u8]) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn core(fixture: &Fixture) -> Core {
        Core {
            state: fixture.state.clone(),
            host: TestHost::without_user(),
        }
    }

    /// Calls a method that takes a `request`.
    async fn send(core: &Core, method: &str, request: Value) -> Result<Value, Value> {
        call(core, method, json!({ "request": request })).await
    }

    #[tokio::test]
    async fn the_window_works_with_files_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let root = &fixture.root;
        // Longer than a partial read, so `completeHtml` shows.
        let page = "x".repeat(MAX_FILE_CONTENT_BYTES + 1);
        write_file(&root.join("page.html"), &page);
        write_file(&root.join("note.txt"), "note");
        write_file(&root.join("docs/inner.txt"), "inner");
        let ws = WORKSPACE_ID;

        let list = |path: Value| {
            let request = json!({ "workspaceId": ws, "path": path });
            send(&core, "workspace_list_dir", request)
        };
        let names = |entries: Value| -> Vec<String> {
            let entries = entries.as_array().unwrap().iter();
            entries
                .map(|entry| entry["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            names(list(Value::Null).await.unwrap()),
            ["docs", "note.txt", "page.html"]
        );
        assert_eq!(names(list(json!("docs")).await.unwrap()), ["inner.txt"]);

        let search = json!({ "workspaceId": ws, "query": "NOTE" });
        let found = send(&core, "workspace_search_artifacts", search).await;
        assert_eq!(names(found.unwrap()), ["note.txt"]);

        let read = |request| send(&core, "workspace_read_file", request);
        let cut = read(json!({ "workspaceId": ws, "path": "page.html" })).await;
        assert_eq!(cut.unwrap()["content"], page[..MAX_FILE_CONTENT_BYTES]);
        let whole = json!({ "workspaceId": ws, "path": "page.html", "completeHtml": true });
        assert_eq!(read(whole).await.unwrap()["content"], page);

        let bytes = json!({ "workspaceId": ws, "path": "note.txt" });
        assert_eq!(
            send(&core, "workspace_read_file_base64", bytes).await,
            Ok(json!({ "path": "note.txt", "mime": "text/plain", "base64": "bm90ZQ==" }))
        );

        let saved = fixture._temp.path().join("saved.txt");
        let download = json!({ "workspaceId": ws, "path": "note.txt", "destination": saved });
        assert_eq!(
            send(&core, "workspace_download_file", download).await,
            Ok(json!(saved))
        );
        assert_eq!(fs::read_to_string(&saved).unwrap(), "note");

        let copy = json!({
            "sourceWorkspaceId": ws, "path": "note.txt", "destWorkspaceId": OTHER_WORKSPACE_ID,
        });
        assert_eq!(
            send(&core, "workspace_copy_path", copy).await,
            Ok(json!("note.txt"))
        );
        assert!(root.join("note.txt").exists());
        assert!(fixture.other_root.join("note.txt").exists());

        let to_docs = json!({ "workspaceId": ws, "path": "note.txt", "destDirPath": "docs" });
        assert_eq!(
            send(&core, "workspace_move_path", to_docs).await,
            Ok(json!("docs/note.txt"))
        );
        assert!(!root.join("note.txt").exists());

        let image = json!({
            "workspaceId": ws, "dataBase64": "bm90ZQ==", "mediaType": "image/png", "filename": null,
        });
        let image = send(&core, "workspace_store_image", image).await.unwrap();
        assert_eq!(image["type"], "image");
        let stored = root.join(image["path"].as_str().unwrap());
        assert_eq!(fs::read_to_string(stored).unwrap(), "note");

        let delete = |request| send(&core, "workspace_delete_path", request);
        assert_eq!(
            delete(json!({ "workspaceId": ws, "path": "docs", "fileOnly": true })).await,
            Err(json!("Cannot delete docs: it is not a file"))
        );
        assert!(root.join("docs").exists());
        assert_eq!(
            delete(json!({ "workspaceId": ws, "path": "docs" })).await,
            Ok(Value::Null)
        );
        assert!(!root.join("docs").exists());
    }

    #[tokio::test]
    async fn file_methods_refuse_a_path_outside_the_workspace() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let outside = fixture.root.parent().unwrap().join("secret.txt");
        write_file(&outside, "secret");
        write_file(&fixture.root.join("note.txt"), "note");
        let canonical = fixture.root.canonicalize().unwrap();
        let canonical_outside = canonical.parent().unwrap().join("secret.txt");
        let saved = fixture._temp.path().join("saved.txt");

        let request = |more: Value| {
            let mut request = json!({ "workspaceId": WORKSPACE_ID, "path": "../secret.txt" });
            request
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            request
        };
        let not_found = "File not found: ../secret.txt".to_string();
        let refused = "Path ../secret.txt is outside the workspace root".to_string();
        let path_is_outside =
            |path: &Path| format!("Path {} is outside the workspace root", path.display());
        for (method, request, error) in [
            ("workspace_read_file", request(json!({})), not_found.clone()),
            (
                "workspace_read_file_base64",
                request(json!({})),
                path_is_outside(&canonical_outside),
            ),
            (
                "workspace_download_file",
                request(json!({ "destination": saved })),
                not_found,
            ),
            (
                "workspace_list_dir",
                request(json!({})),
                path_is_outside(&outside),
            ),
            ("workspace_delete_path", request(json!({})), refused.clone()),
            (
                "workspace_copy_path",
                json!({
                    "sourceWorkspaceId": WORKSPACE_ID,
                    "path": "../secret.txt",
                    "destWorkspaceId": OTHER_WORKSPACE_ID,
                }),
                refused.clone(),
            ),
            (
                "workspace_move_path",
                request(json!({ "destDirPath": "" })),
                refused,
            ),
            (
                "workspace_move_path",
                request(json!({ "path": "note.txt", "destDirPath": ".." })),
                "Path .. is outside the workspace root".to_string(),
            ),
        ] {
            assert_eq!(
                send(&core, method, request).await,
                Err(json!(error)),
                "{method}"
            );
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        assert!(fixture.root.join("note.txt").exists());
        assert!(!saved.exists());
        assert!(!fixture.other_root.join("secret.txt").exists());
    }

    #[tokio::test]
    async fn the_window_reads_agents_tasks_and_schedules_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        crate::db::test_support::insert_task(&pool, "task-1", "completed", None, None).await;

        let agents = call(
            &core,
            "workspace_list_agents",
            json!({ "workspaceId": WORKSPACE_ID }),
        )
        .await
        .unwrap();
        let ids: Vec<_> = agents
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [MAIN_ID, ASSIGNMENT_ID]);

        let task = |id: &str| {
            let request = json!({ "workspaceId": WORKSPACE_ID, "taskId": id });
            send(&core, "workspace_task_by_id", request)
        };
        assert_eq!(task("task-1").await.unwrap()["id"], "task-1");
        assert_eq!(task("gone").await, Ok(Value::Null));

        // `insert_task` stamps every task (1, 1).
        let before = |at: i64| {
            let request = json!({
                "workspaceId": WORKSPACE_ID, "taskId": "task-1", "updatedAt": at, "createdAt": at
            });
            send(&core, "workspace_tasks_before", request)
        };
        assert_eq!(before(2).await.unwrap()[0]["id"], "task-1");
        assert_eq!(before(1).await, Ok(json!([])));

        let preview = |kind: Value, count: Value| {
            let params = json!({ "kind": kind, "count": count });
            call(&core, "workspace_preview_schedule", params)
        };
        let cron = json!({ "type": "cron", "expression": "0 9 * * *", "timezone": "UTC" });
        let times = |result: Result<Value, Value>| result.unwrap().as_array().unwrap().len();
        assert_eq!(times(preview(cron.clone(), json!(2)).await), 2);
        assert_eq!(times(preview(cron, Value::Null).await), 3);
        let interval = json!({ "type": "interval", "intervalMinutes": 5 });
        assert_eq!(times(preview(interval, json!(3)).await), 1);
    }

    /// A task assigned in the fixture's workspace; the id of its session.
    async fn assign_task(pool: &DbPool, task_id: &str) -> String {
        let task = workspace_tasks_repo::NewTask {
            id: task_id,
            created_by_workspace_agent_id: Some(MAIN_ID),
            assigned_to_workspace_agent_id: ASSIGNMENT_ID,
            assigned_agent_definition_id: DEFINITION_ID,
            title: "Review",
            instructions: "Review it",
            lineage: Default::default(),
        };
        workspace_tasks::create_assignment(pool, &task, Ok("conn"), MessageOrigin::User)
            .await
            .unwrap()
            .expect("the task's session")
    }

    /// Starts the task's run in the database only: no turn runs.
    async fn open_cycle(pool: &DbPool, session_id: &str) -> AssistantRun {
        let connection = |id: &str| {
            let connection = json!({
                "id": id, "name": id, "protocolId": "openai", "providerId": "openai",
                "authMode": "developer_api_key", "secretRef": "unused", "modelId": "model",
                "enabled": true, "createdAt": 1, "updatedAt": 1,
            });
            serde_json::from_value(connection).ok()
        };
        match dispatcher::claim(pool, WORKSPACE_ID, session_id, connection).await {
            Ok(dispatcher::Kick::Started { run, .. }) => run,
            other => panic!("the task did not start: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_message_to_a_working_task_waits_for_its_run() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            state: fixture.state.clone(),
            host: host.clone(),
        };
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session_id = assign_task(&pool, "task-1").await;
        let run = open_cycle(&pool, &session_id).await;
        let message = |task_id: &str, text: &str| {
            let request = json!({
                "workspaceId": WORKSPACE_ID, "taskId": task_id, "message": text,
            });
            send(&core, "workspace_send_task_message", request)
        };

        let sent = message("task-1", "also the tests").await.unwrap();
        assert_eq!(sent["queued"], true);
        assert_eq!(sent["run"]["id"], json!(run.id));
        assert_eq!(sent["task"]["id"], "task-1");
        assert_eq!(sent["message"]["origin"], json!({ "kind": "user" }));
        assert_eq!(sent["message"]["content"][0]["text"], "also the tests");
        let [event] = &host.conversation()[..] else {
            panic!("one event: {:?}", host.conversation());
        };
        assert_eq!(event["sessionId"], json!(session_id));
        assert_eq!(event["event"]["type"], "message_created");
        assert_eq!(
            event["event"]["payload"]["message"]["id"],
            sent["message"]["id"]
        );

        assert_eq!(
            message("task-1", " ").await,
            Err(json!("invalid_input: message is required."))
        );
        assert_eq!(
            message("gone", "hello").await,
            Err(json!("not_found: workspace task gone does not exist."))
        );
        assert_eq!(host.conversation().len(), 1);
    }

    #[tokio::test]
    async fn stopping_a_task_or_its_run_stops_the_task() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            state: fixture.state.clone(),
            host: host.clone(),
        };
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        assign_task(&pool, "waiting").await;
        let working = assign_task(&pool, "working").await;
        open_cycle(&pool, &working).await;
        let stopped_by_run = assign_task(&pool, "stopped-by-run").await;
        let run = open_cycle(&pool, &stopped_by_run).await;
        let stop = |task_id: &str| {
            let request = json!({ "workspaceId": WORKSPACE_ID, "taskId": task_id });
            send(&core, "workspace_stop_task", request)
        };

        let waiting = stop("waiting").await.unwrap();
        assert_eq!(waiting["status"], "stopped", "it had no run to wind down");
        let working = stop("working").await.unwrap();
        assert_eq!(working["status"], "stopping");
        let params = json!({ "workspaceId": WORKSPACE_ID, "runId": run.id });
        let stopped = call(&core, "assistant_cancel_run", params).await.unwrap();
        assert_eq!(stopped["id"], json!(run.id));

        let updates: Vec<_> = host
            .conversation()
            .into_iter()
            .map(|envelope| envelope["event"].clone())
            .collect();
        let [first, second, third] = &updates[..] else {
            panic!("one update for each task: {updates:?}");
        };
        for (update, task) in [(first, &waiting), (second, &working)] {
            assert_eq!(update["type"], "task_updated");
            assert_eq!(update["payload"]["task"], *task);
        }
        assert_eq!(third["payload"]["task"]["id"], "stopped-by-run");
        assert_eq!(third["payload"]["task"]["status"], "stopping");

        assert_eq!(stop("waiting").await, Ok(waiting), "it already ended");
        assert_eq!(
            stop("gone").await,
            Err(json!("not_found: workspace task gone does not exist."))
        );
        assert_eq!(host.conversation().len(), 3);
    }

    /// The window can ask before it knows a workspace: `/settings` typed on
    /// the index page sends `default`.
    #[tokio::test]
    async fn without_a_workspace_id_the_most_recently_changed_one_opens() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        fixture
            .state
            .update_workspace_config(OTHER_WORKSPACE_ID, |config| {
                config.updated_at += 1;
                Ok(())
            })
            .unwrap();
        let opened = async |id: Option<Value>| {
            let mut params = json!({ "options": { "includeFiles": false } });
            if let Some(id) = id {
                params["workspaceId"] = id;
            }
            let session = call(&core, "workspace_get_or_create_session", params.clone())
                .await
                .unwrap();
            let details = call(&core, "workspace_get_details", params).await.unwrap();
            assert_eq!(details["session"]["id"], session["session"]["id"]);
            details["workspaceId"].clone()
        };

        assert_eq!(opened(Some(json!(WORKSPACE_ID))).await, WORKSPACE_ID);
        for id in [
            None,
            Some(Value::Null),
            Some(json!("")),
            Some(json!("default")),
        ] {
            assert_eq!(opened(id.clone()).await, OTHER_WORKSPACE_ID, "{id:?}");
        }

        let unknown = json!({ "workspaceId": "gone", "options": { "includeFiles": false } });
        for method in ["workspace_get_details", "workspace_get_or_create_session"] {
            assert_eq!(
                call(&core, method, unknown.clone()).await,
                Err(json!("Workspace not found: gone"))
            );
        }
    }

    #[tokio::test]
    async fn opening_a_workspace_reuses_its_conversation_and_names_its_connection() {
        let workspace = DetailsWorkspace::new().await;
        let connection = json!({
            "id": "conn", "name": "Local", "protocolId": "openai", "providerId": "openai",
            "authMode": "developer_api_key", "secretRef": "unused", "modelId": "model",
            "enabled": true, "createdAt": 1, "updatedAt": 1,
        });
        workspace
            .state
            .config_manager
            .lock()
            .unwrap()
            .add_provider_connection(serde_json::from_value(connection).unwrap())
            .unwrap();
        let core = Core {
            state: workspace.state.clone(),
            host: TestHost::without_user(),
        };
        let open = || {
            let params = json!({ "workspaceId": DETAILS_WORKSPACE_ID });
            call(&core, "workspace_get_or_create_session", params)
        };
        let details = |options: Value| {
            let params = json!({ "workspaceId": DETAILS_WORKSPACE_ID, "options": options });
            call(&core, "workspace_get_details", params)
        };

        let opened = open().await.unwrap();
        assert_eq!(opened["providerConnectionId"], "conn");
        assert_eq!(open().await, Ok(opened.clone()));

        let with_files = details(json!({ "includeFiles": true })).await.unwrap();
        assert_eq!(with_files["session"], opened["session"]);
        assert_eq!(with_files["providerConnectionNames"], json!(["Local"]));
        assert_ne!(with_files["artifactCount"], 0);
        let header = details(json!({ "includeFiles": false })).await.unwrap();
        assert_eq!(header["artifactCount"], 0);
        assert!(details(json!({})).await.is_err(), "the flag has no default");
    }

    #[tokio::test]
    async fn model_and_mcp_picks_change_the_main_and_fail_without_one() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let pick_mcp = || {
            let request = json!({
                "workspaceId": WORKSPACE_ID,
                "mcpServerIds": ["a", "b"],
                "disabledMcpServerIds": ["b"],
            });
            send(&core, "workspace_update_session_mcp", request)
        };
        let pick_provider = || {
            let params = json!({ "workspaceId": WORKSPACE_ID, "providerConnectionId": "conn-b" });
            call(&core, "workspace_set_provider", params)
        };

        assert_eq!(pick_mcp().await, Ok(Value::Null));
        assert_eq!(pick_provider().await, Ok(Value::Null));
        let main = fixture.config().main_agent.unwrap();
        let refs = &main.selected_mcp_servers;
        assert_eq!(workspace_config::enabled_mcp_ids(refs), ["a"]);
        assert_eq!(workspace_config::disabled_mcp_ids(refs), ["b"]);
        assert_eq!(main.provider_connection_ids, ["conn-b"]);

        fixture
            .state
            .update_workspace_config(WORKSPACE_ID, |config| {
                config.main_agent = None;
                Ok(())
            })
            .unwrap();
        assert_eq!(pick_mcp().await, Err(json!(NO_MAIN_AGENT)));
        assert_eq!(pick_provider().await, Err(json!(NO_MAIN_AGENT)));
    }

    #[tokio::test]
    async fn the_window_creates_a_workspace_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        for (title, expected) in [(json!("Notes"), "Notes"), (Value::Null, "New Workspace")] {
            let id = call(&core, "workspace_create", json!({ "title": title }))
                .await
                .unwrap();
            let id = id.as_str().unwrap();
            let root = fixture.root.parent().unwrap().join(id);
            assert_eq!(fixture.state.workspace_root(id), Some(root.clone()));
            assert_eq!(workspace_config::load(&root).unwrap().title, expected);
            assert!(workspace_config::data_path(&root).exists());
        }
    }

    /// `/fork` typed on the index page sends `default`, which forks the most
    /// recently changed workspace.
    #[tokio::test]
    async fn the_window_forks_a_workspace_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        write_file(&fixture.root.join("notes.md"), "from W");
        write_file(&fixture.other_root.join("notes.md"), "from Recent");
        fixture
            .state
            .update_workspace_config(OTHER_WORKSPACE_ID, |config| {
                config.title = "Recent".to_string();
                // Later than the forks this test makes.
                config.updated_at = now_millis() + 60_000;
                Ok(())
            })
            .unwrap();
        let fork = |id: &str, prompt: Value, title: Value| {
            let request = json!({ "workspaceId": id, "prompt": prompt, "title": title });
            send(&core, "workspace_fork", request)
        };

        for (id, title, expected, notes) in [
            (WORKSPACE_ID, json!(" Plan B "), "Plan B", "from W"),
            (WORKSPACE_ID, Value::Null, "W (Fork)", "from W"),
            ("default", Value::Null, "Recent (Fork)", "from Recent"),
            ("", Value::Null, "Recent (Fork)", "from Recent"),
        ] {
            let new_id = fork(id, json!("Try it"), title).await.unwrap();
            let root = fixture.state.workspace_root(new_id.as_str().unwrap());
            let root = root.expect("the fork is open");
            assert_eq!(workspace_config::load(&root).unwrap().title, expected);
            assert_eq!(read(&root, "notes.md"), notes);
            let marker = read(&root, ".clai/memory/fork.md");
            assert!(marker.ends_with("## Fork Prompt\n\nTry it\n"), "{marker}");
        }

        assert_eq!(
            fork("gone", Value::Null, Value::Null).await,
            Err(json!("Workspace not found: gone"))
        );
        *fixture.state.workspace_index.write().unwrap() = WorkspaceIndex::default();
        assert_eq!(
            fork("default", Value::Null, Value::Null).await,
            Err(json!("No workspace is available."))
        );
    }

    #[tokio::test]
    async fn the_window_controls_a_schedule_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let set = |kind: Value| {
            let params = json!({ "workspaceId": WORKSPACE_ID, "kind": kind });
            call(&core, "workspace_set_schedule", params)
        };
        let pause = |paused: bool| {
            let params = json!({ "workspaceId": WORKSPACE_ID, "paused": paused });
            call(&core, "workspace_set_schedule_paused", params)
        };
        let run_now = || {
            let params = json!({ "workspaceId": WORKSPACE_ID });
            call(&core, "workspace_run_now", params)
        };
        // Whether the scheduler would run the main agent on its schedule, and
        // whether it was asked to run it now. `None` when it is not scheduled.
        let scheduled = || async {
            let scheduler = core.state.scheduler.lock().await;
            let instance = scheduler.all_instances().next();
            instance.map(|instance| (instance.enabled, instance.manual_run_pending))
        };

        assert_eq!(pause(true).await, Err(json!("Workspace is not periodic.")));
        assert_eq!(
            run_now().await,
            Err(json!("Agent is currently running or is not scheduled."))
        );

        let interval = json!({ "type": "interval", "intervalMinutes": 5 });
        assert_eq!(set(interval).await, Ok(Value::Null));
        assert!(fixture.config().schedule.enabled);
        assert_eq!(scheduled().await, Some((true, false)));

        let nowhere = json!({ "type": "cron", "expression": "0 9 * * *", "timezone": "Nowhere" });
        assert_eq!(
            set(nowhere).await,
            Err(json!("Unknown IANA timezone: `Nowhere`"))
        );
        let kept = fixture.config().schedule.kind;
        assert!(matches!(
            kept,
            workspace_config::ScheduleKind::Interval {
                interval_minutes: 5
            }
        ));

        assert_eq!(pause(true).await, Ok(Value::Null));
        assert!(fixture.config().schedule.paused);
        assert_eq!(scheduled().await, Some((false, false)));
        // A paused schedule can still be run by hand.
        assert_eq!(run_now().await, Ok(Value::Null));
        assert_eq!(scheduled().await, Some((false, true)));
        assert_eq!(pause(false).await, Ok(Value::Null));
        assert!(!fixture.config().schedule.paused);
        // Resuming keeps the run that was asked for.
        assert_eq!(scheduled().await, Some((true, true)));

        assert_eq!(set(Value::Null).await, Ok(Value::Null));
        assert!(!fixture.config().schedule.enabled);
        assert_eq!(scheduled().await, None);

        fixture
            .state
            .update_workspace_config(WORKSPACE_ID, |config| {
                config.main_agent.as_mut().unwrap().enabled = false;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            run_now().await,
            Err(json!("Manager agent is disabled. Enable it first."))
        );
    }

    #[tokio::test]
    async fn opening_a_workspace_marks_only_that_one_as_read() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        for id in [WORKSPACE_ID, OTHER_WORKSPACE_ID] {
            fixture
                .state
                .update_workspace_config(id, |config| {
                    config.last_run_completed_at = 2_000;
                    Ok(())
                })
                .unwrap();
        }
        let ask = |method: &'static str, id: &str| {
            let params = json!({ "workspaceId": id });
            call(&core, method, params)
        };

        assert_eq!(
            ask("workspace_is_unread", WORKSPACE_ID).await,
            Ok(json!(true))
        );
        assert_eq!(
            ask("workspace_mark_opened", WORKSPACE_ID).await,
            Ok(Value::Null)
        );
        assert_eq!(
            ask("workspace_is_unread", WORKSPACE_ID).await,
            Ok(json!(false))
        );
        assert_eq!(
            ask("workspace_is_unread", OTHER_WORKSPACE_ID).await,
            Ok(json!(true))
        );
        for method in ["workspace_is_unread", "workspace_mark_opened"] {
            assert_eq!(
                ask(method, "gone").await,
                Err(json!("Workspace not found: gone")),
                "{method}"
            );
        }
    }

    /// On Linux a star also adds the workspace to the user's app menu. This
    /// workspace's id cannot name a menu entry, so the test leaves the real
    /// menu alone.
    #[tokio::test]
    async fn the_window_stars_a_workspace_by_method_name() {
        let fixture = Fixture::new();
        let core = core(&fixture);
        let root = fixture._temp.path().join("starred");
        let config = WorkspaceConfig::new("starred".into(), "S".into(), 1_000, MAIN_ID.into());
        workspace_config::save(&root, &config).unwrap();
        fixture
            .state
            .workspace_index
            .write()
            .unwrap()
            .insert_config(root.clone(), &config);

        for starred in [true, false] {
            let params = json!({ "workspaceId": "starred", "starred": starred });
            call(&core, "workspace_set_starred", params).await.unwrap();
            let saved = workspace_config::load(&root).unwrap();
            assert_eq!(saved.starred_at > 0, starred);
        }
    }

    #[test]
    fn read_file_request_defaults_complete_html_to_false() {
        let request: WorkspaceReadFileRequest =
            serde_json::from_value(serde_json::json!({ "workspaceId": "ws", "path": "a.html" }))
                .unwrap();
        assert!(!request.complete_html);
        let request: WorkspaceReadFileRequest = serde_json::from_value(
            serde_json::json!({ "workspaceId": "ws", "path": "a.html", "completeHtml": true }),
        )
        .unwrap();
        assert!(request.complete_html);
    }

    #[test]
    fn bounded_read_stops_one_byte_past_the_limit() {
        let workspace = tempfile::tempdir().unwrap();
        let limit = 1_000;
        for (len, exceeded) in [
            (0, false),
            (limit - 1, false),
            (limit, false),
            (limit + 1, true),
        ] {
            write_bytes(workspace.path(), "f.bin", &vec![b'x'; len]);
            let read = read_file_bounded(&workspace.path().join("f.bin"), limit).unwrap();
            assert_eq!(read.bytes.len(), len.min(limit), "len {len}");
            assert_eq!(read.exceeded, exceeded, "len {len}");
        }

        // A file far over the limit is never loaded whole: the buffer never
        // grew past the one byte that proves the file exceeds the limit.
        write_bytes(workspace.path(), "f.bin", &vec![b'x'; 50 * limit]);
        let read = read_file_bounded(&workspace.path().join("f.bin"), limit).unwrap();
        assert!(read.exceeded);
        assert_eq!(read.bytes.len(), limit);
        assert!(
            read.bytes.capacity() <= limit + 1,
            "{}",
            read.bytes.capacity()
        );

        let error = read_file_bounded(&workspace.path().join("missing"), limit)
            .err()
            .unwrap();
        assert!(error.starts_with("Failed to read "), "{error}");
    }

    #[test]
    fn read_file_default_keeps_the_200_kb_prefix_for_every_viewer() {
        let workspace = tempfile::tempdir().unwrap();
        for path in [
            "page.html",
            "notes.md",
            "data.json",
            "chart.vl.json",
            "log.txt",
        ] {
            write_bytes(
                workspace.path(),
                path,
                &vec![b'a'; MAX_FILE_CONTENT_BYTES + 1],
            );
            let file = read_workspace_text(workspace.path(), read_request(path, false)).unwrap();
            assert_eq!(file.content.len(), MAX_FILE_CONTENT_BYTES, "{path}");
            assert_eq!(file.path, path);
            assert_eq!(file.viewer, viewer_for_path(Path::new(path)));
        }
        write_bytes(
            workspace.path(),
            "exact.txt",
            &vec![b'a'; MAX_FILE_CONTENT_BYTES],
        );
        let file = read_workspace_text(workspace.path(), read_request("exact.txt", false)).unwrap();
        assert_eq!(file.content.len(), MAX_FILE_CONTENT_BYTES);
    }

    #[test]
    fn complete_html_returns_utf8_that_crosses_the_200_kb_prefix() {
        let workspace = tempfile::tempdir().unwrap();
        // "é" occupies bytes 199_999..200_001 and "€" sits past the prefix.
        let mut page = "a".repeat(MAX_FILE_CONTENT_BYTES - 1);
        page.push_str("é<p>€ fin</p></html>");
        write_bytes(workspace.path(), "page.html", page.as_bytes());

        let file = read_workspace_text(workspace.path(), read_request("page.html", true)).unwrap();
        assert_eq!(file.content, page);
        assert_eq!(file.viewer, "html");

        // The plain read is unchanged: its prefix ends inside "é", which it
        // still reports as non-UTF-8.
        let error =
            read_workspace_text(workspace.path(), read_request("page.html", false)).unwrap_err();
        assert!(error.ends_with("does not contain UTF-8 text"), "{error}");
    }

    #[test]
    fn complete_html_is_bounded_by_the_preview_ceiling() {
        let workspace = tempfile::tempdir().unwrap();
        let mut page = vec![b'a'; MAX_PREVIEW_ASSET_BYTES];
        write_bytes(workspace.path(), "max.HTM", &page);
        let file = read_workspace_text(workspace.path(), read_request("max.HTM", true)).unwrap();
        assert_eq!(file.content.len(), MAX_PREVIEW_ASSET_BYTES);

        page.push(b'a');
        write_bytes(workspace.path(), "over.html", &page);
        let error =
            read_workspace_text(workspace.path(), read_request("over.html", true)).unwrap_err();
        assert!(
            error.ends_with(
                "over.html is too large to preview completely (more than 10000000 bytes)"
            ),
            "{error}"
        );
    }

    #[test]
    fn complete_html_reads_other_files_like_the_default() {
        let workspace = tempfile::tempdir().unwrap();
        let mut long = vec![b'a'; MAX_FILE_CONTENT_BYTES + 1];
        for path in ["notes.txt", "notes.md", "data.json", "chart.vl.json"] {
            write_bytes(workspace.path(), path, &long);
            let file = read_workspace_text(workspace.path(), read_request(path, true)).unwrap();
            assert_eq!(file.content.len(), MAX_FILE_CONTENT_BYTES, "{path}");
            assert_eq!(file.viewer, viewer_for_path(Path::new(path)));
        }
        write_bytes(workspace.path(), "short.txt", b"plain");
        let file = read_workspace_text(workspace.path(), read_request("short.txt", true)).unwrap();
        assert_eq!(file.content, "plain");

        // The default's errors too: a character split at the prefix end.
        long.truncate(MAX_FILE_CONTENT_BYTES - 1);
        long.extend_from_slice("é tail".as_bytes());
        write_bytes(workspace.path(), "split.txt", &long);
        let error =
            read_workspace_text(workspace.path(), read_request("split.txt", true)).unwrap_err();
        assert!(
            error.ends_with("split.txt does not contain UTF-8 text"),
            "{error}"
        );
    }

    #[test]
    fn complete_html_keeps_read_errors() {
        let workspace = tempfile::tempdir().unwrap();

        write_bytes(workspace.path(), "bad.html", b"<p>\xff</p>");
        let error =
            read_workspace_text(workspace.path(), read_request("bad.html", true)).unwrap_err();
        assert!(
            error.ends_with("bad.html does not contain UTF-8 text"),
            "{error}"
        );

        for path in ["missing.html", "../outside.html", "/etc/hostname"] {
            for complete_html in [false, true] {
                let error =
                    read_workspace_text(workspace.path(), read_request(path, complete_html))
                        .unwrap_err();
                assert_eq!(error, format!("File not found: {path}"));
            }
        }
    }

    #[test]
    fn previews_as_html_follows_the_panel_precedence() {
        for (requested, viewer, expected) in [
            ("page.html", "html", true),
            ("page.HTM", "text", true),
            (".html", "text", true),
            ("dir/.htm", "text", true),
            ("page.txt", "html", true),
            ("page.txt", "text", false),
            ("page.html", "markdown", false),
            ("page.html", "vega-lite", false),
            ("page.MD", "html", false),
            (".markdown", "html", false),
            ("chart.VL.JSON", "html", false),
            ("chart.vl.json?v=1.html", "html", false),
            ("chart.vl.json#top.html", "text", false),
            ("x.vl.json?x\npage.html", "text", true),
            ("x?x\nchart.vl.json?view.html", "text", false),
            ("x.vl.json#x\rpage.html", "text", true),
            ("x.vl.json?x\u{2028}page.html", "text", true),
            ("x.vl.json?x\u{2029}page.html", "text", true),
            ("x#x\u{2028}chart.VL.JSON#view.html", "text", false),
            ("page.json", "html", true),
        ] {
            assert_eq!(
                previews_as_html(requested, viewer),
                expected,
                "{requested} as {viewer}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn complete_html_follows_the_panel_through_symlink_aliases() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let page = format!("{}<p>ü</p>", "a".repeat(MAX_FILE_CONTENT_BYTES));
        for target in [
            "page.txt",
            "page.html",
            "notes.md",
            "chart.vl.json",
            ".md",
            ".html",
        ] {
            write_bytes(workspace.path(), &format!("real/{target}"), page.as_bytes());
        }

        // (requested, target, resolved viewer, read whole with completeHtml)
        for (path, target, viewer, whole) in [
            ("link.html", "page.txt", "text", true),
            ("link.txt", "page.html", "html", true),
            ("link.htm", ".md", "text", true),
            ("real/.html", "", "text", true),
            ("link.md", "page.txt", "text", false),
            ("link-md.html", "notes.md", "markdown", false),
            ("link.md", "page.html", "html", false),
            ("link-vl.html", "chart.vl.json", "vega-lite", false),
            ("Link.VL.JSON", "page.html", "html", false),
            (".md", "page.html", "html", false),
            (".markdown", ".html", "text", false),
            ("x.vl.json?x\npage.html", "page.txt", "text", true),
            ("x?x\nchart.vl.json?view.html", "page.txt", "text", false),
        ] {
            if !target.is_empty() {
                let link = workspace.path().join(path);
                let _ = fs::remove_file(&link);
                symlink(workspace.path().join("real").join(target), &link).unwrap();
            }
            let file = read_workspace_text(workspace.path(), read_request(path, true)).unwrap();
            let expected_len = if whole {
                page.len()
            } else {
                MAX_FILE_CONTENT_BYTES
            };
            assert_eq!(file.content.len(), expected_len, "{path} -> {target}");
            assert_eq!(file.viewer, viewer, "{path} -> {target}");
            assert_eq!(file.path, path);

            let file = read_workspace_text(workspace.path(), read_request(path, false)).unwrap();
            assert_eq!(file.content.len(), MAX_FILE_CONTENT_BYTES, "{path}");
        }

        let outside = tempfile::tempdir().unwrap();
        write_bytes(outside.path(), "secret.html", b"classified");
        symlink(
            outside.path().join("secret.html"),
            workspace.path().join("escape.html"),
        )
        .unwrap();
        let error =
            read_workspace_text(workspace.path(), read_request("escape.html", true)).unwrap_err();
        assert_eq!(error, "File not found: escape.html");
    }

    #[test]
    fn read_bytes_is_bounded_by_the_preview_ceiling() {
        use base64::Engine as _;

        let workspace = tempfile::tempdir().unwrap();
        let mut bytes = vec![7u8; MAX_PREVIEW_ASSET_BYTES];
        write_bytes(workspace.path(), "assets/max.png", &bytes);
        let file =
            read_workspace_bytes(workspace.path(), read_request("assets/max.png", false)).unwrap();
        assert_eq!(file.path, "assets/max.png");
        assert_eq!(file.mime, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(file.base64)
            .unwrap();
        assert_eq!(decoded, bytes);

        bytes.push(7);
        write_bytes(workspace.path(), "assets/over.mp4", &bytes);
        let error = read_workspace_bytes(workspace.path(), read_request("assets/over.mp4", false))
            .unwrap_err();
        assert!(
            error.ends_with("over.mp4 is too large to inline (more than 10000000 bytes)"),
            "{error}"
        );

        let error =
            read_workspace_bytes(workspace.path(), read_request("../x.png", false)).unwrap_err();
        assert!(error.contains("is outside the workspace root"), "{error}");
        let error =
            read_workspace_bytes(workspace.path(), read_request("assets", false)).unwrap_err();
        assert!(error.starts_with("Not a file: "), "{error}");
    }

    // ---------------------------------------------------------------------
    // artifact_tree_stats
    // ---------------------------------------------------------------------

    fn write_file(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn artifact_tree_stats_counts_files_recursively_and_skips_skiplist_dirs() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("nested/b.txt"), "b");
        write_file(&root.join("nested/deeper/c.txt"), "c");
        write_file(&root.join(".clai/data.sqlite"), "x");
        write_file(&root.join("node_modules/pkg/index.js"), "x");
        write_file(&root.join("target/debug/bin"), "x");
        write_file(&root.join(".git/HEAD"), "x");

        // Count only. The mtime half of the skip-list rule needs pinned
        // timestamps to be worth asserting, which is unix-only here — see
        // `artifact_tree_stats_ignores_mtimes_inside_skipped_dirs`.
        assert_eq!(
            artifact_tree_stats(root).file_count,
            3,
            "only the three real artifacts should count"
        );
    }

    fn listed_names(root: &Path, dir: &Path) -> Vec<String> {
        list_dir_entries(root, dir)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    fn searched_paths(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        search_artifact_files(root, root, "", &mut found);
        let mut paths: Vec<PathBuf> = found.into_iter().map(|e| PathBuf::from(e.path)).collect();
        paths.sort();
        paths
    }

    /// The empty provider CLI configuration directories the sandbox creates
    /// at the workspace root are CLAI's, not artifacts, so the listing hides
    /// them. Once one holds anything it shows again, its files in the search
    /// and the header count too, and a project's own `.claude/` deeper down
    /// always shows.
    #[test]
    fn empty_cli_project_config_dirs_are_hidden_at_the_workspace_root_only() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        crate::assistant::sandbox::filesystem::ensure_cli_project_config_dirs(root);
        write_file(&root.join("notes/a.md"), "a");
        write_file(&root.join("repo/.claude/skill.md"), "s");
        write_file(&root.join("repo/.codex/config.toml"), "c");
        // Empty, like the root's, so only its depth keeps it visible.
        fs::create_dir(root.join("repo/.opencode")).unwrap();

        assert_eq!(listed_names(root, root), ["notes", "repo"]);
        assert_eq!(
            listed_names(root, &root.join("repo")),
            [".claude", ".codex", ".opencode"]
        );
        let mut expected = vec![
            Path::new("notes").join("a.md"),
            Path::new("repo").join(".claude").join("skill.md"),
            Path::new("repo").join(".codex").join("config.toml"),
        ];
        assert_eq!(searched_paths(root), expected);
        assert_eq!(artifact_tree_stats(root).file_count, 3);

        write_file(&root.join(".claude/settings.local.json"), "x");
        assert_eq!(listed_names(root, root), [".claude", "notes", "repo"]);
        expected.insert(0, Path::new(".claude").join("settings.local.json"));
        assert_eq!(searched_paths(root), expected);
        assert_eq!(artifact_tree_stats(root).file_count, 4);
    }

    /// Hiding needs proof the directory is empty: one that cannot be read
    /// stays visible.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_cli_project_config_dir_stays_visible() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let dir = root.join(".codex");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&dir).is_ok();
        let hidden = is_hidden_artifact_dir(root, &dir);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            eprintln!("skipped: permissions do not restrict this user");
            return;
        }
        assert!(!hidden);
    }

    // A symlink is not an entry the artifacts panel can surface:
    // `workspace_list_dir` classifies with `DirEntry::file_type`, so it emits
    // neither a "file" nor a "directory" row for one. The header counter has
    // to agree, or it reports files the panel cannot show.
    #[cfg(unix)]
    #[test]
    fn artifact_tree_stats_does_not_count_symlinked_files() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("real.txt"), "real");
        std::os::unix::fs::symlink(root.join("real.txt"), root.join("link.txt")).unwrap();

        assert_eq!(artifact_tree_stats(root).file_count, 1);
    }

    // Regression: classifying with `Path::is_dir` resolved symlinks, so a link
    // pointing at one of its own ancestors was walked in a circle until the
    // kernel's symlink-resolution limit rejected the path (~40 hops). The walk
    // terminated, but it reported ~41x the real file count and re-walked the
    // whole subtree on every 5s workspace poll.
    #[cfg(unix)]
    #[test]
    fn artifact_tree_stats_does_not_follow_symlink_loops() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("real/a.txt"), "a");
        write_file(&root.join("real/sub/b.txt"), "b");
        std::os::unix::fs::symlink(root.join("real"), root.join("real/loop")).unwrap();

        assert_eq!(
            artifact_tree_stats(root).file_count,
            2,
            "the ancestor symlink must not be descended into"
        );
    }

    // A symlinked directory is skipped whole: not descended into, and not
    // counted as a directory either. Same rule as the loop case, stated
    // without the loop so a future change can't "fix" only the cyclic form.
    #[cfg(unix)]
    #[test]
    fn artifact_tree_stats_does_not_follow_symlinked_directories() {
        let outside = tempfile::tempdir().unwrap();
        write_file(&outside.path().join("b.txt"), "b");
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("real/a.txt"), "a");
        std::os::unix::fs::symlink(outside.path(), root.join("real/link")).unwrap();

        assert_eq!(
            artifact_tree_stats(root).file_count,
            1,
            "a symlinked directory must not pull outside files into the count"
        );
    }

    /// Sets `path`'s mtime to a fixed epoch-ms so mtime assertions do not
    /// depend on wall-clock granularity or on a sleep.
    ///
    /// Unix-only, and so are its callers. The helper must work on
    /// directories (this walk folds a directory's own mtime into its result),
    /// and a read-only handle is enough for `futimens`. Windows would need
    /// both `FILE_FLAG_BACKUP_SEMANTICS` — `CreateFileW` otherwise refuses to
    /// open a directory — and `FILE_WRITE_ATTRIBUTES` access for
    /// `SetFileTime`. The behaviour under test is platform-independent and
    /// the Linux job covers it, so rather than carry a Windows code path that
    /// cannot be exercised here, the mtime tests are gated.
    #[cfg(unix)]
    fn set_mtime_ms(path: &Path, epoch_ms: u64) {
        let file = fs::File::open(path).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_millis(epoch_ms);
        file.set_times(fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    // The counter's doc comment promises a skip-listed tree contributes
    // nothing "not even the dir's own mtime", because `.git` churns on every
    // command and must not read as an artifact change. The count assertion
    // alone cannot catch a regression on the mtime half, so pin both: the
    // skip-listed file is deliberately the newest thing on disk.
    #[cfg(unix)]
    #[test]
    fn artifact_tree_stats_ignores_mtimes_inside_skipped_dirs() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join(".git/HEAD"), "ref");
        set_mtime_ms(&root.join(".git/HEAD"), 2_000_000_000_000);
        set_mtime_ms(&root.join("a.txt"), 1_000_000_000_000);
        // Pinned last: creating `.git` bumped the root directory's mtime, and
        // `artifact_tree_stats` folds that in.
        set_mtime_ms(root, 500_000_000_000);

        let stats = artifact_tree_stats(root);
        assert_eq!(stats.file_count, 1);
        assert_eq!(
            stats.latest_modified_at, 1_000_000_000_000,
            "churn inside a skip-listed tree must not move the artifact mtime"
        );
    }

    // A file's mtime reaches the top of a nested walk, so an in-place edit
    // deep in the tree still marks the workspace as changed. The pinned value
    // is far in the future on purpose: the walk also folds in directory
    // mtimes, which are "now" for a freshly built fixture.
    #[cfg(unix)]
    #[test]
    fn artifact_tree_stats_reports_newest_mtime_from_a_nested_file() {
        const FUTURE_MS: u64 = 4_000_000_000_000; // year 2096
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("nested/deeper/b.txt"), "b");
        set_mtime_ms(&root.join("nested/deeper/b.txt"), FUTURE_MS);

        assert_eq!(
            artifact_tree_stats(root).latest_modified_at,
            FUTURE_MS as i64
        );
    }

    // A rename directly inside the walked directory changes neither the file
    // count nor any file's mtime — only the containing directory's. Folding
    // `dir`'s own mtime is the only thing that makes the artifacts panel
    // notice an agent renaming a root-level file.
    #[cfg(unix)]
    #[test]
    fn artifact_tree_stats_reflects_a_rename_in_the_walked_directory() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        set_mtime_ms(&root.join("a.txt"), 1_000_000_000_000);
        set_mtime_ms(root, 1_000_000_000_000);
        let before = artifact_tree_stats(root);

        // `rename` preserves the file's own mtime and bumps only the
        // directory's, which is precisely the case the fold exists for.
        fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
        let after = artifact_tree_stats(root);

        assert_eq!(
            after.file_count, before.file_count,
            "a rename does not change the count"
        );
        assert!(
            after.latest_modified_at > before.latest_modified_at,
            "a rename must still move the mtime signal (before={}, after={})",
            before.latest_modified_at,
            after.latest_modified_at
        );
    }

    // The budget is what bounds the poll on 500k-entry workspaces, so it has
    // to hold across the *whole* recursion — a per-directory budget would let
    // a wide tree blow straight through it.
    #[test]
    fn artifact_walk_stops_at_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for i in 0..20 {
            write_file(&root.join(format!("f{i}.txt")), "x");
        }

        let stats = artifact_tree_stats_to_budget(root, 5);
        assert_eq!(stats.file_count, 5);
        assert!(stats.capped, "a truncated walk must report itself capped");
    }

    #[test]
    fn artifact_walk_budget_is_shared_across_nested_directories() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        // Three files per level over four levels: any per-directory budget
        // would walk more entries than the global one allows.
        let mut dir = root.to_path_buf();
        for depth in 0..4 {
            for i in 0..3 {
                write_file(&dir.join(format!("d{depth}f{i}.txt")), "x");
            }
            dir = dir.join(format!("level{depth}"));
        }

        // The root holds only three files, so a fourth would have to come from
        // a deeper level — which costs a directory charge first, leaving at
        // most three files inside a budget of four however `read_dir` orders
        // them.
        let stats = artifact_tree_stats_to_budget(root, 4);
        assert!(
            stats.file_count <= 3,
            "the budget must bound the whole recursion, got {}",
            stats.file_count
        );
        assert!(stats.capped);
    }

    // Regression: the budget used to be charged for files only, so directories
    // were free and a file-sparse tree was walked to exhaustion however large
    // it was — exactly the 5s-poll cost the ceiling exists to bound.
    //
    // One directory per level, deeper than the budget allows, with the only
    // file at the bottom: a file-only budget descends the whole chain and
    // reports that file as an exact count. A single chain also keeps the
    // assertion independent of `read_dir` order.
    #[test]
    fn artifact_walk_budget_bounds_directory_recursion() {
        const BUDGET: i64 = 4;
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut dir = root.to_path_buf();
        for depth in 0..(BUDGET + 4) {
            dir = dir.join(format!("level{depth}"));
        }
        write_file(&dir.join("deep.txt"), "x");

        let stats = artifact_tree_stats_to_budget(root, BUDGET);
        assert_eq!(
            stats.file_count, 0,
            "the walk must run out of budget before reaching the bottom"
        );
        assert!(
            stats.capped,
            "directories must spend the budget, or a dir-heavy tree is unbounded"
        );
    }

    // The budget is spent, so the walk cannot know whether anything follows —
    // `capped` is true even though this tree happens to end on the last
    // charged entry. Reporting "N+" for exactly N is honest; reporting an
    // exact figure for a walk that stopped early would not be.
    #[test]
    fn artifact_walk_at_exactly_the_budget_reports_capped() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("b.txt"), "b");

        let stats = artifact_tree_stats_to_budget(root, 2);
        assert_eq!(stats.file_count, 2, "both files are still counted");
        assert!(stats.capped);
    }

    // Mirrors `count_direct_children_with_a_non_positive_cap_is_zero`:
    // a non-positive budget must walk nothing rather than underflow into a
    // full traversal.
    #[test]
    fn artifact_walk_with_a_non_positive_budget_walks_nothing() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("nested/b.txt"), "b");

        for budget in [0, -1] {
            let stats = artifact_tree_stats_to_budget(root, budget);
            assert_eq!(stats.file_count, 0, "budget {budget}");
            assert!(stats.capped, "budget {budget}");
        }
    }

    // A truncated walk still reports an mtime: the artifacts panel keys its
    // refresh on it, so returning `0` for a large workspace would freeze the
    // tree until the count changed.
    #[cfg(unix)]
    #[test]
    fn artifact_walk_reports_an_mtime_when_truncated() {
        const FUTURE_MS: u64 = 4_000_000_000_000; // year 2096
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        set_mtime_ms(&root.join("a.txt"), FUTURE_MS);

        let stats = artifact_tree_stats_to_budget(root, 1);
        assert!(stats.capped);
        assert_eq!(
            stats.latest_modified_at, FUTURE_MS as i64,
            "the entries that were walked must still contribute their mtime"
        );
    }

    // The same tree, walked with room to spare, still reaches the bottom —
    // charging directories must not make a normal deep tree unreachable.
    #[test]
    fn artifact_walk_reaches_deep_files_within_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let mut dir = root.to_path_buf();
        for depth in 0..8 {
            dir = dir.join(format!("level{depth}"));
        }
        write_file(&dir.join("deep.txt"), "x");

        let stats = artifact_tree_stats_to_budget(root, 25_000);
        assert_eq!(stats.file_count, 1);
        assert!(!stats.capped);
    }

    // The one thing the budget does not charge for. Mirrors
    // `count_direct_children_cap_is_not_consumed_by_skipped_dirs`: a budget of
    // one must still reach the single real file, however many skip-listed
    // trees `read_dir` yields first.
    #[test]
    fn artifact_walk_budget_is_not_consumed_by_skipped_dirs() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for skipped in [".git", "node_modules", "target", "dist", "build"] {
            write_file(&root.join(skipped).join("inside.txt"), "x");
        }
        write_file(&root.join("a.txt"), "a");

        assert_eq!(
            artifact_tree_stats_to_budget(root, 1).file_count,
            1,
            "skip-listed directories must not spend the budget"
        );
    }

    // A symlink is not counted, but reading it costs the same dirent as any
    // other entry, so it must still spend budget: otherwise a directory full
    // of symlinks is read to exhaustion for free.
    #[cfg(unix)]
    #[test]
    fn artifact_walk_budget_bounds_uncounted_entries() {
        // The link target lives outside the walked root, so the fixture holds
        // nothing countable and the assertions do not depend on `read_dir`
        // order.
        let outside = tempfile::tempdir().unwrap();
        write_file(&outside.path().join("real.txt"), "real");
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        const BUDGET: i64 = 4;
        for i in 0..(BUDGET + 4) {
            std::os::unix::fs::symlink(outside.path().join("real.txt"), root.join(format!("l{i}")))
                .unwrap();
        }

        let stats = artifact_tree_stats_to_budget(root, BUDGET);
        assert_eq!(stats.file_count, 0, "symlinks are still not counted");
        assert!(stats.capped, "but they are still charged");
    }

    // Below the budget the walk must be untouched — it is a ceiling, not a
    // change in what a normal-sized workspace reports.
    #[test]
    fn artifact_walk_is_exact_below_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("nested/b.txt"), "b");
        write_file(&root.join("nested/deeper/c.txt"), "c");

        let stats = artifact_tree_stats_to_budget(root, 25_000);
        assert_eq!(stats.file_count, 3);
        assert!(!stats.capped, "a complete walk is not a lower bound");
        assert_eq!(artifact_tree_stats(root).file_count, 3);
    }

    // The per-folder `childCount` counts the folder's own entries.
    #[test]
    fn count_direct_children_counts_only_the_top_level() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("b.txt"), "b");
        write_file(&root.join("nested/c.txt"), "c");

        // `a.txt`, `b.txt`, `nested/` — the file inside `nested` is not ours.
        assert_eq!(count_direct_children(root), 3);
    }

    // Skipped trees are hidden by `workspace_list_dir`, so counting them would
    // advertise content the panel refuses to show.
    #[test]
    fn count_direct_children_skips_skip_listed_dirs() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("node_modules/pkg/index.js"), "x");

        assert_eq!(count_direct_children(root), 1);
    }

    // The whole point of the shallow count: the result must not scale with the
    // subtree. A deep branch and a shallow one report the same number, so a
    // folder full of huge subtrees costs one `readdir`, not one walk each.
    #[test]
    fn count_direct_children_does_not_descend() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("deep/1/2/3/4/5/a.txt"), "a");
        write_file(&root.join("deep/1/2/3/4/5/b.txt"), "b");
        write_file(&root.join("deep/1/2/3/4/5/c.txt"), "c");
        write_file(&root.join("shallow/only.txt"), "x");

        assert_eq!(count_direct_children(root), 2);
        assert_eq!(count_direct_children(&root.join("deep")), 1);
        assert_eq!(count_direct_children(&root.join("shallow")), 1);
        // ...while the recursive stat still sees every file.
        assert_eq!(artifact_tree_stats(root).file_count, 4);
    }

    // A symlink counts as an entry even though the panel renders no row for
    // it. Excluding it would make the filter's reject set unbounded, which is
    // what lets the cap bound the read — see `count_direct_children`. A link
    // pointing back at its own parent is still not descended into.
    #[cfg(unix)]
    #[test]
    fn count_direct_children_counts_symlinks_without_following_them() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("real/a.txt"), "a");
        std::os::unix::fs::symlink(root.join("real"), root.join("real/loop")).unwrap();

        // `a.txt` and `loop`; `loop` is not followed back into `real`.
        assert_eq!(count_direct_children(&root.join("real")), 2);
    }

    #[test]
    fn count_direct_children_on_missing_dir_is_zero() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(count_direct_children(&root.path().join("nope")), 0);
    }

    // Saturation is reported as exactly the cap, so the UI can recognise it
    // and render "N+" rather than presenting a bound as a measurement.
    #[test]
    fn count_direct_children_saturates_at_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for index in 0..8 {
            write_file(&root.join(format!("f{index}.txt")), "x");
        }

        assert_eq!(count_direct_children_to_cap(root, 5), 5);
        assert_eq!(count_direct_children_to_cap(root, 8), 8);
        // One below the boundary stays exact.
        assert_eq!(count_direct_children_to_cap(root, 9), 8);
    }

    // `take` sits after the filter, so a reject costs a dirent read without
    // spending budget. That is safe only because the reject set is bounded:
    // rejects are skip-listed *names*, and a directory holds at most one
    // entry per name. This pins the consequence — a skipped directory does
    // not eat into the cap — so a filter that could reject unboundedly many
    // entries would have to change this test to land.
    #[test]
    fn count_direct_children_cap_is_not_consumed_by_skipped_dirs() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("node_modules/pkg/index.js"), "x");
        for index in 0..4 {
            write_file(&root.join(format!("f{index}.txt")), "x");
        }

        // Five entries on disk, one skipped. All four real files fit under a
        // cap of four, so the skipped directory spent none of it.
        assert_eq!(count_direct_children_to_cap(root, 4), 4);
        assert_eq!(count_direct_children_to_cap(root, 9), 4);
    }

    // No caller passes a non-positive cap; the clamp exists so that if one
    // ever does it reads nothing rather than panicking on the `as usize`
    // conversion. The negative case is what the clamp is actually for.
    #[test]
    fn count_direct_children_with_a_non_positive_cap_is_zero() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");

        assert_eq!(count_direct_children_to_cap(root, 0), 0);
        assert_eq!(count_direct_children_to_cap(root, -1), 0);
    }

    #[test]
    fn artifact_tree_stats_on_missing_dir_is_zero() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            artifact_tree_stats(&root.path().join("nope")),
            ArtifactTreeStats::default()
        );
    }

    // =====================================================================
    // R1.5 — coverage for the pure helpers that have no test today.
    // Each test exercises one decision in the production function and pins
    // the contract; none touch the filesystem except where the function
    // itself does, in which case they use the existing `write_file` helper.
    // =====================================================================

    #[test]
    fn viewer_for_path_distinguishes_named_routes() {
        // `.canvas` wins on extension alone.
        assert_eq!(viewer_for_path(Path::new("/w/x.canvas")), "canvas");
        // `*.dashboard.json` is matched on the full file name, not the
        // extension — `.json` alone would have routed to "json".
        assert_eq!(
            viewer_for_path(Path::new("/w/x.dashboard.json")),
            "dashboard",
        );
        assert_eq!(viewer_for_path(Path::new("/w/x.json")), "json");
        assert_eq!(viewer_for_path(Path::new("/w/x.md")), "markdown");
        assert_eq!(viewer_for_path(Path::new("/w/x.markdown")), "markdown");
        assert_eq!(viewer_for_path(Path::new("/w/x.html")), "html");
        assert_eq!(viewer_for_path(Path::new("/w/x.htm")), "html");
        assert_eq!(viewer_for_path(Path::new("/w/x.pdf")), "pdf");
    }

    #[test]
    fn viewer_for_path_extension_is_case_insensitive() {
        // Extension lookup lowercases, so `.MD` still routes to markdown.
        assert_eq!(viewer_for_path(Path::new("/w/x.MD")), "markdown");
        assert_eq!(viewer_for_path(Path::new("/w/x.PDF")), "pdf");
        // `.DOCX` is in the "external" set; same path through the lowercase.
        assert_eq!(viewer_for_path(Path::new("/w/x.DOCX")), "external");
    }

    #[test]
    fn viewer_for_path_falls_back_to_text_for_unknown() {
        // Anything not in the named routes or the external list reads as
        // text — the in-app preview expects UTF-8 and handles errors there.
        assert_eq!(viewer_for_path(Path::new("/w/x.txt")), "text");
        assert_eq!(viewer_for_path(Path::new("/w/x.unknown-ext")), "text");
        assert_eq!(viewer_for_path(Path::new("/w/no-extension")), "text");
    }

    #[test]
    fn viewer_for_path_routes_known_external_extensions() {
        // Spot-check one entry per named group in `is_external_viewer_ext`
        // so renaming any of those bins cannot silently reclassify.
        for (file, expected) in [
            ("/w/x.docx", "external"),
            ("/w/x.mp3", "external"),
            ("/w/x.mp4", "external"),
            ("/w/x.zip", "external"),
            ("/w/x.exe", "external"),
            ("/w/x.woff2", "external"),
            ("/w/x.sqlite", "external"),
        ] {
            assert_eq!(viewer_for_path(Path::new(file)), expected, "{file}");
        }
    }

    #[test]
    fn mime_for_path_maps_known_extensions() {
        // Spot-check one per branch family; the match is exhaustive enough
        // that a regression here would mean a real loss of preview support.
        assert_eq!(mime_for_path(Path::new("/w/x.css")), "text/css");
        assert_eq!(mime_for_path(Path::new("/w/x.mjs")), "text/javascript");
        assert_eq!(mime_for_path(Path::new("/w/x.json")), "application/json");
        assert_eq!(mime_for_path(Path::new("/w/x.svg")), "image/svg+xml");
        assert_eq!(mime_for_path(Path::new("/w/x.png")), "image/png");
        assert_eq!(mime_for_path(Path::new("/w/x.jpg")), "image/jpeg");
        assert_eq!(mime_for_path(Path::new("/w/x.WEBP")), "image/webp");
        assert_eq!(mime_for_path(Path::new("/w/x.mp4")), "video/mp4");
        assert_eq!(mime_for_path(Path::new("/w/x.mp3")), "audio/mpeg");
        assert_eq!(mime_for_path(Path::new("/w/x.txt")), "text/plain");
    }

    #[test]
    fn mime_for_path_falls_back_to_octet_stream_for_unknown() {
        // The default arms both genuinely-unknown extensions and paths
        // without one — neither should crash, both get the generic MIME.
        assert_eq!(
            mime_for_path(Path::new("/w/x.weird-thing")),
            "application/octet-stream",
        );
        assert_eq!(
            mime_for_path(Path::new("/w/no-extension")),
            "application/octet-stream",
        );
    }

    /// A workspace root with two memory files and two artifacts. `.clai` is
    /// skip-listed for the artifact walk, so the memory files must not be
    /// counted as artifacts. `state.md` is backdated so the expected entry
    /// order differs from the directory walk's own order — otherwise a
    /// dropped sort would go unnoticed.
    fn workspace_with_memories(root: &Path) {
        write_file(&root.join(".clai/memory/index.md"), "index");
        write_file(&root.join(".clai/memory/state.md"), "state");
        set_modified(&root.join(".clai/memory/state.md"), 3_600);
        // `dist` is on the artifact walk's skip list, but the memory walk does
        // not apply it — a memory directory that happens to be named after a
        // build output is still memory.
        write_file(&root.join(".clai/memory/dist/note.md"), "note");
        set_modified(&root.join(".clai/memory/dist/note.md"), 7_200);
        write_file(&root.join("report.md"), "report");
        write_file(&root.join("nested/data.json"), "{}");
    }

    /// Backdate `path` by `seconds`.
    fn set_modified(path: &Path, seconds: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    #[test]
    fn details_files_lists_memories_and_counts_artifacts_separately() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        workspace_with_memories(root);

        let (memories, stats) = details_files(Some(root), &options_from_ipc(WITH_FILES)).unwrap();

        // Newest first — the memory panel renders this order verbatim, so the
        // sort is part of what this function owes its caller.
        let names: Vec<_> = memories.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["index.md", "state.md", "note.md"]);
        // Memory paths are relative to the workspace root, not to the memory
        // directory — the panel opens them through the same file commands as
        // any artifact. Compared as a `Path`, not as a string: the separator
        // is `\` on Windows, which is what first broke this assertion in CI.
        let memory_prefix = Path::new(".clai").join("memory");
        assert!(memories
            .iter()
            .all(|entry| Path::new(&entry.relative_path).starts_with(&memory_prefix)));

        assert_eq!(
            stats.file_count, 2,
            "artifacts count the two files outside `.clai`, never the memories"
        );
        assert!(!stats.capped);
        assert!(stats.latest_modified_at > 0);
    }

    #[test]
    fn details_files_skips_both_walks_when_they_were_not_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        workspace_with_memories(root);

        // Neither walk may run for a caller that did not ask, however much is
        // on disk.
        let (memories, stats) =
            details_files(Some(root), &options_from_ipc(WITHOUT_FILES)).unwrap();

        assert!(memories.is_empty());
        assert_eq!(stats, ArtifactTreeStats::default());
    }

    #[test]
    fn details_files_returns_empty_for_a_workspace_without_a_root() {
        let (memories, stats) = details_files(None, &options_from_ipc(WITH_FILES)).unwrap();

        assert!(memories.is_empty());
        assert_eq!(stats, ArtifactTreeStats::default());
    }

    #[test]
    fn details_files_tolerates_a_workspace_that_has_no_memory_directory() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("report.md"), "report");

        // A fresh workspace has no `.clai/memory` yet. That is not an error,
        // and it must not stop the artifact count from being reported.
        let (memories, stats) = details_files(Some(root), &options_from_ipc(WITH_FILES)).unwrap();

        assert!(memories.is_empty());
        assert_eq!(stats.file_count, 1);
    }

    /// The workspace page's 5s poll, spelled the way the page sends it.
    const WITH_FILES: &str = r#"{"includeFiles":true}"#;

    /// The settings modal and the context bar, which want the header only.
    const WITHOUT_FILES: &str = r#"{"includeFiles":false}"#;

    /// What `workspace_get_details` ends up with for a given `options`
    /// argument: the IPC layer deserializes the literal JSON the frontend
    /// sends. Panicking here is the point — a rename that breaks the
    /// `camelCase` key fails these tests instead of shipping.
    fn options_from_ipc(json: &str) -> WorkspaceDetailsOptions {
        serde_json::from_str(json).expect("details options must deserialize")
    }

    /// The flag has no default: an omitted `includeFiles` must fail the call
    /// rather than quietly answer as if the workspace had no files.
    #[test]
    fn details_options_reject_an_omitted_flag() {
        assert!(serde_json::from_str::<WorkspaceDetailsOptions>("{}").is_err());
        assert!(options_from_ipc(WITH_FILES).include_files);
        assert!(!options_from_ipc(WITHOUT_FILES).include_files);
    }

    /// A session carrying one run — the only conversation row the details
    /// payload still reports.
    async fn seed_session_with_run(pool: &DbPool, context: SessionContext) -> String {
        let session = repository::create_session(pool, context)
            .await
            .expect("failed to create session");
        repository::create_run(
            pool,
            repository::CreateRunParams {
                session_id: session.id.clone(),
                status: RunStatus::Completed,
                trigger: RunTrigger::UserMessage,
                connection_id: "conn-1".to_string(),
                protocol_id: "proto-1".to_string(),
                model_id: "model-1".to_string(),
                error: None,
            },
        )
        .await
        .expect("failed to create run");

        session.id
    }

    /// Runs are not gated: the workspace header reads them on every poll,
    /// including the polls that ask for no files at all.
    #[tokio::test]
    async fn the_details_command_loads_the_runs_even_when_no_files_were_asked_for() {
        let workspace = DetailsWorkspace::new().await;

        let details = workspace.details(WITHOUT_FILES).await;

        assert!(
            details.session.is_some(),
            "the fixture must resolve a session, or the run assertion below passes vacuously"
        );
        assert_eq!(details.runs.len(), 1);
    }

    /// A workspace whose manager has never been talked to: the details
    /// command finds no conversation, so it has no session to list runs for.
    /// The other agent's session and run are there to keep the empty answer
    /// honest — it has to come from resolving no manager conversation, not
    /// from an empty database.
    #[tokio::test]
    async fn the_details_command_answers_a_workspace_with_no_conversation() {
        let workspace = DetailsWorkspace::without_a_manager_conversation().await;

        let details = workspace.details(WITH_FILES).await;

        assert!(
            details.session.is_none(),
            "the fixture must resolve no session, or this exercises the other arm"
        );
        assert!(details.runs.is_empty());
        assert!(details.queued_message_ids.is_empty());

        // The rest of the payload is answered in full: a missing conversation
        // is an empty run list, not a short or failed reply.
        assert_eq!(details.workspace_id, DETAILS_WORKSPACE_ID);
        assert_eq!(details.title, "Details");
        assert_eq!(details.kind, "general");
        assert_eq!(
            details.default_workspace_agent_id.as_deref(),
            Some(DETAILS_MANAGER_ID)
        );
        assert!(!details.assigned_agents.is_empty());
        assert!(!details.memories.is_empty());
        assert!(details.artifact_count > 0);
    }

    #[tokio::test]
    async fn a_workspace_whose_database_cannot_open_is_listed_with_the_others() {
        const HEALTHY: &str = "55555555-5555-4555-8555-555555555555";
        const DAMAGED: &str = "66666666-6666-4666-8666-666666666666";
        let temp = tempfile::tempdir().expect("temp dir");
        let parent = temp.path().join("workspaces");
        let mut index = WorkspaceIndex::default();
        for id in [HEALTHY, DAMAGED] {
            let root = parent.join(id);
            let mut config = WorkspaceConfig::new(
                id.to_string(),
                format!("title of {id}"),
                1_000,
                DETAILS_MANAGER_ID.to_string(),
            );
            config.schedule.enabled = true;
            config.schedule.kind = workspace_config::ScheduleKind::Interval {
                interval_minutes: 5,
            };
            config.connected_workspace_ids = vec!["another".to_string()];
            config.refuses_workspace_work = true;
            config.service_description = "Code reviews.".to_string();
            workspace_config::save(&root, &config).expect("seed workspace");
            index.insert_config(root, &config);
        }
        std::fs::write(
            workspace_config::data_path(&parent.join(DAMAGED)),
            "not a database",
        )
        .expect("damage the database");
        let app_config = AppConfig {
            workspace_dirs: vec![parent],
            ..AppConfig::default()
        };
        let config_manager =
            crate::ConfigManager::new_for_tests(app_config, temp.path().join("config.json"));
        let state = AppState::new_for_tests(config_manager, index).expect("app state");

        // A count that fails on a database that did open must not hide the
        // workspace either.
        let healthy_pool = state.workspace_db(HEALTHY).await.expect("healthy db");
        sqlx::query("DROP TABLE workspace_tasks")
            .execute(&healthy_pool)
            .await
            .expect("break the task count");

        let core = Core {
            state,
            host: TestHost::without_user(),
        };
        let list = call(&core, "workspace_list", json!({})).await;
        let list = list.expect("the list itself");

        let entries = list.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        let entry = |id: &str| entries.iter().find(|entry| entry["id"] == id).unwrap();
        assert_eq!(
            *entry(HEALTHY),
            json!({
                "id": HEALTHY,
                "kind": "general",
                "title": format!("title of {HEALTHY}"),
                "enabled": true,
                "messageCount": 0,
                "runningTaskCount": 0,
                "scheduleEnabled": true,
                "schedulePaused": false,
                "scheduleKind": { "type": "interval", "intervalMinutes": 5 },
                "unread": false,
                "starred": false,
                "connectedWorkspaceIds": ["another"],
                "refusesWorkspaceWork": true,
                "serviceDescription": "Code reviews.",
                "updatedAt": 1_000,
            })
        );
        let damaged = entry(DAMAGED);
        assert_eq!(damaged["title"], format!("title of {DAMAGED}"));
        let reason = damaged["unavailable"].as_str().expect("a reason");
        assert!(reason.contains("not a database"), "{reason}");
    }

    const DETAILS_WORKSPACE_ID: &str = "77777777-7777-4777-8777-777777777777";
    const DETAILS_MANAGER_ID: &str = "88888888-8888-4888-8888-888888888888";
    const DETAILS_OTHER_AGENT_ID: &str = "99999999-9999-4999-8999-999999999999";

    /// A workspace on disk (memories, artifacts, `config.json`) plus the
    /// `AppState` and database that [`details`] resolves it through. The
    /// helper-level tests above cannot see the method decide what to pass;
    /// this can.
    struct DetailsWorkspace {
        _temp: tempfile::TempDir,
        state: AppState,
    }

    impl DetailsWorkspace {
        /// The common case: the manager owns the workspace conversation.
        async fn new() -> Self {
            Self::with_conversation_owner(DETAILS_MANAGER_ID).await
        }

        /// Same workspace, but the one session's `automation_id` is not the
        /// manager's, so the manager lookup excludes it
        /// and [`find_workspace_session`] resolves nothing. The owner is
        /// deliberately not on the roster: resolution never reads it.
        async fn without_a_manager_conversation() -> Self {
            Self::with_conversation_owner(DETAILS_OTHER_AGENT_ID).await
        }

        async fn with_conversation_owner(automation_id: &str) -> Self {
            let temp = tempfile::tempdir().expect("temp dir");
            let parent = temp.path().join("workspaces");
            let root = parent.join(DETAILS_WORKSPACE_ID);
            let config = WorkspaceConfig::new(
                DETAILS_WORKSPACE_ID.to_string(),
                "Details".to_string(),
                1_000,
                DETAILS_MANAGER_ID.to_string(),
            );
            workspace_config::save(&root, &config).expect("seed workspace");
            workspace_with_memories(&root);

            let mut index = WorkspaceIndex::default();
            index.insert_config(root.clone(), &config);
            let app_config = AppConfig {
                workspace_dirs: vec![parent],
                ..AppConfig::default()
            };
            let config_manager =
                crate::ConfigManager::new_for_tests(app_config, temp.path().join("config.json"));
            let state = AppState::new_for_tests(config_manager, index).expect("app state");

            let pool = state
                .workspace_db(DETAILS_WORKSPACE_ID)
                .await
                .expect("workspace db");
            // The details command resolves the manager's own conversation and
            // loads the runs from it; a session owned by anyone else is not it.
            seed_session_with_run(
                &pool,
                SessionContext {
                    automation_id: Some(automation_id.to_string()),
                    ..Default::default()
                },
            )
            .await;

            Self { _temp: temp, state }
        }

        async fn details(&self, json: &str) -> WorkspaceDetails {
            let core = Core {
                state: self.state.clone(),
                host: TestHost::without_user(),
            };
            let params = GetDetails {
                workspace_id: Some(DETAILS_WORKSPACE_ID.to_string()),
                options: options_from_ipc(json),
            };
            details(core, params).await.expect("details")
        }
    }

    #[tokio::test]
    async fn an_invalid_schedule_reports_its_error_instead_of_a_countdown() {
        let workspace = DetailsWorkspace::new().await;
        let state = &workspace.state;
        let core = Core {
            state: state.clone(),
            host: TestHost::without_user(),
        };

        for (expression, valid) in [("0 9 * * * 2026", false), ("0 9 * * *", true)] {
            let (_, config) = state
                .update_workspace_config(DETAILS_WORKSPACE_ID, |config| {
                    config.schedule.enabled = true;
                    config.schedule.kind = workspace_config::ScheduleKind::Cron {
                        expression: expression.to_string(),
                        timezone: "UTC".to_string(),
                    };
                    Ok(())
                })
                .unwrap();
            crate::agents::init::apply_workspace_schedule(
                &mut *state.scheduler.lock().await,
                &config,
            );
            assert_eq!(state.scheduler.lock().await.instance_count(), 1);

            let details = workspace.details(WITHOUT_FILES).await;
            let details = serde_json::to_value(details).unwrap();
            let list = call(&core, "workspace_list", json!({})).await.unwrap();
            for payload in [&details, &list[0]] {
                assert_eq!(payload["scheduleEnabled"], true);
                assert_eq!(payload.get("scheduleError").is_none(), valid, "{payload}");
                assert_eq!(
                    payload.get("nextRunInSeconds").is_some(),
                    valid,
                    "{payload}"
                );
            }
        }
    }

    #[tokio::test]
    async fn deletion_waits_for_cancelled_usage_connection_before_wiping_files() {
        use crate::assistant::usage::report::{load, Failure, HOLD_READ};
        use tokio_util::sync::CancellationToken;
        let workspace = DetailsWorkspace::new().await;
        let state = &workspace.state;
        let root = state.workspace_root(DETAILS_WORKSPACE_ID).unwrap();
        let query = serde_json::json!({"requestId":"held","workspaceIds":[DETAILS_WORKSPACE_ID],"view":"analytics","fromMs":10,"toMs":14});
        let opened = CancellationToken::new();
        let release = CancellationToken::new();
        let read = HOLD_READ.scope(
            (opened.clone(), release.clone()),
            load(state, "held", query.clone()),
        );
        let delete = async {
            opened.cancelled().await;
            delete_workspace(state, DETAILS_WORKSPACE_ID.into()).await
        };
        let check = async {
            assert_eq!(read.await, Err(Failure::Cancelled));
            assert_eq!(
                state.workspace_root(DETAILS_WORKSPACE_ID).as_ref(),
                Some(&root)
            );
            assert!(workspace_config::data_path(&root).exists());
            assert_eq!(load(state, "late", query).await, Err(Failure::Unavailable));
            release.cancel();
        };
        let (result, ()) = tokio::join!(delete, check);
        result.unwrap();
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn deletion_broadcast_requires_a_workspace_that_was_present() {
        let workspace = DetailsWorkspace::new().await;
        let state = &workspace.state;

        let (missing_result, missing_removed) =
            delete_workspace_and_check_removed(state, "missing").await;
        assert!(missing_result.is_err());
        assert!(!missing_removed, "an absent workspace was not deleted");
        assert!(state.workspace_root(DETAILS_WORKSPACE_ID).is_some());

        let (delete_result, deleted) =
            delete_workspace_and_check_removed(state, DETAILS_WORKSPACE_ID).await;
        assert!(delete_result.is_ok());
        assert!(deleted, "a removed workspace must be broadcast");
    }

    #[cfg(unix)]
    struct WritableOnDrop<'path>(&'path Path);

    #[cfg(unix)]
    impl Drop for WritableOnDrop<'_> {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_wipe_that_removes_the_workspace_still_broadcasts() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = DetailsWorkspace::new().await;
        let state = &workspace.state;
        let root = state.workspace_root(DETAILS_WORKSPACE_ID).unwrap();
        let parent = root.parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
        // Restores the mode even when an assertion panics, so the temp dir
        // can still be cleaned up.
        let _writable_again = WritableOnDrop(parent);
        if fs::create_dir(parent.join("probe")).is_ok() {
            return; // running as root: the mode bits are advisory
        }

        let (result, removed) =
            delete_workspace_and_check_removed(state, DETAILS_WORKSPACE_ID).await;

        assert!(result.is_err(), "the root cannot be removed");
        assert!(root.exists(), "a partial wipe left its root behind");
        assert!(workspace_config::load(&root).is_err());
        assert!(removed, "an unindexed workspace must be broadcast");
    }

    #[tokio::test]
    async fn deleting_a_workspace_with_an_unreadable_config_clears_its_schedule() {
        let workspace = DetailsWorkspace::new().await;
        let state = &workspace.state;
        let root = state.workspace_root(DETAILS_WORKSPACE_ID).unwrap();
        let mut config = workspace_config::load(&root).unwrap();
        config.schedule.enabled = true;
        crate::agents::init::apply_workspace_schedule(&mut *state.scheduler.lock().await, &config);
        assert_eq!(state.scheduler.lock().await.instance_count(), 1);
        fs::write(workspace_config::config_path(&root), "not json").unwrap();
        let pool = state.workspace_db(DETAILS_WORKSPACE_ID).await.unwrap();

        delete_workspace(state, DETAILS_WORKSPACE_ID.to_string())
            .await
            .expect("delete");

        // An open connection would keep `data.sqlite` locked on Windows.
        assert!(pool.is_closed());
        assert_eq!(pool.size(), 0);
        assert!(!root.exists());
        let scheduler = state.scheduler.lock().await;
        assert_eq!(scheduler.instance_count(), 0);
        assert!(scheduler.get_definition(DETAILS_MANAGER_ID).is_none());
    }

    /// The method's own wiring: the file walk is opt-in, and the opting in
    /// happens where [`details`] calls [`details_files`]. A call that ignores
    /// `options` and always asks for the files passes every helper-level test
    /// above and fails here.
    #[tokio::test]
    async fn the_details_command_walks_the_files_only_when_its_options_asked_for_them() {
        let workspace = DetailsWorkspace::new().await;

        let header_only = workspace.details(WITHOUT_FILES).await;
        assert!(header_only.memories.is_empty(), "the memory walk is opt-in");
        assert_eq!(header_only.artifact_count, 0, "the artifact walk is opt-in");

        let poll = workspace.details(WITH_FILES).await;
        assert!(!poll.memories.is_empty(), "the poll did ask for the files");
        assert!(poll.artifact_count > 0, "the poll did ask for the files");
    }

    #[test]
    fn collect_files_walks_recursively_and_records_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("nested/b.txt"), "b");
        write_file(&root.join("nested/deep/c.txt"), "c");

        let mut entries = Vec::new();
        collect_files(root, root, &mut entries, false).unwrap();

        // Three files, one per depth. Names are unique and ordered the way
        // they were written; the production caller sorts separately, so
        // this list is not expected to be sorted.
        let mut names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt", "b.txt", "c.txt"]);

        // Each entry's relative path is rooted at the workspace root, not
        // absolute. This is what lets the frontend render without knowing
        // the workspace's on-disk path.
        for entry in &entries {
            assert!(
                entry.relative_path.starts_with("nested") || entry.relative_path == "a.txt",
                "unexpected relative_path: {}",
                entry.relative_path,
            );
        }
    }

    #[test]
    fn collect_files_skip_clai_excludes_protected_directories_at_any_depth() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("keep.txt"), "keep");
        write_file(&root.join(".clai/secret.bin"), "secret");
        write_file(
            &root.join("nested/.clai/nested-secret.bin"),
            "nested-secret",
        );
        write_file(&root.join("nested/also-keep.txt"), "also-keep");

        let mut entries = Vec::new();
        collect_files(root, root, &mut entries, /* skip_clai */ true).unwrap();

        let mut names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        // `.clai` is matched at any depth; nested `.clai/nested-secret.bin`
        // must also be excluded. read_dir order is platform-dependent,
        // so sort before comparing.
        assert_eq!(names, vec!["also-keep.txt", "keep.txt"]);
    }

    #[test]
    fn collect_files_returns_an_error_for_unreadable_path() {
        // A path under a non-existent parent surfaces as `Err`, not as a
        // silent empty walk. The frontend surfaces the error string to the
        // user, so a silent zero would hide "I couldn't read this".
        let root = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        let bogus = root.path().join("does/not/exist");
        assert!(collect_files(&bogus, &bogus, &mut entries, false).is_err());
    }

    #[test]
    fn artifact_tree_stats_counts_all_files_for_the_public_form() {
        // The pub form delegates to the budget variant with
        // `MAX_ARTIFACT_WALK_ENTRIES`,
        // which is well above what we materialise here, so the tree counts
        // exactly as written.
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_file(&root.join("a.txt"), "a");
        write_file(&root.join("nested/b.txt"), "b");
        write_file(&root.join("nested/deep/c.txt"), "c");

        assert_eq!(artifact_tree_stats(root).file_count, 3);
    }

    #[test]
    fn resolve_copy_source_rejects_empty_relative_path() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_copy_source(root.path(), "").unwrap_err(),
            "Cannot copy the workspace root.",
        );
        assert!(resolve_copy_source(root.path(), "   ").is_err());
    }

    #[test]
    fn resolve_copy_source_rejects_parent_traversal() {
        let root = tempfile::tempdir().unwrap();
        // `..` is refused before any fs call — the path may not exist on
        // disk and the rejection should still hold.
        let err = resolve_copy_source(root.path(), "../escape").unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");
    }

    #[test]
    fn resolve_copy_source_rejects_protected_directory_components() {
        let root = tempfile::tempdir().unwrap();
        // `.clai` and the artifact-skip list are protected names; passing
        // one as a path component must produce a clear refusal.
        let err = resolve_copy_source(root.path(), ".clai/images").unwrap_err();
        assert!(err.contains("Refusing to copy a protected path"), "{err}");
    }

    #[test]
    fn resolve_copy_source_resolves_a_normal_relative_file() {
        let root = tempfile::tempdir().unwrap();
        // Canonicalize the root before passing it: on Windows, canonicalize()
        // prepends the `\\?\` UNC prefix to absolute paths, while a raw
        // tempdir().path() does not. resolve_copy_source canonicalizes its
        // return value too, so passing a canonicalized root lets callers
        // (and this test) compare paths against it consistently.
        let root = root
            .path()
            .canonicalize()
            .expect("canonicalize tempdir root");
        write_file(&root.join("docs/note.md"), "hello");

        let (resolved, is_dir, name) =
            resolve_copy_source(&root, "docs/note.md").expect("relative file should resolve");
        assert!(
            resolved.starts_with(&root),
            "resolved={:?} root={:?}",
            resolved,
            root
        );
        // A file, not a directory.
        assert!(!is_dir, "file should not be reported as a directory");
        assert_eq!(name, "note.md");
    }

    #[test]
    fn image_media_type_from_extension_recognises_supported_image_extensions() {
        // The native picker returns whatever path the user chose; this is
        // the gate that decides whether the bytes can be stored at all.
        for (file, expected) in [
            ("/w/x.png", Some("image/png")),
            ("/w/x.PNG", Some("image/png")),
            ("/w/x.jpg", Some("image/jpeg")),
            ("/w/x.jpeg", Some("image/jpeg")),
            ("/w/x.JPEG", Some("image/jpeg")),
            ("/w/x.gif", Some("image/gif")),
            ("/w/x.webp", Some("image/webp")),
        ] {
            assert_eq!(
                image_media_type_from_extension(Path::new(file)),
                expected,
                "{file}",
            );
        }
    }

    #[test]
    fn image_media_type_from_extension_rejects_anything_beyond_the_allowlist() {
        // Everything else returns `None`; the store surfaces a clear error
        // to the caller. Spot-check across text, archive, and no-extension.
        assert_eq!(image_media_type_from_extension(Path::new("/w/x.svg")), None);
        assert_eq!(image_media_type_from_extension(Path::new("/w/x.txt")), None);
        assert_eq!(image_media_type_from_extension(Path::new("/w/x.zip")), None);
        assert_eq!(
            image_media_type_from_extension(Path::new("/w/no-ext")),
            None
        );
    }

    #[test]
    fn the_picked_face_survives_the_trip_from_the_roster_to_the_response() {
        let face = AgentAvatarRef {
            seed: "nonce-7".to_string(),
            generator_version: 1,
        };
        // A shared teammate carries the assignment's own id, never the
        // workspace's main-agent id, so this row is a member and not the default.
        let mut agent = WorkspaceAgent::new_manager("assign-1".to_string(), 1);
        agent.name = "Reviewer".to_string();
        agent.avatar = Some(face.clone());
        let resolved = ResolvedAgent {
            agent,
            source: AgentSource::Shared {
                definition_id: "def-1".to_string(),
                revision: 3,
            },
        };
        let workspace = WorkspaceConfig::new(WS.to_string(), "W".to_string(), 1, MGR.to_string());

        let row =
            workspace_agent_rows_from(&AppConfig::default(), &workspace, &[resolved]).remove(0);
        let response = workspace_agent_response_from_row(row, Some(MGR));

        assert_eq!(
            response.avatar,
            Some(face),
            "a face that stops here reverts every crew member to the id-derived fallback"
        );
        assert_eq!(response.display_name, "Reviewer");
        assert!(!response.is_default);
    }

    #[test]
    fn a_blank_agent_name_falls_back_to_the_definition_id() {
        // `workspace_create_agent` stores the requested name verbatim, so an
        // empty one reaches the mapper and must not render as a nameless row.
        let mut agent = WorkspaceAgent::new_manager("assign-1".to_string(), 1);
        agent.name = String::new();
        let resolved = ResolvedAgent {
            agent,
            source: AgentSource::Shared {
                definition_id: "def-1".to_string(),
                revision: 3,
            },
        };
        let workspace = WorkspaceConfig::new(WS.to_string(), "W".to_string(), 1, MGR.to_string());

        let row =
            workspace_agent_rows_from(&AppConfig::default(), &workspace, &[resolved]).remove(0);
        let response = workspace_agent_response_from_row(row, Some(MGR));

        assert_eq!(response.display_name, "def-1");
        assert_eq!(response.agent_name, None);
    }
}
