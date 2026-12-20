use chrono::Utc;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use ts_rs::TS;

use crate::assistant::display;
use crate::assistant::tools::ask_user::AskUserOption;
use crate::assistant::types::{
    AssistantCompaction, AssistantMessage, AssistantRun, AssistantSession, CompactionTrigger,
    MessageId, RunId, ToolInvocation,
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
    /// Progress of one compaction attempt, manual or automatic; see
    /// [`CompactionUpdate`]. Shown outside the transcript.
    CompactionUpdate {
        update: CompactionUpdate,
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

/// One step of a compaction attempt. Carries fixed categories only: never
/// provider text, payloads or secrets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CompactionUpdate {
    /// Shared by every update of one attempt.
    pub attempt_id: String,
    pub trigger: CompactionTrigger,
    pub phase: CompactionPhase,
    pub failure: Option<CompactionFailureKind>,
    /// False only on `completed`: the summary and a CLI session's rotation
    /// are stored in one transaction, so an attempt that ends any other way
    /// leaves history and the CLI session as they were.
    pub history_unchanged: bool,
    /// Epoch ms until which automatic compaction of this route is paused:
    /// set on a failure that started a pause and on `skipped`.
    pub paused_until: Option<i64>,
    pub connection_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum CompactionPhase {
    /// Eligible history was found; the first summary request follows.
    Started,
    /// Committed (and, for CLI, the session rotated); follows
    /// `session_compacted`.
    Completed,
    /// Terminal failure; see `failure`.
    Failed,
    /// The run was stopped during the attempt; history is unchanged.
    Cancelled,
    /// An automatic attempt was suppressed by an unexpired pause. Sent at
    /// most once per run.
    Skipped,
}

/// Why a compaction attempt failed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum CompactionFailureKind {
    /// The shared attempt deadline expired.
    TimedOut,
    /// A carried summary left the next request no room, even after the
    /// attempt's one shortening. Complete summaries are kept at any size.
    SummaryTooLarge,
    SummaryEmpty,
    /// Cut at the output-token budget, or the stream ended early.
    SummaryIncomplete,
    /// The history needs more summary requests than allowed, or one group
    /// alone does not fit a summary request.
    HistoryTooLarge,
    /// The system prompt and tools leave no room, or the summary route
    /// cannot hold its instructions.
    InsufficientRoom,
    /// The route changed or another compaction committed first; the result
    /// was discarded. Never pauses.
    Superseded,
    ProviderError,
    Internal,
}

impl CompactionFailureKind {
    /// Fixed user-facing sentence; carries no provider text.
    pub fn message(self) -> &'static str {
        match self {
            Self::TimedOut => "Compaction timed out.",
            Self::SummaryTooLarge => {
                "Compaction produced a summary too long to continue with the rest of the history."
            }
            Self::SummaryEmpty => "Compaction produced an empty summary.",
            Self::SummaryIncomplete => "Compaction produced an incomplete summary.",
            Self::HistoryTooLarge => {
                "The history is too large to summarize with this model; switch to a model with a larger context or start a new thread."
            }
            Self::InsufficientRoom => {
                "This model has no room left for the conversation after its instructions and tools."
            }
            Self::Superseded => "Compaction was superseded by a newer change and was discarded.",
            Self::ProviderError => "The provider failed while summarizing the conversation.",
            Self::Internal => "Compaction failed while saving its result.",
        }
    }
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
        .map_err(|e| format!("Failed to emit assistant event: {}", e))
}
