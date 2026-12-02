use chrono::Utc;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use ts_rs::TS;

use crate::assistant::display;
use crate::assistant::tools::ask_user::AskUserOption;
use crate::assistant::types::{
    AssistantCompaction, AssistantMessage, AssistantRun, AssistantSession, MessageId, RunId,
    ToolInvocation,
};
use crate::assistant::workspace_tasks_repo::WorkspaceTaskResponse;

pub const ASSISTANT_EVENT_NAME: &str = "assistant://event";

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum AssistantUiEvent {
    SessionCreated {
        session: Box<AssistantSession>,
    },
    MessageCreated {
        message: AssistantMessage,
    },
    /// A message was removed from the conversation: a user message whose
    /// run failed before the provider produced anything (connection error,
    /// usage limit, CLI spawn failure), the empty assistant placeholder
    /// created for that run, or a queued message the user deleted before
    /// pickup. The FE drops it from session state — there's no point
    /// showing a message that never got an answer; the typed text stays
    /// recoverable via the input's history (↑).
    MessageDeleted {
        message_id: MessageId,
    },
    /// Messages that were sitting in the queue ("Queued" chip in the UI)
    /// have been handed to a run. The FE clears their queued markers —
    /// from here on they're ordinary conversation messages.
    QueuedMessagesDelivered {
        message_ids: Vec<MessageId>,
    },
    SessionCompacted {
        compaction: AssistantCompaction,
        summary_message: AssistantMessage,
    },
    RunQueued {
        run: AssistantRun,
    },
    RunStarted {
        run: AssistantRun,
    },
    AssistantDelta {
        message_id: MessageId,
        text: String,
    },
    AssistantThinkingDelta {
        message_id: MessageId,
        text: String,
    },
    AssistantMessageCompleted {
        message: AssistantMessage,
    },
    /// Emitted mid-turn when an assistant message's persisted content
    /// has grown (e.g. a Claude Code stream just added a `ToolUse`
    /// part). The frontend should swap the message's `content` for the
    /// new version so live tool-call rendering doesn't have to wait for
    /// the turn-final `AssistantMessageCompleted`. Distinct from
    /// `*Completed` so the streaming-state UI (spinner, "writing…")
    /// stays on until the run actually ends.
    AssistantMessageUpdated {
        message: AssistantMessage,
    },
    ToolCallStarted {
        tool_call: ToolInvocation,
    },
    ToolCallCompleted {
        tool_call: ToolInvocation,
    },
    ToolCallFailed {
        tool_call: ToolInvocation,
    },
    RunCompleted {
        run: AssistantRun,
    },
    RunFailed {
        run: AssistantRun,
    },
    RunCancelled {
        run: AssistantRun,
    },
    /// A provider request failed with a transient error; attempt `attempt`
    /// of `max_attempts` starts after `delay_ms` unless the run is stopped.
    RunRetrying {
        run_id: RunId,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u32,
    },
    /// The `ask_user` tool is awaiting a human answer. The FE renders an
    /// inline answer block (radios — or checkboxes when `multi_select` —
    /// for options, textarea for free text) keyed by `pending_id` and
    /// submits via `assistant_submit_user_input`.
    AskUserRequested {
        pending_id: String,
        question: String,
        options: Option<Vec<AskUserOption>>,
        /// When true the user may pick any number of options.
        #[serde(default)]
        multi_select: bool,
        extra_context: Option<String>,
    },
    /// The `ask_user` tool has received the user's answer; the inline
    /// block can be cleared.
    AskUserResolved {
        pending_id: String,
    },
    /// A workspace task changed status. The envelope's session is the
    /// task's own session.
    TaskUpdated {
        task: Box<WorkspaceTaskResponse>,
    },
    /// A manual "Run now" found the session busy and was skipped.
    #[serde(rename_all = "camelCase")]
    RunSkipped {
        reason: RunSkipReason,
        active_run_id: Option<RunId>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum RunSkipReason {
    SessionBusy,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantEventEnvelope {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// The workspace this session belongs to. Lets the frontend map
    /// run-lifecycle events (RunStarted/RunCompleted) back to a
    /// workspace card without having to track session→workspace itself.
    pub workspace_id: String,
    pub timestamp: i64,
    pub event: AssistantUiEvent,
}

pub fn emit_event(
    app: &AppHandle,
    workspace_id: &str,
    session: &AssistantSession,
    run_id: Option<&str>,
    event: AssistantUiEvent,
) -> Result<(), String> {
    emit_event_typed(app, workspace_id, session, run_id, event)
        .map_err(|e| format!("Failed to emit assistant event: {}", e))
}

pub(crate) fn emit_event_typed(
    app: &AppHandle,
    workspace_id: &str,
    session: &AssistantSession,
    run_id: Option<&str>,
    event: AssistantUiEvent,
) -> tauri::Result<()> {
    if matches!(
        event,
        AssistantUiEvent::AskUserRequested { .. } | AssistantUiEvent::AskUserResolved { .. }
    ) {
        crate::attention_notifications::AttentionNotifications::schedule_refresh(app, workspace_id);
    }
    let envelope = AssistantEventEnvelope {
        session_id: session.id.clone(),
        run_id: run_id.map(str::to_string),
        workspace_id: workspace_id.to_string(),
        timestamp: Utc::now().timestamp_millis(),
        event: display::event(event),
    };

    app.emit(ASSISTANT_EVENT_NAME, envelope)
}
