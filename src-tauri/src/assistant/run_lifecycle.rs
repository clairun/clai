//! Run lifecycle helpers shared by API and CLI turns.
//!
//! `engine::run_session_turn` loads the session and connection, then dispatches
//! to `api_turn::run_session_turn` or `local_agent::run_session_turn`. Both drive
//! one turn to a terminal run state, emitting one `AssistantUiEvent` stream and
//! returning `Result<(), AssistantEngineError>`. The bookkeeping at
//! every edge of a run — open it, and close it as failed, cancelled or
//! complete — has to behave identically on both paths. All four
//! edges used to be written twice: `fail_run` and `cancel_run` existed
//! character-for-character in each file, `resolve_run_id` existed as a function
//! in `local_agent` and as an inline `match` in `engine`, and the completion
//! edge was an inline copy in each. This module is the single copy.
//!
//! These are the state transitions, not the decisions that trigger them: each
//! function persists one run-state change and emits the matching UI event, and
//! the callers decide *when* a run is failed, cancelled or complete. Callers
//! also own the assistant message — a caller that streamed content finalizes it
//! before closing the run, so nothing here has to guess what was written.

use crate::assistant::conversation::RunConversation;
use crate::assistant::engine::{AssistantDeps, AssistantEngineError, RunTurnInput};
use crate::assistant::events::AssistantUiEvent;
use crate::assistant::providers::failure::FailureKind;
use crate::assistant::repository::{
    self, CreateMessageParams, CreateRunParams, CreateToolCallParams,
};
use crate::assistant::tools::strip_local_mcp_qualifier;
use crate::assistant::tools::view_image::{split_picture, VIEW_IMAGE};
use crate::assistant::types::{
    AssistantSession, ContentPart, MessageRole, ProviderConnection, RunStatus, ToolCallStatus,
    ToolInvocation,
};
use crate::db::retry::Patience;
use crate::db::DbPool;
use serde_json::Value;

/// Reuse the run the caller was handed, or open a new one.
///
/// A supplied `run_id` must belong to the same connection the turn is running
/// on: continuing a run against a different connection would attribute the new
/// turn's model to the wrong row, so it is rejected as
/// `RunConnectionMismatch` rather than silently re-pointed.
pub(crate) async fn resolve_run_id(
    deps: &AssistantDeps,
    session: &AssistantSession,
    connection: &ProviderConnection,
    input: &RunTurnInput,
) -> Result<String, AssistantEngineError> {
    match &input.run_id {
        Some(id) => {
            let existing_run = repository::get_run(&deps.pool, id).await?.ok_or_else(|| {
                AssistantEngineError::Persistence(format!("run not found: {}", id))
            })?;
            if existing_run.connection_id != input.connection_id {
                return Err(AssistantEngineError::RunConnectionMismatch(id.clone()));
            }
            Ok(id.clone())
        }
        None => {
            let run = repository::create_run(
                &deps.pool,
                CreateRunParams {
                    session_id: session.id.clone(),
                    status: RunStatus::Queued,
                    trigger: input.trigger.clone(),
                    connection_id: connection.id.clone(),
                    protocol_id: connection.protocol_id.clone(),
                    model_id: connection.model_id.clone(),
                    error: None,
                },
            )
            .await?;
            Ok(run.id)
        }
    }
}

/// Mark a run failed, failing any tool call still marked running under it.
///
/// The tool calls are closed first so the UI never keeps a spinner alive under
/// a terminal run.
pub(crate) async fn fail_run(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    error_msg: &str,
    error_kind: Option<FailureKind>,
) -> Result<(), AssistantEngineError> {
    fail_run_with_sink(&deps.pool, run_id, error_msg, error_kind, |event| {
        let _ = deps.emit(session, Some(run_id), event);
    })
    .await
}

pub(crate) async fn fail_run_with_sink(
    pool: &DbPool,
    run_id: &str,
    error_msg: &str,
    error_kind: Option<FailureKind>,
    mut emit: impl FnMut(AssistantUiEvent),
) -> Result<(), AssistantEngineError> {
    for tool_call in repository::fail_running_tool_calls_for_run(pool, run_id, error_msg).await? {
        emit(AssistantUiEvent::ToolCallFailed { tool_call });
    }
    let run =
        repository::complete_run(pool, run_id, RunStatus::Failed, Some(error_msg), error_kind)
            .await?;
    emit(AssistantUiEvent::RunFailed { run });
    Ok(())
}

/// Mark a run cancelled. The assistant message is *not* touched here: every
/// caller finalizes it first, so cancelling never has to guess what was
/// streamed. (This used to take a `_message_id` it ignored, which is exactly
/// the shape a silent data-loss bug takes.)
pub(crate) async fn cancel_run(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
) -> Result<(), AssistantEngineError> {
    for tool_call in
        repository::fail_running_tool_calls_for_run(&deps.pool, run_id, "Run cancelled").await?
    {
        let _ = deps.emit(
            session,
            Some(run_id),
            AssistantUiEvent::ToolCallFailed { tool_call },
        );
    }
    let run =
        repository::complete_run(&deps.pool, run_id, RunStatus::Cancelled, None, None).await?;
    let _ = deps.emit(
        session,
        Some(run_id),
        AssistantUiEvent::RunCancelled { run },
    );
    Ok(())
}

/// How [`close_if_active_with_sink`] ends a run.
pub(crate) enum RunEnd<'a> {
    Cancelled,
    Failed(&'a str),
}

/// Close a run that is still active after its turn returned, as
/// [`fail_run_with_sink`] or [`cancel_run`] would, emitting the same events.
/// A run that already reached a terminal state is left untouched.
pub(crate) async fn close_if_active_with_sink(
    pool: &DbPool,
    run_id: &str,
    end: RunEnd<'_>,
    patience: Patience,
    mut emit: impl FnMut(AssistantUiEvent),
) -> Result<(), String> {
    let (status, error, tool_call_error) = match end {
        RunEnd::Cancelled => (RunStatus::Cancelled, None, "Run cancelled"),
        RunEnd::Failed(error) => (RunStatus::Failed, Some(error), error),
    };
    let Some((run, tool_calls)) =
        repository::close_run_if_active(pool, run_id, status, error, tool_call_error, patience)
            .await?
    else {
        return Ok(());
    };
    for tool_call in tool_calls {
        emit(AssistantUiEvent::ToolCallFailed { tool_call });
    }
    emit(match end {
        RunEnd::Cancelled => AssistantUiEvent::RunCancelled { run },
        RunEnd::Failed(_) => AssistantUiEvent::RunFailed { run },
    });
    Ok(())
}

/// A run that raised a warning (see `ToolExecutionContext::had_warnings`)
/// completes *with warnings*.
pub(crate) fn final_status(had_warnings: bool) -> RunStatus {
    if had_warnings {
        RunStatus::CompletedWithWarnings
    } else {
        RunStatus::Completed
    }
}

/// Close a run that finished on its own terms.
pub(crate) async fn complete_run(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    had_warnings: bool,
) -> Result<(), AssistantEngineError> {
    let run = repository::complete_run(&deps.pool, run_id, final_status(had_warnings), None, None)
        .await?;
    let _ = deps.emit(
        session,
        Some(run_id),
        AssistantUiEvent::RunCompleted { run },
    );
    Ok(())
}

/// Where a CLI run records its tool calls and announces them: the workspace
/// database and the UI event channel.
pub(crate) trait RunReporter: Sync {
    fn pool(&self) -> &DbPool;
    fn emit(
        &self,
        session: &AssistantSession,
        run_id: Option<&str>,
        event: AssistantUiEvent,
    ) -> Result<(), String>;
}

impl RunReporter for AssistantDeps {
    fn pool(&self) -> &DbPool {
        &self.pool
    }

    fn emit(
        &self,
        session: &AssistantSession,
        run_id: Option<&str>,
        event: AssistantUiEvent,
    ) -> Result<(), String> {
        AssistantDeps::emit(self, session, run_id, event)
    }
}

/// Persist a tool call as `Running` and announce it to the UI.
///
/// Every provider path reaches this point differently — the API turn has a
/// `ToolInvocationDraft` it is about to execute itself, while each CLI path
/// scrapes an id, a name and an argument blob out of a provider-specific
/// stream envelope — but from here on the record and the event are the same on
/// all four, so this is where they converge.
pub(crate) async fn record_tool_call_started(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    tool_call_id: &str,
    provider_call_id: Option<&str>,
    tool_name: &str,
    params: Value,
) -> Result<(), String> {
    record_tool_call_started_with_sink(
        deps.pool(),
        &session.id,
        run_id,
        tool_call_id,
        provider_call_id,
        tool_name,
        params,
        |event| {
            let _ = deps.emit(session, Some(run_id), event);
        },
    )
    .await
}

/// [`record_tool_call_started`], announcing through `emit`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_tool_call_started_with_sink(
    pool: &DbPool,
    session_id: &str,
    run_id: &str,
    tool_call_id: &str,
    provider_call_id: Option<&str>,
    tool_name: &str,
    params: Value,
    mut emit: impl FnMut(AssistantUiEvent),
) -> Result<(), String> {
    let tool_call = repository::create_tool_call(
        pool,
        CreateToolCallParams {
            id: tool_call_id.to_string(),
            provider_call_id: provider_call_id.map(str::to_string),
            run_id: run_id.to_string(),
            session_id: session_id.to_string(),
            tool_name: tool_name.to_string(),
            params,
            status: ToolCallStatus::Running,
        },
    )
    .await?;
    emit(AssistantUiEvent::ToolCallStarted { tool_call });
    Ok(())
}

/// How a tool call ended, in the only two shapes the record can take.
///
/// The two destinations have different audiences, which is why they take
/// different values. `payload` goes into the tool-role *message*, which the
/// chat never renders (`ChatMessageList.tsx` hides every tool-role message) —
/// it is what the **provider** replays on the next request, so a failure still
/// carries a body explaining itself (an `{"error": …}` object on most paths,
/// the provider's own error block on the Claude path). The `tool_call` **row**
/// is what the *user* sees, inline under the call, and `error` is the
/// human-readable string it shows; it is optional because a provider can report
/// a failed status without saying why.
pub(crate) enum ToolCallOutcome<'a> {
    Completed {
        payload: Value,
    },
    Failed {
        payload: Value,
        error: Option<&'a str>,
    },
}

/// Split an outcome into the three arguments `update_tool_call` wants.
///
/// The rule that matters and is easy to get wrong on a fifth copy: the stored
/// *result* is only ever set on success. A failed call keeps its payload in the
/// tool message for the user to read, but the row itself carries the error, not
/// a result.
fn tool_call_update<'a>(
    outcome: &'a ToolCallOutcome<'_>,
) -> (ToolCallStatus, Option<&'a Value>, Option<&'a str>) {
    match outcome {
        ToolCallOutcome::Completed { payload } => (ToolCallStatus::Completed, Some(payload), None),
        ToolCallOutcome::Failed { error, .. } => (ToolCallStatus::Failed, None, *error),
    }
}

/// What to do when the `tool_call` row cannot be updated.
pub(crate) enum MissingToolCall {
    /// Fail the caller. The API turn wrote the row itself moments earlier, so
    /// a failure here is a genuine persistence fault, not a race.
    Propagate,
    /// Warn and record nothing further. The CLI paths update rows they may
    /// never have created: a provider can emit a result for a tool_use that its
    /// own stream never announced, and losing that one message is much better
    /// than failing the user's turn over it.
    SkipQuietly,
}

/// Which UI event closes a tool call out.
///
/// The row and the event have to agree: a row written as `Failed` that is
/// announced as `ToolCallCompleted` renders as a success that never happened,
/// and nothing downstream would catch it. Deriving both from the same status
/// here is what keeps them in step.
fn completion_event(status: ToolCallStatus, tool_call: ToolInvocation) -> AssistantUiEvent {
    match status {
        ToolCallStatus::Failed => AssistantUiEvent::ToolCallFailed { tool_call },
        _ => AssistantUiEvent::ToolCallCompleted { tool_call },
    }
}

/// Tag the tool message with the CLI runtime that produced it.
///
/// The API path has no runtime to name and passes `None`. The key is `source`,
/// the same one `compaction_service.rs` uses for summary messages.
fn tool_result_metadata(metadata_source: Option<&str>) -> Option<Value> {
    metadata_source.map(|source| serde_json::json!({ "source": source }))
}

/// Close a tool call out: update the row, emit the matching completion event,
/// and write the tool-role message that carries the payload back to the
/// provider on the next request through the run's conversation.
///
/// Returns `Ok(())` without a message (after a warning) when the row cannot
/// be updated under `MissingToolCall::SkipQuietly`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_tool_call_result(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    tool_call_id: &str,
    outcome: ToolCallOutcome<'_>,
    metadata_source: Option<&str>,
    on_missing: MissingToolCall,
    conversation: &mut RunConversation,
) -> Result<(), String> {
    record_tool_call_result_with_sink(
        deps.pool(),
        &session.id,
        run_id,
        tool_call_id,
        outcome,
        metadata_source,
        on_missing,
        conversation,
        |event| {
            let _ = deps.emit(session, Some(run_id), event);
        },
    )
    .await
}

/// [`record_tool_call_result`], announcing through `emit`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_tool_call_result_with_sink(
    pool: &DbPool,
    session_id: &str,
    run_id: &str,
    tool_call_id: &str,
    mut outcome: ToolCallOutcome<'_>,
    metadata_source: Option<&str>,
    on_missing: MissingToolCall,
    conversation: &mut RunConversation,
    mut emit: impl FnMut(AssistantUiEvent),
) -> Result<(), String> {
    // Before the first write, so no encoded picture reaches the database.
    let mut picture = None;
    let call = repository::get_tool_call_for_session(pool, session_id, tool_call_id).await?;
    if call.is_some_and(|call| strip_local_mcp_qualifier(&call.tool_name) == VIEW_IMAGE) {
        let (ToolCallOutcome::Completed { payload } | ToolCallOutcome::Failed { payload, .. }) =
            &mut outcome;
        (*payload, picture) = split_picture(payload.take());
    }

    let (status, result, error) = tool_call_update(&outcome);
    let updated =
        match repository::update_tool_call(pool, tool_call_id, status.clone(), result, error).await
        {
            Ok(tool_call) => tool_call,
            Err(err) => match on_missing {
                MissingToolCall::Propagate => return Err(err),
                MissingToolCall::SkipQuietly => {
                    tracing::warn!(
                        tool_call_id = %tool_call_id,
                        source = ?metadata_source,
                        error = %err,
                        "Tool call update failed even after the tool_use was registered"
                    );
                    return Ok(());
                }
            },
        };

    let started_at = updated.started_at;
    let completed_at = updated.completed_at;
    let provider_call_id = updated.provider_call_id.clone();
    emit(completion_event(status, updated));

    let payload = match outcome {
        ToolCallOutcome::Completed { payload } | ToolCallOutcome::Failed { payload, .. } => payload,
    };
    let mut content = vec![ContentPart::ToolResult {
        tool_call_id: tool_call_id.to_string(),
        provider_call_id,
        payload,
        started_at: Some(started_at),
        completed_at,
    }];
    content.extend(picture);
    let message = conversation
        .create_message(
            pool,
            CreateMessageParams {
                session_id: session_id.to_string(),
                role: MessageRole::Tool,
                content,
                provider_metadata: tool_result_metadata(metadata_source),
                run_id: Some(run_id.to_string()),
            },
        )
        .await?;

    emit(AssistantUiEvent::MessageCreated { message });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_run_stores_and_emits_its_error_kind() {
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let run = repository::create_run(
            &pool,
            repository::CreateRunParams {
                session_id: session.id,
                status: RunStatus::Running,
                trigger: crate::assistant::types::RunTrigger::UserMessage,
                connection_id: "c".into(),
                protocol_id: "openai".into(),
                model_id: "m".into(),
                error: None,
            },
        )
        .await
        .unwrap();

        let mut emitted = Vec::new();
        fail_run_with_sink(
            &pool,
            &run.id,
            "HTTP 429: Usage limit reached.",
            Some(FailureKind::UsageLimit),
            |event| emitted.push(event),
        )
        .await
        .unwrap();

        let [AssistantUiEvent::RunFailed { run: failed }] = emitted.as_slice() else {
            panic!("expected one RunFailed event, got {emitted:?}");
        };
        assert_eq!(failed.error_kind, Some(FailureKind::UsageLimit));
        let stored = repository::get_run(&pool, &run.id).await.unwrap().unwrap();
        assert_eq!(stored.error_kind, Some(FailureKind::UsageLimit));
    }

    #[test]
    fn a_run_without_warnings_completes_cleanly() {
        assert!(matches!(final_status(false), RunStatus::Completed));
    }

    fn invocation(status: ToolCallStatus) -> ToolInvocation {
        ToolInvocation {
            id: "call_a".to_string(),
            run_id: "run_a".to_string(),
            session_id: "session_a".to_string(),
            tool_name: "bash_exec".to_string(),
            params: serde_json::json!({}),
            status,
            result: None,
            result_summary: None,
            has_full_result: false,
            has_full_input: false,
            error: None,
            started_at: 0,
            completed_at: None,
            provider_call_id: None,
        }
    }

    #[test]
    fn a_failed_row_is_announced_as_a_failure() {
        let event = completion_event(ToolCallStatus::Failed, invocation(ToolCallStatus::Failed));
        assert!(matches!(event, AssistantUiEvent::ToolCallFailed { .. }));
    }

    #[test]
    fn a_completed_row_is_announced_as_a_completion() {
        let event = completion_event(
            ToolCallStatus::Completed,
            invocation(ToolCallStatus::Completed),
        );
        assert!(matches!(event, AssistantUiEvent::ToolCallCompleted { .. }));
    }

    #[test]
    fn a_cli_runtime_tags_the_tool_message_with_its_source() {
        assert_eq!(
            tool_result_metadata(Some("opencode")),
            Some(serde_json::json!({ "source": "opencode" }))
        );
    }

    #[test]
    fn the_api_path_leaves_the_tool_message_untagged() {
        assert_eq!(tool_result_metadata(None), None);
    }

    #[test]
    fn a_completed_call_stores_its_payload_as_the_result() {
        let outcome = ToolCallOutcome::Completed {
            payload: serde_json::json!({"ok": true}),
        };
        let (status, result, error) = tool_call_update(&outcome);
        assert!(matches!(status, ToolCallStatus::Completed));
        assert_eq!(result, Some(&serde_json::json!({"ok": true})));
        assert_eq!(error, None);
    }

    #[test]
    fn a_failed_call_stores_no_result_even_though_it_has_a_payload() {
        let outcome = ToolCallOutcome::Failed {
            payload: serde_json::json!({"error": "boom"}),
            error: Some("boom"),
        };
        let (status, result, error) = tool_call_update(&outcome);
        assert!(matches!(status, ToolCallStatus::Failed));
        assert_eq!(result, None);
        assert_eq!(error, Some("boom"));
    }

    #[test]
    fn a_failure_without_a_reason_is_still_a_failure() {
        let outcome = ToolCallOutcome::Failed {
            payload: serde_json::json!({"error": "OpenCode tool execution failed"}),
            error: None,
        };
        let (status, result, error) = tool_call_update(&outcome);
        assert!(matches!(status, ToolCallStatus::Failed));
        assert_eq!(result, None);
        assert_eq!(error, None);
    }

    #[test]
    fn a_run_with_warnings_completes_with_warnings() {
        assert!(matches!(
            final_status(true),
            RunStatus::CompletedWithWarnings
        ));
    }
}
