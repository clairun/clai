use serde::{Deserialize, Serialize};
use tauri::State;
use tokio_util::sync::CancellationToken;

use crate::assistant::compaction_budget::CompactionBudget;
use crate::assistant::compaction_service::{AttemptOutcome, AttemptRoute, RunAttempts};
use crate::assistant::dispatcher;
use crate::assistant::display;
use crate::assistant::engine::AssistantDeps;
use crate::assistant::events::{emit_event, AssistantUiEvent};
use crate::assistant::providers::retry::RetryHooks;
use crate::assistant::repository;
use crate::assistant::runtime;
use crate::assistant::signals;
use crate::assistant::tools::ask_user::{self, AskUserAnswer};
use crate::assistant::tools::workspace_tasks;
use crate::assistant::types::{
    AssistantCompaction, AssistantMessage, AssistantMessageCursor, AssistantMessagePage,
    AssistantRun, AssistantSession, ContentPart, RunStatus,
};
use crate::assistant::usage::report as usage_report;
use crate::assistant::workspace_tasks_repo;
use crate::core::methods::Core;
use crate::db::DbPool;
use crate::AppState;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantSendMessageResult {
    pub session: AssistantSession,
    pub message: AssistantMessage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<AssistantRun>,
    pub queued: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantCompactionResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<AssistantCompaction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_message: Option<AssistantMessage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadSessionMessagesPageRequest {
    pub workspace_id: String,
    pub session_id: String,
    #[serde(default)]
    pub before: Option<AssistantMessageCursor>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneWorkspace {
    workspace_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneSession {
    workspace_id: String,
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneMessage {
    workspace_id: String,
    session_id: String,
    message_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneToolCall {
    workspace_id: String,
    session_id: String,
    tool_call_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneConnection {
    connection_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneRun {
    workspace_id: String,
    run_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessage {
    workspace_id: String,
    session_id: String,
    message: String,
    connection_id: String,
    images: Option<Vec<ContentPart>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditQueuedMessage {
    workspace_id: String,
    session_id: String,
    message_id: String,
    text: String,
}

/// A session and the provider connection it would run on.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConnection {
    workspace_id: String,
    session_id: String,
    connection_id: String,
}

const DEFAULT_MESSAGE_PAGE_LIMIT: u32 = 100;
const MAX_MESSAGE_PAGE_LIMIT: u32 = 500;

async fn session_in_workspace(
    state: &AppState,
    workspace_id: &str,
    session_id: &str,
) -> Result<(DbPool, AssistantSession), String> {
    let pool = state.workspace_db(workspace_id).await?;
    let session = repository::get_session(&pool, session_id)
        .await?
        .ok_or_else(|| format!("Assistant session not found: {}", session_id))?;
    Ok((pool, session))
}

/// A message from `session_id` only, so a caller can't read another session's
/// messages by guessing ids. A foreign message reads as not found.
async fn message_in_session(
    pool: &DbPool,
    session_id: &str,
    message_id: &str,
) -> Result<AssistantMessage, String> {
    repository::get_message(pool, message_id)
        .await?
        .filter(|message| message.session_id == session_id)
        .ok_or_else(|| format!("Assistant message not found: {}", message_id))
}

async fn run_in_workspace(
    state: &AppState,
    workspace_id: &str,
    run_id: &str,
) -> Result<(DbPool, AssistantRun), String> {
    let pool = state.workspace_db(workspace_id).await?;
    let run = repository::get_run(&pool, run_id)
        .await?
        .ok_or_else(|| format!("Assistant run not found: {}", run_id))?;
    Ok((pool, run))
}

/// The run a Stop naming `run` is for. Stop means "stop what this
/// conversation is running now": the page re-reads its run every 5 s, so it
/// can still name the one that just ended.
async fn run_to_stop(pool: &DbPool, run: AssistantRun) -> Result<AssistantRun, String> {
    if !run.status.is_terminal() {
        return Ok(run);
    }
    let active = repository::get_active_run(pool, &run.session_id).await?;
    Ok(active.unwrap_or(run))
}

fn provider_connection(
    state: &AppState,
    connection_id: &str,
) -> Result<crate::assistant::types::ProviderConnection, String> {
    state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .get_provider_connection(connection_id)
        .ok_or_else(|| format!("Provider connection not found: {}", connection_id))
}

pub async fn get_session(
    core: Core,
    params: OneSession,
) -> Result<Option<AssistantSession>, String> {
    let pool = core.state.workspace_db(&params.workspace_id).await?;
    repository::get_session(&pool, &params.session_id).await
}

pub async fn delete_session(core: Core, params: OneSession) -> Result<bool, String> {
    let OneSession {
        workspace_id,
        session_id,
    } = params;
    let (target_pool, _session) =
        session_in_workspace(&core.state, &workspace_id, &session_id).await?;
    // Hard clear: the schema cascades messages/runs/tool calls/compactions.
    // Refuse while a run is in flight — the engine would keep writing rows
    // for (and emitting events about) a session that no longer exists.
    if repository::active_run_id(&target_pool, &session_id)
        .await?
        .is_some()
    {
        return Err(
            "Wait for the current assistant run to finish before clearing the conversation."
                .to_string(),
        );
    }

    // Collect this session's image paths *before* the cascade (the DB
    // cascade kills the messages that point at them). Then delete the
    // session, then sweep the files from `.clai/images/`. Scoped to
    // this session's image refs and validated through
    // `is_store_relative_path`, so we never touch files referenced by
    // other sessions sharing the same workspace root, and a hostile
    // crafted `path` can only ever match a real store file (already
    // validated at send time anyway).
    let image_paths = collect_session_image_paths(&target_pool, &session_id).await?;
    let deleted = repository::delete_session(&target_pool, &session_id).await?;
    if deleted {
        sweep_session_images(&core.state, &workspace_id, &session_id, image_paths).await;
    }
    Ok(deleted)
}

pub async fn count_session_messages(core: Core, params: OneSession) -> Result<u32, String> {
    let (pool, _session) =
        session_in_workspace(&core.state, &params.workspace_id, &params.session_id).await?;
    repository::count_session_messages(&pool, &params.session_id).await
}

pub async fn load_session_messages_page(
    core: Core,
    request: LoadSessionMessagesPageRequest,
) -> Result<AssistantMessagePage, String> {
    let (target_pool, _session) =
        session_in_workspace(&core.state, &request.workspace_id, &request.session_id).await?;
    let limit = request
        .limit
        .unwrap_or(DEFAULT_MESSAGE_PAGE_LIMIT)
        .clamp(1, MAX_MESSAGE_PAGE_LIMIT) as usize;
    let before = request.before.as_ref().map(|cursor| cursor.order_key);
    let newest_first = repository::list_messages_before(
        &target_pool,
        &request.session_id,
        before,
        limit as i64 + 1,
    )
    .await?;
    let (messages, has_more, next_cursor) = build_message_page(newest_first, limit);

    let tool_calls = repository::list_tool_calls_for_messages(&target_pool, &messages).await?;

    let total_count = repository::count_session_messages(&target_pool, &request.session_id).await?;

    Ok(display::page(AssistantMessagePage {
        messages,
        tool_calls,
        next_cursor,
        has_more,
        total_count,
    }))
}

pub async fn get_message(core: Core, params: OneMessage) -> Result<AssistantMessage, String> {
    let pool = core.state.workspace_db(&params.workspace_id).await?;
    message_in_session(&pool, &params.session_id, &params.message_id)
        .await
        .map(display::message)
}

/// Turns `limit + 1` newest-first rows into an ascending page: the extra row
/// only signals `has_more`, and the cursor points at the oldest returned row.
fn build_message_page(
    mut newest_first: Vec<AssistantMessage>,
    limit: usize,
) -> (Vec<AssistantMessage>, bool, Option<AssistantMessageCursor>) {
    let has_more = newest_first.len() > limit;
    newest_first.truncate(limit);
    newest_first.reverse();
    let next_cursor =
        newest_first
            .first()
            .filter(|_| has_more)
            .map(|oldest| AssistantMessageCursor {
                session_id: oldest.session_id.clone(),
                created_at: oldest.created_at,
                order_key: oldest.order_key,
                message_id: oldest.id.clone(),
            });
    (newest_first, has_more, next_cursor)
}

/// Returns only the session's newest run plus its active run (if older),
/// newest first — not the run history.
pub async fn list_runs(core: Core, params: OneSession) -> Result<Vec<AssistantRun>, String> {
    let (target_pool, _session) =
        session_in_workspace(&core.state, &params.workspace_id, &params.session_id).await?;
    repository::current_runs(&target_pool, &params.session_id).await
}

#[tauri::command]
pub(crate) fn assistant_usage_workspaces(
    state: State<'_, AppState>,
) -> Result<Vec<usage_report::Workspace>, usage_report::Failure> {
    usage_report::workspaces(state.inner())
}

#[tauri::command]
pub(crate) async fn assistant_usage_report(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    query: serde_json::Value,
) -> Result<serde_json::Value, usage_report::Failure> {
    usage_report::load(state.inner(), window.label(), query).await
}

#[tauri::command]
pub(crate) fn assistant_cancel_usage_report(window: tauri::WebviewWindow, request_id: String) {
    usage_report::cancel(window.label(), request_id);
}

pub async fn tool_call_input(core: Core, params: OneToolCall) -> Result<serde_json::Value, String> {
    let (target_pool, _session) =
        session_in_workspace(&core.state, &params.workspace_id, &params.session_id).await?;
    repository::get_tool_call_for_session(&target_pool, &params.session_id, &params.tool_call_id)
        .await?
        .map(|call| call.params)
        .ok_or_else(|| format!("Tool call not found in session: {}", params.tool_call_id))
}

pub async fn tool_call_result(
    core: Core,
    params: OneToolCall,
) -> Result<Option<serde_json::Value>, String> {
    let (target_pool, _session) =
        session_in_workspace(&core.state, &params.workspace_id, &params.session_id).await?;
    repository::get_tool_call_for_session(&target_pool, &params.session_id, &params.tool_call_id)
        .await?
        .map(|call| call.result)
        .ok_or_else(|| format!("Tool call not found in session: {}", params.tool_call_id))
}

/// Validate the attachments on a user send: only `ContentPart::Image` parts may
/// ride a user message, so the frontend can't smuggle tool/assistant content in.
/// Walk a session's messages and return the set of image-store
/// relative paths referenced by its `ContentPart::Image` parts. Used
/// by clear to know which on-disk files became orphaned by the DB
/// cascade.
async fn collect_session_image_paths(
    pool: &DbPool,
    session_id: &str,
) -> Result<HashSet<String>, String> {
    let messages = repository::list_messages(pool, session_id).await?;
    let mut paths = HashSet::new();
    for message in messages {
        for part in message.content {
            if let ContentPart::Image { path, .. } = part {
                // Defensive: only ever record paths the store would
                // emit, even though send-time validation already
                // rejected anything else.
                if crate::assistant::image_store::is_store_relative_path(&path) {
                    paths.insert(path);
                }
            }
        }
    }
    Ok(paths)
}

/// Pure helper: turn the workspace root + a set of store-relative
/// image paths into the absolute file paths on disk. The `path`s
/// come from `ContentPart::Image.path` and already start with
/// `.clai/images/<uuid>.<ext>` (validated by
/// `image_store::is_store_relative_path`), so we join them directly
/// under the root — *not* under `<root>/.clai/images/`, which would
/// double the prefix and miss every file. Kept pure so the join
/// logic is testable without spinning up a DB.
fn resolve_session_image_files(root: &Path, paths: &HashSet<String>) -> Vec<PathBuf> {
    paths.iter().map(|p| root.join(p)).collect()
}

/// Delete each collected image file from `<workspace>/.clai/images/`.
/// Resolves the workspace root from the session context; a missing
/// root, missing file, or any other per-file error is logged and
/// skipped — never blocks the user-facing clear result.
async fn sweep_session_images(
    state: &AppState,
    workspace_id: &str,
    session_id: &str,
    paths: HashSet<String>,
) {
    if paths.is_empty() {
        return;
    }
    let Some(root): Option<PathBuf> = state.workspace_root(workspace_id) else {
        return;
    };
    for file in resolve_session_image_files(&root, &paths) {
        match tokio::fs::remove_file(&file).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    session_id = %session_id,
                    file = %file.display(),
                    error = %error,
                    "Clear: failed to remove orphaned image file; ignoring"
                );
            }
        }
    }
}

fn validate_send_images(images: &[ContentPart]) -> Result<(), String> {
    for part in images {
        match part {
            // The path must be a store-owned reference (`.clai/images/<uuid>.<ext>`).
            // Without this check a crafted send could carry an absolute or `..`
            // path, which the send path would `root.join` + base64 + ship to the
            // model — an arbitrary-local-file read/exfiltration hole.
            ContentPart::Image { path, .. } => {
                if !crate::assistant::image_store::is_store_relative_path(path) {
                    return Err(format!(
                        "assistant_send_message: image attachment path is not a workspace                          image-store reference (expected .clai/images/<uuid>.<ext>): {:?}",
                        path
                    ));
                }
            }
            // Only image parts may ride a user send, so the frontend can't
            // smuggle tool/assistant content into a user message.
            bad => {
                return Err(format!(
                    "assistant_send_message only accepts image attachments, got: {:?}",
                    bad
                ));
            }
        }
    }
    Ok(())
}

/// Whether the given connection's active model accepts image input. Drives the
/// composer's paste/attach affordance — a single source of truth so the UI gate
/// can't drift from the backend send-filter. See
/// [`crate::assistant::providers::connection_supports_images`].
pub fn connection_supports_images(core: Core, params: OneConnection) -> Result<bool, String> {
    let connection = provider_connection(&core.state, &params.connection_id)?;
    Ok(crate::assistant::providers::connection_supports_images(
        &connection,
    ))
}

pub async fn send_message(
    core: Core,
    params: SendMessage,
) -> Result<AssistantSendMessageResult, String> {
    let SendMessage {
        workspace_id,
        session_id,
        message,
        connection_id,
        images,
    } = params;
    // Only image parts may ride a user send; reject anything else so the
    // frontend can't smuggle tool/assistant content into a user message.
    let images = images.unwrap_or_default();
    validate_send_images(&images)?;
    let (target_pool, session) =
        session_in_workspace(&core.state, &workspace_id, &session_id).await?;
    provider_connection(&core.state, &connection_id)?;
    let mut content = vec![ContentPart::Text { text: message }];
    content.extend(images);
    let deps = AssistantDeps {
        workspace_id,
        pool: target_pool,
        state: core.state,
        host: core.host,
    };
    let sent = dispatcher::send_message(&deps, &session, content, &connection_id).await?;
    Ok(AssistantSendMessageResult {
        session,
        message: sent.message,
        run: sent.run,
        queued: sent.queued,
    })
}

pub async fn compact_session(
    core: Core,
    params: SessionConnection,
) -> Result<AssistantCompactionResult, String> {
    let SessionConnection {
        workspace_id,
        session_id,
        connection_id,
    } = params;
    let (target_pool, mut session) =
        session_in_workspace(&core.state, &workspace_id, &session_id).await?;
    let connection = provider_connection(&core.state, &connection_id)?;
    if repository::active_run_id(&target_pool, &session.id)
        .await?
        .is_some()
    {
        return Err("Wait for the current assistant run to finish before compacting.".to_string());
    }

    let summary_working_dir = core.state.workspace_root(&workspace_id);
    // The attempt's deadline also covers loading its history.
    let deadline = crate::assistant::compaction::attempt_deadline();
    let emit = |session: &AssistantSession, event: AssistantUiEvent| {
        let _ = emit_event(core.host.as_ref(), &workspace_id, session, None, event);
    };
    // The workspace session's connection as selected now: switching the
    // session to another connection supersedes this summary even while
    // this one stays configured.
    let current_connection = || {
        let selected = crate::commands::workspace::workspace_preferred_connection_id(
            &core.state,
            &workspace_id,
        )
        .ok()
        .flatten();
        if selected.as_deref() == Some(connection_id.as_str()) {
            provider_connection(&core.state, &connection_id).ok()
        } else {
            None
        }
    };
    let route = AttemptRoute {
        pool: &target_pool,
        connection: &connection,
        summary_working_dir: summary_working_dir.as_deref(),
        run_id: None,
        summary_order_key: None,
        emit: &emit,
        current_connection: &current_connection,
        deadline,
    };
    // Manual compaction ignores pauses and keeps the newest 20,000 tokens;
    // only the summary route's allowance matters here.
    let budget = CompactionBudget::for_connection(&connection, "", &[]);
    let outcome = crate::assistant::compaction_service::run_manual_compaction(
        &route,
        &mut session,
        budget,
        &RetryHooks::silent(&CancellationToken::new()),
        &mut RunAttempts::default(),
    )
    .await;

    match outcome {
        AttemptOutcome::Committed(outcome) => Ok(AssistantCompactionResult {
            compaction: Some(outcome.compaction),
            summary_message: Some(outcome.summary_message),
        }),
        AttemptOutcome::NothingToCompact | AttemptOutcome::NotDue | AttemptOutcome::Paused => {
            Ok(AssistantCompactionResult {
                compaction: None,
                summary_message: None,
            })
        }
        // The `failed` update was emitted; the error is a fixed sentence.
        AttemptOutcome::Failed(error) => Err(error.message().to_string()),
    }
}

/// When automatic compaction of the session's route (this connection and its
/// current model) is paused after a failure, the epoch ms the pause ends.
pub async fn compaction_pause(
    core: Core,
    params: SessionConnection,
) -> Result<Option<i64>, String> {
    let (target_pool, session) =
        session_in_workspace(&core.state, &params.workspace_id, &params.session_id).await?;
    let connection = provider_connection(&core.state, &params.connection_id)?;
    crate::assistant::compaction_pause::active_pause(
        &target_pool,
        &session.id,
        &connection,
        repository::now_ms(),
    )
    .await
}

/// Delete a user message that is still waiting in the queue (written while
/// a run was active, not yet picked up). Atomic against delivery: if a run
/// grabbed it in the meantime, this errors and the message stays. Emits
/// `MessageDeleted` on success so every open view drops it.
pub async fn delete_queued_message(core: Core, params: OneMessage) -> Result<(), String> {
    let OneMessage {
        workspace_id,
        session_id,
        message_id,
    } = params;
    let (target_pool, session) =
        session_in_workspace(&core.state, &workspace_id, &session_id).await?;
    let deleted =
        signals::delete_pending_user_message(&target_pool, &session.id, &message_id).await?;
    if !deleted {
        return Err(
            "This message was already picked up by the agent and can no longer be removed."
                .to_string(),
        );
    }
    emit_event(
        core.host.as_ref(),
        &workspace_id,
        &session,
        None,
        AssistantUiEvent::MessageDeleted { message_id },
    )?;
    Ok(())
}

/// Edit the text of a user message that is still waiting in the queue
/// (written while a run was active, not yet picked up). Atomic against
/// delivery: if a run grabbed it in the meantime, this errors and the
/// message stays as-is. Emits `AssistantMessageUpdated` on success so every
/// open view swaps in the new text.
pub async fn edit_queued_message(core: Core, params: EditQueuedMessage) -> Result<(), String> {
    let EditQueuedMessage {
        workspace_id,
        session_id,
        message_id,
        text,
    } = params;
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("A queued message can't be empty — delete it instead.".to_string());
    }
    let (target_pool, session) =
        session_in_workspace(&core.state, &workspace_id, &session_id).await?;
    let updated =
        signals::edit_pending_user_message(&target_pool, &session.id, &message_id, text).await?;
    let Some(message) = updated else {
        return Err(
            "This message was already picked up by the agent and can no longer be edited."
                .to_string(),
        );
    };
    emit_event(
        core.host.as_ref(),
        &workspace_id,
        &session,
        None,
        AssistantUiEvent::AssistantMessageUpdated { message },
    )?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantSubmitUserInputRequest {
    /// Matches the `pending_id` carried on the `AskUserRequested` event.
    pub pending_id: String,
    /// The user's answer text. For option-bearing questions this is the
    /// selected option's label (or the "Other" free-text). For free-text
    /// questions it's the textarea contents.
    pub answer: String,
    /// 0-based index into the question's `options` array when the user
    /// picked a structured option (rather than typing free text via
    /// "Other"). Omitted for plain-text questions.
    #[serde(default)]
    pub selected_option_index: Option<usize>,
    /// Multi-select questions: every picked option's 0-based index, in
    /// option order. Omitted for single-select / free-text questions.
    #[serde(default)]
    pub selected_option_indexes: Option<Vec<usize>>,
}

/// Deliver an answer from the FE back to the blocking `ask_user` tool
/// invocation identified by `pending_id`. Errors when no pending entry
/// matches (e.g. the run already ended or the user submitted twice).
pub fn submit_user_input(request: AssistantSubmitUserInputRequest) -> Result<(), String> {
    ask_user::submit_answer(
        &request.pending_id,
        AskUserAnswer {
            text: request.answer,
            selected_option_index: request.selected_option_index,
            selected_option_indexes: request.selected_option_indexes,
        },
    )
}

/// The workspace's `ask_user` questions still awaiting an answer, so a
/// reloaded webview can re-render their answer panels.
pub fn list_pending_asks(params: OneWorkspace) -> Vec<ask_user::PendingAsk> {
    ask_user::pending_for_workspace(&params.workspace_id)
}

pub async fn cancel_run(core: Core, params: OneRun) -> Result<AssistantRun, String> {
    let OneRun {
        workspace_id,
        run_id,
    } = params;
    let (target_pool, run) = run_in_workspace(&core.state, &workspace_id, &run_id).await?;
    let run = run_to_stop(&target_pool, run).await?;
    let run_id = run.id.clone();

    if run.status.is_terminal() {
        return Ok(run);
    }

    // A task's run stops through the task, so the stop is durable and the
    // cycle ends `stopped`.
    let task = workspace_tasks_repo::load_task_for_session(&target_pool, &run.session_id).await?;
    if let Some(task) = task {
        let deps = AssistantDeps {
            workspace_id,
            pool: target_pool.clone(),
            state: core.state,
            host: core.host,
        };
        workspace_tasks::stop_task(&deps, &task.id).await?;
        return Ok(repository::get_run(&target_pool, &run_id)
            .await?
            .unwrap_or(run));
    }

    if runtime::cancel_run(&run_id) {
        return Ok(run);
    }

    let session = repository::get_session(&target_pool, &run.session_id)
        .await?
        .ok_or_else(|| format!("Assistant session not found: {}", run.session_id))?;

    let cancelled =
        repository::update_run_status(&target_pool, &run_id, RunStatus::Cancelled, None).await?;

    emit_event(
        core.host.as_ref(),
        &workspace_id,
        &session,
        Some(&run_id),
        AssistantUiEvent::RunCancelled {
            run: cancelled.clone(),
        },
    )?;

    Ok(cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::host_tests::TestHost;
    use crate::assistant::repository::CreateRunParams;
    use crate::assistant::types::{AuthMode, ProviderConnection, RunTrigger, ToolCallStatus};
    use crate::commands::path_grants::approval_destination_tests::{
        Fixture, OTHER_WORKSPACE_ID, WORKSPACE_ID,
    };
    use crate::core::methods::tests::call;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn session_and_run_lookups_read_only_the_named_workspace() {
        let temp = tempfile::tempdir().expect("temp dir");
        let (_a_tmp, a) = crate::db::test_support::workspace_pool().await;
        let (_b_tmp, b) = crate::db::test_support::workspace_pool().await;
        let session = repository::create_session(&b, Default::default())
            .await
            .expect("session");
        let run = repository::create_run(
            &b,
            CreateRunParams {
                session_id: session.id.clone(),
                status: RunStatus::Running,
                trigger: RunTrigger::UserMessage,
                connection_id: "conn".to_string(),
                protocol_id: "claude-code".to_string(),
                model_id: String::new(),
                error: None,
            },
        )
        .await
        .expect("run");
        let mut index = crate::workspace_index::WorkspaceIndex::default();
        index.attach_pool("ws-a".to_string(), a);
        index.attach_pool("ws-b".to_string(), b);
        let config_manager = crate::ConfigManager::new_for_tests(
            Default::default(),
            temp.path().join("config.json"),
        );
        let state = AppState::new_for_tests(config_manager, index).expect("app state");

        let missing = session_in_workspace(&state, "ws-a", &session.id).await;
        assert!(missing.is_err(), "workspace A must not find B's session");
        let (_, found) = session_in_workspace(&state, "ws-b", &session.id)
            .await
            .expect("workspace B owns the session");
        assert_eq!(found.id, session.id);

        let missing = run_in_workspace(&state, "ws-a", &run.id).await;
        assert!(missing.is_err(), "workspace A must not find B's run");
        let (_, found) = run_in_workspace(&state, "ws-b", &run.id)
            .await
            .expect("workspace B owns the run");
        assert_eq!(found.id, run.id);
    }

    /// The core over two workspaces in a temporary directory, with one
    /// provider connection, `conn`.
    fn core_with_connection(fixture: &Fixture) -> Core {
        let connection = ProviderConnection {
            id: "conn".into(),
            name: "conn".into(),
            protocol_id: "openai".into(),
            provider_id: "openai".into(),
            auth_mode: AuthMode::DeveloperApiKey,
            base_url: None,
            secret_ref: "unused".into(),
            model_id: "model-1".into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        };
        fixture
            .state
            .config_manager
            .lock()
            .unwrap()
            .add_provider_connection(connection)
            .unwrap();
        Core {
            state: fixture.state.clone(),
            host: TestHost::without_user(),
        }
    }

    async fn say(pool: &DbPool, session_id: &str, content: Vec<ContentPart>) -> AssistantMessage {
        let params = repository::CreateMessageParams {
            run_id: None,
            session_id: session_id.to_string(),
            role: crate::assistant::types::MessageRole::User,
            content,
            provider_metadata: None,
        };
        repository::create_message(pool, params).await.unwrap()
    }

    async fn start_run(pool: &DbPool, session_id: &str) -> AssistantRun {
        let params = CreateRunParams {
            session_id: session_id.to_string(),
            status: RunStatus::Running,
            trigger: RunTrigger::UserMessage,
            connection_id: "conn".to_string(),
            protocol_id: "openai".to_string(),
            model_id: "model-1".to_string(),
            error: None,
        };
        repository::create_run(pool, params).await.unwrap()
    }

    fn text(text: &str) -> Vec<ContentPart> {
        vec![ContentPart::Text { text: text.into() }]
    }

    #[tokio::test]
    async fn the_window_reads_a_conversation_by_method_name() {
        let fixture = Fixture::new();
        let core = core_with_connection(&fixture);
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let other = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let first = say(&pool, &session.id, text("first")).await;
        let second = say(&pool, &session.id, text("second")).await;
        say(&pool, &other.id, text("elsewhere")).await;
        let run = start_run(&pool, &session.id).await;

        let read = |method: &'static str, workspace_id: &str| {
            let params = json!({ "workspaceId": workspace_id, "sessionId": session.id });
            call(&core, method, params)
        };
        assert_eq!(
            read("assistant_get_session", WORKSPACE_ID).await.unwrap()["id"],
            json!(session.id)
        );
        assert_eq!(
            read("assistant_count_session_messages", WORKSPACE_ID).await,
            Ok(json!(2))
        );
        let runs = read("assistant_list_runs", WORKSPACE_ID).await.unwrap();
        assert_eq!(runs.as_array().unwrap().len(), 1);
        assert_eq!(runs[0]["id"], json!(run.id));
        for method in ["assistant_count_session_messages", "assistant_list_runs"] {
            assert_eq!(
                read(method, OTHER_WORKSPACE_ID).await,
                Err(json!(format!(
                    "Assistant session not found: {}",
                    session.id
                ))),
                "another workspace must not read this session"
            );
        }

        let message = json!({
            "workspaceId": WORKSPACE_ID, "sessionId": session.id, "messageId": first.id,
        });
        assert_eq!(
            call(&core, "assistant_get_message", message).await,
            Ok(json!(first))
        );

        // The next page starts at the cursor the last one returned.
        let page = |before: Value, limit: Value| {
            let request = json!({
                "workspaceId": WORKSPACE_ID,
                "sessionId": session.id,
                "before": before,
                "limit": limit,
            });
            call(
                &core,
                "assistant_load_session_messages_page",
                json!({ "request": request }),
            )
        };
        let newest = page(Value::Null, json!(1)).await.unwrap();
        assert_eq!(newest["messages"], json!([second]));
        assert_eq!(newest["totalCount"], 2);
        let older = page(newest["nextCursor"].clone(), Value::Null)
            .await
            .unwrap();
        assert_eq!(older["messages"], json!([first]));
        assert_eq!(older["hasMore"], false);
    }

    #[tokio::test]
    async fn the_window_reads_a_whole_tool_call_by_method_name() {
        let fixture = Fixture::new();
        let core = core_with_connection(&fixture);
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let run = start_run(&pool, &session.id).await;
        let tool_call = repository::CreateToolCallParams {
            id: "tool-1".into(),
            provider_call_id: None,
            run_id: run.id.clone(),
            session_id: session.id.clone(),
            tool_name: "bash_exec".into(),
            params: json!({ "command": "ls" }),
            status: ToolCallStatus::Running,
        };
        repository::create_tool_call(&pool, tool_call)
            .await
            .unwrap();
        repository::update_tool_call(
            &pool,
            "tool-1",
            ToolCallStatus::Completed,
            Some(&json!({ "stdout": "a.md" })),
            None,
        )
        .await
        .unwrap();

        let read = |method, tool_call_id: &str| {
            let params = json!({
                "workspaceId": WORKSPACE_ID, "sessionId": session.id, "toolCallId": tool_call_id,
            });
            call(&core, method, params)
        };
        assert_eq!(
            read("assistant_get_tool_call_input", "tool-1").await,
            Ok(json!({ "command": "ls" }))
        );
        assert_eq!(
            read("assistant_get_tool_call_result", "tool-1").await,
            Ok(json!({ "stdout": "a.md" }))
        );
        assert_eq!(
            read("assistant_get_tool_call_result", "gone").await,
            Err(json!("Tool call not found in session: gone"))
        );
    }

    #[tokio::test]
    async fn the_window_reads_a_connections_state_by_method_name() {
        let fixture = Fixture::new();
        let core = core_with_connection(&fixture);
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let connection = provider_connection(&fixture.state, "conn").unwrap();
        let paused_until = crate::assistant::compaction_pause::start_pause_on(
            &mut pool.acquire().await.unwrap(),
            &session.id,
            &connection,
            repository::now_ms(),
        )
        .await
        .unwrap();

        let supports_images = |id: &str| {
            let params = json!({ "connectionId": id });
            call(&core, "assistant_connection_supports_images", params)
        };
        assert_eq!(supports_images("conn").await, Ok(json!(true)));
        assert_eq!(
            supports_images("gone").await,
            Err(json!("Provider connection not found: gone"))
        );
        let pause = json!({
            "workspaceId": WORKSPACE_ID, "sessionId": session.id, "connectionId": "conn",
        });
        assert_eq!(
            call(&core, "assistant_compaction_pause", pause).await,
            Ok(json!(paused_until))
        );
    }

    /// The events the window received, without their envelopes.
    fn events(host: &TestHost) -> Vec<Value> {
        let envelopes = host.conversation().into_iter();
        envelopes
            .map(|envelope| envelope["event"].clone())
            .collect()
    }

    #[tokio::test]
    async fn a_message_sent_during_a_run_waits_and_can_be_edited_or_deleted() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            host: host.clone(),
            ..core_with_connection(&fixture)
        };
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let run = start_run(&pool, &session.id).await;
        let send = |images: Value| {
            let params = json!({
                "workspaceId": WORKSPACE_ID,
                "sessionId": session.id,
                "message": "and this",
                "connectionId": "conn",
                "images": images,
            });
            call(&core, "assistant_send_message", params)
        };

        let sent = send(json!([image()])).await.unwrap();
        assert_eq!(sent["queued"], true);
        assert_eq!(sent["run"]["id"], json!(run.id));
        let mut content = text("and this");
        content.push(image());
        assert_eq!(sent["message"]["content"], json!(content));
        let second = send(Value::Null).await.unwrap();
        assert_eq!(second["message"]["content"], json!(text("and this")));

        let edit = |message: &Value, new_text: &str| {
            let params = json!({
                "workspaceId": WORKSPACE_ID,
                "sessionId": session.id,
                "messageId": message["id"],
                "text": new_text,
            });
            call(&core, "assistant_edit_queued_message", params)
        };
        let delete = |message: &Value| {
            let params = json!({
                "workspaceId": WORKSPACE_ID,
                "sessionId": session.id,
                "messageId": message["id"],
            });
            call(&core, "assistant_delete_queued_message", params)
        };
        let (first, second) = (&sent["message"], &second["message"]);
        assert_eq!(edit(first, " better ").await, Ok(Value::Null));
        assert_eq!(delete(second).await, Ok(Value::Null));
        let saved = repository::list_messages(&pool, &session.id).await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(json!(saved[0].id), first["id"]);
        assert_eq!(json!(saved[0].content), json!(text("better")));

        let published = events(&host);
        let kinds: Vec<_> = published.iter().map(|event| &event["type"]).collect();
        assert_eq!(
            kinds,
            [
                "message_created",
                "message_created",
                "assistant_message_updated",
                "message_deleted"
            ]
        );
        assert_eq!(published[2]["payload"]["message"], json!(saved[0]));
        assert_eq!(published[3]["payload"]["message_id"], second["id"]);
        for envelope in host.conversation() {
            assert_eq!(envelope["workspaceId"], WORKSPACE_ID);
            assert_eq!(envelope["sessionId"], json!(session.id));
        }

        assert_eq!(
            edit(first, "  ").await,
            Err(json!(
                "A queued message can't be empty — delete it instead."
            ))
        );
        assert_eq!(
            edit(second, "late").await,
            Err(json!(
                "This message was already picked up by the agent and can no longer be edited."
            ))
        );
        assert_eq!(
            delete(second).await,
            Err(json!(
                "This message was already picked up by the agent and can no longer be removed."
            ))
        );
        assert_eq!(events(&host).len(), 4, "a refusal publishes nothing");
    }

    #[tokio::test]
    async fn a_refused_send_saves_and_publishes_nothing() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            host: host.clone(),
            ..core_with_connection(&fixture)
        };
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let send = |workspace_id: &str, connection_id: &str, images: Vec<ContentPart>| {
            let params = json!({
                "workspaceId": workspace_id,
                "sessionId": session.id,
                "message": "go",
                "connectionId": connection_id,
                "images": images,
            });
            call(&core, "assistant_send_message", params)
        };

        let refused = send(WORKSPACE_ID, "conn", vec![image_with_path("/etc/passwd")]).await;
        let error = refused.unwrap_err();
        assert!(
            error.as_str().unwrap().contains("image-store reference"),
            "{error}"
        );
        assert_eq!(
            send(OTHER_WORKSPACE_ID, "conn", vec![]).await,
            Err(json!(format!(
                "Assistant session not found: {}",
                session.id
            )))
        );
        assert_eq!(
            send(WORKSPACE_ID, "gone", vec![]).await,
            Err(json!("Provider connection not found: gone"))
        );
        assert_eq!(
            repository::count_session_messages(&pool, &session.id).await,
            Ok(0)
        );
        assert!(host.conversation().is_empty());
    }

    #[tokio::test]
    async fn stop_signals_a_live_run_and_ends_one_that_nothing_is_running() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            host: host.clone(),
            ..core_with_connection(&fixture)
        };
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let run = start_run(&pool, &session.id).await;
        let stop = |run_id: &str| {
            let params = json!({ "workspaceId": WORKSPACE_ID, "runId": run_id });
            call(&core, "assistant_cancel_run", params)
        };

        let live =
            runtime::register_run(runtime::LiveRunKey::new(WORKSPACE_ID, &session.id), &run.id);
        assert_eq!(stop(&run.id).await, Ok(json!(run)));
        assert!(live.token().is_cancelled());
        assert!(
            host.conversation().is_empty(),
            "the run itself publishes its end"
        );
        drop(live);

        let stopped = stop(&run.id).await.unwrap();
        assert_eq!(stopped["status"], "cancelled");
        let [event] = &host.conversation()[..] else {
            panic!("one event: {:?}", host.conversation());
        };
        assert_eq!(event["workspaceId"], WORKSPACE_ID);
        assert_eq!(event["sessionId"], json!(session.id));
        assert_eq!(event["runId"], json!(run.id));
        assert_eq!(
            event["event"],
            json!({ "type": "run_cancelled", "payload": { "run": stopped } })
        );

        assert_eq!(stop(&run.id).await, Ok(stopped), "it already ended");
        assert_eq!(
            stop("gone").await,
            Err(json!("Assistant run not found: gone"))
        );
        assert_eq!(host.conversation().len(), 1);
    }

    #[tokio::test]
    async fn compacting_waits_for_the_run_and_does_nothing_to_a_short_conversation() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            host: host.clone(),
            ..core_with_connection(&fixture)
        };
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        say(&pool, &session.id, text("short")).await;
        let run = start_run(&pool, &session.id).await;
        let compact = |connection_id: &str| {
            let params = json!({
                "workspaceId": WORKSPACE_ID,
                "sessionId": session.id,
                "connectionId": connection_id,
            });
            call(&core, "assistant_compact_session", params)
        };

        assert_eq!(
            compact("gone").await,
            Err(json!("Provider connection not found: gone"))
        );
        assert_eq!(
            compact("conn").await,
            Err(json!(
                "Wait for the current assistant run to finish before compacting."
            ))
        );
        repository::complete_run(&pool, &run.id, RunStatus::Completed, None, None)
            .await
            .unwrap();
        assert_eq!(compact("conn").await, Ok(json!({})));
        assert!(host.conversation().is_empty());
    }

    #[tokio::test]
    async fn clearing_a_conversation_waits_for_its_run_and_removes_only_its_images() {
        let fixture = Fixture::new();
        let core = core_with_connection(&fixture);
        let pool = fixture.state.workspace_db(WORKSPACE_ID).await.unwrap();
        let store = |bytes: &[u8]| {
            let stored =
                crate::assistant::image_store::store_image(&fixture.root, bytes, "image/png", None)
                    .unwrap();
            image_with_path(&stored.path)
        };
        let file_of = |part: &ContentPart| match part {
            ContentPart::Image { path, .. } => fixture.root.join(path),
            other => panic!("not an image: {other:?}"),
        };
        let (cleared, kept) = (store(b"cleared"), store(b"kept"));
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let other = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        say(&pool, &session.id, vec![cleared.clone()]).await;
        say(&pool, &other.id, vec![kept.clone()]).await;
        let run = start_run(&pool, &session.id).await;
        let clear = || {
            let params = json!({ "workspaceId": WORKSPACE_ID, "sessionId": session.id });
            call(&core, "assistant_delete_session", params)
        };

        assert_eq!(
            clear().await,
            Err(json!(
                "Wait for the current assistant run to finish before clearing the conversation."
            ))
        );
        assert!(file_of(&cleared).exists());

        repository::complete_run(&pool, &run.id, RunStatus::Completed, None, None)
            .await
            .unwrap();
        assert_eq!(clear().await, Ok(json!(true)));
        assert!(repository::get_session(&pool, &session.id)
            .await
            .unwrap()
            .is_none());
        assert!(!file_of(&cleared).exists());
        assert!(file_of(&kept).exists());
    }

    #[tokio::test]
    async fn the_window_lists_and_answers_questions_by_method_name() {
        let fixture = Fixture::new();
        let core = core_with_connection(&fixture);
        // The registry is shared by every test: ids no other test uses.
        let workspace_id = "ws-asks-by-method-name";
        let pending_id = "ask-by-method-name";
        let (_registered, mut answer) = ask_user::register_for_test(ask_user::PendingAsk {
            pending_id: pending_id.into(),
            workspace_id: workspace_id.into(),
            session_id: "session-asks-by-method-name".into(),
            question: "Which?".into(),
            options: None,
            multi_select: true,
            extra_context: None,
            requested_at: 1,
        });
        let asks = || {
            let params = json!({ "workspaceId": workspace_id });
            call(&core, "assistant_list_pending_asks", params)
        };
        let submit = || {
            let request = json!({
                "pendingId": pending_id,
                "answer": "A, C",
                "selectedOptionIndex": null,
                "selectedOptionIndexes": [0, 2],
            });
            call(
                &core,
                "assistant_submit_user_input",
                json!({ "request": request }),
            )
        };

        assert_eq!(asks().await.unwrap()[0]["pendingId"], pending_id);
        assert_eq!(submit().await, Ok(Value::Null));
        let ask_user::AskUserOutcome::Answer(answer) = answer.try_recv().unwrap() else {
            panic!("not an answer");
        };
        assert_eq!(answer.text, "A, C");
        assert_eq!(answer.selected_option_index, None);
        assert_eq!(answer.selected_option_indexes, Some(vec![0, 2]));

        assert_eq!(asks().await, Ok(json!([])));
        assert_eq!(
            submit().await,
            Err(json!(format!("No pending ask_user with id `{pending_id}`")))
        );
    }

    #[tokio::test]
    async fn stop_naming_an_ended_run_is_for_the_run_active_in_its_conversation() {
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        let run_in = |session_id: String| {
            repository::create_run(
                &pool,
                CreateRunParams {
                    session_id,
                    status: RunStatus::Running,
                    trigger: RunTrigger::UserMessage,
                    connection_id: "conn".to_string(),
                    protocol_id: "claude-code".to_string(),
                    model_id: String::new(),
                    error: None,
                },
            )
        };
        let session = repository::create_session(&pool, Default::default())
            .await
            .expect("session");
        let other = repository::create_session(&pool, Default::default())
            .await
            .expect("other session");
        let elsewhere = run_in(other.id.clone()).await.expect("run elsewhere");

        let first = run_in(session.id.clone()).await.expect("first run");
        let stop = run_to_stop(&pool, first.clone()).await.expect("stop");
        assert_eq!(stop.id, first.id, "a running run is the one to stop");

        let ended = repository::complete_run(&pool, &first.id, RunStatus::Completed, None, None)
            .await
            .expect("end the first run");
        let stop = run_to_stop(&pool, ended.clone()).await.expect("stop");
        assert_eq!(stop.id, first.id, "nothing else runs in this conversation");

        let next = run_in(session.id.clone()).await.expect("next run");
        let stop = run_to_stop(&pool, ended).await.expect("stop");
        assert_eq!(stop.id, next.id, "the run active now, not the ended one");
        assert_ne!(stop.id, elsewhere.id);
    }

    #[tokio::test]
    async fn message_in_session_rejects_another_sessions_message() {
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        let owner = repository::create_session(&pool, Default::default())
            .await
            .expect("owner session");
        let other = repository::create_session(&pool, Default::default())
            .await
            .expect("other session");
        let stored = repository::create_message(
            &pool,
            repository::CreateMessageParams {
                run_id: None,
                session_id: owner.id.clone(),
                role: crate::assistant::types::MessageRole::User,
                content: vec![ContentPart::Text {
                    text: "full text".into(),
                }],
                provider_metadata: None,
            },
        )
        .await
        .expect("message");

        let found = message_in_session(&pool, &owner.id, &stored.id)
            .await
            .expect("owner session reads its message");
        assert_eq!(found.id, stored.id);
        assert_eq!(json!(found.content), json!(stored.content));

        let foreign = message_in_session(&pool, &other.id, &stored.id).await;
        assert!(
            foreign.is_err(),
            "another session must not read the message"
        );
        let missing = message_in_session(&pool, &owner.id, "no-such-id").await;
        assert!(missing.is_err());
    }

    fn image() -> ContentPart {
        ContentPart::Image {
            id: "img-1".into(),
            path: ".clai/images/00000000-0000-4000-8000-000000000000.png".into(),
            media_type: "image/png".into(),
            filename: None,
            width: None,
            height: None,
        }
    }

    fn image_with_path(path: &str) -> ContentPart {
        ContentPart::Image {
            id: "img-x".into(),
            path: path.into(),
            media_type: "image/png".into(),
            filename: None,
            width: None,
            height: None,
        }
    }

    fn message(created_at: i64) -> AssistantMessage {
        AssistantMessage {
            origin: Default::default(),
            id: format!("msg-{created_at}"),
            session_id: "sess-1".into(),
            role: crate::assistant::types::MessageRole::User,
            content: Vec::new(),
            created_at,
            order_key: created_at,
            provider_metadata: None,
        }
    }

    fn ids(page: &[AssistantMessage]) -> Vec<&str> {
        page.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn build_message_page_marks_has_more_from_the_extra_row() {
        let newest_first = vec![message(5), message(4), message(3), message(2)];
        let (page, has_more, cursor) = build_message_page(newest_first, 3);
        assert!(has_more);
        assert_eq!(ids(&page), ["msg-3", "msg-4", "msg-5"]);
        assert_eq!(
            cursor,
            Some(AssistantMessageCursor {
                session_id: "sess-1".into(),
                created_at: 3,
                order_key: 3,
                message_id: "msg-3".into(),
            })
        );
    }

    #[test]
    fn build_message_page_without_extra_row_is_the_last_page() {
        let newest_first = vec![message(3), message(2), message(1)];
        let (page, has_more, cursor) = build_message_page(newest_first, 3);
        assert!(!has_more);
        assert_eq!(cursor, None);
        assert_eq!(ids(&page), ["msg-1", "msg-2", "msg-3"]);
    }

    #[test]
    fn build_message_page_of_empty_session() {
        let (page, has_more, cursor) = build_message_page(Vec::new(), 3);
        assert!(page.is_empty());
        assert!(!has_more);
        assert_eq!(cursor, None);
    }

    #[test]
    fn validate_send_images_accepts_only_images() {
        assert!(validate_send_images(&[]).is_ok());
        assert!(validate_send_images(&[image(), image()]).is_ok());
    }

    #[test]
    fn validate_send_images_rejects_non_store_paths() {
        // Absolute path → the arbitrary-file-read/exfiltration vector.
        let err = validate_send_images(&[image_with_path("/etc/passwd")]).unwrap_err();
        assert!(err.contains("image-store reference"), "got: {err}");
        // Parent-dir traversal → rejected.
        assert!(validate_send_images(&[image_with_path("../../secret.png")]).is_err());
        // Non-UUID stem under the store → rejected.
        assert!(validate_send_images(&[image_with_path(".clai/images/passwd.png")]).is_err());
    }

    #[test]
    fn validate_send_images_rejects_non_image_parts() {
        let err = validate_send_images(&[
            image(),
            ContentPart::Text {
                text: "sneaky".into(),
            },
        ])
        .unwrap_err();
        assert!(err.contains("only accepts image attachments"));

        assert!(validate_send_images(&[ContentPart::ToolResult {
            tool_call_id: "t1".into(),
            provider_call_id: None,
            payload: json!({}),
            started_at: None,
            completed_at: None,
        }])
        .is_err());
    }

    #[test]
    fn resolve_session_image_files_joins_root_and_relative_paths() {
        use std::path::Path;
        let root = Path::new("/workspaces/foo");
        let mut paths = HashSet::new();
        paths.insert(".clai/images/uuid-a.png".to_string());
        paths.insert(".clai/images/uuid-b.jpg".to_string());
        let files = resolve_session_image_files(root, &paths);
        // Normalize Windows `\` to `/` so the assertion is separator-agnostic
        // (no-op on Unix). `root.join(p)` yields `\` joins on Windows.
        let mut display: Vec<String> = files
            .iter()
            .map(|p| p.display().to_string().replace('\\', "/"))
            .collect();
        display.sort();
        assert_eq!(
            display,
            vec![
                "/workspaces/foo/.clai/images/uuid-a.png".to_string(),
                "/workspaces/foo/.clai/images/uuid-b.jpg".to_string(),
            ]
        );
    }

    #[test]
    fn resolve_session_image_files_is_a_noop_for_empty_set() {
        use std::path::Path;
        let files = resolve_session_image_files(Path::new("/anywhere"), &HashSet::new());
        assert!(files.is_empty());
    }
}
