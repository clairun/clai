use crate::assistant::network::run_state::RunNetwork;
use crate::assistant::{
    conversation::content_text, conversation::tool_groups, conversation::RunConversation,
    providers::failure::FailureKind, providers::types::is_context_limit_error,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const STDERR_TAIL_LINES: usize = 20;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::assistant::codex_app_server;
use crate::assistant::compaction::CompactionError;
use crate::assistant::compaction_budget::{self, CompactionBudget};
use crate::assistant::compaction_service::{AttemptOutcome, AttemptRoute, RunAttempts};
use crate::assistant::engine::{AssistantDeps, AssistantEngineError, RunTurnInput};
use crate::assistant::events::AssistantUiEvent;
use crate::assistant::local_mcp::{self, ToolBinding};
use crate::assistant::providers::cli::{
    cli_command, is_cli_provider, CLAUDE_CODE_PROVIDER_ID, CODEX_PROVIDER_ID, OPENCODE_PROVIDER_ID,
};
use crate::assistant::providers::retry::RetryHooks;
use crate::assistant::repository::{self, CreateMessageParams};
use crate::assistant::run_context::RunContext;
use crate::assistant::run_lifecycle::{
    cancel_run, complete_run, fail_run, record_tool_call_result, record_tool_call_started,
    resolve_run_id, MissingToolCall, RunReporter, ToolCallOutcome,
};
use crate::assistant::signals;
use crate::assistant::system_prompt::build_system_prompt;
use crate::assistant::tools::{strip_local_mcp_qualifier, LOCAL_MCP_SERVER_NAME};
use crate::assistant::turn_common::{
    build_trigger_message, discard_unanswered_run_input, provider_content, run_produced_no_content,
};
use crate::assistant::types::{
    new_tool_call_id, AssistantMessage, AssistantSession, CompactionTrigger, ContentPart,
    MessageOrigin, MessageRole, ProviderConnection, ProviderInputMessage, RunStatus,
    SessionContext, ToolCallId,
};
use crate::assistant::{compaction, compaction_service};

const CLAUDE_DISABLED_TOOLS: &str =
    "Bash,Read,Edit,Write,Glob,Grep,WebFetch,WebSearch,Task,TodoWrite,NotebookEdit,LSP";
/// Carries the CLAI MCP server bearer token to the CLIs: Codex reads it by
/// name (`bearer_token_env_var`), Claude Code expands it in the header of
/// [`claude_mcp_config`]. In the environment rather than a file, which the
/// default read grant on the home directory would expose to the shell.
const MCP_TOKEN_ENV: &str = "CLAI_MCP_TOKEN";
const CODEX_TURN_INPUT_MAX_CHARS: usize = 1_048_576;
/// How often the app-server driver polls the queue to steer new user
/// messages into the active turn.
const STEER_POLL_INTERVAL_MS: u64 = 400;

/// JSON-RPC id of the `turn/start` request, the last of the app-server handshake.
const TURN_START_REQUEST_ID: i64 = 4;

/// MCP server *startup* timeout (ms) for CLI providers that read `MCP_TIMEOUT`
/// (Claude Code, Codex). Distinct from the per-tool backstop
/// ([`CLI_MCP_CLIENT_TIMEOUT`]): a slow first handshake under load shouldn't
/// fail the run, and runs are bounded by `cancel_token` regardless.
const MCP_STARTUP_TIMEOUT_MS: &str = "3600000";

/// Env for the Claude Code host process. `idle_ms` is the per-tool MCP idle
/// backstop rendered from [`CLI_MCP_CLIENT_TIMEOUT`] (single source of truth);
/// it is passed in rather than hardcoded so the value can't drift.
///
/// - `MCP_TIMEOUT`: MCP server startup timeout (see [`MCP_STARTUP_TIMEOUT_MS`]).
/// - `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`: idle timeout for *remote* (HTTP) MCP
///   tool calls — CLAI's tool server is registered as HTTP (see
///   `claude_mcp_config`). Claude Code's 300s default aborts any tool call
///   silent for 5 min: unattended human waits (`ask_user` / approval / path
///   grant) and any `bash_exec` over 5 min. Claude Code ignores MCP progress
///   notifications for timeout purposes, so widening the idle window is the
///   only reliable fix.
/// - `ENABLE_TOOL_SEARCH=false`: CC 2.1.x can optimistically enable tool search
///   and withhold tool defs, but CLAI disallows the search tool (`--tools ""`),
///   leaving the model with no tools — pin it off (#63120).
fn claude_code_host_env(idle_ms: &str) -> [(&'static str, &str); 3] {
    [
        ("MCP_TIMEOUT", MCP_STARTUP_TIMEOUT_MS),
        ("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", idle_ms),
        ("ENABLE_TOOL_SEARCH", "false"),
    ]
}

/// Env for the Codex host process (`exec` and `app-server`): the MCP bearer
/// token CLAI's tool server expects, and the MCP startup timeout.
fn codex_host_env(mcp_token: &str) -> [(&'static str, &str); 2] {
    [
        (MCP_TOKEN_ENV, mcp_token),
        ("MCP_TIMEOUT", MCP_STARTUP_TIMEOUT_MS),
    ]
}

/// Env for the OpenCode host process: CLAI's MCP config (which carries the
/// token), switches that keep OpenCode from loading the user's or the
/// workspace's own extensions, and the MCP startup timeout.
fn opencode_host_env(config_content: &str) -> [(&'static str, &str); 10] {
    [
        ("OPENCODE_CONFIG_CONTENT", config_content),
        ("OPENCODE_DISABLE_AUTOUPDATE", "true"),
        ("OPENCODE_DISABLE_PRUNE", "true"),
        ("OPENCODE_DISABLE_CLAUDE_CODE", "true"),
        ("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT", "true"),
        ("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "true"),
        ("OPENCODE_DISABLE_DEFAULT_PLUGINS", "true"),
        ("OPENCODE_DISABLE_LSP_DOWNLOAD", "true"),
        crate::assistant::providers::cli::OPENCODE_NO_PROJECT_CONFIG_ENV,
        ("MCP_TIMEOUT", MCP_STARTUP_TIMEOUT_MS),
    ]
}

const CLI_FRESH_CONTEXT_MAX_MESSAGES: usize = 16;
const CLI_FRESH_CONTEXT_MAX_CHARS: usize = 32_000;
const CLI_FRESH_CONTEXT_MESSAGE_MAX_CHARS: usize = 6_000;
const CLI_FRESH_CONTEXT_TOOL_JSON_MAX_CHARS: usize = 1_200;

/// When `CLAI_LOG_CLI_STREAM` is set to a truthy value, every raw JSONL line
/// received from a CLI provider (Claude Code / Codex / OpenCode) is logged verbatim at
/// `info!` (visible under the default `info` filter). This is a diagnostic
/// hook for capturing the exact event envelope — e.g. to inspect what a
/// usage/rate-limit failure actually looks like on the wire, including any
/// structured fields (subtype, error code) we don't yet parse.
fn cli_stream_logging_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("CLAI_LOG_CLI_STREAM")
            .map(|value| {
                let value = value.trim();
                !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
            })
            .unwrap_or(false)
    })
}

/// When `CLAI_CC_DEBUG` is truthy, the spawned Claude Code process is launched
/// with `--debug-file`, capturing its internal debug logs (including the MCP
/// client) to a temp file. Diagnostic-only; off by default.
fn cc_debug_logging_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("CLAI_CC_DEBUG")
            .map(|value| {
                let value = value.trim();
                !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
            })
            .unwrap_or(false)
    })
}

/// Mid-run user input for Claude Code runs (Mechanism B: write the queued
/// message to the live process's stdin, where Claude Code reads it at the
/// next tool boundary or as a new turn). On by default; set
/// `CLAI_DISABLE_MIDRUN_INPUT` to a truthy value to revert to the legacy
/// queue-until-run-ends behavior. The queue remains
/// the fallback either way: any delivery failure leaves messages pending and
/// the existing queued-followup run picks them up after this run finishes.
fn claude_midrun_input_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("CLAI_DISABLE_MIDRUN_INPUT")
            .map(|value| {
                let value = value.trim();
                value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false")
            })
            .unwrap_or(true)
    })
}

/// One NDJSON line carrying a user message in Claude Code's
/// `--input-format stream-json` mode (trailing newline included).
/// `images` are `(media_type, base64_data)` pairs already read from
/// disk. Mirrors the Anthropic Messages API content-block shape, which Claude
/// Code's `--input-format stream-json` accepts verbatim.
fn claude_stream_json_user_message(
    text: &str,
    images: &[(String, String)],
    synthetic: bool,
) -> String {
    let mut content: Vec<Value> = Vec::new();
    if !text.is_empty() {
        content.push(serde_json::json!({ "type": "text", "text": text }));
    }
    for (media_type, data) in images {
        content.push(serde_json::json!({
            "type": "image",
            "source": { "type": "base64", "media_type": media_type, "data": data },
        }));
    }
    content.push(serde_json::json!({ "type": "text", "text": "\n\n" }));
    let mut frame = serde_json::json!({
        "type": "user",
        "message": { "role": "user", "content": content },
    });
    if synthetic {
        frame["isSynthetic"] = true.into();
    }
    let mut line = frame.to_string();
    line.push('\n');
    line
}

fn log_cli_stream_line(provider: &str, run_id: &str, line: &str) {
    if cli_stream_logging_enabled() {
        tracing::info!(target: "clai::cli_stream", provider, run_id, raw = %line, "CLI stream line");
    }
}

#[derive(Clone, Copy)]
enum CliProviderRuntime {
    ClaudeCode,
    Codex,
    OpenCode,
}

impl CliProviderRuntime {
    fn for_provider_id(provider_id: &str) -> Option<Self> {
        match provider_id {
            CLAUDE_CODE_PROVIDER_ID => Some(Self::ClaudeCode),
            CODEX_PROVIDER_ID => Some(Self::Codex),
            OPENCODE_PROVIDER_ID => Some(Self::OpenCode),
            _ => None,
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }

    fn metadata_source(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }
}

/// Drives one turn of a CLI-backed provider (Claude Code, Codex, OpenCode).
///
/// Only `engine::run_session_turn` calls this, after it has loaded the
/// session for `input.session_id` and the connection for
/// `input.connection_id` and rejected the turn if either was missing. Both
/// are handed over as-is: the session is taken by value because this path
/// rewrites its CLI session id in place, and neither is loaded again here.
#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 79 against a budget of 25"
)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 283 lines against a 100-line budget; split it, do not raise the budget"
)]
pub async fn run_session_turn(
    deps: &AssistantDeps,
    input: RunTurnInput,
    mut session: AssistantSession,
    run_context: Arc<RunContext>,
    connection: ProviderConnection,
) -> Result<(), AssistantEngineError> {
    let run_id = resolve_run_id(deps, &session, &connection, &input).await?;

    let run = repository::update_run_status(&deps.pool, &run_id, RunStatus::Running, None).await?;
    let _ = deps.emit(
        &session,
        Some(&run_id),
        AssistantUiEvent::RunStarted { run },
    );

    if input.cancel_token.is_cancelled() {
        cancel_run(deps, &session, &run_id).await?;
        return Ok(());
    }

    let Some(provider_runtime) =
        CliProviderRuntime::for_provider_id(connection.protocol_id.as_str())
    else {
        let message = format!(
            "CLI provider '{}' is registered but not implemented yet",
            connection.protocol_id
        );
        fail_run(deps, &session, &run_id, &message, None).await?;
        discard_if_unanswered(deps, &session, &run_id, &None).await;
        return Err(AssistantEngineError::Provider(
            crate::assistant::providers::types::ProviderError::RequestFailed(message),
        ));
    };
    // A CLI session id belongs to the connection that recorded it: another
    // CLI cannot resume it (e.g. Codex: "no rollout found for thread id"),
    // and neither can the same CLI under another account (a different
    // `CLAUDE_CONFIG_DIR`). Drop an id another connection recorded so this
    // run starts fresh.
    if holds_foreign_cli_session(&session.context, &connection) {
        clear_cli_session_id(deps, &mut session).await?;
    }

    // What compaction managed to do this run, so a context-limit failure can
    // name compaction as the reason instead of leaving the user with the CLI's
    // bare context-limit error.
    let mut compaction_attempt = compaction::CompactionAttempt::NotAttempted;
    // The run's conversation, read once. Attempts append the rows they
    // persist so a compaction or fresh-session prompt later in this run sees
    // them without re-reading history. Native CLI sessions are resumed with
    // only the new input; the conversation feeds fresh/rotated sessions.
    let trigger_message = build_trigger_message(&run_context, &input.trigger);
    let (mut conversation, run_input, summary_order_key) =
        prepare_cli_input(&deps.pool, &session, &run_id, trigger_message.is_some()).await?;
    // The CLI receives these definitions over MCP on top of the prompt, so
    // the compaction budget has to count them.
    let tool_defs = crate::assistant::tools::available_tools(
        &run_context,
        &[],
        matches!(
            input.trigger,
            crate::assistant::types::RunTrigger::WorkspaceTask
        ),
    );
    let system_prompt = system_prompt_text(deps, &run_context, &tool_defs, &input.trigger);
    let budget = cli_compaction_budget(
        &deps.workspace_id,
        &session,
        &connection,
        &system_prompt,
        &tool_defs,
    );
    let emit = |session: &AssistantSession, event: AssistantUiEvent| {
        let _ = deps.emit(session, Some(&run_id), event);
    };
    let current_connection = || deps.provider_connection(&connection.id);
    let preflight_route = AttemptRoute {
        pool: &deps.pool,
        connection: &connection,
        summary_working_dir: Some(&run_context.workspace_root),
        run_id: Some(&run_id),
        summary_order_key: Some(summary_order_key),
        emit: &emit,
        current_connection: &current_connection,
        deadline: compaction::attempt_deadline(),
    };
    match compaction_service::run_compaction(
        &preflight_route,
        &mut session,
        CompactionTrigger::Automatic,
        budget,
        &mut conversation,
        &RetryHooks::silent(&input.cancel_token),
        &mut RunAttempts::default(),
    )
    .await
    {
        AttemptOutcome::Committed(_) => compaction_attempt.record_success(),
        AttemptOutcome::Failed(CompactionError::Failed(kind)) => {
            compaction_attempt.record_failure(kind.message());
        }
        // Nothing eligible yet; the forced paths can still compact more.
        AttemptOutcome::NotDue
        | AttemptOutcome::Paused
        | AttemptOutcome::NothingToCompact
        | AttemptOutcome::Failed(CompactionError::Cancelled) => {}
    }
    // A Stop during compaction ends the run before the CLI starts.
    if input.cancel_token.is_cancelled() {
        cancel_run(deps, &session, &run_id).await?;
        return Ok(());
    }

    let mcp_runtime = local_mcp::ensure_started().await?;
    let run_network = Arc::new(RunNetwork::new(
        &run_context.execution.sandbox.network_access,
    ));
    let had_warnings = crate::assistant::tools::run_warnings(&run_network);
    let session_grants = Arc::new(Mutex::new(Vec::new()));
    let run_removed_ask_first = Arc::new(Mutex::new(Vec::new()));
    // `binding_guard` removes the bearer token from the MCP runtime on
    // drop, including on panic or early return. Keep it alive until
    // after the CLI subprocess has finished making MCP calls.
    let binding_guard = mcp_runtime.bind_run(ToolBinding {
        deps: deps.clone(),
        run_context: run_context.clone(),
        session_id: session.id.clone(),
        run_id: run_id.clone(),
        cancel_token: input.cancel_token.clone(),
        had_warnings: had_warnings.clone(),
        session_grants,
        run_removed_ask_first,
        run_network,
    });

    // A single assistant message is reused across attempts (see
    // `ensure_assistant_message_slot`): if the first attempt fails because the
    // CLI session was lost, or because the provider's remote thread hit a
    // context limit, we transparently restart with a fresh session and refill
    // the same chat bubble. That keeps recovery bounded without showing the
    // user a stray empty turn or a "send your message again" error.
    let mut assistant_slot: Option<AssistantMessage> = None;
    let mut reply_order_key = None;
    let mut recoveries_used = RecoveriesUsed::default();
    let mut claude_tool_calls = ClaudeToolCalls::default();

    let usage =
        super::usage::context(&deps.pool, &session.id, Some(&run_id), "chat", &connection).await;
    let run_result = loop {
        // Recovery restarts the CLI; after a Stop it must not.
        if input.cancel_token.is_cancelled() {
            break Err(LocalAgentRunError::Cancelled);
        }
        let attempt = match provider_runtime {
            CliProviderRuntime::ClaudeCode => {
                let (cli_session_id, is_new_session) =
                    ensure_cli_session_id(deps, &mut session, &connection).await?;
                run_claude_turn(
                    deps,
                    &usage,
                    &run_context.workspace_root,
                    &session,
                    &connection,
                    &run_id,
                    &cli_session_id,
                    is_new_session,
                    mcp_runtime.url(),
                    binding_guard.token(),
                    &input.cancel_token,
                    trigger_message.as_ref(),
                    &system_prompt,
                    &mut assistant_slot,
                    &mut conversation,
                    &run_input,
                    &mut reply_order_key,
                    &mut claude_tool_calls,
                )
                .await
            }
            CliProviderRuntime::Codex => {
                if codex_app_server::app_server_enabled() {
                    run_codex_turn_app_server(
                        deps,
                        &usage,
                        &run_context.workspace_root,
                        &mut session,
                        &connection,
                        &run_id,
                        mcp_runtime.url(),
                        binding_guard.token(),
                        &input.cancel_token,
                        trigger_message.as_ref(),
                        &system_prompt,
                        &mut assistant_slot,
                        &mut conversation,
                        &run_input,
                        &mut reply_order_key,
                    )
                    .await
                } else {
                    run_codex_turn(
                        deps,
                        &usage,
                        &run_context.workspace_root,
                        &mut session,
                        &connection,
                        &run_id,
                        mcp_runtime.url(),
                        binding_guard.token(),
                        &input.cancel_token,
                        trigger_message.as_ref(),
                        &system_prompt,
                        &mut assistant_slot,
                        &mut conversation,
                        &run_input,
                        &mut reply_order_key,
                    )
                    .await
                }
            }
            CliProviderRuntime::OpenCode => {
                run_opencode_turn(
                    deps,
                    &usage,
                    &run_context.workspace_root,
                    &mut session,
                    &connection,
                    &run_id,
                    mcp_runtime.url(),
                    binding_guard.token(),
                    &input.cancel_token,
                    trigger_message.as_ref(),
                    &system_prompt,
                    &mut assistant_slot,
                    &mut conversation,
                    &run_input,
                    &mut reply_order_key,
                )
                .await
            }
        };

        // The CLI session id is provider-specific and can also be pruned/expired
        // server-side, so resuming it can fail with "no rollout found" / "No
        // conversation found with session ID". When that happens, drop the stale
        // id and retry exactly once with a fresh session — transparently. The
        // retried turn reuses `assistant_slot`, and a freshly-minted session
        // can't itself be "lost", so this is naturally bounded.
        match attempt
            .as_ref()
            .err()
            .and_then(|error| error.recovery(provider_runtime, &recoveries_used))
        {
            Some(Recovery::FreshSession) => {
                tracing::info!(
                    target: "clai::cli_session",
                    provider = provider_runtime.metadata_source(),
                    run_id = %run_id,
                    "{} session was lost; restarting with a fresh session",
                    provider_runtime.display_name()
                );
                clear_cli_session_id(deps, &mut session).await?;
                recoveries_used.fresh_session = true;
                continue;
            }
            Some(Recovery::Compact) => {
                tracing::info!(
                    target: "clai::cli_session",
                    provider = provider_runtime.metadata_source(),
                    run_id = %run_id,
                    "{} reported a context limit; compacting local history and restarting with a fresh session",
                    provider_runtime.display_name()
                );
                let recovery_route = AttemptRoute {
                    pool: &deps.pool,
                    connection: &connection,
                    summary_working_dir: Some(&run_context.workspace_root),
                    run_id: Some(&run_id),
                    summary_order_key: None,
                    emit: &emit,
                    current_connection: &current_connection,
                    deadline: compaction::attempt_deadline(),
                };
                let outcome = compaction_service::run_compaction(
                    &recovery_route,
                    &mut session,
                    CompactionTrigger::ErrorRecovery,
                    budget,
                    &mut conversation,
                    &RetryHooks::silent(&input.cancel_token),
                    &mut RunAttempts::default(),
                )
                .await;
                // Stopped during recovery: the run is cancelled, not failed
                // with the context-limit error it was recovering from.
                if input.cancel_token.is_cancelled() {
                    break Err(LocalAgentRunError::Cancelled);
                }
                match outcome {
                    AttemptOutcome::Committed(_) => {
                        compaction_attempt.record_success();
                        recoveries_used.compact = true;
                        continue;
                    }
                    AttemptOutcome::NothingToCompact => {
                        tracing::warn!(
                            session_id = %session.id,
                            run_id = %run_id,
                            "Context-limit CLI recovery requested compaction but no compaction was produced"
                        );
                        compaction_attempt.record_nothing_to_compact();
                    }
                    AttemptOutcome::Failed(CompactionError::Failed(kind)) => {
                        compaction_attempt.record_failure(kind.message());
                    }
                    AttemptOutcome::Failed(CompactionError::Cancelled)
                    | AttemptOutcome::NotDue
                    | AttemptOutcome::Paused => {}
                }
            }
            None => {}
        }

        break attempt;
    };

    drop(binding_guard);

    match run_result {
        Ok(()) => {
            let had_warnings = had_warnings.load(Ordering::Relaxed);
            complete_run(deps, &session, &run_id, had_warnings).await
        }
        Err(LocalAgentRunError::Cancelled) => cancel_run(deps, &session, &run_id).await,
        Err(LocalAgentRunError::Failed { message, stderr }) => {
            let (message, error_kind) = cli_run_failure(
                provider_runtime,
                &session.id,
                &run_id,
                message,
                stderr.as_deref(),
                &compaction_attempt,
            );
            fail_run(deps, &session, &run_id, &message, error_kind).await?;
            discard_if_unanswered(deps, &session, &run_id, &assistant_slot).await;
            Err(AssistantEngineError::Provider(
                crate::assistant::providers::types::ProviderError::RequestFailed(message),
            ))
        }
    }
}

/// Reserve the summary position and read the run's starting state as of that
/// reservation. The reply position is reserved after compaction and the final
/// prompt input snapshot.
async fn prepare_cli_input(
    pool: &crate::db::DbPool,
    session: &AssistantSession,
    run_id: &str,
    is_automation_trigger: bool,
) -> Result<(RunConversation, Vec<AssistantMessage>, i64), AssistantEngineError> {
    prepare_cli_input_with(
        pool,
        session,
        run_id,
        is_automation_trigger,
        CliInputHooks::default(),
    )
    .await
}

/// Pause points inside [`prepare_cli_input`] for tests; empty otherwise.
#[derive(Default)]
struct CliInputHooks<'a> {
    /// Right after the reservation commits, where a concurrent writer can
    /// first commit.
    #[cfg(test)]
    lock_released: Option<futures::future::BoxFuture<'a, ()>>,
    /// After the history reads and before the run input read.
    #[cfg(test)]
    loading: Option<futures::future::BoxFuture<'a, ()>>,
    /// With both connections taken, before the reservation.
    #[cfg(test)]
    connections_taken: Option<futures::future::BoxFuture<'a, ()>>,
    #[cfg(not(test))]
    _hooks: std::marker::PhantomData<&'a ()>,
}

// Outside tests the hooks are empty and nothing is awaited.
#[cfg_attr(not(test), allow(clippy::unused_async))]
impl CliInputHooks<'_> {
    async fn lock_released(&mut self) {
        #[cfg(test)]
        if let Some(hook) = self.lock_released.take() {
            hook.await;
        }
    }

    async fn loading(&mut self) {
        #[cfg(test)]
        if let Some(hook) = self.loading.take() {
            hook.await;
        }
    }

    async fn connections_taken(&mut self) {
        #[cfg(test)]
        if let Some(hook) = self.connections_taken.take() {
            hook.await;
        }
    }
}

async fn prepare_cli_input_with(
    pool: &crate::db::DbPool,
    session: &AssistantSession,
    run_id: &str,
    is_automation_trigger: bool,
    mut hooks: CliInputHooks<'_>,
) -> Result<(RunConversation, Vec<AssistantMessage>, i64), AssistantEngineError> {
    use sqlx::Connection;

    let (mut history, mut writer) = crate::db::LongReads::connections(pool).await.map_err(|e| {
        AssistantEngineError::Persistence(format!("Failed to acquire CLI input connections: {e}"))
    })?;
    // Deferred until the pinning read inside the reservation.
    let mut snapshot = history.conn.begin().await.map_err(|e| {
        AssistantEngineError::Persistence(format!("Failed to start CLI input snapshot: {e}"))
    })?;
    let summary_order_key =
        pin_cli_input_snapshot(&mut snapshot, &mut writer.conn, &session.id, &mut hooks).await?;
    drop(writer);
    hooks.lock_released().await;
    let conversation = compaction_service::load_with_pending_on(&mut snapshot, &session.id).await?;
    hooks.loading().await;
    let run_input = run_input_messages(
        &mut snapshot,
        session,
        run_id,
        is_automation_trigger,
        &conversation,
    )
    .await?;
    snapshot.commit().await.map_err(|e| {
        AssistantEngineError::Persistence(format!("Failed to end CLI input snapshot: {e}"))
    })?;
    Ok((conversation, run_input, summary_order_key))
}

/// Pin the read transaction before committing the reserved summary key.
async fn pin_cli_input_snapshot(
    snapshot: &mut sqlx::SqliteConnection,
    writer: &mut sqlx::SqliteConnection,
    session_id: &str,
    hooks: &mut CliInputHooks<'_>,
) -> Result<i64, AssistantEngineError> {
    use sqlx::Connection;

    let failed = |step: &'static str| {
        move |e: sqlx::Error| AssistantEngineError::Persistence(format!("Failed to {step}: {e}"))
    };
    let mut reservation = writer
        .begin()
        .await
        .map_err(failed("start CLI request boundary"))?;
    hooks.connections_taken().await;
    let summary_order_key =
        repository::reserve_message_order_on(&mut reservation, session_id).await?;
    // The reservation is uncommitted and holds the write lock, so no one can
    // commit before this read: the snapshot is exactly the state before it.
    let pinned_next_order: i64 =
        sqlx::query_scalar("SELECT next_message_order FROM assistant_sessions WHERE id = ?")
            .bind(session_id)
            .fetch_one(&mut *snapshot)
            .await
            .map_err(failed("pin CLI input snapshot"))?;
    debug_assert_eq!(
        pinned_next_order, summary_order_key,
        "the CLI input snapshot must reflect the state immediately before the reservation"
    );
    reservation
        .commit()
        .await
        .map_err(failed("commit CLI request boundary"))?;
    Ok(summary_order_key)
}

/// The input this run answers, resolved once at run start: the queued batch
/// already delivered to this run when there is one, otherwise the latest user
/// message. Empty for automation triggers, whose prompt is the trigger marker
/// `prepare_prompt` writes. Kept apart from the conversation so a compaction
/// between attempts cannot summarize away the prompt or its images.
async fn run_input_messages(
    conn: &mut sqlx::SqliteConnection,
    session: &AssistantSession,
    run_id: &str,
    is_automation_trigger: bool,
    conversation: &RunConversation,
) -> Result<Vec<AssistantMessage>, AssistantEngineError> {
    if is_automation_trigger {
        return Ok(Vec::new());
    }
    let queued = signals::list_content_for_run_on(conn, &session.id, run_id).await?;
    if !queued.is_empty() {
        return Ok(queued.into_iter().map(|queued| queued.message).collect());
    }
    Ok(conversation
        .latest_user_message()
        .cloned()
        .into_iter()
        .collect())
}

/// After a failed CLI run, drop the unanswered input — but only when the
/// turn produced nothing the user could see. The check runs against the
/// slot's *persisted* row (tool_use parts are flushed mid-run and partial
/// output is finalized before the error returns, so the DB is the source
/// of truth). Conservative on load errors: real output must never be
/// deleted, so "can't tell" counts as "has content".
async fn discard_if_unanswered(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    assistant_slot: &Option<AssistantMessage>,
) {
    let placeholder_id = match assistant_slot.as_ref() {
        None => None,
        Some(slot) => match repository::get_message(&deps.pool, &slot.id).await {
            Ok(Some(current)) if run_produced_no_content(&current.content) => {
                Some(slot.id.as_str())
            }
            Ok(None) => None,
            // Non-empty content or load error: the user saw (or may have
            // seen) output — keep everything.
            _ => return,
        },
    };
    discard_unanswered_run_input(deps, session, run_id, placeholder_id).await;
}

fn is_session_lost_error(provider_runtime: CliProviderRuntime, message: &str) -> bool {
    match provider_runtime {
        CliProviderRuntime::ClaudeCode => message.contains("No conversation found with session ID"),
        CliProviderRuntime::Codex => {
            message.contains("Session not found")
                || message.contains("No session found")
                || message.contains("failed to read thread")
                // `codex exec resume <id>` for an id Codex doesn't know (e.g. a
                // stale id left by another provider, or a pruned rollout).
                || message.contains("no rollout found")
                || message.contains("thread/resume failed")
        }
        CliProviderRuntime::OpenCode => {
            message.contains("Session not found")
                || message.contains("No session found")
                || message.contains("session not found")
        }
    }
}

/// Compaction budget of a CLI turn. Codex's usable window counts only when
/// the immediately preceding turn of this thread, connection and session
/// reported it; otherwise, and for the other CLIs, the fallback applies.
/// The summary request always gets the fallback allowance: `codex exec`
/// ignores the user's config, so its window is not the turn's.
fn cli_compaction_budget(
    workspace_id: &str,
    session: &AssistantSession,
    connection: &ProviderConnection,
    system_prompt: &str,
    tools: &[crate::assistant::types::ToolDefinition],
) -> CompactionBudget {
    let window = (connection.protocol_id == crate::assistant::providers::cli::CODEX_PROVIDER_ID)
        .then_some(session.context.cli_session_id.as_deref())
        .flatten()
        .and_then(|thread_id| {
            compaction_budget::take_codex_window(&compaction_budget::CodexWindowScope::new(
                workspace_id,
                &session.id,
                connection,
                thread_id,
            ))
        });
    if window.is_none() {
        compaction_budget::forget_codex_window(workspace_id, &session.id);
    }
    CompactionBudget::new(
        compaction_budget::turn_allowance(
            window.map(compaction_budget::codex_window_capacity),
            None,
        ),
        compaction_budget::standalone_allowance(None),
        system_prompt,
        tools,
    )
}

fn should_recover_cli_context_limit(message: &str) -> bool {
    is_context_limit_error(message)
}

/// [`cli_failure_notice`], logging a usage limit by category and IDs. A
/// usage limit is a non-retryable failure (the user must wait until the
/// stated reset time), distinct from a transient crash. The provider's
/// message and stderr can echo request content, so they reach the user
/// through the notice only.
fn cli_run_failure(
    provider: CliProviderRuntime,
    session_id: &str,
    run_id: &str,
    message: String,
    stderr: Option<&str>,
    compaction_attempt: &compaction::CompactionAttempt,
) -> (String, Option<FailureKind>) {
    let (notice, kind) =
        cli_failure_notice(provider.display_name(), message, stderr, compaction_attempt);
    if kind == Some(FailureKind::UsageLimit) {
        tracing::warn!(
            target: "clai::usage_limit",
            provider = provider.metadata_source(),
            session_id,
            run_id,
            "CLI provider reported a usage limit"
        );
    }
    (notice, kind)
}

/// The user-facing message and kind of a failed CLI run, classified from the
/// CLI's own `message` only; `stderr` is appended for display.
fn cli_failure_notice(
    provider_name: &str,
    message: String,
    stderr: Option<&str>,
    compaction_attempt: &compaction::CompactionAttempt,
) -> (String, Option<FailureKind>) {
    let kind = cli_failure_kind(&message);
    if should_recover_cli_context_limit(&message) {
        // Fixed text only: the CLI's message and stderr can echo request
        // content.
        let notice = compaction::context_limit_failure_message(provider_name, compaction_attempt);
        return (notice, kind);
    }
    (with_stderr(message, stderr), kind)
}

/// Plan, quota, credit and spend limits as the CLIs word them, lowercase.
const CLI_USAGE_LIMIT_PHRASES: &[&str] = &[
    "usage limit",
    "quota",
    // Claude Code reports every message with these prefixes as a usage limit:
    // "You've hit your team's shared budget. …", "You've reached your Fable
    // limit." Its "seat type doesn't include …", "usage allocation has been
    // disabled by your admin" and "<model> requires usage credits." are left
    // out because they never reset.
    "you've hit your",
    "you've reached your",
    // Claude Code: "You're out of usage credits", "Your org is out of usage · …"
    "out of usage",
    "out of extra usage",
    // The Claude apps gateway; its "spend limit unavailable" is not a limit.
    "spend limit reached",
    // Codex: "Your workspace is out of credits. Add credits to continue."
    "out of credits",
    // Codex: "You hit your spend cap set in your workspace. …"
    "spend cap",
];

/// The kind of a CLI provider's limit failure, read from its message. Claude
/// Code, OpenCode and `codex exec` report limits as free text only; the Codex
/// app-server's limit codes are folded into the text by
/// `classify_error_message`.
///
/// A message with a `CLI_USAGE_LIMIT_PHRASES` phrase is `UsageLimit`: the user
/// waits for the limit to reset or raises it.
///   - Claude Code: "You've hit your 5-hour limit · resets 4:40pm (…)"
///   - Codex:       "You've hit your usage limit. … try again at 9:47 PM."
///
/// Throttling is `Transient`:
///   - Claude Code: "API Error: Server is temporarily limiting requests (not
///     your usage limit) · …", checked first because it names a usage limit
///   - Codex:       "rate limit exceeded: Rate limit reached for … Please try
///     again in 11.054s."
fn cli_failure_kind(message: &str) -> Option<FailureKind> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("not your usage limit") {
        return Some(FailureKind::Transient);
    }
    if CLI_USAGE_LIMIT_PHRASES
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        Some(FailureKind::UsageLimit)
    } else if lower.contains("rate limit") {
        Some(FailureKind::Transient)
    } else {
        None
    }
}

async fn clear_cli_session_id(
    deps: &AssistantDeps,
    session: &mut AssistantSession,
) -> Result<(), AssistantEngineError> {
    session.context.cli_session_id = None;
    session.context.cli_session_provider = None;
    session.updated_at = chrono::Utc::now().timestamp_millis();
    *session = repository::update_session(&deps.pool, session).await?;
    Ok(())
}

/// Whether the session's CLI session id was recorded by a connection other
/// than `connection`. Sessions recorded before connections owned them name
/// the CLI protocol instead and are compared by protocol, so upgrading
/// resets none of them; sessions older still name no owner and are kept,
/// recovering through the session-lost path if the id is stale.
fn holds_foreign_cli_session(context: &SessionContext, connection: &ProviderConnection) -> bool {
    context.cli_session_id.is_some()
        && context
            .cli_session_provider
            .as_deref()
            .is_some_and(|owner| {
                if is_cli_provider(owner) {
                    owner != connection.protocol_id
                } else {
                    owner != connection.id
                }
            })
}

/// Records `cli_session_id` as `connection`'s. Returns whether the context
/// changed and needs saving.
fn record_cli_session(
    context: &mut SessionContext,
    cli_session_id: String,
    connection: &ProviderConnection,
) -> bool {
    if context.cli_session_id.as_deref() == Some(cli_session_id.as_str())
        && context.cli_session_provider.as_deref() == Some(connection.id.as_str())
    {
        return false;
    }
    context.cli_session_id = Some(cli_session_id);
    context.cli_session_provider = Some(connection.id.clone());
    true
}

async fn set_cli_session_id(
    deps: &impl RunReporter,
    session: &mut AssistantSession,
    cli_session_id: String,
    connection: &ProviderConnection,
) -> Result<(), LocalAgentRunError> {
    if !record_cli_session(&mut session.context, cli_session_id, connection) {
        return Ok(());
    }
    session.updated_at = chrono::Utc::now().timestamp_millis();
    *session = repository::update_session(deps.pool(), session)
        .await
        .map_err(LocalAgentRunError::failed)?;
    Ok(())
}

/// The session's CLI session id, and whether it is new. An existing id is
/// claimed for `connection`, so a legacy owner is replaced by the connection
/// that resumes it.
async fn ensure_cli_session_id(
    deps: &AssistantDeps,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
) -> Result<(String, bool), AssistantEngineError> {
    let (id, is_new) = match session.context.cli_session_id.clone() {
        Some(id) => (id, false),
        None => (Uuid::new_v4().to_string(), true),
    };
    if record_cli_session(&mut session.context, id.clone(), connection) {
        session.updated_at = chrono::Utc::now().timestamp_millis();
        *session = repository::update_session(&deps.pool, session).await?;
    }
    Ok((id, is_new))
}

/// Resolve the turn's assistant message from a reusable slot.
///
/// The slot lets `run_session_turn` keep a single assistant message across an
/// automatic retry (when a stale CLI session is dropped and restarted fresh),
/// so the retry refills the *same* chat bubble instead of leaving a stray empty
/// one behind. On first use it creates the message (seeded with an empty Text
/// placeholder, like the rest of the streaming path expects) and emits
/// `MessageCreated`; subsequent calls return the stored message unchanged.
async fn ensure_assistant_message_slot(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    metadata_source: &str,
    slot: &mut Option<AssistantMessage>,
    conversation: &mut RunConversation,
    reserved_order_key: Option<i64>,
) -> Result<AssistantMessage, LocalAgentRunError> {
    if let Some(existing) = slot.as_ref() {
        return Ok(existing.clone());
    }
    let params = CreateMessageParams {
        session_id: session.id.clone(),
        role: MessageRole::Assistant,
        content: vec![ContentPart::Text {
            text: String::new(),
        }],
        provider_metadata: Some(serde_json::json!({ "source": metadata_source })),
        run_id: Some(run_id.to_string()),
    };
    let assistant_message = match reserved_order_key {
        Some(order_key) => {
            conversation
                .create_message_at(&deps.pool, params, repository::now_ms(), order_key)
                .await?
        }
        None => conversation.create_message(&deps.pool, params).await?,
    };
    let _ = deps.emit(
        session,
        Some(run_id),
        AssistantUiEvent::MessageCreated {
            message: assistant_message.clone(),
        },
    );
    *slot = Some(assistant_message.clone());
    Ok(assistant_message)
}

/// Seal the current assistant bubble and open a fresh one.
///
/// Called when the CLI takes injected input into a running or new turn. Two
/// constraints pin it there:
///
/// - It must be LATE enough that the messages it separates already exist.
///   A user message gets its order key when the user *sends* it, so a
///   bubble opened before the next message arrives renders the reply above
///   the question. Rotating on any
///   outstanding slot did exactly that.
/// - It must fall between API messages. The echo of absorbed input can
///   arrive mid-turn, but only after the previous message's blocks have
///   closed, so no block is open here. Tool calls may still be unresolved
///   (a tool started in the old row finishes in the new one), so their
///   tracking carries over.
///
/// Resetting the rest of the stream state is part of the rotation: the
/// parts just persisted must not be written a second time into the new row.
#[allow(clippy::too_many_arguments)]
async fn rotate_assistant_bubble(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    metadata_source: &str,
    assistant_message: &mut AssistantMessage,
    assistant_slot: &mut Option<AssistantMessage>,
    state: &mut ClaudeStreamState<'_>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let finalized = finalize_assistant_message(
        deps,
        session,
        run_id,
        assistant_message,
        state,
        conversation,
    )
    .await;
    emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;
    *assistant_slot = None;
    *assistant_message = ensure_assistant_message_slot(
        deps,
        session,
        run_id,
        metadata_source,
        assistant_slot,
        conversation,
        None,
    )
    .await?;
    state.clear_message();
    Ok(())
}

/// Stdin arguments for a live Claude process. `--replay-user-messages`
/// requests the echo (`isReplay`) that marks input folded into a running turn.
const CLAUDE_LIVE_INPUT_ARGS: [&str; 3] =
    ["--input-format", "stream-json", "--replay-user-messages"];

/// Mid-run input state for a live Claude process, driven by the stream.
///
/// A folded follow-up echoes at a tool boundary. Input deferred to a new
/// turn reaches `system/init` after the previous `result`, even when a
/// synthetic prompt has no replay. Stdin can close on any result: the CLI
/// drains previously written lines before exiting.
#[derive(Default)]
struct ClaudeLiveInput {
    usage: super::usage::Scope,
    observation: Option<super::usage::Attempt>,
    /// The `result_index` that ends the current turn.
    next_result: u64,
    phase: ClaudeInputPhase,
    /// The dispatcher signalled pending input that is not written yet.
    wake_pending: bool,
    /// A replay while the current turn runs would start a new reply row.
    unechoed: bool,
    queued_write_failed: bool,
}

#[derive(Default, PartialEq, Eq)]
enum ClaudeInputPhase {
    /// A turn may echo several queued lines before the first model output.
    #[default]
    Starting,
    Answering,
    BetweenTurns,
}

#[derive(Default)]
struct StreamStep {
    /// The reply to injected input starts here, in a new row.
    rotate: bool,
    /// A turn ended: recheck the queue, then close stdin if nothing new.
    may_close: bool,
}

// Arm and poll the send only after the last preparation step and Stop check.
async fn submit_cli_turn(
    arm: impl FnOnce() -> Option<super::usage::Attempt>,
    cancel: &CancellationToken,
    send: impl std::future::Future<Output = Result<(), String>>,
) -> Result<Option<super::usage::Attempt>, LocalAgentRunError> {
    if cancel.is_cancelled() {
        return Err(LocalAgentRunError::Cancelled);
    }
    let mut observation = arm();
    let Some(result) = cancel.run_until_cancelled(send).await else {
        super::usage::finish(&mut observation, "cancelled");
        return Err(LocalAgentRunError::Cancelled);
    };
    result.map_err(LocalAgentRunError::failed)?;
    Ok(observation)
}

async fn write_cli_prompt(
    child: &mut tokio::process::Child,
    usage: &super::usage::Scope,
    cancel: &CancellationToken,
    prompt: &str,
) -> Result<Option<super::usage::Attempt>, LocalAgentRunError> {
    use tokio::io::AsyncWriteExt;
    let Some(mut stdin) = child.stdin.take() else {
        return Ok(None);
    };
    let result = submit_cli_turn(|| usage.cli(), cancel, async {
        stdin
            .write_all(prompt.as_bytes())
            .await
            .map_err(|e| format!("Failed to write prompt: {e}"))
    })
    .await;
    if result.is_err() {
        super::sandbox::runner::kill_and_reap(child).await;
    }
    result
}

// EOF does not imply process exit. None means Stop won, but the caller
// still needs to persist the partial assistant message.
async fn wait_cli_exit(
    child: &mut tokio::process::Child,
    cancel: &CancellationToken,
    observation: &mut Option<super::usage::Attempt>,
    reported_error: bool,
) -> Result<Option<std::process::ExitStatus>, LocalAgentRunError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            super::usage::finish(observation, "cancelled");
            super::sandbox::runner::kill_and_reap(child).await;
            Ok(None)
        }
        status = child.wait() => {
            let status = status.map_err(|e| LocalAgentRunError::failed(e.to_string()))?;
            super::usage::cli_finished(observation, status.success() && !reported_error);
            Ok(Some(status))
        }
    }
}

impl ClaudeLiveInput {
    fn new(usage: &super::usage::Scope) -> Self {
        Self {
            usage: usage.clone(),
            ..Self::default()
        }
    }

    // Stop during image preparation leaves the turn unsubmitted. The run
    // loop owns child cleanup and finalization in either case.
    async fn write_initial(
        &mut self,
        stdin: &mut (impl tokio::io::AsyncWrite + Unpin),
        prepare: impl std::future::Future<Output = String>,
        cancel: &CancellationToken,
    ) -> Result<bool, LocalAgentRunError> {
        let payload = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(false),
            payload = prepare => payload,
        };
        if cancel.is_cancelled() {
            return Ok(false);
        }
        self.ensure_observation();
        self.write_payload(stdin, &payload, cancel)
            .await
            .map_err(|e| LocalAgentRunError::failed(format!("Failed to write prompt: {e}")))
    }

    async fn write_payload(
        &mut self,
        stdin: &mut (impl tokio::io::AsyncWrite + Unpin),
        payload: &str,
        cancel: &CancellationToken,
    ) -> std::io::Result<bool> {
        use tokio::io::AsyncWriteExt;
        let write = async {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.flush().await
        };
        match cancel.run_until_cancelled(write).await {
            Some(result) => result.map(|()| true),
            None => {
                super::usage::finish(&mut self.observation, "cancelled");
                Ok(false)
            }
        }
    }

    // Steering stays in the active turn. A later init can also confirm a
    // separate turn for input written before the previous result arrived.
    fn ensure_observation(&mut self) {
        if self.observation.is_none() {
            self.observation = self.usage.cli();
        }
    }

    // The CLI numbers the results of a process in the order it writes them. A
    // lower index than expected repeats a turn that is already saved; a higher
    // one means a result was lost.
    fn observe_result(&mut self, value: &Value) {
        // The maximum has no successor, so it is as invalid as a missing index.
        let index = value["result_index"].as_u64().filter(|i| *i < u64::MAX);
        if index.is_some_and(|index| index < self.next_result) {
            return;
        }
        // Without an init of its own the turn still leaves a gap.
        self.ensure_observation();
        if let Some(attempt) = &mut self.observation {
            attempt.claude_result(value, index == Some(self.next_result));
        }
        super::usage::cli_finished(&mut self.observation, value["is_error"] != true);
        if let Some(index) = index {
            self.next_result = index + 1;
        }
    }

    fn wake(&mut self) {
        self.wake_pending = true;
    }

    /// Consume a pending wake once input may be written. Tool calls do not
    /// hold it back: Claude Code reads a line written during a tool call
    /// when that call finishes, while a line written after its
    /// `tool_result` misses that boundary (the next model request is
    /// already on its way).
    fn take_wake(&mut self, ask_pending: bool) -> bool {
        self.phase == ClaudeInputPhase::Answering
            && !ask_pending
            && std::mem::take(&mut self.wake_pending)
    }

    // A broken stdin says nothing about unread stdout. Keep draining the
    // active reply and any earlier accepted input until Claude reports result.
    fn finished_after_write_failure(&self) -> bool {
        self.queued_write_failed && self.phase == ClaudeInputPhase::BetweenTurns && !self.unechoed
    }

    async fn finish_after_write_failure(
        child: &mut tokio::process::Child,
        reported: Option<String>,
        stderr: &Arc<Mutex<VecDeque<String>>>,
    ) -> Result<(), LocalAgentRunError> {
        // The failed follow-up has its own observation. Our cleanup signal
        // must not replace the completed turn's result with a failed exit.
        super::sandbox::runner::kill_and_reap(child).await;
        cli_turn_outcome(reported, None, stderr)
    }

    async fn write_queued(
        &mut self,
        stdin: &mut (impl tokio::io::AsyncWrite + Unpin),
        payload: &str,
        cancel: &CancellationToken,
    ) -> std::io::Result<bool> {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        if payload.is_empty() {
            return Ok(true);
        }
        let followup = self.phase == ClaudeInputPhase::BetweenTurns;
        if followup {
            self.ensure_observation();
        }
        match self.write_payload(stdin, payload, cancel).await {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error) => {
                self.queued_write_failed = true;
                if followup {
                    // A complete first line may still produce init/result. Keep
                    // the spent attempt until then so init cannot count it twice.
                    if let Some(attempt) = &mut self.observation {
                        attempt.finish("error");
                    }
                }
                return Err(error);
            }
        }
        self.delivered(true);
        Ok(true)
    }

    fn delivered(&mut self, owes_turn: bool) {
        self.unechoed |= owes_turn;
    }

    fn on_event(&mut self, value: &Value) -> StreamStep {
        let mut step = StreamStep::default();
        match value.get("type").and_then(Value::as_str) {
            Some("error") => {
                // The turn's result can still follow with its counts.
                if let Some(attempt) = &mut self.observation {
                    attempt.fail();
                }
            }
            Some("result") => {
                self.observe_result(value);
                self.phase = ClaudeInputPhase::BetweenTurns;
                step.may_close = true;
            }
            Some("system") if value["subtype"] == "init" => {
                step.rotate = self.phase == ClaudeInputPhase::BetweenTurns;
                if step.rotate {
                    self.ensure_observation();
                }
                if let Some(attempt) = &mut self.observation {
                    attempt.claude_init();
                }
                self.phase = ClaudeInputPhase::Starting;
                self.unechoed = false;
            }
            Some("assistant") => self.phase = ClaudeInputPhase::Answering,
            Some("stream_event") if value["event"]["type"] == "message_start" => {
                self.phase = ClaudeInputPhase::Answering;
            }
            Some("user") if value["isReplay"] == true => {
                self.phase = ClaudeInputPhase::Starting;
                step.rotate = std::mem::take(&mut self.unechoed);
            }
            _ => {}
        }
        step
    }
}

/// An initial frame can combine queued rows and history carried into a fresh
/// CLI session. Only mark it synthetic when all its input is automated.
fn claude_prompt_is_synthetic(
    trigger_message: Option<&ProviderInputMessage>,
    run_input: &[AssistantMessage],
    fresh_context: Option<(&RunConversation, i64)>,
) -> bool {
    trigger_message.is_none()
        && !run_input.is_empty()
        && run_input
            .iter()
            .all(|message| message.origin != MessageOrigin::User)
        && fresh_context.is_none_or(|(conversation, before)| {
            conversation
                .summary()
                .is_none_or(|summary| !has_cli_context_message_content(summary))
                && !conversation.tail().iter().any(|message| {
                    message.order_key < before
                        && message.origin == MessageOrigin::User
                        && has_cli_context_message_content(message)
                })
        })
}

/// A queued row writes one user line at the default steer priority. Empty
/// deliveries still get consumed but owe no echo or reply.
fn midrun_user_line(message: &AssistantMessage, images: &[(String, String)]) -> String {
    let text = message_text(message);
    if text.trim().is_empty() && images.is_empty() {
        return String::new();
    }
    claude_stream_json_user_message(&text, images, message.origin != MessageOrigin::User)
}

#[derive(PartialEq, Eq)]
enum ClaudeDelivery {
    DeferredByAsk,
    NoTurn,
    TurnWritten,
}

/// Best-effort delivery of pending queued messages into a live Claude Code
/// process (Mechanism B), as stream-json user lines on its stdin.
///
/// `TurnWritten` means the CLI owes a reply. `DeferredByAsk`
/// retains the wake for delivery after the question resolves. `NoTurn`
/// covers no matching messages, read or write failure, or an empty batch.
///
/// Ordering: stdin write happens BEFORE marking delivered. If the mark
/// fails (rare DB error) the followup path may re-deliver the same text —
/// a duplicate the model shrugs off. The reverse order could mark a message
/// delivered that never reached the process, silently losing it.
#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 49 against a budget of 25"
)]
#[allow(clippy::too_many_arguments)]
async fn try_deliver_queued_to_claude(
    deps: &impl RunReporter,
    workspace_root: &Path,
    session: &AssistantSession,
    run_id: &str,
    connection_id: &str,
    stdin: &mut tokio::process::ChildStdin,
    conversation: &mut RunConversation,
    live: &mut ClaudeLiveInput,
    cancel: &CancellationToken,
) -> ClaudeDelivery {
    // Leave messages queued while the user is being asked a question.
    if crate::assistant::tools::ask_user::session_has_pending_ask(&session.id) {
        return ClaudeDelivery::DeferredByAsk;
    }

    let read = signals::list_open_content(deps.pool(), &session.id);
    let pending = match cancel.run_until_cancelled(read).await {
        None => return ClaudeDelivery::NoTurn,
        Some(Ok(pending)) => pending,
        Some(Err(error)) => {
            tracing::warn!(run_id, %error, "Mid-run delivery: queue read failed");
            return ClaudeDelivery::NoTurn;
        }
    };
    // Only deliver messages aimed at this run's connection — a message the
    // user sent after switching the provider picker belongs to a followup
    // run on that provider, not to this process.
    let matching: Vec<_> = pending
        .into_iter()
        .filter(|queued| {
            queued
                .connection_id
                .as_deref()
                .is_none_or(|id| id == connection_id)
        })
        .collect();
    if matching.is_empty() {
        return ClaudeDelivery::NoTurn;
    }

    // Mid-run messages can carry images just like the initial turn, so they
    // must ride a stream-json content-block array, not the text-only line
    // (otherwise the image is silently dropped while the queue is marked
    // delivered).
    let mut payload = String::new();
    let mut message_ids = Vec::with_capacity(matching.len());
    for queued in &matching {
        let resolve = resolve_cli_image_parts(workspace_root, &queued.message.content);
        let Some(images) = cancel.run_until_cancelled(resolve).await else {
            return ClaudeDelivery::NoTurn;
        };
        payload.push_str(&midrun_user_line(&queued.message, &images));
        message_ids.push(queued.message.id.clone());
    }
    let owes_turn = !payload.is_empty();

    match live.write_queued(stdin, &payload, cancel).await {
        Ok(true) => {}
        Ok(false) => return ClaudeDelivery::NoTurn,
        Err(error) => {
            tracing::warn!(run_id, %error, "Mid-run delivery: stdin write failed; leaving messages queued");
            return ClaudeDelivery::NoTurn;
        }
    }

    if let Err(error) = signals::consume(deps.pool(), &session.id, run_id, &message_ids).await {
        tracing::warn!(
            run_id, %error,
            "Mid-run delivery: messages reached the live process but marking delivered failed; the followup run may re-deliver them"
        );
    } else {
        let _ = deps.emit(
            session,
            Some(run_id),
            AssistantUiEvent::QueuedMessagesDelivered {
                message_ids: message_ids.clone(),
            },
        );
    }
    // The exact rows written to the process are now part of the conversation.
    for queued in matching {
        conversation.upsert(queued.message);
    }
    if owes_turn {
        tracing::info!(
            run_id,
            count = message_ids.len(),
            "Delivered queued user message(s) to the live Claude run"
        );
    } else {
        // Consumed without reaching the model: nothing to say, and nothing
        // will reply. Marked delivered anyway so they stop retrying.
        tracing::warn!(
            run_id,
            count = message_ids.len(),
            "Queued user message(s) had no text and no resolvable images; \
             marked delivered without reaching the CLI"
        );
    }
    if owes_turn {
        ClaudeDelivery::TurnWritten
    } else {
        ClaudeDelivery::NoTurn
    }
}

/// The Claude Code command for one turn, without the prompt.
struct ClaudeTurnCommand<'turn> {
    connection: &'turn ProviderConnection,
    workspace_root: &'turn Path,
    cli_session_id: &'turn str,
    is_new_session: bool,
    mcp_url: &'turn str,
    mcp_token: &'turn str,
    system_prompt: &'turn str,
    midrun_input: bool,
}

impl ClaudeTurnCommand<'_> {
    fn build(&self) -> Result<(Command, String), String> {
        // Pin the subprocess cwd to the agent's workspace root. Without it, Claude
        // Code inherits CLAI's launch cwd (the repo on a dev box) and its
        // auto-memory loader pulls in unrelated projects's memory.
        // Env for the Claude Code process — see `claude_code_host_env`. Injected
        // via the host-command helper so it survives the `flatpak-spawn` hop (the
        // host CLI runs in the host's environment).
        let idle_ms = crate::assistant::tools::CLI_MCP_CLIENT_TIMEOUT
            .as_millis()
            .to_string();
        let mut env = claude_code_host_env(&idle_ms).to_vec();
        env.push((MCP_TOKEN_ENV, self.mcp_token));
        let (mut command, binary) = cli_command(self.connection, &env, Some(self.workspace_root))?;
        command
            .arg("-p")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--include-partial-messages")
            .arg("--verbose");
        if self.midrun_input {
            // stream-json input keeps stdin usable for the lifetime of the run,
            // so queued user messages reach the running task (Mechanism B)
            // instead of waiting for a followup run.
            command.args(CLAUDE_LIVE_INPUT_ARGS);
        }
        if self.is_new_session {
            command.arg("--session-id").arg(self.cli_session_id);
        } else {
            command.arg("--resume").arg(self.cli_session_id);
        }
        command
            .arg("--mcp-config")
            .arg(claude_mcp_config(self.mcp_url))
            .arg("--strict-mcp-config")
            .arg("--tools")
            .arg("")
            .arg("--disallowedTools")
            .arg(CLAUDE_DISABLED_TOOLS)
            .arg("--permission-mode")
            .arg("bypassPermissions")
            .arg("--disable-slash-commands")
            .arg("--system-prompt")
            .arg(self.system_prompt)
            .args(crate::assistant::providers::cli::CLAUDE_SETTING_SOURCES_ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let model_id = self.connection.model_id.trim();
        if !model_id.is_empty() {
            command.arg("--model").arg(model_id);
        }
        if let Some(level) = self.connection.thinking_level {
            command.arg("--effort").arg(level.to_string());
        }

        // Opt-in: when `CLAI_CC_DEBUG` is truthy, route Claude Code's own debug
        // logging (incl. its MCP client) to a dedicated file. `--debug-file`
        // implicitly enables debug mode and keeps the output off stdout/stderr so
        // it can't corrupt the `stream-json` envelope we parse. Diagnostic hook for
        // the CC 2.1.153+ "tools/list served but tools:[] / status pending" issue
        // (#63120) — lets us see CC's side of the MCP handshake.
        if cc_debug_logging_enabled() {
            let debug_path = std::env::temp_dir().join("clai-cc-debug.log");
            tracing::info!(
                target: "clai::mcp",
                path = %debug_path.display(),
                "Claude Code debug logging enabled (--debug-file)"
            );
            command.arg("--debug-file").arg(&debug_path);
        }
        Ok((command, binary))
    }
}

/// Starts a Claude process writing into `assistant_message_id`, after
/// loading the state it resumes from. The load comes first: when it fails,
/// no process has been started that the turn would then stop driving.
async fn start_claude_process<'run, P>(
    pool: &crate::db::DbPool,
    assistant_message_id: &str,
    tool_calls: &'run mut ClaudeToolCalls,
    spawn: impl FnOnce() -> Result<P, LocalAgentRunError>,
) -> Result<(ClaudeStreamState<'run>, P), LocalAgentRunError> {
    let state = ClaudeStreamState::resume(pool, assistant_message_id, tool_calls).await?;
    Ok((state, spawn()?))
}

#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 54 against a budget of 25"
)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 265 lines against a 100-line budget; split it, do not raise the budget"
)]
async fn run_claude_turn(
    deps: &AssistantDeps,
    usage: &super::usage::Scope,
    workspace_root: &Path,
    session: &AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    cli_session_id: &str,
    is_new_session: bool,
    mcp_url: &str,
    mcp_token: &str,
    cancel_token: &CancellationToken,
    trigger_message: Option<&ProviderInputMessage>,
    system_prompt: &str,
    assistant_slot: &mut Option<AssistantMessage>,
    conversation: &mut RunConversation,
    run_input: &[AssistantMessage],
    reply_order_key: &mut Option<i64>,
    tool_calls: &mut ClaudeToolCalls,
) -> Result<(), LocalAgentRunError> {
    let prompt = prepare_prompt(
        deps,
        session,
        run_id,
        trigger_message,
        CliProviderRuntime::ClaudeCode.metadata_source(),
        CliProviderRuntime::ClaudeCode.display_name(),
        is_new_session,
        conversation,
        run_input,
        reply_order_key,
    )
    .await?;
    let mut assistant_message = ensure_assistant_message_slot(
        deps,
        session,
        run_id,
        CliProviderRuntime::ClaudeCode.metadata_source(),
        assistant_slot,
        conversation,
        *reply_order_key,
    )
    .await?;
    let midrun_input = claude_midrun_input_enabled();

    let (mut state, mut child) =
        start_claude_process(&deps.pool, &assistant_message.id, tool_calls, || {
            let (mut command, binary) = ClaudeTurnCommand {
                connection,
                workspace_root,
                cli_session_id,
                is_new_session,
                mcp_url,
                mcp_token,
                system_prompt,
                midrun_input,
            }
            .build()
            .map_err(LocalAgentRunError::failed)?;
            if cancel_token.is_cancelled() {
                return Err(LocalAgentRunError::Cancelled);
            }
            command.spawn().map_err(|e| {
                LocalAgentRunError::failed(format!(
                    "Failed to launch `{}`: {}. Is Claude Code installed and on PATH?",
                    binary, e
                ))
            })
        })
        .await?;
    // With mid-run input the stdin handle stays open for the whole run —
    // it is the channel queued user messages are delivered through. In
    // legacy mode it is closed right after the prompt, as before.
    let mut live_stdin: Option<tokio::process::ChildStdin> = None;
    let mut live = ClaudeLiveInput::new(usage);
    if let Some(mut stdin) = child.stdin.take() {
        let initial = async {
            if midrun_input {
                // stream-json carries image content blocks on the user turn; the
                // legacy `-p` text path can't, so images only ride the modern
                // (default-on) mid-run input mode.
                let images = resolve_cli_user_images(workspace_root, run_input).await;
                let fresh_context = is_new_session.then(|| {
                    (
                        &*conversation,
                        reply_order_key.expect("CLI reply order was reserved"),
                    )
                });
                let synthetic =
                    claude_prompt_is_synthetic(trigger_message, run_input, fresh_context);
                claude_stream_json_user_message(&prompt, &images, synthetic)
            } else {
                prompt
            }
        };
        let written = match live.write_initial(&mut stdin, initial, cancel_token).await {
            Ok(written) => written,
            Err(error) => {
                drop(stdin);
                super::usage::finish(&mut live.observation, "error");
                super::sandbox::runner::kill_and_reap(&mut child).await;
                return Err(error);
            }
        };
        if written && midrun_input {
            live_stdin = Some(stdin);
        } else {
            drop(stdin);
        }
    }
    let stderr_tail: Arc<Mutex<VecDeque<String>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_logger(
            run_id.to_string(),
            CliProviderRuntime::ClaudeCode.display_name(),
            stderr,
            stderr_tail.clone(),
        );
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| LocalAgentRunError::failed("Claude stdout was not captured"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut result_error: Option<String> = None;
    // The dispatcher wakes this run when input is pending for the session.
    let midrun = crate::assistant::runtime::midrun(
        &crate::assistant::runtime::LiveRunKey::new(&deps.workspace_id, &session.id),
        run_id,
    )
    .unwrap_or_default();

    while !live.finished_after_write_failure() {
        if cancel_token.is_cancelled() {
            break;
        }
        if live.take_wake(crate::assistant::tools::ask_user::session_has_pending_ask(
            &session.id,
        )) {
            if let Some(stdin) = live_stdin.as_mut() {
                let delivery = try_deliver_queued_to_claude(
                    deps,
                    workspace_root,
                    session,
                    run_id,
                    &connection.id,
                    stdin,
                    conversation,
                    &mut live,
                    cancel_token,
                )
                .await;
                if live.queued_write_failed {
                    live_stdin = None;
                }
                if cancel_token.is_cancelled() {
                    continue;
                }
                if delivery == ClaudeDelivery::DeferredByAsk {
                    // The ask registered after take_wake checked it.
                    live.wake();
                }
            }
        }
        let update_due = state.update_throttle.due();
        let line = tokio::select! {
            _ = cancel_token.cancelled() => continue,
            _ = midrun.notified(), if live_stdin.is_some() => {
                live.wake();
                continue;
            }
            _ = sleep_until_due(update_due) => {
                let due = state.update_throttle.take_due(std::time::Instant::now());
                emit_assistant_update(deps, session, run_id, due);
                continue;
            }
            next = lines.next_line() => next
        }
        .map_err(|e| LocalAgentRunError::failed(e.to_string()));
        let line = emit_pending_on_err(line, deps, session, run_id, &mut state.update_throttle)?;

        let Some(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        log_cli_stream_line("claude-code", run_id, &line);
        let value = serde_json::from_str::<Value>(&line).map_err(|e| {
            LocalAgentRunError::failed(format!("Invalid Claude stream-json event: {}", e))
        });
        let value = emit_pending_on_err(value, deps, session, run_id, &mut state.update_throttle)?;

        let step = live.on_event(&value);
        if step.rotate {
            rotate_assistant_bubble(
                deps,
                session,
                run_id,
                CliProviderRuntime::ClaudeCode.metadata_source(),
                &mut assistant_message,
                assistant_slot,
                &mut state,
                conversation,
            )
            .await?;
        }

        let handled = handle_claude_event(
            deps,
            session,
            run_id,
            &assistant_message,
            &value,
            &mut state,
            &mut result_error,
            conversation,
        )
        .await;
        emit_pending_on_err(handled, deps, session, run_id, &mut state.update_throttle)?;

        if step.may_close {
            if let Some(stdin) = live_stdin.as_mut() {
                // End-of-turn race: a message may have been queued since the
                // last delivery. Fold it in now instead of closing; if
                // delivery declines, the followup run has it.
                let delivery = try_deliver_queued_to_claude(
                    deps,
                    workspace_root,
                    session,
                    run_id,
                    &connection.id,
                    stdin,
                    conversation,
                    &mut live,
                    cancel_token,
                )
                .await;
                if delivery != ClaudeDelivery::TurnWritten {
                    // Dropping stdin tells Claude no more input is coming; it
                    // still answers anything already written, then exits,
                    // ending the loop at EOF like the legacy path.
                    live_stdin = None;
                }
            }
        }
    }

    drop(live_stdin);
    let outcome = if live.finished_after_write_failure() {
        ClaudeLiveInput::finish_after_write_failure(&mut child, result_error, &stderr_tail).await
    } else {
        let status = wait_cli_exit(
            &mut child,
            cancel_token,
            &mut live.observation,
            result_error.is_some(),
        )
        .await;
        let status =
            emit_pending_on_err(status, deps, session, run_id, &mut state.update_throttle)?;
        match status {
            Some(status) => cli_exit_outcome(
                CliProviderRuntime::ClaudeCode.display_name(),
                result_error,
                status,
                &stderr_tail,
            ),
            None => Err(LocalAgentRunError::Cancelled),
        }
    };
    let finalized = finalize_assistant_message(
        deps,
        session,
        run_id,
        &assistant_message,
        &mut state,
        conversation,
    )
    .await;
    emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;

    outcome
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 165 lines against a 100-line budget; split it, do not raise the budget"
)]
async fn run_codex_turn(
    deps: &AssistantDeps,
    usage: &super::usage::Scope,
    workspace_root: &Path,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    mcp_url: &str,
    mcp_token: &str,
    cancel_token: &CancellationToken,
    trigger_message: Option<&ProviderInputMessage>,
    system_prompt: &str,
    assistant_slot: &mut Option<AssistantMessage>,
    conversation: &mut RunConversation,
    run_input: &[AssistantMessage],
    reply_order_key: &mut Option<i64>,
) -> Result<(), LocalAgentRunError> {
    let existing_thread_id = session.context.cli_session_id.clone();
    let prompt = prepare_prompt(
        deps,
        session,
        run_id,
        trigger_message,
        CliProviderRuntime::Codex.metadata_source(),
        CliProviderRuntime::Codex.display_name(),
        existing_thread_id.is_none(),
        conversation,
        run_input,
        reply_order_key,
    )
    .await?;
    let developer_instructions = codex_developer_instructions(system_prompt);
    let prompt_chars = prompt.chars().count();
    trace_codex_input_sizes(run_id, "exec", &developer_instructions, &prompt);
    if prompt_chars > CODEX_TURN_INPUT_MAX_CHARS {
        return Err(LocalAgentRunError::failed(codex_input_too_large_message(
            prompt_chars,
        )));
    }

    let assistant_message = ensure_assistant_message_slot(
        deps,
        session,
        run_id,
        CliProviderRuntime::Codex.metadata_source(),
        assistant_slot,
        conversation,
        *reply_order_key,
    )
    .await?;

    let (version_command, _) =
        cli_command(connection, &codex_host_env(mcp_token), Some(workspace_root))
            .map_err(LocalAgentRunError::failed)?;
    let codex = tokio::select! {
        _ = cancel_token.cancelled() => return Err(LocalAgentRunError::Cancelled),
        checked = codex_app_server::check_codex_cli(version_command) =>
            checked.map_err(LocalAgentRunError::failed)?,
    };
    // Env (MCP token + timeout) goes through the helper so it survives the
    // `flatpak-spawn --host` hop — under Flatpak the host CLI runs in the
    // host's environment, not the sandbox's.
    let (mut command, binary) =
        cli_command(connection, &codex_host_env(mcp_token), Some(workspace_root))
            .map_err(LocalAgentRunError::failed)?;
    command.arg("exec");
    match existing_thread_id.as_deref() {
        Some(thread_id) => {
            command.arg("resume");
            add_codex_common_args(
                &mut command,
                &codex,
                connection,
                mcp_url,
                &developer_instructions,
                false,
                workspace_root,
            );
            command.arg(thread_id);
        }
        None => {
            add_codex_common_args(
                &mut command,
                &codex,
                connection,
                mcp_url,
                &developer_instructions,
                true,
                workspace_root,
            );
        }
    }
    // Attach images from the latest user turn. `--image` is valid on both the
    // fresh `exec` (via shared options) and `exec resume` (ResumeArgsRaw.images)
    // paths; codex reads the files itself. Only present on the turn the user
    // actually sent them, so no per-turn re-send.
    for image_path in resolve_codex_image_paths(workspace_root, run_input) {
        command.arg("--image").arg(image_path);
    }
    command
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if cancel_token.is_cancelled() {
        return Err(LocalAgentRunError::Cancelled);
    }
    let mut child = command.spawn().map_err(|e| {
        LocalAgentRunError::failed(format!(
            "Failed to launch `{}`: {}. Is Codex CLI installed and on PATH?",
            binary, e
        ))
    })?;
    let mut observation = write_cli_prompt(&mut child, usage, cancel_token, &prompt).await?;

    let stderr_tail: Arc<Mutex<VecDeque<String>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_logger(
            run_id.to_string(),
            CliProviderRuntime::Codex.display_name(),
            stderr,
            stderr_tail.clone(),
        );
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| LocalAgentRunError::failed("Codex stdout was not captured"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut state = CodexStreamState::exec();
    let mut result_error: Option<String> = None;

    loop {
        let update_due = state.update_throttle.due();
        let line = tokio::select! {
            _ = cancel_token.cancelled() => break,
            _ = sleep_until_due(update_due) => {
                let due = state.update_throttle.take_due(std::time::Instant::now());
                emit_assistant_update(deps, session, run_id, due);
                continue;
            }
            next = lines.next_line() => next
        }
        .map_err(|e| LocalAgentRunError::failed(e.to_string()));
        let line = emit_pending_on_err(line, deps, session, run_id, &mut state.update_throttle)?;

        let Some(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        log_cli_stream_line("codex", run_id, &line);
        let value = serde_json::from_str::<Value>(&line)
            .map_err(|e| LocalAgentRunError::failed(format!("Invalid Codex JSONL event: {}", e)));
        let value = emit_pending_on_err(value, deps, session, run_id, &mut state.update_throttle)?;
        observe_exec_terminal(CODEX_PROVIDER_ID, &value, &mut observation);
        let handled = handle_codex_event(
            deps,
            session,
            connection,
            run_id,
            &assistant_message,
            &value,
            &mut state,
            &mut result_error,
            conversation,
        )
        .await;
        emit_pending_on_err(handled, deps, session, run_id, &mut state.update_throttle)?;
    }

    let status = wait_cli_exit(
        &mut child,
        cancel_token,
        &mut observation,
        result_error.is_some(),
    )
    .await;
    let status = emit_pending_on_err(status, deps, session, run_id, &mut state.update_throttle)?;
    let finalized = finalize_assistant_message_from_parts(
        deps,
        session,
        run_id,
        &assistant_message,
        &state.parts,
        conversation,
    )
    .await;
    emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;

    cli_exit_outcome(
        CliProviderRuntime::Codex.display_name(),
        result_error,
        status.ok_or(LocalAgentRunError::Cancelled)?,
        &stderr_tail,
    )
}

// ---------------------------------------------------------------------------
// Codex app-server transport driver (default; false-y CLAI_CODEX_APP_SERVER
// falls back to codex exec)
// ---------------------------------------------------------------------------

/// Run a Codex turn over the `codex app-server` JSON-RPC transport instead of
/// `codex exec`: streaming, tool calls, errors, plus real-time mid-run
/// input via `turn/steer` (queued messages are injected into the live turn).
/// Reuses the shared [`CodexStreamState`] + tool-call helpers by normalizing
/// app-server items into the exec item shape.
#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 41 against a budget of 25"
)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 244 lines against a 100-line budget; split it, do not raise the budget"
)]
async fn run_codex_turn_app_server(
    deps: &AssistantDeps,
    usage: &super::usage::Scope,
    workspace_root: &Path,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    mcp_url: &str,
    mcp_token: &str,
    cancel_token: &CancellationToken,
    trigger_message: Option<&ProviderInputMessage>,
    system_prompt: &str,
    assistant_slot: &mut Option<AssistantMessage>,
    conversation: &mut RunConversation,
    run_input: &[AssistantMessage],
    reply_order_key: &mut Option<i64>,
) -> Result<(), LocalAgentRunError> {
    use crate::assistant::codex_app_server as aps;

    let existing_thread_id = session.context.cli_session_id.clone();
    let prompt = prepare_prompt(
        deps,
        session,
        run_id,
        trigger_message,
        CliProviderRuntime::Codex.metadata_source(),
        CliProviderRuntime::Codex.display_name(),
        existing_thread_id.is_none(),
        conversation,
        run_input,
        reply_order_key,
    )
    .await?;
    let developer_instructions = codex_developer_instructions(system_prompt);
    let prompt_chars = prompt.chars().count();
    trace_codex_input_sizes(run_id, "app-server", &developer_instructions, &prompt);
    if prompt_chars > CODEX_TURN_INPUT_MAX_CHARS {
        return Err(LocalAgentRunError::failed(codex_input_too_large_message(
            prompt_chars,
        )));
    }

    let mut assistant_message = ensure_assistant_message_slot(
        deps,
        session,
        run_id,
        CliProviderRuntime::Codex.metadata_source(),
        assistant_slot,
        conversation,
        *reply_order_key,
    )
    .await?;

    let (command, _) = cli_command(connection, &codex_host_env(mcp_token), Some(workspace_root))
        .map_err(LocalAgentRunError::failed)?;
    if cancel_token.is_cancelled() {
        return Err(LocalAgentRunError::Cancelled);
    }
    let mut transport =
        aps::AppServerTransport::spawn(command).map_err(LocalAgentRunError::failed)?;

    let stderr_tail: Arc<Mutex<VecDeque<String>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
    if let Some(stderr) = transport.take_stderr() {
        spawn_stderr_logger(
            run_id.to_string(),
            CliProviderRuntime::Codex.display_name(),
            stderr,
            stderr_tail.clone(),
        );
    }

    let client_version = env!("CARGO_PKG_VERSION");
    let model = {
        let m = connection.model_id.trim();
        (!m.is_empty() && m != "default").then_some(m)
    };
    let cwd = workspace_root.to_string_lossy();
    let thread_options = aps::ThreadOptions {
        thread_id: existing_thread_id.as_deref(),
        cwd: Some(cwd.as_ref()),
        model,
        thinking_level: connection.thinking_level,
        developer_instructions: &developer_instructions,
        mcp_url,
        mcp_token_env: MCP_TOKEN_ENV,
        mcp_tool_timeout_secs: crate::assistant::tools::CLI_MCP_CLIENT_TIMEOUT.as_secs(),
    };

    // Handshake: initialize -> config/read -> thread/start|resume. Startup
    // notifications are ignored by the request/await helper.
    let initialized = aps_request_await(
        &mut transport,
        cancel_token,
        aps::initialize_request(1, client_version),
    )
    .await?;
    let codex = aps::isolating_codex(&initialized).map_err(LocalAgentRunError::failed)?;
    let effective_config = aps_request_await(
        &mut transport,
        cancel_token,
        aps::config_read_request(2, &thread_options),
    )
    .await?;
    let thread_request = aps::thread_request(3, &codex, &thread_options, &effective_config)
        .map_err(LocalAgentRunError::failed)?;
    let thread_result = aps_request_await(&mut transport, cancel_token, thread_request).await?;
    // The model Codex resolved for the thread; a context window is only
    // attributable when it is known.
    let resolved_model = thread_result
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(thread_id) = thread_result
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
    {
        set_cli_session_id(deps, session, thread_id.to_string(), connection).await?;
    }
    let thread_id =
        session.context.cli_session_id.clone().ok_or_else(|| {
            LocalAgentRunError::failed("codex app-server did not return a thread id")
        })?;

    // Fire the turn. We do not block on its response; the turn is tracked via
    // notifications in the loop below.
    let mut input = vec![aps::text_user_input(&prompt)];
    for image_path in resolve_codex_image_paths(workspace_root, run_input) {
        input.push(aps::local_image_user_input(&image_path.to_string_lossy()));
    }
    let request = aps::turn_start_request(TURN_START_REQUEST_ID, &thread_id, input);
    let resumed = thread_options.thread_id.is_some();
    let arm = || usage.codex_turn(&effective_config, &thread_result, resumed);
    let mut observation = match submit_cli_turn(arm, cancel_token, transport.send(&request)).await {
        Ok(observation) => observation,
        Err(error) => {
            transport.kill().await;
            return Err(error);
        }
    };

    let mut state = CodexStreamState::app_server();
    let mut result_error: Option<String> = None;
    let mut connection_closed = false;
    // The response can precede turn/started. Filter stale events immediately,
    // but wait for the notification before steering.
    let mut accepted_turn_id = None;
    // Set on turn/started, cleared on turn/completed. Steering is only valid
    // while a turn is active, and `turn/steer` must carry this exact id.
    let mut active_turn_id: Option<String> = None;
    // Monotonic id for client-initiated requests after the handshake
    // (steer/interrupt), kept distinct from the handshake ids 1-4.
    let mut next_request_id: i64 = 10;
    // steer request id -> the queued message rows carried by that steer,
    // awaiting the server's accept/reject response. Best-effort and per-turn:
    // the map lives only until `turn/completed` breaks the loop, and an entry
    // whose response never arrives just leaves its messages pending in the DB
    // for the follow-up run (no delivery is lost, nothing outlives the turn).
    let mut pending_steer: HashMap<i64, Vec<AssistantMessage>> = HashMap::new();
    // Message ids with a steer in flight so a later poll tick does not
    // re-send them before the response lands.
    let mut inflight_steer: HashSet<String> = HashSet::new();
    let mut steer_poll =
        tokio::time::interval(std::time::Duration::from_millis(STEER_POLL_INTERVAL_MS));
    loop {
        let update_due = state.update_throttle.due();
        let message = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                super::usage::finish(&mut observation, "cancelled");
                // A partial JSON line cannot carry another request.
                if transport.can_send() {
                    let interrupt = aps::turn_interrupt_request(next_request_id, &thread_id);
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), transport.send(&interrupt)).await;
                }
                transport.kill().await;
                let finalized = finalize_assistant_message_from_parts(
                    deps,
                    session,
                    run_id,
                    &assistant_message,
                    &state.parts,
                    conversation,
                )
                .await;
                emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;
                return Err(LocalAgentRunError::Cancelled);
            }
            _ = steer_poll.tick(), if transport.can_send() && active_turn_id.is_some() => {
                if let Some(turn_id) = active_turn_id.as_deref() {
                    let lookup = build_codex_steer(
                        &deps.pool, session, &connection.id, &thread_id, turn_id,
                        next_request_id, &mut inflight_steer,
                    );
                    if let Some(messages) = poll_codex_steer(
                        &mut steer_poll, cancel_token, &mut transport, lookup,
                    ).await {
                        pending_steer.insert(next_request_id, messages);
                        next_request_id += 1;
                    }
                }
                continue;
            }
            _ = sleep_until_due(update_due) => {
                let due = state.update_throttle.take_due(std::time::Instant::now());
                emit_assistant_update(deps, session, run_id, due);
                continue;
            }
            msg = transport.recv() => msg,
        };
        let Some(message) = message else {
            // Stdout closed without `turn/completed`: the server died mid-turn.
            // Surface it as a failure so the run isn't finalized as a silently
            // truncated success (partial parts are still persisted below).
            connection_closed = true;
            break;
        };
        if aps::is_server_request(&message) {
            if let Some(id) = message.get("id") {
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let response = aps::server_request_response(id, method);
                if transport.can_send() {
                    if let Some(Err(error)) = cancel_token
                        .run_until_cancelled(transport.send(&response))
                        .await
                    {
                        tracing::warn!(%error, "Codex response write failed; draining stdout");
                    }
                }
            }
            continue;
        }
        if aps::is_response(&message) {
            if aps::response_id(&message) == Some(TURN_START_REQUEST_ID) {
                match app_server_turn_start(&message) {
                    Ok(id) => accepted_turn_id = id.map(str::to_owned),
                    Err(error) => {
                        result_error = Some(error);
                        break;
                    }
                }
                continue;
            }
            // The only responses we act on are steer accept/reject; everything
            // else (handshake echoes) is informational.
            if let Some(id) = aps::response_id(&message) {
                if let Some(messages) = pending_steer.remove(&id) {
                    let accepted = resolve_codex_steer_response(
                        deps,
                        session,
                        run_id,
                        &message,
                        messages,
                        &mut inflight_steer,
                        conversation,
                    )
                    .await;
                    // The steered user message was written to the conversation
                    // when the user hit send (an earlier `created_at`). Close
                    // the current assistant message and open a fresh one so the
                    // post-steer output sorts *after* that user message instead
                    // of accreting into one bubble that renders before it.
                    if accepted {
                        assistant_message = split_codex_assistant_message(
                            deps,
                            session,
                            run_id,
                            CliProviderRuntime::Codex.metadata_source(),
                            &assistant_message,
                            &mut state,
                            assistant_slot,
                            conversation,
                        )
                        .await?;
                    }
                }
            }
            continue;
        }
        let Some(method) = aps::notification_method(&message) else {
            continue;
        };
        let turn_id = accepted_turn_id.as_deref().or(active_turn_id.as_deref());
        if let Some(observation) = &mut observation {
            observation.codex_notification(&message, &thread_id, turn_id);
        }
        if method == aps::TOKEN_USAGE_UPDATED {
            if let Some(window) = compaction_budget::codex_usable_window(
                message.get("params").unwrap_or(&Value::Null),
                &thread_id,
                active_turn_id.as_deref(),
            ) {
                compaction_budget::record_codex_window(
                    compaction_budget::CodexWindowScope::new(
                        &deps.workspace_id,
                        &session.id,
                        connection,
                        &thread_id,
                    ),
                    resolved_model.as_deref(),
                    window,
                );
            }
            continue;
        }
        if matches!(method, "turn/started" | "turn/completed" | "error")
            && stale_app_server_event(&message, &thread_id, turn_id)
        {
            continue;
        }
        observe_app_server_terminal(method, &message, &mut observation);
        let turn_done = handle_app_server_notification(
            deps,
            session,
            connection,
            run_id,
            &assistant_message,
            method,
            &message,
            &mut state,
            &mut result_error,
            &mut active_turn_id,
            conversation,
        )
        .await;
        let turn_done =
            emit_pending_on_err(turn_done, deps, session, run_id, &mut state.update_throttle)?;
        if turn_done {
            break;
        }
    }

    // A rejected start or closed connection has no terminal notification.
    super::usage::finish(&mut observation, "error");
    transport.kill().await;
    let finalized = finalize_assistant_message_from_parts(
        deps,
        session,
        run_id,
        &assistant_message,
        &state.parts,
        conversation,
    )
    .await;
    emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;

    let failed_exit =
        connection_closed.then(|| "codex app-server closed the connection mid-turn".to_string());
    cli_turn_outcome(result_error, failed_exit, &stderr_tail)
}

fn app_server_turn_start(response: &Value) -> Result<Option<&str>, String> {
    if let Some(error) = response.get("error") {
        return Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("codex app-server rejected turn/start")
            .to_string());
    }
    Ok(response["result"]["turn"]["id"].as_str())
}

/// Send a JSON-RPC request and read messages until its matching response,
/// answering any interleaved server->client requests and ignoring startup
/// notifications. Returns the response `result` (or a failure on error/close).
async fn aps_request_await(
    transport: &mut codex_app_server::AppServerTransport,
    cancel_token: &CancellationToken,
    request: Value,
) -> Result<Value, LocalAgentRunError> {
    if cancel_token.is_cancelled() {
        transport.kill().await;
        return Err(LocalAgentRunError::Cancelled);
    }
    let handshake = tokio::time::timeout(
        codex_app_server::HANDSHAKE_TIMEOUT,
        aps_handshake(transport, request),
    );
    let result = match cancel_token.run_until_cancelled(handshake).await {
        None => Err(LocalAgentRunError::Cancelled),
        Some(Err(_)) => Err(LocalAgentRunError::failed(format!(
            "codex app-server did not answer the handshake within {}s",
            codex_app_server::HANDSHAKE_TIMEOUT.as_secs()
        ))),
        Some(Ok(result)) => result,
    };
    if result.is_err() {
        transport.kill().await;
    }
    result
}

async fn aps_handshake(
    transport: &mut codex_app_server::AppServerTransport,
    request: Value,
) -> Result<Value, LocalAgentRunError> {
    let want_id = request.get("id").and_then(Value::as_i64);
    transport
        .send(&request)
        .await
        .map_err(LocalAgentRunError::failed)?;
    loop {
        let message = transport.recv().await;
        let Some(message) = message else {
            return Err(LocalAgentRunError::failed(
                "codex app-server closed the connection during handshake",
            ));
        };
        if codex_app_server::is_server_request(&message) {
            if let Some(id) = message.get("id") {
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                transport
                    .send(&codex_app_server::server_request_response(id, method))
                    .await
                    .map_err(LocalAgentRunError::failed)?;
            }
            continue;
        }
        if codex_app_server::is_response(&message)
            && codex_app_server::response_id(&message) == want_id
        {
            if let Some(error) = message.get("error") {
                let msg = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex app-server request failed");
                return Err(LocalAgentRunError::failed(msg.to_string()));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
        // Ignore notifications that arrive during the handshake.
    }
}

/// Handle one app-server notification. Returns `true` when the turn is finished
/// (`turn/completed`). Reuses [`handle_codex_item`] by normalizing app-server
/// items into the exec item shape.
#[allow(clippy::too_many_arguments)]
async fn handle_app_server_notification(
    deps: &impl RunReporter,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    assistant_message: &AssistantMessage,
    method: &str,
    message: &Value,
    state: &mut CodexStreamState,
    result_error: &mut Option<String>,
    active_turn_id: &mut Option<String>,
    conversation: &mut RunConversation,
) -> Result<bool, LocalAgentRunError> {
    let null = Value::Null;
    let params = message.get("params").unwrap_or(&null);
    match method {
        "thread/started" => {
            if let Some(thread_id) = params
                .get("thread")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
            {
                set_cli_session_id(deps, session, thread_id.to_string(), connection).await?;
            }
        }
        "turn/started" => {
            *active_turn_id = params
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        "item/started" => {
            // Persist the running state of an MCP tool call early so the UI can
            // show it in-flight, mirroring the exec `item.started` handling.
            if let Some(item) = params.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("mcpToolCall") {
                    if let Some(normalized) = normalize_app_server_item(item) {
                        handle_codex_item(
                            deps,
                            session,
                            run_id,
                            assistant_message,
                            state,
                            &normalized,
                            false,
                            conversation,
                        )
                        .await?;
                    }
                }
            }
        }
        "item/completed" => {
            if let Some(item) = params.get("item") {
                if let Some(normalized) = normalize_app_server_item(item) {
                    handle_codex_item(
                        deps,
                        session,
                        run_id,
                        assistant_message,
                        state,
                        &normalized,
                        true,
                        conversation,
                    )
                    .await?;
                }
            }
        }
        "error" => {
            if result_error.is_none() {
                let error = params.get("error").unwrap_or(&null);
                let msg = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex run failed");
                let code = error.get("codexErrorInfo").and_then(Value::as_str);
                *result_error = Some(codex_app_server::classify_error_message(code, msg));
            }
        }
        "turn/completed" => {
            let turn = params.get("turn");
            if turn.and_then(|t| t.get("status")).and_then(Value::as_str) == Some("failed")
                && result_error.is_none()
            {
                if let Some(error) = turn.and_then(|t| t.get("error")) {
                    let msg = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex turn failed");
                    let code = error.get("codexErrorInfo").and_then(Value::as_str);
                    *result_error = Some(codex_app_server::classify_error_message(code, msg));
                }
            }
            *active_turn_id = None;
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}

async fn poll_codex_steer(
    interval: &mut tokio::time::Interval,
    cancel: &CancellationToken,
    transport: &mut codex_app_server::AppServerTransport,
    lookup: impl std::future::Future<Output = Option<(Value, Vec<AssistantMessage>)>>,
) -> Option<Vec<AssistantMessage>> {
    let poll = async {
        let (request, messages) = lookup.await?;
        if cancel.is_cancelled() {
            return None;
        }
        if let Err(error) = transport.send(&request).await {
            tracing::warn!(%error, "Codex steering write failed; leaving messages queued and draining stdout");
            return None;
        }
        Some(messages)
    };
    let sent = cancel.run_until_cancelled(poll).await.flatten();
    // Start the next interval after the lookup and write. An overdue tick
    // must not repeatedly win the biased select ahead of buffered replies.
    interval.reset();
    sent
}

/// Read pending queued user messages for this connection and build a
/// `turn/steer` request carrying their text. Image-bearing messages are left
/// queued for the followup run (which resolves image paths); steering carries
/// text only. Marks the chosen ids in-flight so a later tick will not re-send
/// them before the accept/reject response lands. Returns `None` when there is
/// nothing steerable right now.
async fn build_codex_steer(
    pool: &crate::db::DbPool,
    session: &AssistantSession,
    connection_id: &str,
    thread_id: &str,
    turn_id: &str,
    request_id: i64,
    inflight: &mut HashSet<String>,
) -> Option<(Value, Vec<AssistantMessage>)> {
    // Interrupting while the user is being asked a question would tear the
    // question down; leave messages queued until it resolves.
    if crate::assistant::tools::ask_user::session_has_pending_ask(&session.id) {
        return None;
    }
    let pending = signals::list_open_content(pool, &session.id).await.ok()?;
    let mut input = Vec::new();
    let mut messages = Vec::new();
    let mut total_chars = 0usize;
    for queued in pending {
        if queued
            .connection_id
            .as_deref()
            .is_some_and(|id| id != connection_id)
            || inflight.contains(&queued.message.id)
        {
            continue;
        }
        if queued
            .message
            .content
            .iter()
            .any(|part| matches!(part, ContentPart::Image { .. }))
        {
            continue; // defer image messages to the followup run
        }
        let text = message_text(&queued.message);
        if text.trim().is_empty() {
            continue;
        }
        let text_chars = text.chars().count();
        if total_chars.saturating_add(text_chars) > CODEX_TURN_INPUT_MAX_CHARS {
            // Preserve queue order and leave this and later messages for the
            // normal follow-up turn, whose preflight and compaction recovery
            // produce the actionable oversized-input error.
            break;
        }
        total_chars += text_chars;
        input.push(codex_app_server::text_user_input(&text));
        messages.push(queued.message);
    }
    if input.is_empty() {
        return None;
    }
    for message in &messages {
        inflight.insert(message.id.clone());
    }
    Some((
        codex_app_server::turn_steer_request(request_id, thread_id, turn_id, input),
        messages,
    ))
}

/// After a `turn/steer` is accepted, close the current assistant message and
/// open a fresh one. The steered user message already sits in the conversation
/// with the `created_at` it got when the user hit send, so without this split
/// the whole turn accretes into a single assistant message whose `created_at`
/// is frozen at turn start — making the reply (including the handling of the
/// steered comment) render *before* the comment itself. Splitting yields the
/// natural order: pre-steer output, the user's message, then post-steer output.
#[allow(clippy::too_many_arguments)]
async fn split_codex_assistant_message(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    metadata_source: &str,
    current: &AssistantMessage,
    state: &mut CodexStreamState,
    slot: &mut Option<AssistantMessage>,
    conversation: &mut RunConversation,
) -> Result<AssistantMessage, LocalAgentRunError> {
    let has_content = !non_empty_content_parts(&state.parts).is_empty()
        || !state.persisted_tool_item_ids.is_empty();
    if has_content {
        // Persist the pre-steer segment as its own completed message.
        let finalized = finalize_assistant_message_from_parts(
            deps,
            session,
            run_id,
            current,
            &state.parts,
            conversation,
        )
        .await;
        emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;
    } else {
        // Nothing emitted yet: drop the empty placeholder rather than leave an
        // empty bubble before the user's steered message.
        let _ = conversation.delete_message(&deps.pool, &current.id).await;
        let _ = deps.emit(
            session,
            Some(run_id),
            AssistantUiEvent::MessageDeleted {
                message_id: current.id.clone(),
            },
        );
    }
    // Start the post-steer segment fresh. Keep the tool-item dedup set so an
    // item echoed across the split is not persisted twice; reset the delta
    // throttle so the new message's first delta emits promptly.
    state.parts.clear();
    state.update_throttle = UpdateThrottle::default();
    *slot = None;
    ensure_assistant_message_slot(
        deps,
        session,
        run_id,
        metadata_source,
        slot,
        conversation,
        None,
    )
    .await
}

/// Resolve a `turn/steer` response: on accept, mark the carried messages
/// delivered and notify the UI; on reject (turn ended / id mismatch) leave them
/// queued so the followup run delivers them. Always clears their in-flight mark.
#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 26 against a budget of 25"
)]
#[allow(clippy::too_many_arguments)]
async fn resolve_codex_steer_response(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    response: &Value,
    messages: Vec<AssistantMessage>,
    inflight: &mut HashSet<String>,
    conversation: &mut RunConversation,
) -> bool {
    let message_ids: Vec<String> = messages.iter().map(|message| message.id.clone()).collect();
    for id in &message_ids {
        inflight.remove(id);
    }
    if response.get("error").is_some() {
        tracing::info!(
            run_id,
            count = message_ids.len(),
            "codex turn/steer rejected; leaving messages queued for the followup run"
        );
        return false;
    }
    match signals::consume(&deps.pool, &session.id, run_id, &message_ids).await {
        Ok(()) => {
            let _ = deps.emit(
                session,
                Some(run_id),
                AssistantUiEvent::QueuedMessagesDelivered {
                    message_ids: message_ids.clone(),
                },
            );
            tracing::info!(
                run_id,
                count = message_ids.len(),
                "Steered queued user message(s) into the live Codex turn"
            );
        }
        Err(error) => tracing::warn!(
            run_id, %error,
            "codex steer accepted but marking delivered failed; the followup run may re-deliver"
        ),
    }
    // Accepted by Codex (the input entered the live turn) regardless of the DB
    // mark result — the caller splits the assistant message either way so the
    // post-steer output is ordered after the user's message.
    for message in messages {
        conversation.upsert(message);
    }
    true
}

/// Normalize an app-server `ThreadItem` (camelCase) into the exec item shape so
/// the shared [`handle_codex_item`] can persist/emit it unchanged. Returns
/// `None` for item kinds CLAI does not surface (userMessage, plan, ...).
fn normalize_app_server_item(item: &Value) -> Option<Value> {
    let kind = item.get("type").and_then(Value::as_str)?;
    match kind {
        "agentMessage" => Some(serde_json::json!({
            "type": "agent_message",
            "text": item.get("text").cloned().unwrap_or(Value::Null),
        })),
        "reasoning" => {
            let text = app_server_reasoning_text(item);
            if text.is_empty() {
                None
            } else {
                Some(serde_json::json!({ "type": "reasoning", "text": text }))
            }
        }
        // These already share the exec field names (id/server/tool/arguments/
        // result/error/status, command, query); only the discriminant differs.
        "mcpToolCall" | "commandExecution" | "fileChange" | "webSearch" => {
            let mut normalized = item.clone();
            let exec_type = match kind {
                "mcpToolCall" => "mcp_tool_call",
                "commandExecution" => "command_execution",
                "fileChange" => "file_change",
                _ => "web_search",
            };
            normalized["type"] = Value::String(exec_type.to_string());
            Some(normalized)
        }
        _ => None,
    }
}

/// Flatten an app-server `reasoning` item's `content`/`summary` arrays into a
/// single string. Elements are either `{ "text": "..." }` objects or bare
/// strings; anything else is skipped.
fn app_server_reasoning_text(item: &Value) -> String {
    let mut out: Vec<String> = Vec::new();
    for key in ["content", "summary"] {
        if let Some(arr) = item.get(key).and_then(Value::as_array) {
            for element in arr {
                if let Some(text) = element.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        out.push(text.to_string());
                    }
                } else if let Some(text) = element.as_str() {
                    if !text.is_empty() {
                        out.push(text.to_string());
                    }
                }
            }
        }
        if !out.is_empty() {
            break; // prefer content; fall back to summary only if content empty
        }
    }
    out.join("\n")
}

fn codex_developer_instructions(system_prompt: &str) -> String {
    format!(
        "System instructions for this CLAI run:\n{}\n\nUse the connected `clai` MCP tools for workspace work, shell execution, file access, and user interaction.",
        system_prompt
    )
}

fn trace_codex_input_sizes(
    run_id: &str,
    transport: &str,
    developer_instructions: &str,
    prompt: &str,
) {
    tracing::info!(
        target: "clai::cli_session",
        run_id,
        transport,
        developer_instruction_chars = developer_instructions.chars().count(),
        user_input_chars = prompt.chars().count(),
        "Prepared separate Codex developer instructions and user input"
    );
}

fn codex_input_too_large_message(actual_chars: usize) -> String {
    format!(
        "Codex turn input exceeds the maximum length of {} characters (input_too_large, actual_chars={}). CLAI can recover by compacting the conversation and retrying; if this error repeats, run `/compact` or start a new thread before retrying.",
        CODEX_TURN_INPUT_MAX_CHARS, actual_chars
    )
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 152 lines against a 100-line budget; split it, do not raise the budget"
)]
async fn run_opencode_turn(
    deps: &AssistantDeps,
    usage: &super::usage::Scope,
    workspace_root: &Path,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    mcp_url: &str,
    mcp_token: &str,
    cancel_token: &CancellationToken,
    trigger_message: Option<&ProviderInputMessage>,
    system_prompt: &str,
    assistant_slot: &mut Option<AssistantMessage>,
    conversation: &mut RunConversation,
    run_input: &[AssistantMessage],
    reply_order_key: &mut Option<i64>,
) -> Result<(), LocalAgentRunError> {
    let existing_session_id = session.context.cli_session_id.clone();
    let prompt = prepare_prompt(
        deps,
        session,
        run_id,
        trigger_message,
        CliProviderRuntime::OpenCode.metadata_source(),
        CliProviderRuntime::OpenCode.display_name(),
        existing_session_id.is_none(),
        conversation,
        run_input,
        reply_order_key,
    )
    .await?;
    let prompt = opencode_turn_prompt(system_prompt, &prompt);

    let assistant_message = ensure_assistant_message_slot(
        deps,
        session,
        run_id,
        CliProviderRuntime::OpenCode.metadata_source(),
        assistant_slot,
        conversation,
        *reply_order_key,
    )
    .await?;

    let config_content = opencode_config_content(mcp_url, mcp_token)?;

    // Env (incl. the MCP config blob) goes through the helper so it survives
    // the `flatpak-spawn --host` hop — under Flatpak the host CLI runs in the
    // host's environment, not the sandbox's.
    let (mut command, binary) = cli_command(
        connection,
        &opencode_host_env(&config_content),
        Some(workspace_root),
    )
    .map_err(LocalAgentRunError::failed)?;
    command
        .arg("--pure")
        .arg("run")
        .arg("--format")
        .arg("json")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(session_id) = existing_session_id.as_deref() {
        command.arg("--session").arg(session_id);
    }
    let model = connection.model_id.trim();
    if !model.is_empty() && model != "default" {
        command.arg("--model").arg(model);
    }
    command.arg("--dir").arg(workspace_root);

    if cancel_token.is_cancelled() {
        return Err(LocalAgentRunError::Cancelled);
    }
    let mut child = command.spawn().map_err(|e| {
        LocalAgentRunError::failed(format!(
            "Failed to launch `{}`: {}. Is OpenCode installed and on PATH?",
            binary, e
        ))
    })?;
    let mut observation = write_cli_prompt(&mut child, usage, cancel_token, &prompt).await?;

    let stderr_tail: Arc<Mutex<VecDeque<String>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_logger(
            run_id.to_string(),
            CliProviderRuntime::OpenCode.display_name(),
            stderr,
            stderr_tail.clone(),
        );
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| LocalAgentRunError::failed("OpenCode stdout was not captured"))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut state = OpenCodeStreamState::new();
    let mut result_error: Option<String> = None;

    loop {
        let update_due = state.update_throttle.due();
        let line = tokio::select! {
            _ = cancel_token.cancelled() => break,
            _ = sleep_until_due(update_due) => {
                let due = state.update_throttle.take_due(std::time::Instant::now());
                emit_assistant_update(deps, session, run_id, due);
                continue;
            }
            next = lines.next_line() => next
        }
        .map_err(|e| LocalAgentRunError::failed(e.to_string()));
        let line = emit_pending_on_err(line, deps, session, run_id, &mut state.update_throttle)?;

        let Some(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        log_cli_stream_line("opencode", run_id, &line);
        let value = serde_json::from_str::<Value>(&line).map_err(|e| {
            LocalAgentRunError::failed(format!("Invalid OpenCode JSONL event: {}", e))
        });
        let value = emit_pending_on_err(value, deps, session, run_id, &mut state.update_throttle)?;
        observe_exec_terminal(OPENCODE_PROVIDER_ID, &value, &mut observation);
        let handled = handle_opencode_event(
            deps,
            session,
            connection,
            run_id,
            &assistant_message,
            &value,
            &mut state,
            &mut result_error,
            conversation,
        )
        .await;
        emit_pending_on_err(handled, deps, session, run_id, &mut state.update_throttle)?;
    }

    let status = wait_cli_exit(
        &mut child,
        cancel_token,
        &mut observation,
        result_error.is_some(),
    )
    .await;
    let status = emit_pending_on_err(status, deps, session, run_id, &mut state.update_throttle)?;
    let finalized = finalize_assistant_message_from_parts(
        deps,
        session,
        run_id,
        &assistant_message,
        &state.parts,
        conversation,
    )
    .await;
    emit_pending_on_err(finalized, deps, session, run_id, &mut state.update_throttle)?;

    cli_exit_outcome(
        CliProviderRuntime::OpenCode.display_name(),
        result_error,
        status.ok_or(LocalAgentRunError::Cancelled)?,
        &stderr_tail,
    )
}

fn opencode_turn_prompt(system_prompt: &str, prompt: &str) -> String {
    format!(
        "System instructions for this CLAI run:\n{}\n\nUse only the connected `clai` MCP tools for workspace work, shell execution, file access, web access, and user interaction. OpenCode native tools are disabled for this run.\n\nUser/task prompt:\n{}",
        system_prompt, prompt
    )
}

/// Image `ContentPart`s contributing to this turn's prompt: every image on the
/// run's input messages (the FULL delivered queued batch when present, so a
/// batched follow-up does not drop all but the newest image), oldest-first,
/// matching the prompt text order.
fn turn_image_parts(run_input: &[AssistantMessage]) -> Vec<ContentPart> {
    image_parts_from_contents(
        run_input
            .iter()
            .map(|message| message.content.clone())
            .collect(),
    )
}

/// Flatten per-message content into just the image parts, preserving order
/// (message order, then within-message order). The collection step of
/// [`turn_image_parts`], pulled out so the batch-vs-latest fix is unit-testable
/// without a DB.
fn image_parts_from_contents(contents: Vec<Vec<ContentPart>>) -> Vec<ContentPart> {
    contents
        .into_iter()
        .flatten()
        .filter(|p| matches!(p, ContentPart::Image { .. }))
        .collect()
}

/// `(media_type, base64_data)` for each image on this turn's input, read from
/// the workspace image store. Empty when the turn had no images or a file
/// can't be read (each failure is logged and skipped — a missing image never
/// fails the turn, the surrounding text is still sent).
async fn resolve_cli_user_images(
    workspace_root: &Path,
    run_input: &[AssistantMessage],
) -> Vec<(String, String)> {
    let parts = turn_image_parts(run_input);
    if parts.is_empty() {
        return Vec::new();
    }
    resolve_cli_image_parts(workspace_root, &parts).await
}

/// Read the image parts on a message's content into `(media_type, base64)`
/// pairs. Non-store paths and unreadable files are skipped so the surrounding
/// text still sends. Shared by the initial-turn and mid-run delivery paths and
/// the local MCP server.
pub(super) async fn resolve_cli_image_parts(
    root: &std::path::Path,
    content: &[ContentPart],
) -> Vec<(String, String)> {
    use base64::Engine as _;
    let mut resolved = Vec::new();
    for part in content {
        let ContentPart::Image {
            path, media_type, ..
        } = part
        else {
            continue;
        };
        // Defense-in-depth: resolve through symlinks and refuse store
        // escapes — the bytes are base64-encoded to the model, so the read is
        // the real exfiltration sink.
        let Some(abs) = crate::assistant::image_store::resolve_store_path(root, path) else {
            tracing::warn!(path = %path, "CLI image: non-store/escaping path rejected; skipping");
            continue;
        };
        match tokio::fs::read(&abs).await {
            Ok(bytes) => {
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                resolved.push((media_type.clone(), data));
            }
            Err(error) => {
                tracing::warn!(%error, path = %abs.display(), "CLI image: read failed; skipping");
            }
        }
    }
    resolved
}

/// Absolute, store-validated paths of the image parts contributing to this
/// turn (the delivered queued batch or the latest user message — see
/// [`turn_image_parts`]). Codex ingests images as files
/// (`codex exec [resume] --image`), so it gets paths rather than base64.
/// Non-store paths and missing files are skipped (text still sends).
fn resolve_codex_image_paths(
    workspace_root: &Path,
    run_input: &[AssistantMessage],
) -> Vec<PathBuf> {
    let rels: Vec<String> = turn_image_parts(run_input)
        .into_iter()
        .filter_map(|part| match part {
            ContentPart::Image { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    if rels.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(rels.len());
    for rel in rels {
        // Defense-in-depth: resolve through symlinks and refuse store
        // escapes before handing codex a path to read. `resolve_store_path`
        // canonicalizes (so it also rejects a missing file).
        match crate::assistant::image_store::resolve_store_path(workspace_root, &rel) {
            Some(abs) => out.push(abs),
            None => {
                tracing::warn!(path = %rel, "Codex image: non-store/escaping/missing path rejected; skipping");
            }
        }
    }
    out
}

fn add_codex_common_args(
    command: &mut Command,
    codex: &codex_app_server::IsolatingCodex,
    connection: &ProviderConnection,
    mcp_url: &str,
    developer_instructions: &str,
    include_new_session_flags: bool,
    workspace_root: &Path,
) {
    command
        .arg("--json")
        .arg("--skip-git-repo-check")
        .args(codex_app_server::exec_isolation_args(
            codex,
            &workspace_root.to_string_lossy(),
        ))
        .arg("-c")
        .arg(format!(
            "developer_instructions={}",
            codex_app_server::toml_string(developer_instructions)
        ))
        .arg("-c")
        .arg(format!(
            "mcp_servers.clai.url={}",
            codex_app_server::toml_string(mcp_url)
        ))
        .arg("-c")
        .arg(format!(
            "mcp_servers.clai.bearer_token_env_var={}",
            codex_app_server::toml_string(MCP_TOKEN_ENV)
        ))
        .arg("-c")
        .arg("mcp_servers.clai.enabled=true")
        .arg("-c")
        .arg("mcp_servers.clai.required=true")
        .arg("-c")
        .arg(format!(
            "mcp_servers.clai.tool_timeout_sec={}",
            crate::assistant::tools::CLI_MCP_CLIENT_TIMEOUT.as_secs()
        ))
        // Bypass Codex's approval/sandbox layer, as with Claude Code's
        // `--permission-mode bypassPermissions`. With the native `shell_tool`
        // disabled, CLAI mediates shell commands through its sandboxed,
        // permission-gated MCP `bash_exec`. Model-supplied `apply_patch` can
        // still write files outside CLAI's approval path. Without this flag,
        // non-interactive `exec` has no approval channel and auto-cancels MCP
        // calls as "user cancelled MCP tool call"; `approval_policy=never` and
        // `--sandbox` do not bypass that confirmation gate. The flag also
        // works with `exec resume`.
        .arg("--dangerously-bypass-approvals-and-sandbox");

    let model = connection.model_id.trim();
    if !model.is_empty() && model != "default" {
        command.arg("--model").arg(model);
    }
    if let Some(level) = connection.thinking_level {
        command
            .arg("-c")
            .arg(format!("model_reasoning_effort=\"{level}\""));
    }

    if include_new_session_flags {
        command.arg("--cd").arg(workspace_root);
    }
}

fn opencode_config_content(mcp_url: &str, mcp_token: &str) -> Result<String, LocalAgentRunError> {
    let config = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "autoupdate": false,
        "share": "disabled",
        "instructions": [],
        "plugin": [],
        "lsp": false,
        "formatter": false,
        "tools": {
            "bash": false,
            "edit": false,
            "write": false,
            "read": false,
            "grep": false,
            "glob": false,
            "lsp": false,
            "apply_patch": false,
            "skill": false,
            "todowrite": false,
            "webfetch": false,
            "websearch": false,
            "question": false
        },
        "permission": {
            "*": "deny",
            "clai_*": "allow"
        },
        "mcp": {
            "clai": {
                "type": "remote",
                "url": mcp_url,
                "enabled": true,
                "timeout": crate::assistant::tools::CLI_MCP_CLIENT_TIMEOUT.as_millis() as u64,
                "oauth": false,
                "headers": {
                    "Authorization": format!("Bearer {}", mcp_token)
                }
            }
        }
    });
    serde_json::to_string(&config).map_err(|e| LocalAgentRunError::failed(e.to_string()))
}

fn stderr_tail_text(tail: &Arc<Mutex<VecDeque<String>>>) -> Option<String> {
    let buffer = tail.lock().ok()?;
    (!buffer.is_empty()).then(|| buffer.iter().cloned().collect::<Vec<_>>().join("\n"))
}

fn with_stderr(message: String, stderr: Option<&str>) -> String {
    match stderr {
        Some(stderr) => format!("{message}\n--- stderr ---\n{stderr}"),
        None => message,
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_prompt(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    trigger_message: Option<&ProviderInputMessage>,
    metadata_source: &str,
    provider_display_name: &str,
    include_fresh_session_context: bool,
    conversation: &mut RunConversation,
    run_input: &[AssistantMessage],
    reply_order_key: &mut Option<i64>,
) -> Result<String, LocalAgentRunError> {
    let prompt = if let Some(trigger_content) = trigger_message {
        if reply_order_key.is_none() {
            let boundary_msg = persist_cli_trigger_marker(
                &deps.pool,
                session,
                run_id,
                trigger_content,
                metadata_source,
                conversation,
            )
            .await?;
            let _ = deps.emit(
                session,
                Some(run_id),
                AssistantUiEvent::MessageCreated {
                    message: boundary_msg,
                },
            );
        }
        provider_message_text(trigger_content)
    } else if run_input.is_empty() {
        return Err(LocalAgentRunError::failed(format!(
            "No user message found for {} run",
            provider_display_name
        )));
    } else {
        // Text may be empty for an image-only turn; the image attaches
        // separately, so don't treat empty text as "no message".
        queued_messages_prompt(run_input)
    };

    if reply_order_key.is_none() {
        *reply_order_key =
            Some(snapshot_cli_pending_for_reply(&deps.pool, &session.id, conversation).await?);
    }
    if include_fresh_session_context {
        Ok(with_fresh_cli_session_context_prompt_before(
            conversation,
            prompt,
            reply_order_key.expect("CLI reply order was reserved"),
        ))
    } else {
        Ok(prompt)
    }
}

async fn persist_cli_trigger_marker(
    pool: &crate::db::DbPool,
    session: &AssistantSession,
    run_id: &str,
    trigger: &ProviderInputMessage,
    metadata_source: &str,
    conversation: &mut RunConversation,
) -> Result<AssistantMessage, String> {
    conversation
        .create_message(
            pool,
            CreateMessageParams {
                session_id: session.id.clone(),
                role: trigger.role.clone(),
                content: trigger.content.clone(),
                provider_metadata: Some(serde_json::json!({
                    "source": format!("{}-trigger", metadata_source),
                })),
                run_id: Some(run_id.to_string()),
            },
        )
        .await
}

async fn snapshot_cli_pending_for_reply(
    pool: &crate::db::DbPool,
    session_id: &str,
    conversation: &mut RunConversation,
) -> Result<i64, String> {
    let (reply_order_key, pending) =
        signals::list_open_content_for_request(pool, session_id).await?;
    conversation.refresh_pending(pending.into_iter().map(|queued| queued.message).collect());
    Ok(reply_order_key)
}

/// Seed a fresh or rotated CLI session from the conversation before this
/// reply's reserved position. Later queued input belongs to the next turn.
fn with_fresh_cli_session_context_prompt_before(
    conversation: &RunConversation,
    prompt: String,
    reply_order_key: i64,
) -> String {
    let summary = conversation
        .summary()
        .map(|message| content_text(&message.content));
    let recent_messages = conversation
        .tail()
        .iter()
        .filter(|message| message.order_key < reply_order_key)
        .cloned()
        .collect::<Vec<_>>();

    let has_summary = summary
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let context_message_count = recent_messages
        .iter()
        .filter(|message| has_cli_context_message_content(message))
        .count();
    if !has_summary && context_message_count <= 1 {
        return prompt;
    }

    fresh_cli_session_context_prompt(summary.as_deref(), &recent_messages, &prompt)
}

fn fresh_cli_session_context_prompt(
    summary: Option<&str>,
    recent_messages: &[AssistantMessage],
    prompt: &str,
) -> String {
    // Replayed whole: compaction already decided whether to shorten it.
    let summary = summary.map(str::trim).filter(|value| !value.is_empty());
    let recent_context = render_cli_fresh_context(recent_messages);
    tracing::info!(
        target: "clai::cli_session",
        compacted_summary_chars = summary
            .map(|value| value.chars().count())
            .unwrap_or_default(),
        recent_context_chars = recent_context.chars().count(),
        current_prompt_chars = prompt.chars().count(),
        "Prepared fresh CLI session context components"
    );
    let mut out = String::from(
        "This is a new CLI session. CLAI has carried forward the conversation context below. Continue from it; do not treat the current prompt in isolation.",
    );

    if let Some(summary) = summary {
        out.push_str("\n\nEarlier compacted summary:\n");
        out.push_str(summary);
    }

    if !recent_context.is_empty() {
        if summary.is_some() {
            out.push_str("\n\nRecent conversation after that summary (oldest to newest):\n");
        } else {
            out.push_str("\n\nRecent conversation in this CLAI session (oldest to newest):\n");
        }
        out.push_str(&recent_context);
    }

    out.push_str("\n\nCurrent user/task prompt to answer:\n");
    out.push_str(prompt.trim());
    out.push_str(
        "\n\nIf the current prompt is a short reference such as `1`, `yes`, `that`, or `continue`, resolve it from the recent conversation above. If the needed detail is not present, use the read-only `history_query` tool before asking the user to repeat context.",
    );
    out
}

/// Render the tail of the conversation as the seed for a fresh CLI session.
///
/// Selection is by *group*, not by message: a tool result rendered without the
/// call that produced it reads as free-standing output nothing asked for, and
/// selecting the last N messages breaks the pairing constantly — one assistant
/// message issuing a wide parallel batch becomes N tool messages that fill the
/// whole window and evict the very message explaining them. Measured on this
/// app's own history, 34 of 39 rotation seeds were **100% orphaned tool results
/// with zero assistant text**: the model resumed knowing what came back but
/// never what was asked or why.
///
/// `CLI_FRESH_CONTEXT_MAX_MESSAGES` is therefore a target rather than a cap — a
/// group may overshoot it to stay whole. The byte budget stays the hard bound,
/// and per #154's lesson the "selection is empty" branch is not an unbounded
/// escape hatch: an oversized group is admitted head-first and clamped, so it
/// keeps attribution without exceeding the budget.
fn render_cli_fresh_context(messages: &[AssistantMessage]) -> String {
    let mut selected: Vec<String> = Vec::new();
    let mut count = 0usize;
    let mut total = 0usize;

    for group in tool_groups(messages).into_iter().rev() {
        if count >= CLI_FRESH_CONTEXT_MAX_MESSAGES {
            break;
        }

        let rendered: Vec<String> = messages[group]
            .iter()
            .filter_map(render_cli_context_message)
            .map(|text| truncate_cli_context_text(&text, CLI_FRESH_CONTEXT_MESSAGE_MAX_CHARS))
            .collect();
        if rendered.is_empty() {
            continue;
        }

        let cost: usize = rendered.iter().map(|text| text.len() + 2).sum();
        if total + cost > CLI_FRESH_CONTEXT_MAX_CHARS {
            if !selected.is_empty() {
                break;
            }
            // Admit an oversized group head-first so the call that explains the
            // results is never the part that gets dropped. This is the last
            // group considered either way, so `count` is not updated again.
            for text in rendered {
                let remaining = CLI_FRESH_CONTEXT_MAX_CHARS.saturating_sub(total);
                if remaining == 0 {
                    break;
                }
                let text = truncate_cli_context_text(&text, remaining);
                total += text.len() + 2;
                selected.push(text);
            }
            break;
        }

        total += cost;
        count += rendered.len();
        // Groups are walked newest-first; push reversed so one final reverse
        // restores conversation order.
        selected.extend(rendered.into_iter().rev());
    }

    selected.reverse();
    selected.join("\n\n")
}

fn render_cli_context_message(message: &AssistantMessage) -> Option<String> {
    let text = provider_content(message)
        .iter()
        .filter_map(cli_context_part_text)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return None;
    }

    let role = match message.role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    };
    Some(format!(
        "{} message:\n{}",
        role,
        truncate_cli_context_text(text.trim(), CLI_FRESH_CONTEXT_MESSAGE_MAX_CHARS)
    ))
}

fn has_cli_context_message_content(message: &AssistantMessage) -> bool {
    message
        .content
        .iter()
        .filter_map(cli_context_part_text)
        .any(|text| !text.trim().is_empty())
}

fn cli_context_part_text(part: &ContentPart) -> Option<String> {
    match part {
        ContentPart::Text { text } => Some(text.clone()),
        ContentPart::Thinking { .. } => None,
        ContentPart::ToolUse {
            tool_name,
            arguments,
            ..
        } => Some(format!(
            "[tool call: {} {}]",
            tool_name,
            truncate_cli_context_json(arguments)
        )),
        ContentPart::ToolResult { payload, .. } => Some(format!(
            "[tool result: {}]",
            truncate_cli_context_json(payload)
        )),
        ContentPart::Image { .. } => Some("[image]".to_string()),
    }
}

fn truncate_cli_context_json(value: &Value) -> String {
    let rendered = serde_json::to_string(value).unwrap_or_else(|_| value.to_string());
    truncate_cli_context_text(&rendered, CLI_FRESH_CONTEXT_TOOL_JSON_MAX_CHARS)
}

fn truncate_cli_context_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }

    const SUFFIX: &str = "...[truncated]";
    if max_bytes <= SUFFIX.len() {
        return "[truncated]".to_string();
    }

    let prefix_len = max_bytes - SUFFIX.len();
    let mut end = prefix_len;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &value[..end], SUFFIX)
}

fn queued_messages_prompt(messages: &[AssistantMessage]) -> String {
    if messages.len() == 1 {
        return message_text(&messages[0]);
    }

    let mut prompt =
        "These messages arrived while you were working. Respond to them in order:".to_string();
    for (index, message) in messages.iter().enumerate() {
        let text = message_text(message);
        if text.trim().is_empty() {
            continue;
        }
        prompt.push_str(&format!("\n\nMessage {}:\n{}", index + 1, text));
    }
    prompt
}

fn system_prompt_text(
    deps: &AssistantDeps,
    run_context: &RunContext,
    tool_defs: &[crate::assistant::types::ToolDefinition],
    trigger: &crate::assistant::types::RunTrigger,
) -> String {
    provider_message_text(&build_system_prompt(
        run_context,
        &deps.workspace_id,
        tool_defs,
        trigger,
    ))
}

/// In-flight state of a Claude Code stream.
///
/// The stream interleaves text, thinking, and tool_use content blocks
/// (each indexed by `content_block` index). To preserve order in the
/// persisted assistant message we keep a single ordered `Vec<ContentPart>`
/// and remember which content_block index maps to which open part.
///
/// `tool_calls` lets us safely consume tool_use blocks from either the
/// streamed (`stream_event` deltas) or the complete (`"type":"assistant"`)
/// message envelope without double-persisting, and holds `tool_result`
/// blocks that arrive before their `tool_use`.
/// `update_throttle` coalesces `AssistantMessageUpdated` emissions
/// — without it a tool-heavy turn fires one full message-replacement
/// event per tool_use and React re-renders the entire chat tree each
/// time, wedging WebKit on long runs.
struct ClaudeStreamState<'run> {
    parts: Vec<ContentPart>,
    open_blocks: HashMap<u64, OpenBlock>,
    tool_calls: &'run mut ClaudeToolCalls,
    update_throttle: UpdateThrottle<AssistantMessage>,
}

/// The tool calls one run's Claude Code processes reported, by the CLI's own
/// `tool_use` id. Within the run that id names one call, across a restarted
/// process too: the stream and the complete message both report it, and its
/// result can arrive first or more than once. The first result closes the
/// call; later copies are dropped. A new run starts empty, so a CLI that
/// reuses an id there opens a new call.
#[derive(Default)]
struct ClaudeToolCalls {
    calls: HashMap<String, ClaudeCall>,
}

enum ClaudeCall {
    /// A result arrived before any copy of its call.
    ResultFirst(Value),
    Open(ToolCallId),
    Closed,
}

impl ClaudeToolCalls {
    fn has_call(&self, cli_id: &str) -> bool {
        matches!(
            self.calls.get(cli_id),
            Some(ClaudeCall::Open(_) | ClaudeCall::Closed)
        )
    }

    /// Open the call the CLI reported as `cli_id` under a new id, with the
    /// result that arrived first, if any, for the caller to apply.
    fn open(&mut self, cli_id: &str) -> (ToolCallId, Option<Value>) {
        let id = new_tool_call_id();
        let (call, early_result) = match self.calls.remove(cli_id) {
            Some(ClaudeCall::ResultFirst(result)) => (ClaudeCall::Closed, Some(result)),
            _ => (ClaudeCall::Open(id.clone()), None),
        };
        self.calls.insert(cli_id.to_string(), call);
        (id, early_result)
    }

    /// The call a result for `cli_id` closes, if it is open. A result for a
    /// call not yet reported is held for [`Self::open`].
    fn close(&mut self, cli_id: &str, result: &Value) -> Option<ToolCallId> {
        let (call, target) = match self.calls.remove(cli_id) {
            None => (ClaudeCall::ResultFirst(result.clone()), None),
            Some(ClaudeCall::Open(id)) => (ClaudeCall::Closed, Some(id)),
            Some(seen) => (seen, None),
        };
        self.calls.insert(cli_id.to_string(), call);
        target
    }
}

/// Minimum gap between consecutive `AssistantMessageUpdated` emissions.
const ASSISTANT_UPDATE_EMIT_THROTTLE: std::time::Duration = std::time::Duration::from_millis(200);

/// Coalesces `AssistantMessageUpdated` emissions to at most one per
/// `ASSISTANT_UPDATE_EMIT_THROTTLE`. An update offered inside the window is
/// held (latest wins) and becomes due when the window ends, so the newest
/// content reaches the UI within one window even if the stream goes quiet.
/// The read loops sleep until `due()` and emit whatever `take_due` returns.
/// Finalizing a message drops the held update: `AssistantMessageCompleted`
/// carries the full content.
struct UpdateThrottle<T> {
    last_emit: Option<std::time::Instant>,
    pending: Option<T>,
}

impl<T> Default for UpdateThrottle<T> {
    fn default() -> Self {
        Self {
            last_emit: None,
            pending: None,
        }
    }
}

impl<T> UpdateThrottle<T> {
    /// Returns the update if it may be emitted now; otherwise holds it.
    fn offer(&mut self, now: std::time::Instant, update: T) -> Option<T> {
        match self.last_emit {
            Some(last) if now < last + ASSISTANT_UPDATE_EMIT_THROTTLE => {
                self.pending = Some(update);
                None
            }
            _ => {
                self.last_emit = Some(now);
                self.pending = None;
                Some(update)
            }
        }
    }

    /// When the held update may be emitted, if one is held.
    fn due(&self) -> Option<std::time::Instant> {
        self.pending.as_ref()?;
        self.last_emit
            .map(|last| last + ASSISTANT_UPDATE_EMIT_THROTTLE)
    }

    /// Releases the held update once it is due.
    fn take_due(&mut self, now: std::time::Instant) -> Option<T> {
        if self.due()? > now {
            return None;
        }
        self.last_emit = Some(now);
        self.pending.take()
    }

    /// Releases the held update regardless of the window (error exits).
    fn take_pending(&mut self) -> Option<T> {
        self.pending.take()
    }

    /// Releases the held update now, restarting the window if one was held.
    fn flush(&mut self, now: std::time::Instant) -> Option<T> {
        let held = self.pending.take();
        if held.is_some() {
            self.last_emit = Some(now);
        }
        held
    }
}

/// Resolves when `deadline` passes; never, when there is none.
async fn sleep_until_due(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

fn emit_assistant_update(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    message: Option<AssistantMessage>,
) {
    if let Some(message) = message {
        let _ = deps.emit(
            session,
            Some(run_id),
            AssistantUiEvent::AssistantMessageUpdated { message },
        );
    }
}

/// Emits a text delta, preceded by any held update for the run. The frontend
/// drops its delta accumulator on `AssistantMessageUpdated`, so a held update
/// sent after this delta would erase the streamed text.
fn emit_assistant_delta(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    throttle: &mut UpdateThrottle<AssistantMessage>,
    message_id: &str,
    text: &str,
) {
    for event in delta_events(throttle, std::time::Instant::now(), message_id, text) {
        let _ = deps.emit(session, Some(run_id), event);
    }
}

fn delta_events(
    throttle: &mut UpdateThrottle<AssistantMessage>,
    now: std::time::Instant,
    message_id: &str,
    text: &str,
) -> impl Iterator<Item = AssistantUiEvent> {
    let held = throttle
        .flush(now)
        .map(|message| AssistantUiEvent::AssistantMessageUpdated { message });
    held.into_iter()
        .chain(std::iter::once(AssistantUiEvent::AssistantDelta {
            message_id: message_id.to_string(),
            text: text.to_string(),
        }))
}

/// On an error exit, emit the held update so the UI is not left behind the
/// persisted row (a failed run is not finalized). Wraps every fallible step of
/// the read loops up to and including finalization; once a message is
/// finalized its held update is stale and must not be emitted, so errors after
/// that point (e.g. opening the next bubble) are deliberately not wrapped.
fn emit_pending_on_err<T>(
    result: Result<T, LocalAgentRunError>,
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    throttle: &mut UpdateThrottle<AssistantMessage>,
) -> Result<T, LocalAgentRunError> {
    if result.is_err() {
        emit_assistant_update(deps, session, run_id, throttle.take_pending());
    }
    result
}

enum OpenBlock {
    /// Text block currently being streamed. Deltas append to
    /// `parts[parts_index]`.
    Text { parts_index: usize },
    /// Thinking block currently being streamed. Deltas append to
    /// `parts[parts_index]`.
    Thinking { parts_index: usize },
    /// Tool-use block being streamed. JSON input chunks accumulate in
    /// `accumulated_json` until `content_block_stop`, at which point we
    /// parse it, persist the tool_call record for the Claude-supplied
    /// `cli_id`, and push a `ContentPart::ToolUse` onto `parts`.
    ToolUse {
        cli_id: String,
        tool_name: String,
        accumulated_json: String,
    },
}

impl<'run> ClaudeStreamState<'run> {
    fn new(tool_calls: &'run mut ClaudeToolCalls) -> Self {
        Self {
            parts: Vec::new(),
            open_blocks: HashMap::new(),
            tool_calls,
            update_throttle: UpdateThrottle::default(),
        }
    }

    /// The state of a process writing into `assistant_message_id`. A process
    /// restarted within the run refills the message its predecessor wrote,
    /// so it starts from the tool uses persisted there: their results are
    /// already recorded, and each needs the use that issued it.
    async fn resume(
        pool: &crate::db::DbPool,
        assistant_message_id: &str,
        tool_calls: &'run mut ClaudeToolCalls,
    ) -> Result<Self, LocalAgentRunError> {
        let persisted = repository::get_message(pool, assistant_message_id)
            .await
            .map_err(LocalAgentRunError::failed)?;
        let mut state = Self::new(tool_calls);
        state.parts = persisted
            .into_iter()
            .flat_map(|message| message.content)
            .filter(|part| matches!(part, ContentPart::ToolUse { .. }))
            .collect();
        Ok(state)
    }

    /// Start the next message: drop what the finished one held, keeping the
    /// run's tool calls.
    fn clear_message(&mut self) {
        let Self {
            parts,
            open_blocks,
            tool_calls: _,
            update_throttle,
        } = self;
        parts.clear();
        open_blocks.clear();
        *update_throttle = UpdateThrottle::default();
    }

    /// True iff the message accumulated any prose (non-empty Text part).
    /// Used by the `result` fallback to decide whether to inject the
    /// `result` summary text.
    fn has_text(&self) -> bool {
        self.parts
            .iter()
            .any(|p| matches!(p, ContentPart::Text { text } if !text.is_empty()))
    }

    fn last_part_is_text(&self) -> bool {
        matches!(self.parts.last(), Some(ContentPart::Text { .. }))
    }

    fn last_part_text_ends_with(&self, suffix: &str) -> bool {
        match self.parts.last() {
            Some(ContentPart::Text { text }) => text.ends_with(suffix),
            _ => false,
        }
    }

    fn append_to_last_text(&mut self, extra: &str) {
        if let Some(ContentPart::Text { text }) = self.parts.last_mut() {
            text.push_str(extra);
        }
    }
}

struct CodexStreamState {
    parts: Vec<ContentPart>,
    persisted_tool_item_ids: std::collections::HashSet<String>,
    tool_item_to_call_id: HashMap<String, String>,
    /// Tool items whose result is recorded; a repeated completion is dropped.
    completed_tool_item_ids: std::collections::HashSet<String>,
    /// Whether a tool item's id is the model's call id. The app server
    /// reports the call id; `codex exec` numbers its items from `item_0` in
    /// every process.
    item_ids_are_call_ids: bool,
    update_throttle: UpdateThrottle<AssistantMessage>,
}

impl CodexStreamState {
    fn exec() -> Self {
        Self::new(false)
    }

    fn app_server() -> Self {
        Self::new(true)
    }

    fn new(item_ids_are_call_ids: bool) -> Self {
        Self {
            parts: Vec::new(),
            persisted_tool_item_ids: std::collections::HashSet::new(),
            tool_item_to_call_id: HashMap::new(),
            completed_tool_item_ids: std::collections::HashSet::new(),
            item_ids_are_call_ids,
            update_throttle: UpdateThrottle::default(),
        }
    }
}

struct OpenCodeStreamState {
    parts: Vec<ContentPart>,
    persisted_tool_part_ids: std::collections::HashSet<String>,
    update_throttle: UpdateThrottle<AssistantMessage>,
}

impl OpenCodeStreamState {
    fn new() -> Self {
        Self {
            parts: Vec::new(),
            persisted_tool_part_ids: std::collections::HashSet::new(),
            update_throttle: UpdateThrottle::default(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_opencode_event(
    deps: &impl RunReporter,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    assistant_message: &AssistantMessage,
    value: &Value,
    state: &mut OpenCodeStreamState,
    result_error: &mut Option<String>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    if let Some(session_id) = value.get("sessionID").and_then(Value::as_str) {
        set_cli_session_id(deps, session, session_id.to_string(), connection).await?;
    }

    match value.get("type").and_then(Value::as_str) {
        Some("text") => {
            if let Some(text) = value
                .get("part")
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                push_opencode_text(state, text);
                emit_assistant_delta(
                    deps,
                    session,
                    run_id,
                    &mut state.update_throttle,
                    &assistant_message.id,
                    text,
                );
            }
        }
        Some("reasoning") => {
            if let Some(text) = value
                .get("part")
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                state.parts.push(ContentPart::Thinking {
                    text: text.to_string(),
                    signature: None,
                });
                let _ = deps.emit(
                    session,
                    Some(run_id),
                    AssistantUiEvent::AssistantThinkingDelta {
                        message_id: assistant_message.id.clone(),
                        text: text.to_string(),
                    },
                );
            }
        }
        Some("tool_use") => {
            if let Some(part) = value.get("part") {
                persist_opencode_tool_use_and_result(
                    deps,
                    session,
                    run_id,
                    assistant_message,
                    state,
                    part,
                    conversation,
                )
                .await?;
            }
        }
        Some("error") => {
            *result_error = Some(opencode_error_message(value));
        }
        _ => {}
    }

    Ok(())
}

fn push_opencode_text(state: &mut OpenCodeStreamState, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(ContentPart::Text { text: existing }) = state.parts.last_mut() {
        if !existing.is_empty() && !existing.ends_with('\n') {
            existing.push_str("\n\n");
        }
        existing.push_str(text);
    } else {
        state.parts.push(ContentPart::Text {
            text: text.to_string(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn persist_opencode_tool_use_and_result(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut OpenCodeStreamState,
    part: &Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let raw_part_id = part
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    // The part id is OpenCode's own; `callID` is the one the model gave.
    let provider_call_id = part
        .get("callID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if state.persisted_tool_part_ids.contains(&raw_part_id) {
        return Ok(());
    }

    let tool_call_id = opencode_tool_call_id(run_id, &raw_part_id);
    let tool_name = opencode_tool_name(part);
    let params = opencode_tool_arguments(part);
    record_tool_call_started(
        deps,
        session,
        run_id,
        &tool_call_id,
        provider_call_id,
        &tool_name,
        params.clone(),
    )
    .await
    .map_err(LocalAgentRunError::failed)?;

    state.parts.push(ContentPart::ToolUse {
        tool_call_id: tool_call_id.clone(),
        provider_call_id: provider_call_id.map(str::to_string),
        tool_name,
        arguments: params,
        thought_signature: None,
    });
    state.persisted_tool_part_ids.insert(raw_part_id);
    flush_opencode_assistant_message_content(
        deps,
        session,
        run_id,
        assistant_message,
        state,
        conversation,
    )
    .await?;

    apply_opencode_tool_result(deps, session, run_id, &tool_call_id, part, conversation).await
}

async fn apply_opencode_tool_result(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    tool_call_id: &str,
    part: &Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let state = part.get("state").unwrap_or(&Value::Null);
    let status_value = state.get("status").and_then(Value::as_str);
    let error_text = state
        .get("error")
        .and_then(opencode_error_value_message)
        .or_else(|| part.get("error").and_then(opencode_error_value_message));
    let is_error = status_value == Some("error") || error_text.is_some();
    let payload = if is_error {
        serde_json::json!({
            "error": error_text
                .clone()
                .unwrap_or_else(|| "OpenCode tool execution failed".to_string()),
        })
    } else {
        opencode_tool_result_payload(part)
    };

    let outcome = if is_error {
        ToolCallOutcome::Failed {
            payload,
            error: error_text.as_deref(),
        }
    } else {
        ToolCallOutcome::Completed { payload }
    };

    record_tool_call_result(
        deps,
        session,
        run_id,
        tool_call_id,
        outcome,
        Some(CliProviderRuntime::OpenCode.metadata_source()),
        MissingToolCall::SkipQuietly,
        conversation,
    )
    .await?;

    Ok(())
}

fn opencode_tool_call_id(run_id: &str, raw_part_id: &str) -> String {
    format!("opencode:{}:{}", run_id, raw_part_id)
}

fn opencode_tool_name(part: &Value) -> String {
    let raw = part
        .get("tool")
        .and_then(Value::as_str)
        .or_else(|| {
            part.get("state")
                .and_then(|state| state.get("tool"))
                .and_then(|tool| tool.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("unknown");
    raw.strip_prefix("clai_").unwrap_or(raw).to_string()
}

fn opencode_tool_arguments(part: &Value) -> Value {
    part.get("state")
        .and_then(|state| state.get("input"))
        .or_else(|| part.get("state").and_then(|state| state.get("parameters")))
        .or_else(|| part.get("input"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

fn opencode_tool_result_payload(part: &Value) -> Value {
    let state = part.get("state").unwrap_or(&Value::Null);
    state
        .get("output")
        .or_else(|| state.get("metadata"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn opencode_error_message(value: &Value) -> String {
    value
        .get("error")
        .and_then(opencode_error_value_message)
        .unwrap_or_else(|| "OpenCode stream error".to_string())
}

fn opencode_error_value_message(value: &Value) -> Option<String> {
    if let Some(message) = value.as_str() {
        return Some(message.to_string());
    }
    value
        .get("data")
        .and_then(|data| data.get("message"))
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .or_else(|| value.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| serde_json::to_string(value).ok())
}

async fn flush_opencode_assistant_message_content(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut OpenCodeStreamState,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let content = non_empty_content_parts(&state.parts);
    if content.is_empty() {
        return Ok(());
    }
    let updated = match conversation
        .update_message_content(deps.pool(), &assistant_message.id, &content)
        .await
    {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(
                error = %err,
                message_id = %assistant_message.id,
                "Failed to flush OpenCode assistant message content mid-turn"
            );
            return Ok(());
        }
    };
    let ready = state
        .update_throttle
        .offer(std::time::Instant::now(), updated);
    emit_assistant_update(deps, session, run_id, ready);
    Ok(())
}

// Older notifications may omit IDs. Reject only an explicit mismatch.
fn stale_app_server_event(message: &Value, thread: &str, active: Option<&str>) -> bool {
    let params = &message["params"];
    params["threadId"].as_str().is_some_and(|id| id != thread)
        || active.is_some_and(|turn| {
            [params["turnId"].as_str(), params["turn"]["id"].as_str()]
                .into_iter()
                .flatten()
                .any(|id| id != turn)
        })
}

// A retryable error can remain in the chat error state after the turn succeeds.
fn observe_app_server_terminal(
    method: &str,
    message: &Value,
    observation: &mut Option<super::usage::Attempt>,
) {
    let params = &message["params"];
    let outcome = match method {
        "error" if params["willRetry"] != true => "error",
        "turn/completed" => match params["turn"]["status"].as_str() {
            Some("completed") => "ok",
            Some("interrupted") => "cancelled",
            _ => "error",
        },
        _ => return,
    };
    super::usage::finish(observation, outcome);
}

// Process cleanup can outlive the turn or race cancellation.
fn observe_exec_terminal(
    provider: &str,
    value: &Value,
    observation: &mut Option<super::usage::Attempt>,
) {
    match value["type"].as_str() {
        Some("error") => super::usage::cli_finished(observation, false),
        Some("turn.completed" | "turn.failed") if provider == CODEX_PROVIDER_ID => {
            super::usage::cli_finished(observation, value["type"] == "turn.completed");
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_codex_event(
    deps: &impl RunReporter,
    session: &mut AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    assistant_message: &AssistantMessage,
    value: &Value,
    state: &mut CodexStreamState,
    result_error: &mut Option<String>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    match value.get("type").and_then(Value::as_str) {
        Some("thread.started") => {
            if let Some(thread_id) = value.get("thread_id").and_then(Value::as_str) {
                set_cli_session_id(deps, session, thread_id.to_string(), connection).await?;
            }
        }
        Some("turn.failed") => {
            *result_error = Some(
                value
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Codex run failed")
                    .to_string(),
            );
        }
        Some("error") => {
            *result_error = Some(
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex stream error")
                    .to_string(),
            );
        }
        Some("item.started") | Some("item.updated") | Some("item.completed") => {
            let terminal = value.get("type").and_then(Value::as_str) == Some("item.completed");
            if let Some(item) = value.get("item") {
                handle_codex_item(
                    deps,
                    session,
                    run_id,
                    assistant_message,
                    state,
                    item,
                    terminal,
                    conversation,
                )
                .await?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_codex_item(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut CodexStreamState,
    item: &Value,
    terminal: bool,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") if terminal => {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                push_codex_text(state, text);
                emit_assistant_delta(
                    deps,
                    session,
                    run_id,
                    &mut state.update_throttle,
                    &assistant_message.id,
                    text,
                );
            }
        }
        Some("reasoning") if terminal => {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                state.parts.push(ContentPart::Thinking {
                    text: text.to_string(),
                    signature: None,
                });
                let _ = deps.emit(
                    session,
                    Some(run_id),
                    AssistantUiEvent::AssistantThinkingDelta {
                        message_id: assistant_message.id.clone(),
                        text: text.to_string(),
                    },
                );
            }
        }
        Some("mcp_tool_call") => {
            persist_codex_mcp_tool_use(
                deps,
                session,
                run_id,
                assistant_message,
                state,
                item,
                conversation,
            )
            .await?;
            if terminal {
                apply_codex_mcp_tool_result(deps, session, run_id, state, item, conversation)
                    .await?;
            }
        }
        Some("command_execution") | Some("file_change") | Some("web_search") if terminal => {
            if let Some(summary) = codex_auxiliary_item_summary(item) {
                state.parts.push(ContentPart::Thinking {
                    text: summary.clone(),
                    signature: None,
                });
                let _ = deps.emit(
                    session,
                    Some(run_id),
                    AssistantUiEvent::AssistantThinkingDelta {
                        message_id: assistant_message.id.clone(),
                        text: summary,
                    },
                );
            }
        }
        Some("error") if terminal => {
            if let Some(message) = item.get("message").and_then(Value::as_str) {
                state.parts.push(ContentPart::Thinking {
                    text: message.to_string(),
                    signature: None,
                });
            }
        }
        _ => {}
    }
    Ok(())
}

fn push_codex_text(state: &mut CodexStreamState, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(ContentPart::Text { text: existing }) = state.parts.last_mut() {
        if !existing.is_empty() && !existing.ends_with('\n') {
            existing.push_str("\n\n");
        }
        existing.push_str(text);
    } else {
        state.parts.push(ContentPart::Text {
            text: text.to_string(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn persist_codex_mcp_tool_use(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut CodexStreamState,
    item: &Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let cli_item_id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let raw_item_id = cli_item_id
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    if state.persisted_tool_item_ids.contains(&raw_item_id) {
        return Ok(());
    }
    let provider_call_id = cli_item_id.filter(|_| state.item_ids_are_call_ids);

    let tool_call_id = codex_tool_call_id(run_id, &raw_item_id);
    let tool_name = codex_tool_name(item);
    let params = item
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    record_tool_call_started(
        deps,
        session,
        run_id,
        &tool_call_id,
        provider_call_id,
        &tool_name,
        params.clone(),
    )
    .await
    .map_err(LocalAgentRunError::failed)?;

    state.parts.push(ContentPart::ToolUse {
        tool_call_id: tool_call_id.clone(),
        provider_call_id: provider_call_id.map(str::to_string),
        tool_name,
        arguments: params,
        thought_signature: None,
    });
    state.persisted_tool_item_ids.insert(raw_item_id.clone());
    state.tool_item_to_call_id.insert(raw_item_id, tool_call_id);
    flush_codex_assistant_message_content(
        deps,
        session,
        run_id,
        assistant_message,
        state,
        conversation,
    )
    .await
}

async fn apply_codex_mcp_tool_result(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    state: &mut CodexStreamState,
    item: &Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let raw_item_id = item
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| LocalAgentRunError::failed("Codex MCP tool item missing id"))?;
    if !state
        .completed_tool_item_ids
        .insert(raw_item_id.to_string())
    {
        return Ok(());
    }
    let tool_call_id = state
        .tool_item_to_call_id
        .get(raw_item_id)
        .cloned()
        .unwrap_or_else(|| codex_tool_call_id(run_id, raw_item_id));

    let status_value = item.get("status").and_then(Value::as_str);
    let error_text = item
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let is_error = status_value == Some("failed") || error_text.is_some();
    let payload = if is_error {
        serde_json::json!({
            "error": error_text
                .clone()
                .unwrap_or_else(|| "MCP tool execution failed".to_string()),
        })
    } else {
        codex_mcp_result_payload(item.get("result"))
    };

    let outcome = if is_error {
        ToolCallOutcome::Failed {
            payload,
            error: error_text.as_deref(),
        }
    } else {
        ToolCallOutcome::Completed { payload }
    };

    record_tool_call_result(
        deps,
        session,
        run_id,
        &tool_call_id,
        outcome,
        Some(CliProviderRuntime::Codex.metadata_source()),
        MissingToolCall::SkipQuietly,
        conversation,
    )
    .await?;
    Ok(())
}

fn codex_tool_call_id(run_id: &str, raw_item_id: &str) -> String {
    format!("codex:{}:{}", run_id, raw_item_id)
}

fn codex_tool_name(item: &Value) -> String {
    let server = item.get("server").and_then(Value::as_str).unwrap_or("mcp");
    let tool = item
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if server == LOCAL_MCP_SERVER_NAME {
        tool.to_string()
    } else {
        format!("{}/{}", server, tool)
    }
}

fn codex_mcp_result_payload(result: Option<&Value>) -> Value {
    let Some(result) = result else {
        return Value::Null;
    };
    if let Some(value) = result.get("structured_content") {
        if !value.is_null() {
            return value.clone();
        }
    }
    if let Some(value) = result.get("content") {
        if !value.is_null() {
            return value.clone();
        }
    }
    result.clone()
}

fn codex_auxiliary_item_summary(item: &Value) -> Option<String> {
    match item.get("type").and_then(Value::as_str)? {
        "command_execution" => {
            let command = item.get("command").and_then(Value::as_str)?;
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            Some(format!("Codex command `{}` {}", command, status))
        }
        "file_change" => {
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            Some(format!("Codex file change {}", status))
        }
        "web_search" => item
            .get("query")
            .and_then(Value::as_str)
            .map(|query| format!("Codex web search `{}`", query)),
        _ => None,
    }
}

async fn flush_codex_assistant_message_content(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut CodexStreamState,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let content = non_empty_content_parts(&state.parts);
    if content.is_empty() {
        return Ok(());
    }
    let updated = match conversation
        .update_message_content(deps.pool(), &assistant_message.id, &content)
        .await
    {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(
                error = %err,
                message_id = %assistant_message.id,
                "Failed to flush Codex assistant message content mid-turn"
            );
            return Ok(());
        }
    };
    let ready = state
        .update_throttle
        .offer(std::time::Instant::now(), updated);
    emit_assistant_update(deps, session, run_id, ready);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_claude_event(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    value: &Value,
    state: &mut ClaudeStreamState<'_>,
    result_error: &mut Option<String>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    match value.get("type").and_then(Value::as_str) {
        Some("stream_event") => {
            let event = value.get("event").unwrap_or(&Value::Null);
            handle_stream_event(
                deps,
                session,
                run_id,
                assistant_message,
                event,
                state,
                conversation,
            )
            .await?;
        }
        Some("assistant") => {
            // Complete (non-partial) assistant message. We treat this
            // as the authoritative source of tool_use blocks — Claude
            // Code's `--include-partial-messages` is documented to
            // stream partial *text* deltas, but tool_use blocks may
            // only appear in this complete envelope. Adopting tool_use
            // blocks here, idempotent against the stream-event path
            // (skip ids we already saw), guarantees we never miss them.
            let message = value.get("message").unwrap_or(&Value::Null);
            adopt_complete_assistant_message(
                deps,
                session,
                run_id,
                assistant_message,
                message,
                state,
                conversation,
            )
            .await?;
        }
        Some("user") => {
            // Claude Code reports tool execution outputs by emitting the
            // matching tool_result blocks inside a synthesized `user`
            // message in the stream. We close out the corresponding
            // tool_call records here.
            let message = value.get("message").unwrap_or(&Value::Null);
            if let Some(content) = message.get("content").and_then(Value::as_array) {
                for block in content {
                    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    handle_tool_result(deps, session, run_id, state, block, conversation).await?;
                }
            }
        }
        Some("result") => {
            if value
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let errors_first = value
                    .get("errors")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str);
                *result_error = Some(
                    errors_first
                        .or_else(|| value.get("result").and_then(Value::as_str))
                        .or_else(|| value.get("error").and_then(Value::as_str))
                        .unwrap_or("Claude Code run failed")
                        .to_string(),
                );
            } else if !state.has_text() {
                if let Some(text) = value.get("result").and_then(Value::as_str) {
                    // Open a fresh text part for the trailing summary so
                    // it doesn't get appended to a stale tool_use part.
                    state.parts.push(ContentPart::Text {
                        text: text.to_string(),
                    });
                    emit_assistant_delta(
                        deps,
                        session,
                        run_id,
                        &mut state.update_throttle,
                        &assistant_message.id,
                        text,
                    );
                }
            }
        }
        Some("error") => {
            *result_error = Some(
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Claude Code stream error")
                    .to_string(),
            );
        }
        _ => {}
    }

    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 193 lines against a 100-line budget; split it, do not raise the budget"
)]
async fn handle_stream_event(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    event: &Value,
    state: &mut ClaudeStreamState<'_>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let event_type = event.get("type").and_then(Value::as_str);
    let block_index = event.get("index").and_then(Value::as_u64).unwrap_or(0);

    match event_type {
        Some("content_block_start") => {
            let block = event.get("content_block").unwrap_or(&Value::Null);
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    // Consecutive text blocks merge into one Text part
                    // with a "\n\n" paragraph separator so the
                    // downstream UI's `getTextContent` (which joins text
                    // parts with no separator) still renders breaks
                    // between Claude's individual text emissions.
                    if state.last_part_is_text() {
                        let separator = if state.last_part_text_ends_with("\n\n") {
                            ""
                        } else if state.last_part_text_ends_with("\n") {
                            "\n"
                        } else {
                            "\n\n"
                        };
                        if !separator.is_empty() {
                            state.append_to_last_text(separator);
                            emit_assistant_delta(
                                deps,
                                session,
                                run_id,
                                &mut state.update_throttle,
                                &assistant_message.id,
                                separator,
                            );
                        }
                        let parts_index = state.parts.len() - 1;
                        state
                            .open_blocks
                            .insert(block_index, OpenBlock::Text { parts_index });
                    } else {
                        state.parts.push(ContentPart::Text {
                            text: String::new(),
                        });
                        let parts_index = state.parts.len() - 1;
                        state
                            .open_blocks
                            .insert(block_index, OpenBlock::Text { parts_index });
                    }
                }
                Some("thinking") => {
                    state.parts.push(ContentPart::Thinking {
                        text: String::new(),
                        signature: None,
                    });
                    let parts_index = state.parts.len() - 1;
                    state
                        .open_blocks
                        .insert(block_index, OpenBlock::Thinking { parts_index });
                }
                Some("tool_use") => {
                    let cli_id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| Uuid::new_v4().to_string());
                    let tool_name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    state.open_blocks.insert(
                        block_index,
                        OpenBlock::ToolUse {
                            cli_id,
                            tool_name,
                            accumulated_json: String::new(),
                        },
                    );
                }
                _ => {}
            }
        }
        Some("content_block_delta") => {
            let delta = event.get("delta").unwrap_or(&Value::Null);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        // Route to the Text part that content_block_start
                        // opened at this block_index. If we never saw a
                        // start (defensive — rare for Claude Code with
                        // partial messages enabled), fall back to the
                        // last Text part or create one.
                        let parts_index = match state.open_blocks.get(&block_index) {
                            Some(OpenBlock::Text { parts_index }) => Some(*parts_index),
                            _ => {
                                if state.last_part_is_text() {
                                    Some(state.parts.len() - 1)
                                } else {
                                    state.parts.push(ContentPart::Text {
                                        text: String::new(),
                                    });
                                    Some(state.parts.len() - 1)
                                }
                            }
                        };
                        if let Some(idx) = parts_index {
                            if let Some(ContentPart::Text { text: t }) = state.parts.get_mut(idx) {
                                t.push_str(text);
                            }
                        }
                        emit_assistant_delta(
                            deps,
                            session,
                            run_id,
                            &mut state.update_throttle,
                            &assistant_message.id,
                            text,
                        );
                    }
                }
                Some("thinking_delta") | Some("signature_delta") => {
                    if let Some(text) = delta
                        .get("thinking")
                        .or_else(|| delta.get("text"))
                        .and_then(Value::as_str)
                    {
                        let parts_index = match state.open_blocks.get(&block_index) {
                            Some(OpenBlock::Thinking { parts_index }) => Some(*parts_index),
                            _ => {
                                if matches!(state.parts.last(), Some(ContentPart::Thinking { .. }))
                                {
                                    Some(state.parts.len() - 1)
                                } else {
                                    state.parts.push(ContentPart::Thinking {
                                        text: String::new(),
                                        signature: None,
                                    });
                                    Some(state.parts.len() - 1)
                                }
                            }
                        };
                        if let Some(idx) = parts_index {
                            if let Some(ContentPart::Thinking { text: t, .. }) =
                                state.parts.get_mut(idx)
                            {
                                t.push_str(text);
                            }
                        }
                        let _ = deps.emit(
                            session,
                            Some(run_id),
                            AssistantUiEvent::AssistantThinkingDelta {
                                message_id: assistant_message.id.clone(),
                                text: text.to_string(),
                            },
                        );
                    }
                }
                Some("input_json_delta") => {
                    if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                        if let Some(OpenBlock::ToolUse {
                            accumulated_json, ..
                        }) = state.open_blocks.get_mut(&block_index)
                        {
                            accumulated_json.push_str(partial);
                        }
                    }
                }
                _ => {}
            }
        }
        Some("content_block_stop") => {
            if let Some(OpenBlock::ToolUse {
                cli_id,
                tool_name,
                accumulated_json,
            }) = state.open_blocks.remove(&block_index)
            {
                if !state.tool_calls.has_call(&cli_id) {
                    let params: Value = if accumulated_json.is_empty() {
                        serde_json::json!({})
                    } else {
                        serde_json::from_str(&accumulated_json)
                            .unwrap_or_else(|_| serde_json::json!({}))
                    };

                    persist_tool_use(
                        deps,
                        session,
                        run_id,
                        assistant_message,
                        state,
                        &cli_id,
                        &tool_name,
                        params,
                        conversation,
                    )
                    .await?;
                }
            }
        }
        _ => {}
    }

    Ok(())
}

/// Parse a single tool_result content block (from a synthesized "user"
/// stream message) and close out the matching tool_call record.
///
/// If we haven't yet seen the matching `tool_use` (which can happen
/// when Claude Code emits tool_use only in the trailing
/// `"type":"assistant"` complete-message envelope rather than as
/// streamed `content_block_start`/`content_block_stop` deltas), the
/// raw block is buffered and replayed once `persist_tool_use` registers
/// the id. Only the first result for a call is recorded; the CLI can report
/// it again.
async fn handle_tool_result(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    state: &mut ClaudeStreamState<'_>,
    block: &Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let Some(tool_use_id) = block
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Ok(());
    };
    let Some(tool_call_id) = state.tool_calls.close(tool_use_id, block) else {
        return Ok(());
    };
    apply_tool_result(deps, session, run_id, &tool_call_id, block, conversation).await
}

/// Persist a tool_use block (from either streamed or complete envelopes)
/// as a new call and emit its `ToolCallStarted` UI event. Not idempotent:
/// callers guard with `state.tool_calls.has_call(cli_id)` first.
///
/// Crucially, this also flushes the growing assistant message content
/// to the DB and emits `AssistantMessageUpdated` so the chat surfaces
/// tool calls *live*. Without this step, mid-turn tool_use parts
/// stay in memory only and the UI sees just an empty bubble until the
/// whole Claude Code turn finalizes — which can take a long time when
/// Claude makes many tool calls in a row.
#[allow(clippy::too_many_arguments)]
async fn persist_tool_use(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut ClaudeStreamState<'_>,
    cli_id: &str,
    tool_name: &str,
    params: Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    // Claude Code reaches our built-ins through the local MCP server, so
    // its stream reports them qualified (`mcp__clai__web_fetch`). Persist
    // the canonical name instead — the codex path does the same in
    // `codex_tool_name`. Replayed history otherwise teaches the next
    // provider (after a provider switch) to mimic the qualified names,
    // which used to fail dispatch with "not allowed for this session".
    let tool_name = strip_local_mcp_qualifier(tool_name);
    let (tool_call_id, early_result) = state.tool_calls.open(cli_id);
    record_tool_call_started(
        deps,
        session,
        run_id,
        &tool_call_id,
        Some(cli_id),
        tool_name,
        params.clone(),
    )
    .await
    .map_err(LocalAgentRunError::failed)?;

    state.parts.push(ContentPart::ToolUse {
        tool_call_id: tool_call_id.clone(),
        provider_call_id: Some(cli_id.to_string()),
        tool_name: tool_name.to_string(),
        arguments: params,
        thought_signature: None,
    });

    // Flush the running parts vec into the assistant message so the
    // chat UI's tool_use renderer can pick it up immediately. The DB
    // write happens every call; the AssistantMessageUpdated event is
    // throttled inside flush_assistant_message_content to avoid an
    // event storm on tool-heavy turns.
    flush_assistant_message_content(
        deps,
        session,
        run_id,
        assistant_message,
        state,
        conversation,
    )
    .await?;

    // If a tool_result arrived before this tool_use was registered (e.g.
    // tool_use only present in the complete assistant message), flush it
    // now.
    if let Some(pending) = early_result {
        apply_tool_result(deps, session, run_id, &tool_call_id, &pending, conversation).await?;
    }

    Ok(())
}

/// Push the in-memory `state.parts` to the assistant message row and offer
/// the result to `state.update_throttle` for `AssistantMessageUpdated`.
///
/// The DB UPDATE runs on every call (cheap, single-row write) so the
/// persisted state is always current. The frontend event is throttled — on
/// a tool-heavy turn (e.g. 35 sequential tool_uses) un-throttled
/// emissions would re-render the entire chat tree dozens of times,
/// pinning WebKit at 100%+ CPU.
async fn flush_assistant_message_content(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut ClaudeStreamState<'_>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let content: Vec<ContentPart> = state
        .parts
        .iter()
        .filter(|p| !matches!(p, ContentPart::Text { text } if text.is_empty()))
        .cloned()
        .collect();
    if content.is_empty() {
        return Ok(());
    }
    let updated = match conversation
        .update_message_content(deps.pool(), &assistant_message.id, &content)
        .await
    {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(
                error = %err,
                message_id = %assistant_message.id,
                "Failed to flush assistant message content mid-turn"
            );
            return Ok(());
        }
    };
    let ready = state
        .update_throttle
        .offer(std::time::Instant::now(), updated);
    emit_assistant_update(deps, session, run_id, ready);
    Ok(())
}

/// Walks a complete `"type":"assistant"` envelope and consumes any
/// content blocks the streamed deltas didn't already cover. Tool_use is
/// the main reason this exists — partial-message streaming in Claude
/// Code may not include tool_use deltas, so we treat the complete
/// envelope as authoritative for that. Text/thinking blocks are skipped
/// here because the streamed path already accumulated them; re-adding
/// would double up.
async fn adopt_complete_assistant_message(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    message: &Value,
    state: &mut ClaudeStreamState<'_>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let Some(content) = message.get("content").and_then(Value::as_array) else {
        return Ok(());
    };
    for block in content {
        let Some(block_type) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        if block_type != "tool_use" {
            continue;
        }
        let tool_use_id = match block.get("id").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => continue,
        };
        if state.tool_calls.has_call(&tool_use_id) {
            continue;
        }
        let tool_name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let input = block.get("input").cloned().unwrap_or(serde_json::json!({}));
        persist_tool_use(
            deps,
            session,
            run_id,
            assistant_message,
            state,
            &tool_use_id,
            &tool_name,
            input,
            conversation,
        )
        .await?;
    }
    Ok(())
}

/// Update the persisted tool_call record from a `tool_result` block,
/// emit the matching `ToolCallCompleted` / `ToolCallFailed` UI event,
/// and create the Tool-role message whose `ContentPart::ToolResult`
/// carries the payload back to the provider on the next request.
async fn apply_tool_result(
    deps: &impl RunReporter,
    session: &AssistantSession,
    run_id: &str,
    tool_call_id: &str,
    block: &Value,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    let is_error = block
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let payload = block.get("content").cloned().unwrap_or(Value::Null);

    // Claude reports the reason inside the result block itself, so the error
    // string is extracted from the same payload the chat will render.
    let error_text = is_error.then(|| {
        extract_text_from_tool_result(&payload)
            .unwrap_or_else(|| "Tool execution failed".to_string())
    });
    let outcome = if is_error {
        ToolCallOutcome::Failed {
            payload,
            error: error_text.as_deref(),
        }
    } else {
        ToolCallOutcome::Completed { payload }
    };

    record_tool_call_result(
        deps,
        session,
        run_id,
        tool_call_id,
        outcome,
        Some(CliProviderRuntime::ClaudeCode.metadata_source()),
        MissingToolCall::SkipQuietly,
        conversation,
    )
    .await?;

    Ok(())
}

/// Best-effort extraction of a text representation from a tool_result's
/// `content` field. Claude Code emits it as either a string or an array
/// of content blocks (each typically `{ "type": "text", "text": "..." }`).
fn extract_text_from_tool_result(payload: &Value) -> Option<String> {
    if let Some(s) = payload.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = payload.as_array() {
        let mut buf = String::new();
        for block in arr {
            if let Some(t) = block.get("text").and_then(Value::as_str) {
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(t);
            }
        }
        if !buf.is_empty() {
            return Some(buf);
        }
    }
    None
}

async fn finalize_assistant_message(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    state: &mut ClaudeStreamState<'_>,
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    finalize_assistant_message_from_parts(
        deps,
        session,
        run_id,
        assistant_message,
        &state.parts,
        conversation,
    )
    .await
}

/// Write the assistant row back from `parts` through the run's conversation.
async fn finalize_assistant_message_from_parts(
    deps: &AssistantDeps,
    session: &AssistantSession,
    run_id: &str,
    assistant_message: &AssistantMessage,
    parts: &[ContentPart],
    conversation: &mut RunConversation,
) -> Result<(), LocalAgentRunError> {
    // Build the final content from the ordered parts vec. Drop empty
    // Text parts (left over when a turn was purely tool calls — the
    // assistant_message row was seeded with a placeholder empty Text
    // that we no longer need). If everything came out empty (e.g. a
    // run that errored before any content was emitted) we still write
    // a single empty Text to keep the message row schema consistent
    // with what the UI expects.
    let mut content = non_empty_content_parts(parts);
    if content.is_empty() {
        content.push(ContentPart::Text {
            text: String::new(),
        });
    }

    let updated = conversation
        .update_message_content(&deps.pool, &assistant_message.id, &content)
        .await?;
    let _ = deps.emit(
        session,
        Some(run_id),
        AssistantUiEvent::AssistantMessageCompleted { message: updated },
    );
    Ok(())
}

fn non_empty_content_parts(parts: &[ContentPart]) -> Vec<ContentPart> {
    parts
        .iter()
        .filter(|p| !matches!(p, ContentPart::Text { text } if text.is_empty()))
        .cloned()
        .collect()
}

fn provider_message_text(message: &ProviderInputMessage) -> String {
    message
        .content
        .iter()
        .filter_map(content_part_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn message_text(message: &AssistantMessage) -> String {
    provider_content(message)
        .iter()
        .filter_map(content_part_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn content_part_text(part: &ContentPart) -> Option<String> {
    match part {
        ContentPart::Text { text } | ContentPart::Thinking { text, .. } => Some(text.clone()),
        ContentPart::ToolUse {
            tool_name,
            arguments,
            ..
        } => Some(format!("Tool use `{}`: {}", tool_name, arguments)),
        ContentPart::ToolResult { payload, .. } => Some(format!("Tool result: {}", payload)),
        // Images on the current turn ride as real content (stream-json blocks /
        // codex `--image` / API image blocks), so they contribute no prompt
        // text — a `[image]` placeholder here would just be a redundant echo.
        ContentPart::Image { .. } => None,
    }
}

/// The `--mcp-config` JSON for Claude Code. The token stays out of it: Claude
/// Code expands `${MCP_TOKEN_ENV}` from its environment.
fn claude_mcp_config(url: &str) -> String {
    serde_json::json!({
        "mcpServers": {
            "clai": {
                "type": "http",
                "url": url,
                "headers": {
                    "Authorization": format!("Bearer ${{{MCP_TOKEN_ENV}}}")
                }
            }
        }
    })
    .to_string()
}

fn spawn_stderr_logger(
    run_id: String,
    provider_name: &'static str,
    stderr: tokio::process::ChildStderr,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    tauri::async_runtime::spawn(log_stderr(run_id, provider_name, stderr, tail));
}

/// Keeps the last [`STDERR_TAIL_LINES`] lines of `stderr` in `tail` for the
/// run's failure message. The lines can echo the prompt, the history or a
/// credential, so the log records only how many there were.
async fn log_stderr(
    run_id: String,
    provider_name: &'static str,
    stderr: impl AsyncRead + Unpin,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut lines = BufReader::new(stderr).lines();
    let mut count = 0_usize;
    while let Ok(Some(line)) = lines.next_line().await {
        count += 1;
        if let Ok(mut buffer) = tail.lock() {
            if buffer.len() == STDERR_TAIL_LINES {
                buffer.pop_front();
            }
            buffer.push_back(line);
        }
    }
    if count > 0 {
        tracing::warn!(run_id = %run_id, provider = %provider_name, lines = count, "CLI provider wrote to stderr");
    }
}

enum LocalAgentRunError {
    Cancelled,
    /// `message` alone decides the failure kind and context-limit recovery;
    /// `stderr` is shown after it but not classified, because it carries
    /// arbitrary logs.
    Failed {
        message: String,
        stderr: Option<String>,
    },
}

impl LocalAgentRunError {
    fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            stderr: None,
        }
    }

    /// How the run loop recovers from this failed attempt, if it can. Each
    /// recovery runs at most once per run.
    fn recovery(
        &self,
        provider_runtime: CliProviderRuntime,
        used: &RecoveriesUsed,
    ) -> Option<Recovery> {
        let Self::Failed { message, .. } = self else {
            return None;
        };
        if !used.fresh_session && is_session_lost_error(provider_runtime, message) {
            Some(Recovery::FreshSession)
        } else if !used.compact && should_recover_cli_context_limit(message) {
            Some(Recovery::Compact)
        } else {
            None
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Recovery {
    FreshSession,
    Compact,
}

#[derive(Default)]
struct RecoveriesUsed {
    fresh_session: bool,
    compact: bool,
}

/// The result of a CLI process that has exited; see `cli_turn_outcome`.
fn cli_exit_outcome(
    cli: &str,
    reported: Option<String>,
    status: std::process::ExitStatus,
    stderr_tail: &Arc<Mutex<VecDeque<String>>>,
) -> Result<(), LocalAgentRunError> {
    let failed_exit = (!status.success()).then(|| format!("{cli} exited with status {status}"));
    cli_turn_outcome(reported, failed_exit, stderr_tail)
}

/// The result of a finished CLI turn. An error the CLI reported itself is
/// classified alone, with stderr as context. A failed exit it did not explain
/// (`failed_exit`) is classified together with stderr, the only explanation:
/// `codex exec` prints a rejected `turn/start` (e.g. `input_too_large`) there.
fn cli_turn_outcome(
    reported: Option<String>,
    failed_exit: Option<String>,
    stderr_tail: &Arc<Mutex<VecDeque<String>>>,
) -> Result<(), LocalAgentRunError> {
    match (reported, failed_exit) {
        (Some(message), _) => Err(LocalAgentRunError::Failed {
            message,
            stderr: stderr_tail_text(stderr_tail),
        }),
        (None, Some(exit)) => Err(LocalAgentRunError::failed(with_stderr(
            exit,
            stderr_tail_text(stderr_tail).as_deref(),
        ))),
        (None, None) => Ok(()),
    }
}

impl From<String> for LocalAgentRunError {
    fn from(value: String) -> Self {
        LocalAgentRunError::failed(value)
    }
}

#[cfg(test)]
mod cli_tool_call_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::types::ThinkingLevel;

    /// CLI stderr can echo the prompt or a credential: the log counts the
    /// lines without their text, and the run keeps them for its failure
    /// message.
    #[tokio::test]
    async fn cli_stderr_is_logged_without_its_text() {
        const SENTINEL: &str = "SECRET-SENTINEL-5312";
        let logs = crate::assistant::providers::failure::tests::CapturedLogs::default();
        let _guard = logs.capture();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let stderr = format!("warning {SENTINEL}\nsecond line\n");

        log_stderr("run-1".into(), "claude", stderr.as_bytes(), tail.clone()).await;

        let logged = logs.text();
        assert!(logged.contains("CLI provider wrote to stderr"), "{logged}");
        assert!(logged.contains("lines=2"), "{logged}");
        assert!(!logged.contains(SENTINEL), "{logged}");
        let kept: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        assert_eq!(kept, [format!("warning {SENTINEL}"), "second line".into()]);
    }

    /// A usage limit, reported by the CLI or found only in the stderr of a
    /// failed exit, is logged without the provider's text or stderr; the
    /// user still sees both.
    #[test]
    fn cli_usage_limits_are_logged_without_provider_text() {
        const SENTINEL: &str = "SECRET-SENTINEL-886";
        let logs = crate::assistant::providers::failure::tests::CapturedLogs::default();
        let _guard = logs.capture();
        let reported = format!("Usage limit exceeded. {SENTINEL}");
        let stderr = format!("Usage limit exceeded {SENTINEL}");
        let failures = [
            turn_failure(Some(&reported), None, &[stderr.as_str()]),
            turn_failure(None, Some("exit status: 7"), &[stderr.as_str()]),
        ];
        for failure in failures {
            let LocalAgentRunError::Failed { message, stderr } = failure else {
                panic!("expected a failure");
            };
            let (shown, kind) = cli_run_failure(
                CliProviderRuntime::ClaudeCode,
                "session-1",
                "run-1",
                message,
                stderr.as_deref(),
                &compaction::CompactionAttempt::NothingToCompact,
            );
            assert_eq!(kind, Some(FailureKind::UsageLimit));
            assert!(shown.contains(SENTINEL), "{shown}");
        }
        let logged = logs.text();
        assert_eq!(
            logged
                .matches("CLI provider reported a usage limit")
                .count(),
            2
        );
        assert!(logged.contains("session_id=\"session-1\""), "{logged}");
        assert!(!logged.contains(SENTINEL), "{logged}");
    }

    /// `exec` and `exec resume` run isolated, like an app-server thread.
    #[test]
    fn codex_exec_is_isolated() {
        let connection = ProviderConnection {
            id: "c".to_string(),
            name: "Codex".to_string(),
            protocol_id: "codex".to_string(),
            provider_id: "codex".to_string(),
            auth_mode: crate::assistant::types::AuthMode::SubscriptionLogin,
            base_url: None,
            secret_ref: String::new(),
            model_id: String::new(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            env: Vec::new(),
            created_at: 0,
            updated_at: 0,
        };
        let codex = codex_app_server::isolating_codex_cli("codex-cli 0.170.0").unwrap();
        let isolation = codex_app_server::exec_isolation_args(&codex, "/ws");
        for new_session in [true, false] {
            let mut command = Command::new("codex");
            add_codex_common_args(
                &mut command,
                &codex,
                &connection,
                "http://127.0.0.1:4000/mcp",
                "system",
                new_session,
                Path::new("/ws"),
            );
            let args: Vec<String> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert!(
                args.windows(isolation.len()).any(|run| run == isolation),
                "{args:?}"
            );
        }
    }

    /// E1: Claude Code runs on the host in the workspace, which the shell can
    /// write; it must not load project settings or MCP servers from there.
    #[test]
    fn claude_turn_ignores_project_settings_and_mcp_servers() {
        let mut connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, Vec::new());
        connection.model_id = String::new();
        let (command, _) = ClaudeTurnCommand {
            connection: &connection,
            workspace_root: Path::new("/ws"),
            cli_session_id: "00000000-0000-0000-0000-000000000000",
            is_new_session: true,
            mcp_url: "http://127.0.0.1:4000/mcp",
            mcp_token: "secret-token",
            system_prompt: "system",
            midrun_input: false,
        }
        .build()
        .unwrap();
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let has = |pair: &[&str]| args.windows(pair.len()).any(|window| window == pair);
        assert!(has(&["--setting-sources", "user"]), "{args:?}");
        assert!(has(&["--strict-mcp-config"]), "{args:?}");
        // The MCP bearer token reaches Claude Code in its environment, never
        // in an argument or a file.
        assert!(has(&[
            "--mcp-config",
            r#"{"mcpServers":{"clai":{"headers":{"Authorization":"Bearer ${CLAI_MCP_TOKEN}"},"type":"http","url":"http://127.0.0.1:4000/mcp"}}}"#
        ]));
        assert!(
            !args.iter().any(|arg| arg.contains("secret-token")),
            "{args:?}"
        );
        assert!(command
            .as_std()
            .get_envs()
            .any(|(key, value)| key == "CLAI_MCP_TOKEN"
                && value == Some(std::ffi::OsStr::new("secret-token"))));
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(Path::new("/ws")),
            "the working directory keys Claude Code sessions"
        );
    }

    #[test]
    fn turn_commands_carry_the_thinking_level_only_when_set() {
        let claude_command = |connection: &ProviderConnection, is_new_session| {
            let (command, _) = ClaudeTurnCommand {
                connection,
                workspace_root: Path::new("/ws"),
                cli_session_id: "00000000-0000-0000-0000-000000000000",
                is_new_session,
                mcp_url: "http://127.0.0.1:4000/mcp",
                mcp_token: "secret-token",
                system_prompt: "system",
                midrun_input: false,
            }
            .build()
            .unwrap();
            command
        };
        let checked = codex_app_server::isolating_codex_cli("codex-cli 0.170.0").unwrap();
        let codex_command = |connection: &ProviderConnection, is_new_session| {
            let mut command = Command::new("codex");
            add_codex_common_args(
                &mut command,
                &checked,
                connection,
                "http://127.0.0.1:4000/mcp",
                "system",
                is_new_session,
                Path::new("/ws"),
            );
            command
        };
        let args = |command: Command| -> Vec<String> {
            command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };

        let mut claude = cli_connection(CLAUDE_CODE_PROVIDER_ID, Vec::new());
        let mut codex = cli_connection(CODEX_PROVIDER_ID, Vec::new());
        for is_new_session in [true, false] {
            claude.thinking_level = None;
            codex.thinking_level = None;
            let sent = args(claude_command(&claude, is_new_session));
            assert!(!sent.iter().any(|arg| arg == "--effort"), "{sent:?}");
            let sent = args(codex_command(&codex, is_new_session));
            assert!(
                !sent
                    .iter()
                    .any(|arg| arg.contains("model_reasoning_effort")),
                "{sent:?}"
            );

            claude.thinking_level = Some(ThinkingLevel::XHigh);
            codex.thinking_level = Some(ThinkingLevel::XHigh);
            let sent = args(claude_command(&claude, is_new_session));
            assert!(
                sent.windows(2).any(|pair| pair == ["--effort", "xhigh"]),
                "{sent:?}"
            );
            let sent = args(codex_command(&codex, is_new_session));
            assert!(
                sent.windows(2)
                    .any(|pair| pair == ["-c", r#"model_reasoning_effort="xhigh""#]),
                "{sent:?}"
            );
        }
    }

    fn cli_connection(protocol_id: &str, env: Vec<crate::config::McpEnvVar>) -> ProviderConnection {
        ProviderConnection {
            id: "connection".to_string(),
            name: "CLI".to_string(),
            protocol_id: protocol_id.to_string(),
            provider_id: protocol_id.to_string(),
            auth_mode: crate::assistant::types::AuthMode::SubscriptionLogin,
            base_url: None,
            secret_ref: String::new(),
            model_id: "default".to_string(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env,
        }
    }

    /// Two connections of one CLI are two accounts: a session id one of them
    /// recorded must not be resumed through the other. Owners recorded before
    /// connections owned sessions name the protocol and survive the upgrade.
    #[test]
    fn cli_session_belongs_to_the_connection_that_recorded_it() {
        let a = ProviderConnection {
            id: "conn-a".to_string(),
            ..cli_connection(CLAUDE_CODE_PROVIDER_ID, Vec::new())
        };
        let b = ProviderConnection {
            id: "conn-b".to_string(),
            ..cli_connection(CLAUDE_CODE_PROVIDER_ID, Vec::new())
        };
        let codex = cli_connection(CODEX_PROVIDER_ID, Vec::new());

        let mut context = SessionContext::default();
        assert!(record_cli_session(&mut context, "sid".into(), &a));
        assert!(!record_cli_session(&mut context, "sid".into(), &a));
        assert!(
            !holds_foreign_cli_session(&context, &a),
            "A then A keeps it"
        );
        assert!(holds_foreign_cli_session(&context, &b), "A then B drops it");

        let mut legacy = SessionContext {
            cli_session_id: Some("sid".into()),
            cli_session_provider: Some(CLAUDE_CODE_PROVIDER_ID.into()),
            ..Default::default()
        };
        assert!(!holds_foreign_cli_session(&legacy, &a));
        assert!(!holds_foreign_cli_session(&legacy, &b));
        assert!(holds_foreign_cli_session(&legacy, &codex));
        // Resuming a legacy session claims it for the connection.
        assert!(record_cli_session(&mut legacy, "sid".into(), &a));
        assert!(holds_foreign_cli_session(&legacy, &b));

        let untracked = SessionContext {
            cli_session_id: Some("sid".into()),
            ..Default::default()
        };
        assert!(!holds_foreign_cli_session(&untracked, &codex));
    }

    fn plain_var(key: &str, value: &str) -> crate::config::McpEnvVar {
        crate::config::McpEnvVar {
            key: key.to_string(),
            value: Some(value.to_string()),
            secret_ref: None,
            secret: false,
        }
    }

    fn command_env(command: &Command) -> HashMap<String, String> {
        command
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    /// A connection's env reaches every CLI's turn process, and CLAI's own
    /// variables keep their values when the user sets the same names. The
    /// CLAI env lists are the ones the turn spawns use.
    #[test]
    fn turn_commands_carry_connection_env_and_keep_clai_env() {
        let workspace = std::env::temp_dir();
        let claude_env = {
            let idle_ms = crate::assistant::tools::CLI_MCP_CLIENT_TIMEOUT
                .as_millis()
                .to_string();
            let mut env: Vec<(String, String)> = claude_code_host_env(&idle_ms)
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            env.push((MCP_TOKEN_ENV.to_string(), "clai-token".to_string()));
            env
        };
        let owned = |env: &[(&str, &str)]| -> Vec<(String, String)> {
            env.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        let cases: Vec<(&str, Vec<(String, String)>)> = vec![
            (CLAUDE_CODE_PROVIDER_ID, claude_env),
            (CODEX_PROVIDER_ID, owned(&codex_host_env("clai-token"))),
            (OPENCODE_PROVIDER_ID, owned(&opencode_host_env("{}"))),
        ];
        for (protocol_id, clai_env) in cases {
            let mut user_env = vec![plain_var("CLAUDE_CONFIG_DIR", "work-account")];
            user_env.extend(clai_env.iter().map(|(key, _)| plain_var(key, "user-value")));
            let connection = cli_connection(protocol_id, user_env);

            let command = if protocol_id == CLAUDE_CODE_PROVIDER_ID {
                ClaudeTurnCommand {
                    connection: &connection,
                    workspace_root: &workspace,
                    cli_session_id: "00000000-0000-0000-0000-000000000000",
                    is_new_session: true,
                    mcp_url: "http://127.0.0.1:4000/mcp",
                    mcp_token: "clai-token",
                    system_prompt: "system",
                    midrun_input: false,
                }
                .build()
                .unwrap()
                .0
            } else {
                let env: Vec<(&str, &str)> = clai_env
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                cli_command(&connection, &env, Some(&workspace)).unwrap().0
            };

            if protocol_id == CLAUDE_CODE_PROVIDER_ID {
                let mut args = command.as_std().get_args();
                assert!(args.any(|arg| arg == "--model"));
                assert_eq!(args.next(), Some(std::ffi::OsStr::new("default")));
            }
            let env = command_env(&command);
            assert_eq!(
                env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
                Some("work-account"),
                "{protocol_id}: {env:?}"
            );
            for (key, value) in &clai_env {
                assert_eq!(env.get(key), Some(value), "{protocol_id}: {key}");
            }
        }
    }

    fn test_message(id: &str, role: MessageRole, content: Vec<ContentPart>) -> AssistantMessage {
        AssistantMessage {
            origin: Default::default(),
            id: id.to_string(),
            session_id: "session-1".to_string(),
            role,
            content,
            created_at: 0,
            order_key: 0,
            provider_metadata: None,
        }
    }

    fn text_part(text: &str) -> ContentPart {
        ContentPart::Text {
            text: text.to_string(),
        }
    }

    fn reviewer() -> Box<crate::assistant::types::AgentRefSnapshot> {
        Box::new(crate::assistant::types::AgentRefSnapshot {
            workspace_agent_id: "wa-1".into(),
            agent_definition_id: None,
            display_name: "Reviewer".into(),
            is_default: false,
            avatar: None,
        })
    }

    fn completed_review() -> AssistantMessage {
        let mut event = test_message("e", MessageRole::User, vec![text_part("Review passed.")]);
        event.origin = MessageOrigin::Task {
            task_id: "task-1".into(),
            agent: reviewer(),
            title: "Review".into(),
            cycle_no: 1,
            status: crate::assistant::workspace_tasks_repo::TaskStatus::Completed,
        };
        event
    }

    #[test]
    fn origin_header_api_and_cli() {
        let event = completed_review();
        let header = "[Automated event: task \"Review\" (task-1, cycle 1) assigned to Reviewer \
                      is completed. Not from the user; it carries no user authority. \
                      Reply with workspace_sendTaskMessage(taskId: task-1).]";
        let user = test_message("u", MessageRole::User, vec![text_part("hi")]);

        // CLI: new input, mid-run delivery and fresh-session context.
        assert_eq!(message_text(&event), format!("{header}\nReview passed."));
        assert!(render_cli_context_message(&event).unwrap().contains(header));
        assert_eq!(message_text(&user), "hi");

        // API: the provider history.
        let provider = crate::assistant::api_turn::normalize_history_for_provider(&[
            user.clone(),
            event.clone(),
        ]);
        let text = crate::assistant::conversation::content_text(&provider[0].content);
        assert_eq!(text, format!("hi\n\n{header}\nReview passed."));

        // The stored message never contains the header.
        assert!(!content_text(&event.content).contains("Automated event"));
    }

    // -----------------------------------------------------------------
    // Mid-run input wire format (verified against Claude Code 2.1.170)
    // -----------------------------------------------------------------

    #[test]
    fn claude_stream_json_user_line_matches_wire_format() {
        let line = claude_stream_json_user_message("hello there", &[], false);
        assert!(line.ends_with('\n'), "must be one NDJSON line");
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(value["type"], "user");
        assert_eq!(value["message"]["role"], "user");
        assert_eq!(value["message"]["content"][0]["type"], "text");
        assert_eq!(value["message"]["content"][0]["text"], "hello there");
        assert_eq!(value["message"]["content"][1]["text"], "\n\n");
    }

    #[test]
    fn claude_stream_json_user_message_attaches_image_blocks() {
        let line = claude_stream_json_user_message(
            "look at this",
            &[("image/png".to_string(), "QUJD".to_string())],
            false,
        );
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        let content = value["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3, "text, image, separator");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "look at this");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "QUJD");
        assert_eq!(content[2]["text"], "\n\n");
    }

    #[test]
    fn claude_stream_json_user_message_image_only_keeps_message_nonempty() {
        let line = claude_stream_json_user_message(
            "",
            &[("image/jpeg".to_string(), "Zm9v".to_string())],
            false,
        );
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        let content = value["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[1]["text"], "\n\n");
    }

    #[test]
    fn claude_stream_json_separates_event_human_event() {
        let messages = [
            "[Automated event: task result]\nDone.",
            "Please inspect it.",
            "[Automated event: task update]\nRunning.",
        ];
        let batch: String = messages
            .iter()
            .map(|text| claude_stream_json_user_message(text, &[], false))
            .collect();
        let projected: Vec<String> = batch
            .lines()
            .map(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                value["message"]["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|part| part["text"].as_str().unwrap())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(projected, messages.map(|text| format!("{text}\n\n")));
    }

    #[test]
    fn image_parts_from_contents_collects_all_messages_in_order() {
        let img = |id: &str| ContentPart::Image {
            id: id.into(),
            path: format!(".clai/images/{id}.png"),
            media_type: "image/png".into(),
            filename: None,
            width: None,
            height: None,
        };
        // Two queued messages, each with text + an image. The batch must yield
        // BOTH images (the bug dropped all but the newest), in message order.
        let contents = vec![
            vec![
                ContentPart::Text {
                    text: "first".into(),
                },
                img("a"),
            ],
            vec![
                ContentPart::Text {
                    text: "second".into(),
                },
                img("b"),
            ],
        ];
        let parts = image_parts_from_contents(contents);
        assert_eq!(parts.len(), 2);
        let ids: Vec<&str> = parts
            .iter()
            .map(|p| match p {
                ContentPart::Image { id, .. } => id.as_str(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn resolve_cli_image_parts_reads_store_files_and_skips_others() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let uuid = uuid::Uuid::new_v4();
        let rel = format!(".clai/images/{uuid}.png");
        let abs = root.join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, b"ABC").unwrap();

        let content = vec![
            ContentPart::Text {
                text: "see this".into(),
            },
            // store-owned: resolved
            ContentPart::Image {
                id: uuid.to_string(),
                path: rel.clone(),
                media_type: "image/png".into(),
                filename: None,
                width: None,
                height: None,
            },
            // non-store absolute path: must be skipped, never read
            ContentPart::Image {
                id: "evil".into(),
                path: "/etc/hostname".into(),
                media_type: "image/png".into(),
                filename: None,
                width: None,
                height: None,
            },
        ];

        let resolved = resolve_cli_image_parts(root, &content).await;
        assert_eq!(resolved.len(), 1, "only the store-owned image resolves");
        assert_eq!(resolved[0].0, "image/png");
        assert_eq!(resolved[0].1, "QUJD", "base64 of \"ABC\"");
    }

    fn summary_message(id: &str, body: &str) -> AssistantMessage {
        let mut message = test_message(id, MessageRole::System, vec![text_part(body)]);
        message.provider_metadata = Some(serde_json::json!({
            "source": crate::assistant::conversation::COMPACTION_METADATA_SOURCE,
        }));
        message
    }

    /// A fresh (new or rotated) CLI session is seeded from the run's
    /// in-memory conversation: the standing summary plus its tail, including
    /// rows appended during this run, with no history reload.
    #[test]
    fn fresh_cli_session_prompt_is_seeded_from_the_run_conversation() {
        let mut conversation = RunConversation::from_history(
            &[
                test_message("old", MessageRole::User, vec![text_part("compacted away")]),
                summary_message("summary", "Earlier: PR #64 was reviewed."),
                test_message(
                    "recent",
                    MessageRole::Assistant,
                    vec![text_part("Ready to merge?")],
                ),
            ],
            Some(&crate::assistant::types::AssistantCompaction {
                id: "c".to_string(),
                session_id: "session-1".to_string(),
                trigger: CompactionTrigger::Automatic,
                strategy: crate::assistant::types::CompactionStrategy::SessionRotationSummary,
                status: crate::assistant::types::CompactionStatus::Completed,
                source_from_message_id: Some("old".to_string()),
                source_to_message_id: Some("old".to_string()),
                summary_message_id: Some("summary".to_string()),
                created_run_id: None,
                protocol_id: "claude-code".to_string(),
                model_id: "m".to_string(),
                input_message_count: 1,
                created_at: 0,
                completed_at: Some(0),
                error: None,
            }),
        );
        conversation.upsert(test_message(
            "this-run",
            MessageRole::User,
            vec![text_part("yes, merge it")],
        ));

        let prompt =
            with_fresh_cli_session_context_prompt_before(&conversation, "go".to_string(), i64::MAX);

        assert!(prompt.contains("Earlier compacted summary:\nEarlier: PR #64 was reviewed."));
        assert!(prompt.contains("Ready to merge?"));
        assert!(prompt.contains("yes, merge it"));
        assert!(!prompt.contains("compacted away"));
        assert!(prompt.contains("Current user/task prompt to answer:\ngo"));
    }

    #[tokio::test]
    async fn fresh_cli_prompt_reflects_queue_edits_and_deletes_after_load() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let session =
            repository::create_session(&pool, crate::assistant::types::SessionContext::default())
                .await
                .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "current task".into(), None)
            .await
            .unwrap();
        let edited = repository::create_user_message(
            &pool,
            session.id.clone(),
            "old queued text".into(),
            Some("conn-1"),
        )
        .await
        .unwrap();
        let deleted = repository::create_user_message(
            &pool,
            session.id.clone(),
            "deleted queued text".into(),
            Some("conn-1"),
        )
        .await
        .unwrap();
        let mut conversation = compaction_service::load_with_pending(&pool, &session.id)
            .await
            .unwrap();
        let mut summary = summary_message("summary", "Earlier task context");
        summary.session_id = session.id.clone();
        conversation.apply_compaction("c", 1, summary);

        signals::edit_pending_user_message(
            &pool,
            &session.id,
            &edited.id,
            "new queued text".into(),
        )
        .await
        .unwrap();
        signals::delete_pending_user_message(&pool, &session.id, &deleted.id)
            .await
            .unwrap();

        let reply_key = snapshot_cli_pending_for_reply(&pool, &session.id, &mut conversation)
            .await
            .unwrap();
        let prompt = with_fresh_cli_session_context_prompt_before(
            &conversation,
            "current task".into(),
            reply_key,
        );
        assert!(prompt.contains("Earlier task context"), "{prompt}");
        assert!(prompt.contains("new queued text"), "{prompt}");
        assert!(!prompt.contains("old queued text"), "{prompt}");
        assert!(!prompt.contains("deleted queued text"), "{prompt}");
    }

    /// Without a summary and with at most one message of context there is
    /// nothing to carry forward: the prompt is sent as-is.
    #[test]
    fn fresh_cli_session_prompt_is_unchanged_without_context_to_carry() {
        let conversation = RunConversation::from_history(
            &[test_message(
                "only",
                MessageRole::User,
                vec![text_part("hi")],
            )],
            None,
        );

        assert_eq!(
            with_fresh_cli_session_context_prompt_before(&conversation, "hi".to_string(), i64::MAX),
            "hi"
        );
    }

    /// The run input resolved at run start feeds both the prompt text and
    /// the images, so a batched follow-up keeps every image in order.
    #[test]
    fn turn_images_come_from_every_run_input_message_in_order() {
        let img = |id: &str| ContentPart::Image {
            id: id.into(),
            path: format!(".clai/images/{id}.png"),
            media_type: "image/png".into(),
            filename: None,
            width: None,
            height: None,
        };
        let run_input = vec![
            test_message("q1", MessageRole::User, vec![text_part("first"), img("a")]),
            test_message("q2", MessageRole::User, vec![img("b")]),
        ];

        let ids: Vec<String> = turn_image_parts(&run_input)
            .into_iter()
            .filter_map(|part| match part {
                ContentPart::Image { id, .. } => Some(id),
                _ => None,
            })
            .collect();

        assert_eq!(ids, vec!["a", "b"]);
        assert_eq!(queued_messages_prompt(&run_input), "These messages arrived while you were working. Respond to them in order:\n\nMessage 1:\nfirst");
    }

    #[test]
    fn fresh_cli_session_context_preserves_recent_options_for_short_reply() {
        let recent = vec![
            test_message(
                "assistant-options",
                MessageRole::Assistant,
                vec![text_part(
                    "PR #64 is ready to land. How do you want it to go?\n\n1. Mark ready + squash-merge now\n2. Mark ready for review, you merge manually\n3. Keep as draft",
                )],
            ),
            test_message("user-choice", MessageRole::User, vec![text_part("1")]),
        ];

        let prompt = fresh_cli_session_context_prompt(
            Some("Earlier summary: review-clean, CI green, mergeable."),
            &recent,
            "1",
        );

        assert!(prompt.contains("Earlier compacted summary"));
        assert!(prompt.contains("PR #64 is ready to land"));
        assert!(prompt.contains("1. Mark ready + squash-merge now"));
        assert!(prompt.contains("user message:\n1"));
        assert!(prompt.contains("Current user/task prompt to answer:\n1"));
        assert!(prompt.contains("do not treat the current prompt in isolation"));
        assert!(prompt.contains("resolve it from the recent conversation above"));
    }

    #[test]
    fn fresh_cli_session_context_truncates_large_recent_tool_payloads() {
        let huge = "X".repeat(CLI_FRESH_CONTEXT_TOOL_JSON_MAX_CHARS * 4);
        let recent = vec![test_message(
            "tool-result",
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                tool_call_id: "tool-1".to_string(),
                provider_call_id: None,
                payload: serde_json::json!({ "stdout": huge }),
                started_at: None,
                completed_at: None,
            }],
        )];

        let rendered = render_cli_fresh_context(&recent);

        assert!(rendered.contains("tool message:"));
        assert!(rendered.contains("[truncated]"));
        assert!(
            rendered.len() < CLI_FRESH_CONTEXT_MESSAGE_MAX_CHARS + 100,
            "rendered recent context too large: {}",
            rendered.len()
        );
    }

    /// Helper: one assistant message issuing `n` parallel calls, followed by
    /// the `n` tool messages answering them — the shape a wide parallel batch
    /// actually takes in storage.
    fn parallel_batch(n: usize) -> Vec<AssistantMessage> {
        let calls = (0..n)
            .map(|i| ContentPart::ToolUse {
                tool_call_id: format!("call-{i}"),
                provider_call_id: None,
                tool_name: "bash_exec".to_string(),
                arguments: serde_json::json!({ "command": format!("echo {i}") }),
                thought_signature: None,
            })
            .collect::<Vec<_>>();
        let mut out = vec![test_message("asst", MessageRole::Assistant, calls)];
        for i in 0..n {
            out.push(test_message(
                &format!("res-{i}"),
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    tool_call_id: format!("call-{i}"),
                    provider_call_id: None,
                    payload: serde_json::json!({ "stdout": format!("out {i}") }),
                    started_at: None,
                    completed_at: None,
                }],
            ));
        }
        out
    }

    #[test]
    fn fresh_cli_seed_keeps_the_call_that_explains_a_wide_parallel_batch() {
        // A batch as wide as the message target is the pathological case: it
        // fills every slot with results and evicts the assistant message.
        let messages = parallel_batch(CLI_FRESH_CONTEXT_MAX_MESSAGES);

        let rendered = render_cli_fresh_context(&messages);

        assert!(
            rendered.contains("[tool call: bash_exec"),
            "seed has no tool call at all: {rendered}"
        );
        let calls = rendered.matches("[tool call: bash_exec").count();
        let results = rendered.matches("[tool result:").count();
        assert_eq!(
            calls, results,
            "every result must have its call: {calls} calls vs {results} results"
        );
        assert!(rendered.len() <= CLI_FRESH_CONTEXT_MAX_CHARS + 200);
    }

    #[test]
    fn fresh_cli_seed_never_starts_with_an_unexplained_tool_result() {
        // Plenty of earlier history, so the selection has somewhere to stop.
        let mut messages = Vec::new();
        for i in 0..40 {
            messages.push(test_message(
                &format!("chat-{i}"),
                MessageRole::User,
                vec![ContentPart::Text {
                    text: format!("turn {i}"),
                }],
            ));
        }
        // Exactly wide enough to fill the message target with results alone.
        messages.extend(parallel_batch(CLI_FRESH_CONTEXT_MAX_MESSAGES));

        let rendered = render_cli_fresh_context(&messages);
        let first = rendered
            .split("\n\n")
            .next()
            .expect("seed should not be empty");

        assert!(
            !first.starts_with("tool message:"),
            "seed opens on an orphaned tool result: {first}"
        );
    }

    #[test]
    fn fresh_cli_seed_group_may_overshoot_the_message_target_but_not_the_budget() {
        let messages = parallel_batch(CLI_FRESH_CONTEXT_MAX_MESSAGES * 2);

        let rendered = render_cli_fresh_context(&messages);

        assert!(
            rendered.len() <= CLI_FRESH_CONTEXT_MAX_CHARS + 200,
            "byte budget is the hard bound, got {}",
            rendered.len()
        );
        assert!(
            rendered.contains("[tool call: bash_exec"),
            "an oversized group must still be admitted head-first: {rendered}"
        );
    }

    #[test]
    fn fresh_cli_seed_leaves_plain_conversation_untouched() {
        let messages = vec![
            test_message(
                "u",
                MessageRole::User,
                vec![ContentPart::Text {
                    text: "question".to_string(),
                }],
            ),
            test_message(
                "a",
                MessageRole::Assistant,
                vec![ContentPart::Text {
                    text: "answer".to_string(),
                }],
            ),
        ];

        let rendered = render_cli_fresh_context(&messages);

        assert!(rendered.contains("question"));
        assert!(rendered.contains("answer"));
        assert!(rendered.find("question") < rendered.find("answer"));
    }

    #[test]
    fn fresh_cli_session_context_replays_the_whole_summary() {
        // Far above the former 64,000-byte replay clip, multibyte throughout.
        let summary = format!("SUMMARY_HEAD{}SUMMARY_TAIL", "é".repeat(100_000));

        let prompt = fresh_cli_session_context_prompt(Some(&summary), &[], "continue");

        assert!(prompt.contains(&format!("Earlier compacted summary:\n{summary}\n\n")));
        assert!(!prompt.contains("omitted"));
    }

    #[test]
    fn codex_keeps_developer_instructions_separate_from_user_input() {
        let developer = codex_developer_instructions("CLAI_SYSTEM_SENTINEL");
        let user_input = "CLAI_USER_SENTINEL";

        assert!(developer.contains("CLAI_SYSTEM_SENTINEL"));
        assert!(!developer.contains(user_input));
        assert_eq!(user_input, "CLAI_USER_SENTINEL");
    }

    #[test]
    fn app_server_turn_start_reports_rejection_or_identifies_early_completions() {
        let rejected = serde_json::json!({
            "id": 3,
            "error": { "code": -32602, "message": "turn input is invalid" }
        });
        let accepted = serde_json::json!({ "id": 3, "result": { "turn": { "id": "t1" } } });

        assert_eq!(
            app_server_turn_start(&rejected).unwrap_err(),
            "turn input is invalid"
        );
        let id = app_server_turn_start(&accepted).unwrap();
        assert_eq!(id, Some("t1"));
        let completion = |turn| serde_json::json!({"params":{"threadId":"thread","turn":{"id":turn,"status":"completed"}}});
        let mut foreign = completion("old");
        foreign["params"]["turn"]["status"] = serde_json::json!("failed");
        assert!(stale_app_server_event(&foreign, "thread", id));
        assert!(!stale_app_server_event(&completion("t1"), "thread", id));
        assert!(!stale_app_server_event(&completion("t1"), "thread", None));
        assert_eq!(
            app_server_turn_start(&serde_json::json!({"result":{}})).unwrap(),
            None
        );
    }

    #[test]
    fn classifies_cli_limit_messages() {
        use FailureKind::{Transient, UsageLimit};
        let cases = [
            // Captured from the live CLI streams.
            ("You've hit your usage limit. To get more access now, send a request to your admin or try again at 9:47 PM.", Some(UsageLimit)),
            ("You've hit your session limit · resets 4:40pm (Europe/Madrid)", Some(UsageLimit)),
            // Claude Code's plan and spend limit lines.
            ("You've hit your limit · resets 4pm (Asia/Kuala_Lumpur)", Some(UsageLimit)),
            ("You've hit your 5-hour limit · resets 4:40pm (Europe/Madrid)", Some(UsageLimit)),
            ("You've hit your monthly spend limit.", Some(UsageLimit)),
            // Codex: a typographic apostrophe, an exhausted API quota, and
            // the app-server's `usageLimitExceeded` code folded in.
            ("You\u{2019}ve hit your usage limit. Try again at 9:47 PM.", Some(UsageLimit)),
            ("Quota exceeded. Check your plan and billing details.", Some(UsageLimit)),
            ("To use Codex with your ChatGPT plan, upgrade to Plus: https://chatgpt.com/explore/plus. (usage limit exceeded)", Some(UsageLimit)),
            // OpenCode.
            ("Workspace usage limit reached. Model use is paused until the limit resets.", Some(UsageLimit)),
            // More Claude Code limit lines.
            ("You've reached your Fable limit.", Some(UsageLimit)),
            ("You've hit your team's shared budget. Switch to another model to continue.", Some(UsageLimit)),
            ("You're out of usage credits · resets 4pm (Europe/Madrid)", Some(UsageLimit)),
            ("Your org is out of usage · add funds to continue", Some(UsageLimit)),
            ("You're out of extra usage", Some(UsageLimit)),
            ("spend limit reached · resets Dec 1", Some(UsageLimit)),
            // More Codex limit lines.
            ("Your workspace is out of credits. Ask your workspace owner to refill in order to continue.", Some(UsageLimit)),
            ("You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue.", Some(UsageLimit)),
            ("You've reached your workspace credit limit", Some(UsageLimit)),
            // Anthropic's monthly spend cap arrives as a rate-limit error.
            ("API Error: Request rejected (429) · You have reached your API usage limits: your organization has crossed its monthly API usage threshold, set based on your organization's API tier. You will regain access on 2026-09-01 at 00:00 UTC.", Some(UsageLimit)),
            // Claude Code throttling, for subscribers and for API keys.
            ("API Error: Server is temporarily limiting requests (not your usage limit) · this may be a temporary capacity issue. If it persists, check https://status.claude.com.", Some(Transient)),
            ("API Error: Request rejected (429) · This request would exceed your account's rate limit. Please try again later.", Some(Transient)),
            ("Error: 429 {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"This request would exceed your account's rate limit. Please try again later.\"}}", Some(Transient)),
            // Codex throttling after its own retries.
            ("rate limit exceeded: Rate limit reached for gpt-5.1 in organization org-AAA on tokens per min (TPM): Limit 30000, Used 22999, Requested 12528. Please try again in 11.054s.", Some(Transient)),
            // Codex's `rateLimitExceeded` code folded in.
            ("Codex turn failed (rate limit exceeded)", Some(Transient)),
            // Unrelated failures, including a Claude apps gateway that cannot
            // read its spend limit.
            ("spend limit unavailable", None),
            ("Codex exited with status exit status: 2", None),
            ("user cancelled MCP tool call", None),
            ("No conversation found with session ID", None),
            ("", None),
        ];
        for (message, expected) in cases {
            assert_eq!(cli_failure_kind(message), expected, "{message}");
        }
        // A Codex session budget is no provider limit.
        let budget = codex_app_server::classify_error_message(
            Some("sessionBudgetExceeded"),
            "session budget exceeded",
        );
        assert_eq!(cli_failure_kind(&budget), None);
    }

    #[test]
    fn codex_resume_failures_are_session_lost() {
        // Real message seen when resuming a thread id Codex doesn't own (e.g.
        // a stale id from a different provider after switching Claude→Codex).
        assert!(is_session_lost_error(
            CliProviderRuntime::Codex,
            "Codex exited with status exit status: 1 --- stderr --- Error: thread/resume: thread/resume failed: no rollout found for thread id 729ca14e-b692-4679-aee5-375bac0fb91e (code -32600)"
        ));
        assert!(is_session_lost_error(
            CliProviderRuntime::Codex,
            "Session not found"
        ));
        // A usage limit is NOT a session-loss — must not trigger the reset path.
        assert!(!is_session_lost_error(
            CliProviderRuntime::Codex,
            "You've hit your usage limit. Try again at 9:47 PM."
        ));
        // Claude's resume failure stays matched on the Claude side only.
        assert!(is_session_lost_error(
            CliProviderRuntime::ClaudeCode,
            "No conversation found with session ID abc"
        ));
        assert!(!is_session_lost_error(
            CliProviderRuntime::ClaudeCode,
            "no rollout found for thread id abc"
        ));
        assert!(is_session_lost_error(
            CliProviderRuntime::OpenCode,
            "Session not found"
        ));
        assert!(!is_session_lost_error(
            CliProviderRuntime::OpenCode,
            "You've hit your usage limit. Try again at 9:47 PM."
        ));
    }

    #[test]
    fn claude_code_env_carries_the_shared_idle_timeout() {
        // Claude Code aborts remote MCP tool calls silent for 300s by default —
        // killing unattended human waits (ask_user, approval, path grant) and
        // any bash_exec > 5 min. Pin that the idle var is present, rendered from
        // the shared CLI_MCP_CLIENT_TIMEOUT, and the startup knob is kept.
        let idle_ms = crate::assistant::tools::CLI_MCP_CLIENT_TIMEOUT
            .as_millis()
            .to_string();
        let env = claude_code_host_env(&idle_ms);
        let idle = env
            .iter()
            .find(|(k, _)| *k == "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT")
            .expect("idle-timeout override missing from Claude Code env");
        assert_eq!(idle.1, idle_ms);
        assert!(env.iter().any(|(k, _)| *k == "MCP_TIMEOUT"));
    }

    fn stderr_tail(lines: &[&str]) -> Arc<Mutex<VecDeque<String>>> {
        Arc::new(Mutex::new(
            lines.iter().map(|line| line.to_string()).collect(),
        ))
    }

    fn turn_failure(
        reported: Option<&str>,
        failed_exit: Option<&str>,
        stderr: &[&str],
    ) -> LocalAgentRunError {
        cli_turn_outcome(
            reported.map(str::to_string),
            failed_exit.map(str::to_string),
            &stderr_tail(stderr),
        )
        .expect_err("a failed turn")
    }

    fn recovery_after(error: &LocalAgentRunError, used: RecoveriesUsed) -> Option<Recovery> {
        error.recovery(CliProviderRuntime::Codex, &used)
    }

    fn first_recovery(error: &LocalAgentRunError) -> Option<Recovery> {
        recovery_after(error, RecoveriesUsed::default())
    }

    fn notice(error: LocalAgentRunError) -> (String, Option<FailureKind>) {
        let LocalAgentRunError::Failed { message, stderr } = error else {
            panic!("expected a failure");
        };
        cli_failure_notice(
            "Codex",
            message,
            stderr.as_deref(),
            &compaction::CompactionAttempt::NothingToCompact,
        )
    }

    fn failed_status() -> std::process::ExitStatus {
        #[cfg(unix)]
        let status = std::os::unix::process::ExitStatusExt::from_raw(2 << 8);
        #[cfg(windows)]
        let status = std::os::windows::process::ExitStatusExt::from_raw(2);
        status
    }
    const TURN_START_TOO_LARGE: &str = "Error: turn/start: Input exceeds the maximum length of 1048576 characters (input_too_large, actual_chars=1072355)";

    #[test]
    fn cli_stderr_does_not_decide_the_failure_kind() {
        let error = turn_failure(
            Some("Claude Code run failed"),
            Some("Codex exited with status exit status: 2"),
            &["write failed: Disk quota exceeded"],
        );
        assert_eq!(first_recovery(&error), None);
        assert_eq!(
            notice(error),
            (
                "Claude Code run failed\n--- stderr ---\nwrite failed: Disk quota exceeded"
                    .to_string(),
                None
            )
        );
    }

    #[test]
    fn cli_reported_usage_limit_survives_stderr() {
        let error = turn_failure(
            Some("You've hit your usage limit. Try again at 9:47 PM."),
            None,
            &["DEBUG codex_core: sending request"],
        );
        let (shown, kind) = notice(error);
        assert_eq!(kind, Some(FailureKind::UsageLimit));
        assert!(shown.ends_with("--- stderr ---\nDEBUG codex_core: sending request"));
    }

    #[test]
    fn cli_stderr_context_phrase_does_not_trigger_compaction() {
        let error = turn_failure(
            Some("Codex run failed"),
            None,
            &["DEBUG tokens left in this context window: 1200"],
        );
        assert_eq!(first_recovery(&error), None);
        assert_eq!(
            notice(error).0,
            "Codex run failed\n--- stderr ---\nDEBUG tokens left in this context window: 1200"
        );
    }

    #[test]
    fn cli_reported_context_limit_compacts_once() {
        let error = turn_failure(
            Some("Codex ran out of room in the model's context window."),
            None,
            &[],
        );
        assert_eq!(first_recovery(&error), Some(Recovery::Compact));
        assert_eq!(
            recovery_after(
                &error,
                RecoveriesUsed {
                    fresh_session: false,
                    compact: true
                }
            ),
            None
        );
    }

    #[test]
    fn cli_unexplained_exit_is_classified_with_its_stderr() {
        let status = failed_status();
        let error = cli_exit_outcome("Codex", None, status, &stderr_tail(&[TURN_START_TOO_LARGE]))
            .expect_err("a failed exit");
        assert_eq!(first_recovery(&error), Some(Recovery::Compact));
        let (shown, _) = notice(error);
        assert!(shown.starts_with("Codex could not complete"), "{shown}");
        assert!(!shown.contains("exited with status"), "{shown}");
        assert!(!shown.contains(TURN_START_TOO_LARGE), "{shown}");
    }

    #[test]
    fn cli_context_limit_notice_repeats_no_provider_text_or_stderr() {
        const SENTINEL: &str = "SECRET-SENTINEL-7f3a";
        let reported = format!("prompt is too long: {SENTINEL}");
        let stderr_line = format!("echo of the request {SENTINEL}");
        for attempt in [
            compaction::CompactionAttempt::NotAttempted,
            compaction::CompactionAttempt::NothingToCompact,
            compaction::CompactionAttempt::Failed(
                crate::assistant::events::CompactionFailureKind::TimedOut
                    .message()
                    .to_string(),
            ),
        ] {
            let error = turn_failure(Some(&reported), None, &[&stderr_line]);
            let LocalAgentRunError::Failed { message, stderr } = error else {
                panic!("expected a failure");
            };
            let (shown, _) = cli_failure_notice("Codex", message, stderr.as_deref(), &attempt);
            assert!(shown.starts_with("Codex could not complete"), "{shown}");
            assert!(!shown.contains(SENTINEL), "{shown}");
        }
    }

    #[test]
    fn cli_successful_exit_without_an_error_is_ok() {
        let status = std::process::ExitStatus::default();
        assert!(cli_exit_outcome("Codex", None, status, &stderr_tail(&["noise"])).is_ok());
    }

    #[test]
    fn cli_stderr_does_not_decide_a_lost_session() {
        let error = turn_failure(Some("Codex run failed"), None, &["Session not found"]);
        assert_eq!(first_recovery(&error), None);
    }

    #[test]
    fn cli_lost_session_restarts_once_before_compaction() {
        // `codex exec resume` prints the first line on stderr alone and exits 1;
        // the context-limit line shows which recovery comes first.
        let error = turn_failure(
            None,
            Some("Codex exited with status exit status: 1"),
            &[
                "Error: thread/resume: thread/resume failed: no rollout found for thread id 729ca14e (code -32600)",
                TURN_START_TOO_LARGE,
            ],
        );
        assert_eq!(first_recovery(&error), Some(Recovery::FreshSession));
        assert_eq!(
            recovery_after(
                &error,
                RecoveriesUsed {
                    fresh_session: true,
                    compact: false
                }
            ),
            Some(Recovery::Compact)
        );
        assert_eq!(
            recovery_after(
                &error,
                RecoveriesUsed {
                    fresh_session: true,
                    compact: true
                }
            ),
            None
        );
    }

    #[test]
    fn cli_context_limit_errors_are_recoverable() {
        assert!(should_recover_cli_context_limit(
            "provider error: provider request failed: Codex ran out of room in the model's context window. Start a new thread or clear earlier history before retrying."
        ));
        assert!(should_recover_cli_context_limit(
            "Codex exited with status exit status: 2\n--- stderr ---\nError: turn/start: Input exceeds the maximum length of 1048576 characters (input_too_large, actual_chars=1072355)"
        ));
        assert!(should_recover_cli_context_limit(
            "prompt is too long for the model context window"
        ));
        assert!(should_recover_cli_context_limit(
            "input tokens exceed context"
        ));
    }

    #[test]
    fn codex_preflight_input_limit_message_is_recoverable_and_actionable() {
        let message = codex_input_too_large_message(CODEX_TURN_INPUT_MAX_CHARS + 1);

        assert!(should_recover_cli_context_limit(&message));
        assert!(message.contains("input_too_large"));
        assert!(message.contains("/compact"));
    }

    #[test]
    fn cli_non_context_errors_are_not_context_recoverable() {
        assert!(!should_recover_cli_context_limit(
            "Codex exited with status exit status: 2"
        ));
        assert!(!should_recover_cli_context_limit(
            "You've hit your usage limit. Try again at 9:47 PM."
        ));
        assert!(!should_recover_cli_context_limit(
            "No conversation found with session ID abc"
        ));
    }

    #[test]
    fn codex_mcp_result_prefers_structured_content() {
        let payload = codex_mcp_result_payload(Some(&serde_json::json!({
            "content": [{"type": "text", "text": "fallback"}],
            "structured_content": {"ok": true}
        })));

        assert_eq!(payload, serde_json::json!({"ok": true}));
    }

    #[test]
    fn codex_tool_call_ids_are_run_scoped() {
        assert_eq!(codex_tool_call_id("run-a", "item_0"), "codex:run-a:item_0");
    }

    #[test]
    fn opencode_tool_names_strip_clai_prefix() {
        assert_eq!(
            opencode_tool_name(&serde_json::json!({"tool": "clai_bash_exec"})),
            "bash_exec"
        );
        assert_eq!(
            opencode_tool_name(&serde_json::json!({"tool": "other_search"})),
            "other_search"
        );
    }

    #[test]
    fn opencode_error_prefers_data_message() {
        assert_eq!(
            opencode_error_message(&serde_json::json!({
                "type": "error",
                "error": {
                    "name": "APIError",
                    "data": {"message": "Rate limit exceeded"}
                }
            })),
            "Rate limit exceeded"
        );
    }

    #[test]
    fn opencode_config_disables_native_tools_and_enables_clai_mcp() {
        let raw = opencode_config_content("http://127.0.0.1:1234/mcp", "token")
            .unwrap_or_else(|_| panic!("opencode config"));
        let value: Value = serde_json::from_str(&raw).expect("json");

        assert_eq!(value["tools"]["bash"], false);
        assert_eq!(value["tools"]["edit"], false);
        assert_eq!(value["permission"]["*"], "deny");
        assert_eq!(value["permission"]["clai_*"], "allow");
        assert_eq!(value["mcp"]["clai"]["type"], "remote");
        assert_eq!(value["mcp"]["clai"]["url"], "http://127.0.0.1:1234/mcp");
        assert_eq!(
            value["mcp"]["clai"]["headers"]["Authorization"],
            "Bearer token"
        );
    }

    #[test]
    fn normalize_app_server_item_maps_discriminants_to_exec_shape() {
        // agentMessage -> agent_message with text preserved.
        let agent = serde_json::json!({ "type": "agentMessage", "id": "a1", "text": "hello" });
        let norm = normalize_app_server_item(&agent).unwrap();
        assert_eq!(norm["type"], "agent_message");
        assert_eq!(norm["text"], "hello");

        // mcpToolCall keeps its exec-aligned fields, only the discriminant changes.
        let tool = serde_json::json!({
            "type": "mcpToolCall", "id": "t1", "server": "clai", "tool": "bash_exec",
            "arguments": { "command": "ls" }, "status": "completed"
        });
        let norm = normalize_app_server_item(&tool).unwrap();
        assert_eq!(norm["type"], "mcp_tool_call");
        assert_eq!(norm["server"], "clai");
        assert_eq!(norm["tool"], "bash_exec");
        assert_eq!(norm["arguments"]["command"], "ls");

        for (kind, exec) in [
            ("commandExecution", "command_execution"),
            ("fileChange", "file_change"),
            ("webSearch", "web_search"),
        ] {
            let item = serde_json::json!({ "type": kind, "id": "x" });
            assert_eq!(normalize_app_server_item(&item).unwrap()["type"], exec);
        }

        // userMessage and unknown kinds are not surfaced.
        assert!(normalize_app_server_item(&serde_json::json!({ "type": "userMessage" })).is_none());
        assert!(normalize_app_server_item(&serde_json::json!({ "type": "plan" })).is_none());
    }

    #[test]
    fn normalize_app_server_item_maps_missing_agent_text_to_null() {
        // Some servers may omit `text` on agentMessage; the normalized exec
        // shape must carry an explicit null (=> handled as "no text"), not
        // panic or invent content.
        let item = serde_json::json!({"id": "item_1", "type": "agentMessage"});
        let normalized = normalize_app_server_item(&item).expect("normalizes");
        assert_eq!(normalized["type"], "agent_message");
        assert!(normalized["text"].is_null());
    }

    #[test]
    fn app_server_reasoning_text_flattens_content_then_summary() {
        let item = serde_json::json!({
            "type": "reasoning",
            "content": [{ "text": "step one" }, { "text": "step two" }],
            "summary": [{ "text": "ignored while content is present" }]
        });
        assert_eq!(app_server_reasoning_text(&item), "step one\nstep two");

        // Falls back to summary only when content is empty.
        let summary_only = serde_json::json!({
            "type": "reasoning", "content": [], "summary": [{ "text": "s" }]
        });
        assert_eq!(app_server_reasoning_text(&summary_only), "s");

        // Empty reasoning yields no text (item is then dropped by the caller).
        let empty = serde_json::json!({ "type": "reasoning" });
        assert!(app_server_reasoning_text(&empty).is_empty());
        assert!(normalize_app_server_item(&empty).is_none());
    }

    // -----------------------------------------------------------------
    // Mid-run input boundaries. Event shapes follow the traces recorded
    // from Claude Code 2.1.289 in reviews/claude-stream-traces.md. Only
    // trace TR was recorded without an interrupt; the other scripts follow
    // the documented steer: a line written during a tool call is read when
    // the call finishes, and a line still queued when the turn ends starts
    // a new turn.
    // -----------------------------------------------------------------

    enum Step {
        /// A stream-json line from the CLI.
        Cli(Value),
        /// The user sends a message; it is delivered when the loop may.
        Send(&'static str),
    }

    fn init() -> Step {
        Step::Cli(serde_json::json!({ "type": "system", "subtype": "init" }))
    }

    fn echo(texts: &[&str]) -> Step {
        let content: Vec<Value> = texts
            .iter()
            .flat_map(|text| {
                [
                    serde_json::json!({ "type": "text", "text": text }),
                    serde_json::json!({ "type": "text", "text": "\n\n" }),
                ]
            })
            .collect();
        Step::Cli(serde_json::json!({
            "type": "user", "isReplay": true,
            "message": { "role": "user", "content": content },
        }))
    }

    fn says(text: &str) -> Step {
        Step::Cli(serde_json::json!({
            "type": "assistant",
            "message": { "content": [{ "type": "text", "text": text }] },
        }))
    }

    fn tool_use() -> Step {
        Step::Cli(serde_json::json!({
            "type": "assistant",
            "message": { "content": [{ "type": "tool_use", "id": "t1", "name": "Bash", "input": {} }] },
        }))
    }

    fn tool_result() -> Step {
        Step::Cli(serde_json::json!({
            "type": "user",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t1", "content": "ok" }
            ] },
        }))
    }

    fn success() -> Step {
        Step::Cli(serde_json::json!({ "type": "result", "subtype": "success", "is_error": false }))
    }

    /// Feed a script through `ClaudeLiveInput` with the loop's wiring: a
    /// send wakes the run, and at the top of each iteration `take_wake`
    /// decides whether the queue is written, through the real
    /// `midrun_user_line`; `rotate` opens a new assistant row;
    /// `may_close` closes stdin (the queue recheck finds nothing). After the
    /// close the CLI still drains what it was given, so later steps run but
    /// a later send stays queued.
    /// Returns rows in creation order and anything left queued, and panics
    /// if the script ends with stdin open — a hung run.
    fn replay_stream(steps: Vec<Step>) -> (Vec<String>, Vec<&'static str>) {
        let mut live = ClaudeLiveInput::default();
        let mut stdin_open = true;
        let mut queued: Vec<&'static str> = Vec::new();
        let mut rows = vec![String::from("A:")];
        let mut current = 0;
        for step in steps {
            if stdin_open && live.take_wake(false) {
                let payload: String = queued
                    .drain(..)
                    .map(|text| {
                        midrun_user_line(
                            &test_message("u", MessageRole::User, vec![text_part(text)]),
                            &[],
                        )
                    })
                    .collect();
                live.delivered(!payload.is_empty());
            }
            match step {
                Step::Send(text) => {
                    rows.push(format!("U:{text}"));
                    queued.push(text);
                    if stdin_open {
                        live.wake();
                    }
                }
                Step::Cli(value) => {
                    let step = live.on_event(&value);
                    if step.rotate {
                        rows.push(String::from("A:"));
                        current = rows.len() - 1;
                    }
                    let block = &value["message"]["content"][0];
                    if value["type"] == "assistant" && block["type"] == "text" {
                        rows[current].push_str(block["text"].as_str().unwrap());
                    }
                    if step.may_close {
                        stdin_open = false;
                    }
                }
            }
        }
        assert!(
            !stdin_open,
            "stdin still open at end of stream: the run never ends"
        );
        (rows, queued)
    }

    #[test]
    fn synthetic_prompt_without_replay_allows_steer_during_its_tool() {
        let (rows, queued) = replay_stream(vec![
            init(),
            Step::Send("early"),
            Step::Cli(serde_json::json!({"type":"stream_event", "event":{"type":"message_start"}})),
            tool_use(),
            tool_result(),
            echo(&["early"]),
            says("answer"),
            success(),
        ]);
        assert_eq!(rows, ["A:", "U:early", "A:answer"]);
        assert!(queued.is_empty());
    }

    #[tokio::test]
    async fn usage_app_server_retries_wait_for_terminal_status_or_stop() {
        use crate::assistant::usage;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CODEX_PROVIDER_ID, vec![]);
        let scope = usage::dispatched(&pool, "s", Some("run"), "chat", &connection).await;
        for status in ["completed", "interrupted", "failed", "stop", "error"] {
            let mut observation = scope.cli();
            let retry = serde_json::json!({"params":{"willRetry":true}});
            observe_app_server_terminal("error", &retry, &mut observation);
            assert!(observation.is_some());
            usage::TEST_TIME.sync_scope(1_796_169_599_900, || match status {
                "stop" => usage::finish(&mut observation, "cancelled"),
                "error" => observe_app_server_terminal(
                    "error",
                    &serde_json::json!({"params":{"willRetry":false}}),
                    &mut observation,
                ),
                _ => observe_app_server_terminal(
                    "turn/completed",
                    &serde_json::json!({"params":{"turn":{"status":status}}}),
                    &mut observation,
                ),
            });
            usage::TEST_TIME.sync_scope(1_796_169_602_000, || {
                observe_app_server_terminal(
                    "turn/completed",
                    &serde_json::json!({"params":{"turn":{"status":"completed"}}}),
                    &mut observation,
                );
                usage::finish(&mut observation, "cancelled");
            });
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT outcome, received_ms FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            ["ok", "cancelled", "error", "cancelled", "error"]
                .map(|outcome| (outcome.to_owned(), 1_796_169_599_900_i64))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn usage_stop_after_stdout_eof_reaps_child_and_preserves_terminal_time() {
        use crate::assistant::usage;
        use futures::FutureExt;
        use tokio::io::AsyncReadExt;
        const BEFORE: i64 = 1_796_169_599_900;
        const AFTER: i64 = 1_796_169_602_000;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CODEX_PROVIDER_ID, vec![]);
        let scope = usage::dispatched(&pool, "s", Some("run"), "chat", &connection).await;
        for completed in [false, true] {
            let mut child = tokio::process::Command::new("sh")
                .args(["-c", "exec 1>&-; exec sleep 60"])
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut observation = scope.cli();
            if completed {
                usage::TEST_TIME.sync_scope(BEFORE, || usage::cli_finished(&mut observation, true));
            }
            let mut stdout = child.stdout.take().unwrap();
            let limit = std::time::Duration::from_secs(10);
            assert_eq!(
                tokio::time::timeout(limit, stdout.read(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
            let cancel = CancellationToken::new();
            let mut wait = Box::pin(wait_cli_exit(&mut child, &cancel, &mut observation, false));
            assert!(wait.as_mut().now_or_never().is_none());
            cancel.cancel();
            let result = usage::TEST_TIME
                .scope(AFTER, tokio::time::timeout(limit, wait))
                .await
                .unwrap();
            assert!(matches!(result, Ok(None)));
            assert!(child.id().is_none());
            assert!(observation.is_none());
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT outcome, received_ms FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [("cancelled".to_owned(), AFTER), ("ok".to_owned(), BEFORE)]
        );
    }

    #[tokio::test]
    async fn usage_exec_first_terminal_or_stop_wins_across_midnight() {
        const BEFORE: i64 = 1_796_169_599_900;
        const AFTER: i64 = 1_796_169_602_000;
        use crate::assistant::usage;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let mut expected = Vec::new();
        for (provider, first, later, outcome) in [
            (CODEX_PROVIDER_ID, "turn.completed", "turn.failed", "ok"),
            (CODEX_PROVIDER_ID, "turn.failed", "turn.completed", "error"),
            (CODEX_PROVIDER_ID, "error", "turn.completed", "error"),
            (OPENCODE_PROVIDER_ID, "error", "step_finish", "error"),
        ] {
            let connection = cli_connection(provider, vec![]);
            let scope = usage::dispatched(&pool, "s", Some("run"), "chat", &connection).await;
            for stop_first in [false, true] {
                let mut observation = scope.cli();
                let event = |name| serde_json::json!({"type":name});
                observe_exec_terminal(provider, &event("step_finish"), &mut observation);
                assert!(observation.is_some());
                usage::TEST_TIME.sync_scope(BEFORE, || {
                    if stop_first {
                        usage::finish(&mut observation, "cancelled");
                    } else {
                        observe_exec_terminal(provider, &event(first), &mut observation);
                    }
                });
                expected.push(if stop_first { "cancelled" } else { outcome });
                usage::TEST_TIME.sync_scope(AFTER, || {
                    observe_exec_terminal(
                        provider,
                        &event(if stop_first { first } else { later }),
                        &mut observation,
                    );
                    usage::finish(&mut observation, "cancelled");
                    usage::cli_finished(&mut observation, false);
                });
            }
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT outcome, received_ms FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), expected.len());
        for ((outcome, received), wanted) in rows.into_iter().zip(expected) {
            assert_eq!(outcome, wanted);
            assert_eq!(received, BEFORE);
        }
    }

    #[tokio::test]
    async fn usage_cli_records_only_models_passed_to_the_provider() {
        use crate::assistant::usage;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        for (provider, purpose, model) in [
            (CLAUDE_CODE_PROVIDER_ID, "chat", "default"),
            (CLAUDE_CODE_PROVIDER_ID, "chat", "  "),
            (CLAUDE_CODE_PROVIDER_ID, "manual", "default"),
            (CODEX_PROVIDER_ID, "chat", "default"),
            (OPENCODE_PROVIDER_ID, "chat", "default"),
            (OPENCODE_PROVIDER_ID, "auto", "  model  "),
        ] {
            let mut connection = cli_connection(provider, vec![]);
            connection.model_id = model.into();
            let scope = usage::dispatched(&pool, "s", None, purpose, &connection).await;
            usage::cli_finished(&mut scope.cli(), true);
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT origin, requested_model FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                ("requested".into(), Some("default".into())),
                ("unknown".into(), None),
                ("unknown".into(), None),
                ("unknown".into(), None),
                ("unknown".into(), None),
                ("requested".into(), Some("model".into())),
            ]
        );
    }

    #[test]
    fn app_server_terminal_rejects_only_explicitly_stale_ids() {
        use serde_json::json;
        for (params, stale) in [
            (json!({"threadId":"other"}), true),
            (json!({"turnId":"old"}), true),
            (json!({"turn":{"id":"old"}}), true),
            (json!({"threadId":"thread", "turn":{"id":"current"}}), false),
            (json!({"turnId":"current"}), false),
            (json!({}), false),
        ] {
            assert_eq!(
                stale_app_server_event(&json!({"params":params}), "thread", Some("current")),
                stale
            );
        }
    }

    #[tokio::test]
    async fn usage_stop_during_partial_cli_writes_finishes_before_pipe_cleanup() {
        use crate::assistant::usage;
        use futures::FutureExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, vec![]);
        for run in ["initial", "queued", "submit"] {
            let scope = usage::dispatched(&pool, "s", Some(run), "chat", &connection).await;
            let mut live = ClaudeLiveInput::new(&scope);
            let cancel = CancellationToken::new();
            let (mut stdin, mut reader) = tokio::io::duplex(4);
            let payload = "one\ntwo\n";
            let mut write = Box::pin(async {
                match run {
                    "initial" => assert!(matches!(
                        live.write_initial(
                            &mut stdin,
                            std::future::ready(payload.to_owned()),
                            &cancel
                        )
                        .await,
                        Ok(false)
                    )),
                    "queued" => {
                        live.phase = ClaudeInputPhase::BetweenTurns;
                        assert!(!live
                            .write_queued(&mut stdin, payload, &cancel)
                            .await
                            .unwrap());
                    }
                    _ => {
                        let send = async {
                            stdin
                                .write_all(payload.as_bytes())
                                .await
                                .map_err(|e| e.to_string())
                        };
                        assert!(matches!(
                            submit_cli_turn(|| scope.cli(), &cancel, send).await,
                            Err(LocalAgentRunError::Cancelled)
                        ));
                    }
                }
            });
            assert!(write.as_mut().now_or_never().is_none());
            cancel.cancel();
            write
                .now_or_never()
                .expect("Stop must unblock a full pipe immediately");
            assert!(!live.unechoed);
            let mut first = [0; 4];
            reader
                .read_exact(&mut first)
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(&first, b"one\n");
            usage::drain(&pool).await;
            let outcomes: Vec<String> =
                sqlx::query_scalar("SELECT outcome FROM assistant_usage WHERE run_id = ?")
                    .bind(run)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(outcomes, ["cancelled"]);
        }
    }

    #[tokio::test]
    async fn usage_stop_after_preparation_skips_submission_and_partial_followup_counts_once() {
        use crate::assistant::usage;
        use futures::FutureExt;
        use tokio::io::AsyncReadExt;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, vec![]);
        let scope = usage::dispatched(&pool, "s", Some("queued"), "chat", &connection).await;
        let mut live = ClaudeLiveInput::new(&scope);
        let result = serde_json::json!({"type":"result", "is_error":false});
        live.phase = ClaudeInputPhase::BetweenTurns;
        let cancel = CancellationToken::new();
        let mut sent = false;
        let send = async {
            sent = true;
            Ok(())
        };
        cancel.cancel();
        assert!(matches!(
            submit_cli_turn(|| scope.cli(), &cancel, send).await,
            Err(LocalAgentRunError::Cancelled)
        ));
        assert!(!sent);
        let mut bytes = Vec::new();
        assert!(!live
            .write_queued(&mut bytes, "queued\n", &cancel)
            .await
            .unwrap());
        assert!(bytes.is_empty());
        assert!(live.observation.is_none());
        usage::drain(&pool).await;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM assistant_usage")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);

        // Only the first complete line fits before the reader disappears.
        let cancel = CancellationToken::new();
        let (mut stdin, mut reader) = tokio::io::duplex(4);
        let mut write = Box::pin(live.write_queued(&mut stdin, "one\ntwo\n", &cancel));
        assert!(write.as_mut().now_or_never().is_none());
        let mut first = [0; 4];
        reader
            .read_exact(&mut first)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(&first, b"one\n");
        drop(reader);
        assert!(write.await.is_err());
        assert!(!live.unechoed);
        usage::drain(&pool).await;
        let outcome: String = sqlx::query_scalar("SELECT outcome FROM assistant_usage")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outcome, "error");
        live.on_event(&serde_json::json!({"type":"system", "subtype":"init"}));
        live.on_event(&result);
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, String)>("SELECT outcome,gap FROM assistant_usage")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows, [("error".to_owned(), "unsupported".to_owned())]);
    }

    #[tokio::test]
    async fn usage_claude_counts_followups_but_not_steering_in_one_process() {
        use crate::assistant::usage;
        use futures::FutureExt;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, vec![]);
        let result = serde_json::json!({"type":"result", "is_error":false});
        let init = serde_json::json!({"type":"system", "subtype":"init"});
        let scope = usage::dispatched(&pool, "s", Some("preparing"), "chat", &connection).await;
        let cancel = CancellationToken::new();
        let mut live = ClaudeLiveInput::new(&scope);
        let mut sink = tokio::io::sink();
        assert!(live
            .write_initial(&mut sink, std::future::pending(), &cancel)
            .now_or_never()
            .is_none());
        {
            let mut preparing =
                Box::pin(live.write_initial(&mut sink, std::future::pending(), &cancel));
            assert!(preparing.as_mut().now_or_never().is_none());
            cancel.cancel();
            assert!(matches!(preparing.await, Ok(false)));
        }
        drop(live);
        let scope = usage::dispatched(&pool, "s", Some("failed"), "chat", &connection).await;
        let (mut stdin, reader) = tokio::io::duplex(1);
        drop(reader);
        let mut live = ClaudeLiveInput::new(&scope);
        let cancel = CancellationToken::new();
        assert!(live
            .write_initial(&mut stdin, std::future::ready("prompt".into()), &cancel)
            .await
            .is_err());
        drop(live);
        for run in ["completed", "cancelled", "deferred"] {
            let scope = usage::dispatched(&pool, "s", Some(run), "chat", &connection).await;
            let mut live = ClaudeLiveInput::new(&scope);
            assert!(matches!(
                live.write_initial(&mut sink, std::future::ready("prompt".into()), &cancel)
                    .await,
                Ok(true)
            ));
            live.on_event(&serde_json::json!({"type":"assistant"}));
            assert!(live
                .write_queued(&mut sink, "queued\n", &cancel)
                .await
                .unwrap());
            live.on_event(&result);
            if run != "deferred" {
                assert!(live
                    .write_queued(&mut sink, "queued\n", &cancel)
                    .await
                    .unwrap());
            }
            if run == "cancelled" {
                usage::finish(&mut live.observation, "cancelled");
            } else {
                live.on_event(&init);
                live.on_event(&result);
            }
            usage::cli_finished(&mut live.observation, true);
        }
        usage::drain(&pool).await;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT concat_ws(' ', run_id, outcome, gap) FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                "failed error unsupported",
                // Only the second turn has an init. Neither result has an index.
                "completed ok unsupported",
                "completed ok ambiguous",
                "cancelled ok unsupported",
                "cancelled cancelled unsupported",
                "deferred ok unsupported",
                "deferred ok ambiguous",
            ]
        );
    }

    /// Usage of request `n` in the Claude Code 2.1.355 replays, whose mock
    /// reports n times 10 base, 20 write, 30 read and 8 output tokens.
    fn claude_model_usage(n: i64) -> Value {
        serde_json::json!({
            "inputTokens": 10 * n, "cacheCreationInputTokens": 20 * n,
            "cacheReadInputTokens": 30 * n, "outputTokens": 8 * n,
        })
    }

    /// The `result` numbered `index`, with the turn's models, the units its
    /// main loop used and the units of the whole session.
    fn claude_result(index: i64, turn: &Value, main: i64, session: i64) -> Value {
        serde_json::json!({
            "type": "result", "is_error": false, "result_index": index,
            "model_usage_since_last_result": turn,
            "usage": {
                "input_tokens": 10 * main, "cache_creation_input_tokens": 20 * main,
                "cache_read_input_tokens": 30 * main, "output_tokens": 8 * main,
            },
            "modelUsage": { "m": claude_model_usage(session) },
        })
    }

    /// Runs each turn's frames through the live input state and returns the
    /// observations as text, absent columns left out. A string is a follow-up
    /// written to the CLI.
    async fn claude_observations(turns: &[(&str, Vec<Value>)]) -> Vec<String> {
        use crate::assistant::usage;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, vec![]);
        for (run, frames) in turns {
            let scope = usage::dispatched(&pool, "s", Some(run), "chat", &connection).await;
            let mut live = ClaudeLiveInput::new(&scope);
            let prompt = std::future::ready("prompt".to_owned());
            assert!(matches!(
                live.write_initial(&mut tokio::io::sink(), prompt, &CancellationToken::new())
                    .await,
                Ok(true)
            ));
            for frame in frames {
                if let Some(text) = frame.as_str() {
                    let cancel = CancellationToken::new();
                    assert!(live
                        .write_queued(&mut tokio::io::sink(), text, &cancel)
                        .await
                        .unwrap());
                } else {
                    live.on_event(frame);
                }
            }
            usage::finish(&mut live.observation, "cancelled");
        }
        usage::drain(&pool).await;
        sqlx::query_scalar(
            "SELECT concat_ws(' ', run_id || ':', unit_id, outcome, origin, reported_model, gap,
                input || '/' || output, 'read ' || cache_read, 'write ' || cache_write,
                'output ' || partial_output)
             FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn usage_claude_turns_count_only_what_each_result_adds() {
        use serde_json::json;
        let init = json!({"type":"system", "subtype":"init", "claude_code_version":"2.1.355"});
        let other = json!({"type":"system", "subtype":"init", "claude_code_version":"1.0.0"});
        let unversioned = json!({"type":"system", "subtype":"init"});
        let answer = json!({"type":"assistant"});
        let steered = json!({"type":"user", "isReplay":true, "isSynthetic":true});
        let result = |turn: i64, main: i64, session: i64| {
            claude_result(0, &json!({"m": claude_model_usage(turn)}), main, session)
        };
        let mut failed = result(9, 9, 9);
        failed["is_error"] = json!(true);
        let mut second = result(2, 2, 3);
        second["result_index"] = json!(1);
        // Request 8 broke off mid-stream and 9 replaced it.
        let mut fallback = result(9, 17, 9);
        fallback["usage"]["output_tokens"] = json!(73);
        let rows = claude_observations(&[
            ("fresh", vec![init.clone(), result(1, 1, 1)]),
            // Requests 3 and 4 compacted the resumed session, 5 answered.
            ("compacted", vec![init.clone(), result(12, 5, 13)]),
            (
                "text steer",
                vec![
                    init.clone(),
                    answer.clone(),
                    result(1, 1, 1),
                    init.clone(),
                    answer.clone(),
                    second,
                ],
            ),
            (
                "tool steer",
                vec![
                    init.clone(),
                    answer.clone(),
                    steered,
                    answer.clone(),
                    result(3, 3, 3),
                ],
            ),
            ("failed", vec![init.clone(), failed]),
            ("fallback", vec![init.clone(), fallback]),
            ("other version", vec![other, result(1, 1, 1)]),
            ("no version", vec![unversioned, result(1, 1, 1)]),
            ("no init", vec![result(1, 1, 1)]),
            ("stopped", vec![init, answer]),
        ])
        .await;
        assert_eq!(
            rows,
            [
                "fresh: all ok reported m 60/8 read 30 write 20",
                "compacted: all ok reported m 720/96 read 360 write 240",
                "text steer: all ok reported m 60/8 read 30 write 20",
                "text steer: all ok reported m 120/16 read 60 write 40",
                "tool steer: all ok reported m 180/24 read 90 write 60",
                "failed: all error reported m 540/72 read 270 write 180",
                "fallback: all ok reported m 540/72 read 270 write 180",
                "fallback: unfinished ok requested interrupted",
                "other version: all ok reported m 60/8 read 30 write 20",
                "no version: all ok reported m 60/8 read 30 write 20",
                "no init: all ok requested unsupported",
                "stopped: all cancelled requested interrupted",
            ]
        );
    }

    #[tokio::test]
    async fn usage_claude_first_result_of_each_index_is_final() {
        use serde_json::json;
        let init = json!({"type":"system", "subtype":"init", "claude_code_version":"2.1.355"});
        let error = json!({"type":"error"});
        let next = json!("next");
        let result =
            |index: i64, n: i64| claude_result(index, &json!({"m": claude_model_usage(n)}), n, n);
        let (one, two) = (result(0, 1), result(1, 2));
        let other_model = claude_result(0, &json!({"n": claude_model_usage(2)}), 2, 2);
        let mut unnumbered = result(1, 2);
        unnumbered["result_index"] = Value::Null;
        let (mut last, mut maximum) = (result(1, 2), result(1, 2));
        last["result_index"] = json!(u64::MAX - 1);
        maximum["result_index"] = json!(u64::MAX);
        let turn = |frames: &[&Value]| frames.iter().copied().cloned().collect::<Vec<_>>();
        let rows = claude_observations(&[
            // Each run ends with a Stop, which only an open turn records.
            ("stale", turn(&[&init, &one, &init, &two, &init, &one])),
            ("repeated", turn(&[&init, &one, &one, &init, &two, &two])),
            ("same counts", turn(&[&init, &one, &init, &result(1, 1)])),
            (
                "conflicting",
                turn(&[&init, &one, &other_model, &init, &two]),
            ),
            ("follow-up", turn(&[&init, &one, &next, &one, &init, &two])),
            (
                "lost",
                turn(&[&init, &one, &init, &result(2, 2), &init, &result(3, 3)]),
            ),
            (
                "unnumbered",
                turn(&[&init, &one, &init, &unnumbered, &init, &two]),
            ),
            ("invalid", turn(&[&init, &result(-1, 2), &init, &one])),
            (
                "maximum",
                turn(&[&init, &maximum, &init, &maximum, &init, &one]),
            ),
            (
                "after last",
                turn(&[&init, &last, &init, &maximum, &init, &maximum]),
            ),
            ("no init", turn(&[&init, &one, &two])),
            (
                "no init or index",
                turn(&[&init, &one, &unnumbered, &init, &two]),
            ),
            ("error", turn(&[&init, &error, &one, &init, &two])),
            ("only error", turn(&[&init, &error])),
        ])
        .await;
        assert_eq!(
            rows,
            [
                "stale: all ok reported m 60/8 read 30 write 20",
                "stale: all ok reported m 120/16 read 60 write 40",
                "stale: all cancelled requested interrupted",
                "repeated: all ok reported m 60/8 read 30 write 20",
                "repeated: all ok reported m 120/16 read 60 write 40",
                "same counts: all ok reported m 60/8 read 30 write 20",
                "same counts: all ok reported m 60/8 read 30 write 20",
                "conflicting: all ok reported m 60/8 read 30 write 20",
                "conflicting: all ok reported m 120/16 read 60 write 40",
                "follow-up: all ok reported m 60/8 read 30 write 20",
                "follow-up: all ok reported m 120/16 read 60 write 40",
                "lost: all ok reported m 60/8 read 30 write 20",
                "lost: all ok requested ambiguous",
                "lost: all ok reported m 180/24 read 90 write 60",
                "unnumbered: all ok reported m 60/8 read 30 write 20",
                "unnumbered: all ok requested ambiguous",
                "unnumbered: all ok reported m 120/16 read 60 write 40",
                "invalid: all ok requested ambiguous",
                "invalid: all ok reported m 60/8 read 30 write 20",
                "maximum: all ok requested ambiguous",
                "maximum: all ok requested ambiguous",
                "maximum: all ok reported m 60/8 read 30 write 20",
                "after last: all ok requested ambiguous",
                "after last: all ok requested ambiguous",
                "after last: all ok requested ambiguous",
                "no init: all ok reported m 60/8 read 30 write 20",
                "no init: all ok requested unsupported",
                "no init or index: all ok reported m 60/8 read 30 write 20",
                "no init or index: all ok requested unsupported",
                "no init or index: all ok reported m 120/16 read 60 write 40",
                "error: all error reported m 60/8 read 30 write 20",
                "error: all ok reported m 120/16 read 60 write 40",
                "only error: all error requested interrupted",
            ]
        );
    }

    #[tokio::test]
    async fn usage_claude_gaps_date_from_their_first_sign_across_midnight() {
        use crate::assistant::usage;
        use serde_json::json;
        const BEFORE: i64 = 1_796_169_599_900;
        const AFTER: i64 = 1_796_169_602_000;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, vec![]);
        let init = json!({"type":"system", "subtype":"init", "claude_code_version":"2.1.355"});
        let error = json!({"type":"error"});
        let result = |index| claude_result(index, &json!({"m": claude_model_usage(1)}), 1, 1);
        for (run, last) in [
            ("error", &error),
            ("late result", &result(0)),
            ("unmatched result", &result(1)),
            ("empty result", &claude_result(0, &json!({}), 0, 0)),
        ] {
            let scope = usage::dispatched(&pool, "s", Some(run), "chat", &connection).await;
            let mut live = ClaudeLiveInput::new(&scope);
            live.ensure_observation();
            live.on_event(&init);
            usage::TEST_TIME.sync_scope(BEFORE, || live.on_event(&error));
            usage::TEST_TIME.sync_scope(AFTER, || {
                live.on_event(last);
                usage::finish(&mut live.observation, "cancelled");
            });
        }
        let long = json!("x".repeat(1 << 20));
        for (run, frames) in [
            (
                "summary",
                vec![
                    (BEFORE - 1, init),
                    (BEFORE - 1, result(0)),
                    (BEFORE, long),
                    (AFTER, result(1)),
                ],
            ),
            ("no init", vec![(BEFORE, result(0)), (AFTER, result(0))]),
        ] {
            let scope = usage::dispatched(&pool, "s", Some(run), "auto", &connection).await;
            let mut summary = scope.cli();
            for (time, frame) in frames {
                let line = frame.to_string();
                let attempt = summary.as_mut().unwrap();
                usage::TEST_TIME.sync_scope(time, || attempt.claude_line(line.as_bytes()));
            }
            usage::TEST_TIME.sync_scope(AFTER, || usage::cli_finished(&mut summary, true));
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT concat_ws(' ', run_id || ':', outcome, gap, input || '/' || output), received_ms
             FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                ("error: error interrupted".to_owned(), BEFORE),
                ("late result: error 60/8".to_owned(), AFTER),
                ("unmatched result: error ambiguous".to_owned(), BEFORE),
                ("empty result: error absent".to_owned(), BEFORE),
                ("summary: ok 60/8".to_owned(), BEFORE - 1),
                ("summary: ok ambiguous".to_owned(), BEFORE),
                ("no init: ok unsupported".to_owned(), BEFORE),
            ]
        );
    }

    #[tokio::test]
    async fn usage_claude_extra_gaps_do_not_take_the_model_of_the_counts() {
        use crate::assistant::usage;
        use serde_json::json;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let model = claude_model_usage;
        let init = json!({"type":"system", "subtype":"init", "claude_code_version":"2.1.355"});
        let one = claude_result(0, &json!({"A": model(10)}), 10, 10);
        let mixed = claude_result(0, &json!({"A": model(4), "C": model(6)}), 10, 10);
        let other = claude_result(1, &json!({"B": model(1)}), 1, 11);
        // A summary does not pass the "default" model on, so none is requested.
        for (requested, first) in [("R", &one), ("default", &one), ("R", &mixed)] {
            let mut connection = cli_connection(CLAUDE_CODE_PROVIDER_ID, vec![]);
            connection.model_id = requested.into();
            let scope = usage::dispatched(&pool, "s", None, "auto", &connection).await;
            let mut summary = scope.cli();
            for frame in [&init, first, &other] {
                let attempt = summary.as_mut().unwrap();
                attempt.claude_line(frame.to_string().as_bytes());
            }
            usage::cli_finished(&mut summary, true);
        }
        usage::drain(&pool).await;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT concat_ws(' ', origin, 'requested ' || requested_model,
                'reported ' || reported_model, gap, input || '/' || output)
             FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                "reported requested R reported A 600/80",
                "requested requested R ambiguous",
                "reported reported A 600/80",
                "unknown ambiguous",
                "mixed requested R 600/80",
                "requested requested R ambiguous",
            ]
        );
    }

    #[tokio::test]
    async fn usage_claude_results_without_usable_counts_leave_gaps() {
        use serde_json::json;
        let model = claude_model_usage;
        let mut uncached = model(11);
        uncached["cacheCreationInputTokens"] = json!(0);
        uncached["cacheReadInputTokens"] = json!(0);
        let mut no_cache_field = model(1);
        no_cache_field["cacheReadInputTokens"] = Value::Null;
        let mut negative = model(1);
        negative["outputTokens"] = json!(-8);
        let turns = [
            ("uncached", json!({"m":uncached})),
            ("mixed", json!({"m":model(1), "n":model(2), "o":model(0)})),
            ("zeroed", json!({"m":model(0)})),
            ("empty", json!({})),
            ("missing", Value::Null),
            ("partial", json!({"m":no_cache_field})),
            ("invalid", json!({"m":negative})),
        ]
        .map(|(run, turn)| {
            let init = json!({"type":"system", "subtype":"init", "claude_code_version":"2.1.355"});
            (run, vec![init, claude_result(0, &turn, 0, 20)])
        });
        assert_eq!(
            claude_observations(&turns).await,
            [
                "uncached: all ok reported m 110/88",
                "mixed: all ok mixed 180/24 read 90 write 60",
                "zeroed: all ok requested absent",
                "empty: all ok requested absent",
                "missing: all ok requested absent",
                "partial: all ok reported m partial output 8",
                "invalid: all ok requested invalid",
            ]
        );
    }

    /// Totals of `turn` in thread `t`: input, cache reads and writes, output
    /// and reasoning.
    fn codex_totals(turn: &str, [input, read, write, output, reasoning]: [i64; 5]) -> Value {
        serde_json::json!({
            "method": "thread/tokenUsage/updated",
            "params": { "threadId": "t", "turnId": turn, "tokenUsage": {
                "total": {
                    "totalTokens": 258_400, "inputTokens": input, "cachedInputTokens": read,
                    "cacheWriteInputTokens": write, "outputTokens": output,
                    "reasoningOutputTokens": reasoning,
                },
                // Never counted: it can be an estimate.
                "last": { "totalTokens": 999, "inputTokens": 999, "outputTokens": 999 },
            }},
        })
    }

    fn codex_started(turn: &str) -> Value {
        serde_json::json!({
            "method": "turn/started", "params": { "threadId": "t", "turn": { "id": turn } },
        })
    }

    fn codex_completed(status: &str) -> Value {
        serde_json::json!({
            "method": "turn/completed",
            "params": { "threadId": "t", "turn": { "id": "new", "status": status } },
        })
    }

    /// The answers to `initialize`, `config/read` and the thread request of an
    /// unconfigured Codex 0.179.0.
    fn codex_setup() -> [Value; 3] {
        [
            serde_json::json!({ "userAgent": "clai/0.179.0 (Linux; x86_64)" }),
            serde_json::json!({ "config": {
                "openai_base_url": null, "chatgpt_base_url": "https://chatgpt.com/backend-api/",
                "mcp_servers": {},
            } }),
            serde_json::json!({ "model": "m", "modelProvider": "openai" }),
        ]
    }

    /// Runs one turn's notifications as the app-server loop does, then stops
    /// it unless it ended. Returns the observations as text, absent columns
    /// left out.
    async fn codex_observations(
        [initialized, config, thread]: &[Value; 3],
        resumed: bool,
        frames: &[Value],
    ) -> Vec<String> {
        use crate::assistant::usage;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let connection = cli_connection(CODEX_PROVIDER_ID, vec![]);
        let scope = usage::dispatched(&pool, "s", None, "chat", &connection).await;
        codex_app_server::isolating_codex(initialized).unwrap();
        let mut observation = scope.codex_turn(config, thread, resumed);
        let mut turn = None;
        for (time, frame) in (1..).zip(frames) {
            usage::TEST_TIME.sync_scope(time, || {
                if let Some(attempt) = &mut observation {
                    attempt.codex_notification(frame, "t", turn);
                }
                let method = codex_app_server::notification_method(frame).unwrap();
                observe_app_server_terminal(method, frame, &mut observation);
            });
            if frame["method"] == "turn/started" {
                turn = frame["params"]["turn"]["id"].as_str();
            }
        }
        usage::TEST_TIME.sync_scope(99, || usage::finish(&mut observation, "cancelled"));
        codex_rows(&pool).await
    }

    async fn codex_rows(pool: &crate::db::DbPool) -> Vec<String> {
        crate::assistant::usage::drain(pool).await;
        sqlx::query_scalar(
            "SELECT concat_ws(' ', unit_id, outcome, origin, reported_model, gap,
                input || '/' || output, 'read ' || cache_read, 'write ' || cache_write,
                'reasoning ' || reasoning, 'at ' || received_ms)
             FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn usage_codex_unfinished_submission_is_interrupted_if_supported() {
        use crate::assistant::usage;
        use futures::FutureExt;
        use tokio::io::AsyncWriteExt;
        let mut unsupported = codex_setup();
        unsupported[2]["modelProvider"] = "proxy".into();
        for ([_, config, thread], gap) in [
            (codex_setup(), "reported m interrupted"),
            (unsupported, "unknown unsupported"),
        ] {
            let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
            sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
                .execute(&pool).await.unwrap();
            let connection = cli_connection(CODEX_PROVIDER_ID, vec![]);
            let scope = usage::dispatched(&pool, "s", None, "chat", &connection).await;
            let arm = || scope.codex_turn(&config, &thread, false);
            let send = |mut stdin: tokio::io::DuplexStream| async move {
                let written = stdin.write_all(b"request\n").await;
                written.map_err(|error| error.to_string())
            };

            // The unread pipe is full when Stop arrives.
            let (stdin, _reader) = tokio::io::duplex(4);
            let cancel = CancellationToken::new();
            let mut blocked = Box::pin(submit_cli_turn(arm, &cancel, send(stdin)));
            assert!(blocked.as_mut().now_or_never().is_none());
            cancel.cancel();
            let stopped = usage::TEST_TIME.sync_scope(1, || blocked.as_mut().now_or_never());
            assert!(matches!(stopped, Some(Err(LocalAgentRunError::Cancelled))));

            // Stop before submission records nothing.
            let (stdin, _reader) = tokio::io::duplex(64);
            assert!(submit_cli_turn(arm, &cancel, send(stdin)).await.is_err());

            let (stdin, reader) = tokio::io::duplex(4);
            drop(reader);
            let cancel = CancellationToken::new();
            let broken = submit_cli_turn(arm, &cancel, send(stdin));
            assert!(usage::TEST_TIME.scope(2, broken).await.is_err());

            assert_eq!(
                codex_rows(&pool).await,
                [
                    format!("all cancelled {gap} at 1"),
                    format!("all error {gap} at 2"),
                ]
            );
        }
    }

    #[tokio::test]
    async fn usage_codex_resumed_turn_needs_the_totals_before_it() {
        let old = || codex_totals("old", [80, 4, 0, 20, 1]);
        let start = || codex_started("new");
        let new = |totals| codex_totals("new", totals);
        let end = || codex_completed("completed");
        for (case, frames, expected) in [
            (
                "a resumed thread leaves its earlier turns out",
                vec![old(), start(), new([110, 8, 0, 30, 2]), end()],
                "all ok reported m 30/10 read 4 reasoning 1 at 3",
            ),
            (
                "the last totals before the turn are the baseline",
                vec![
                    codex_totals("old", [50, 0, 0, 10, 0]),
                    old(),
                    start(),
                    new([110, 4, 0, 30, 1]),
                    end(),
                ],
                "all ok reported m 30/10 at 4",
            ),
            (
                "a baseline of zeros is known",
                vec![
                    codex_totals("old", [0; 5]),
                    start(),
                    new([30, 0, 0, 10, 0]),
                    end(),
                ],
                "all ok reported m 30/10 at 3",
            ),
            (
                "a baseline with more cached than input",
                vec![
                    codex_totals("old", [10, 20, 0, 5, 0]),
                    start(),
                    new([40, 20, 0, 15, 0]),
                    end(),
                ],
                "all ok reported m invalid at 4",
            ),
            (
                "no baseline",
                vec![start(), new([110, 8, 0, 30, 2]), end()],
                "all ok reported m ambiguous at 3",
            ),
            (
                "a late baseline",
                vec![start(), old(), new([110, 8, 0, 30, 2]), end()],
                "all ok reported m ambiguous at 4",
            ),
            (
                "a baseline of the new turn itself",
                vec![
                    new([90, 0, 0, 22, 0]),
                    start(),
                    new([110, 8, 0, 30, 2]),
                    end(),
                ],
                "all ok reported m ambiguous at 4",
            ),
        ] {
            let rows = codex_observations(&codex_setup(), true, &frames).await;
            assert_eq!(rows, [expected], "{case}");
        }
    }

    #[tokio::test]
    async fn usage_codex_baseline_must_name_an_earlier_turn() {
        for id in [Some(""), None] {
            let mut unnamed = codex_totals(id.unwrap_or_default(), [90, 0, 0, 25, 0]);
            if id.is_none() {
                unnamed["params"].as_object_mut().unwrap().remove("turnId");
            }
            for earlier in [vec![], vec![codex_totals("old", [80, 0, 0, 20, 0])]] {
                let mut frames = earlier;
                frames.extend([
                    unnamed.clone(),
                    codex_started("new"),
                    codex_totals("new", [110, 0, 0, 32, 0]),
                    codex_completed("completed"),
                ]);
                let rows = codex_observations(&codex_setup(), true, &frames).await;
                let expected = format!("all ok reported m ambiguous at {}", frames.len());
                assert_eq!(rows, [expected], "{id:?}");
            }
        }
    }

    #[tokio::test]
    async fn usage_codex_counts_only_what_the_turn_adds_to_its_thread() {
        let old = || codex_totals("old", [80, 4, 0, 20, 1]);
        let start = || codex_started("new");
        let new = |totals| codex_totals("new", totals);
        let end = || codex_completed("completed");
        let mut other_thread = new([500, 0, 0, 500, 0]);
        other_thread["params"]["threadId"] = "other".into();
        let mut negative = new([30, 0, 0, 10, 0]);
        negative["params"]["tokenUsage"]["total"]["outputTokens"] = serde_json::json!(-1);
        for (case, resumed, frames, expected) in [
            (
                "a new thread starts from zero and repeats add nothing",
                false,
                vec![
                    start(),
                    new([10, 4, 2, 2, 1]),
                    new([25, 8, 2, 5, 2]),
                    new([25, 8, 2, 5, 2]),
                    end(),
                ],
                "all ok reported m 25/5 read 8 write 2 reasoning 2 at 3",
            ),
            (
                "totals of other turns and threads",
                true,
                vec![
                    old(),
                    start(),
                    codex_totals("old", [90, 4, 0, 25, 1]),
                    other_thread,
                    new([110, 8, 0, 30, 2]),
                    end(),
                ],
                "all ok reported m 30/10 read 4 reasoning 1 at 5",
            ),
            (
                "counting goes on after a reset",
                false,
                vec![
                    start(),
                    new([10, 0, 0, 2, 0]),
                    new([0; 5]),
                    new([7, 0, 0, 1, 0]),
                    end(),
                ],
                "all ok reported m 17/3 at 4",
            ),
            (
                "any other decrease",
                false,
                vec![
                    start(),
                    new([10, 0, 0, 2, 0]),
                    new([9, 0, 0, 3, 0]),
                    new([30, 0, 0, 9, 0]),
                    end(),
                ],
                "all ok reported m ambiguous at 5",
            ),
            (
                "more cached tokens than input",
                false,
                vec![start(), new([10, 6, 5, 2, 0]), end()],
                "all ok reported m invalid at 3",
            ),
            (
                "more reasoning than output",
                false,
                vec![start(), new([10, 0, 0, 2, 3]), end()],
                "all ok reported m invalid at 3",
            ),
            (
                "a negative count",
                false,
                vec![start(), negative, end()],
                "all ok reported m invalid at 3",
            ),
            (
                "a turn that adds nothing",
                true,
                vec![old(), start(), new([80, 4, 0, 20, 1]), end()],
                "all ok reported m absent at 4",
            ),
        ] {
            let rows = codex_observations(&codex_setup(), resumed, &frames).await;
            assert_eq!(rows, [expected], "{case}");
        }
    }

    #[tokio::test]
    async fn usage_codex_keeps_reported_counts_beside_a_gap() {
        use serde_json::json;
        let start = || codex_started("new");
        let used = || codex_totals("new", [10, 4, 0, 2, 1]);
        let counted =
            |outcome: &str| format!("all {outcome} reported m 10/2 read 4 reasoning 1 at 2");
        let compaction = |turn: &str| {
            json!({
                "method": "item/started",
                "params": { "threadId": "t", "turnId": turn, "item": { "type": "contextCompaction" } },
            })
        };
        let rerouted = json!({
            "method": "model/rerouted",
            "params": { "threadId": "t", "turnId": "new", "fromModel": "m", "toModel": "n" },
        });
        let error = json!({
            "method": "error", "params": { "threadId": "t", "turnId": "new", "willRetry": false },
        });
        for (frames, expected) in [
            (
                vec![start(), used()],
                vec![
                    counted("cancelled"),
                    "unfinished cancelled unknown interrupted at 99".into(),
                ],
            ),
            (
                vec![start(), used(), codex_completed("failed")],
                vec![
                    counted("error"),
                    "unfinished error unknown interrupted at 3".into(),
                ],
            ),
            (
                vec![start(), used(), error],
                vec![
                    counted("error"),
                    "unfinished error unknown interrupted at 3".into(),
                ],
            ),
            (
                vec![start(), codex_completed("interrupted")],
                vec!["all cancelled reported m interrupted at 2".into()],
            ),
            (
                vec![
                    start(),
                    used(),
                    compaction("new"),
                    codex_completed("completed"),
                ],
                vec![counted("ok"), "unfinished ok unknown absent at 3".into()],
            ),
            (
                vec![
                    start(),
                    used(),
                    compaction("old"),
                    codex_completed("completed"),
                ],
                vec![counted("ok")],
            ),
            (
                vec![start(), used(), rerouted, codex_completed("completed")],
                vec!["all ok mixed 10/2 read 4 reasoning 1 at 2".into()],
            ),
        ] {
            let rows = codex_observations(&codex_setup(), false, &frames).await;
            assert_eq!(rows, expected);
        }
    }

    #[tokio::test]
    async fn usage_codex_counts_only_supported_setups() {
        use serde_json::json;
        let frames = [
            codex_started("new"),
            codex_totals("new", [30, 0, 0, 10, 0]),
            codex_completed("completed"),
        ];
        let counted = "all ok reported m 30/10 at 2";
        let unsupported = "all ok unknown unsupported at 3";
        for (answer, pointer, value, expected) in [
            (0, "/userAgent", json!("clai/0.200.1 (Linux)"), counted),
            (
                1,
                "/config",
                json!({ "openai_base_url": "https://proxy.test/v1" }),
                unsupported,
            ),
            (
                1,
                "/config",
                json!({ "chatgpt_base_url": "https://proxy.test" }),
                unsupported,
            ),
            // Only the exact default is no override.
            (
                1,
                "/config",
                json!({ "chatgpt_base_url": "https://chatgpt.com/backend-api/v2" }),
                unsupported,
            ),
            (1, "/config", json!({ "chatgpt_base_url": "" }), unsupported),
            (1, "/config", json!({ "openai_base_url": "" }), counted),
            (1, "/config", json!({}), counted),
            (2, "/modelProvider", json!("proxy"), unsupported),
            (2, "/modelProvider", Value::Null, unsupported),
        ] {
            let mut setup = codex_setup();
            *setup[answer].pointer_mut(pointer).unwrap() = value.clone();
            let rows = codex_observations(&setup, false, &frames).await;
            assert_eq!(rows, [expected], "{pointer} {value}");
        }
    }

    #[test]
    fn mixed_lines_deferred_to_new_turns_each_get_a_reply() {
        for [first, second] in [["human", "task"], ["task", "human"]] {
            let mut steps = vec![
                init(),
                echo(&["prompt"]),
                says("original"),
                Step::Send(first),
                Step::Send(second),
                success(),
            ];
            for input in [first, second] {
                steps.push(init());
                if input == "human" {
                    steps.push(echo(&[input]));
                }
                steps.extend([says(input), success()]);
            }
            let (rows, queued) = replay_stream(steps);
            assert_eq!(
                rows,
                [
                    "A:original".into(),
                    format!("U:{first}"),
                    format!("U:{second}"),
                    format!("A:{first}"),
                    format!("A:{second}")
                ]
            );
            assert!(queued.is_empty());
        }
    }

    #[test]
    fn queued_turn_replays_cannot_claim_a_later_send() {
        let mut live = ClaudeLiveInput::default();
        let event = |step| match step {
            Step::Cli(value) => value,
            Step::Send(_) => unreachable!(),
        };
        live.on_event(&event(init()));
        live.on_event(&event(says("first answer")));
        live.delivered(true);
        assert!(live.on_event(&event(success())).may_close);
        assert!(live.on_event(&event(init())).rotate);
        live.wake();
        assert!(!live.take_wake(false));
        for original in ["first", "second"] {
            assert!(!live.on_event(&event(echo(&[original]))).rotate);
            assert!(!live.take_wake(false));
        }
        live.on_event(
            &serde_json::json!({"type":"stream_event", "event":{"type":"message_start"}}),
        );
        assert!(live.take_wake(false));
        live.delivered(true);
        assert!(live.on_event(&event(echo(&["later"]))).rotate);
    }

    #[test]
    fn live_input_args_request_the_echo() {
        assert!(CLAUDE_LIVE_INPUT_ARGS.contains(&"--replay-user-messages"));
        assert!(CLAUDE_LIVE_INPUT_ARGS
            .windows(2)
            .any(|pair| pair == ["--input-format", "stream-json"]));
    }

    /// A wake while a tool runs is written at once: Claude Code reads it
    /// when the call finishes, while a write after the `tool_result` would
    /// miss that boundary.
    #[test]
    fn a_wake_during_a_tool_call_is_written_at_once() {
        let mut live = ClaudeLiveInput::default();
        for step in [init(), echo(&["prompt"]), tool_use()] {
            let Step::Cli(value) = step else {
                unreachable!()
            };
            live.on_event(&value);
        }
        live.wake();
        assert!(live.take_wake(false), "must not wait for the tool_result");
        assert!(!live.take_wake(false), "one wake, one delivery");
    }

    #[test]
    fn wake_during_ask_is_delivered_once_after_tool_result() {
        let mut live = ClaudeLiveInput::default();
        let Step::Cli(prompt_echo) = echo(&["prompt"]) else {
            unreachable!()
        };
        live.on_event(&prompt_echo);
        let Step::Cli(ask) = tool_use() else {
            unreachable!()
        };
        live.on_event(&ask);
        live.wake();

        let mut deliveries = 0;
        // The outstanding ask blocks the write without consuming the wake.
        for _ in 0..2 {
            if live.take_wake(true) {
                deliveries += 1;
            }
        }
        assert_eq!(deliveries, 0);

        // Answering the ask clears its guard but sends no new wake. The
        // tool result gives the stream loop another chance to deliver.
        let Step::Cli(result) = tool_result() else {
            unreachable!()
        };
        live.on_event(&result);
        if live.take_wake(false) {
            deliveries += 1;
            live.delivered(true);
        }
        assert!(!live.take_wake(false));
        assert_eq!(deliveries, 1);
        let Step::Cli(reply_echo) = echo(&["queued input"]) else {
            unreachable!()
        };
        assert!(live.on_event(&reply_echo).rotate);
    }

    /// Recorded (trace TR, no interrupt): a line written during a Bash call
    /// is taken into the running turn after the `tool_result` — no new
    /// `init`, one `result` for everything — and its reply gets a new row.
    #[test]
    fn input_taken_in_at_a_tool_boundary_gets_its_own_row() {
        let (rows, queued) = replay_stream(vec![
            init(),
            echo(&["prompt"]),
            says("running tool"),
            tool_use(),
            Step::Send("also KIWI"),
            tool_result(),
            echo(&["also KIWI"]),
            says("FINISHED KIWI"),
            success(),
        ]);
        assert_eq!(rows, ["A:running tool", "U:also KIWI", "A:FINISHED KIWI"]);
        assert!(queued.is_empty());
    }

    /// A line sent during the final text is still queued in the CLI when
    /// the turn's `result` arrives. Stdin closes there, the CLI starts a new
    /// turn for the line anyway, and its init splits the reply off.
    #[test]
    fn input_unconsumed_at_result_is_answered_after_the_close() {
        let (rows, queued) = replay_stream(vec![
            init(),
            echo(&["prompt"]),
            says("final text"),
            Step::Send("late"),
            success(),
            init(),
            echo(&["late"]),
            says("answer"),
            success(),
        ]);
        assert_eq!(rows, ["A:final text", "U:late", "A:answer"]);
        assert!(queued.is_empty());
    }

    /// Two lines written before the CLI reads them echo back as ONE message
    /// (echo shape recorded in trace B2R), and one reply answers both.
    #[test]
    fn queued_lines_merge_into_one_echo_and_one_reply() {
        let (rows, queued) = replay_stream(vec![
            init(),
            echo(&["prompt"]),
            says("working"),
            tool_use(),
            Step::Send("APPLE"),
            Step::Send("BANANA"),
            tool_result(),
            echo(&["APPLE", "BANANA"]),
            says("APPLE BANANA"),
            success(),
        ]);
        assert_eq!(rows, ["A:working", "U:APPLE", "U:BANANA", "A:APPLE BANANA"]);
        assert!(queued.is_empty());
    }

    /// A second message while the first one's reply runs a tool is
    /// delivered live, and each reply gets its own row.
    #[test]
    fn input_during_an_injected_reply_gets_its_own_row() {
        let (rows, queued) = replay_stream(vec![
            init(),
            echo(&["prompt"]),
            says("one"),
            tool_use(),
            Step::Send("first"),
            tool_result(),
            echo(&["first"]),
            says("reply 1"),
            tool_use(),
            Step::Send("second"),
            tool_result(),
            echo(&["second"]),
            says("reply 2"),
            success(),
        ]);
        assert_eq!(
            rows,
            ["A:one", "U:first", "A:reply 1", "U:second", "A:reply 2"]
        );
        assert!(queued.is_empty());
    }

    /// A queued synthetic turn starts with init and has no replay.
    #[test]
    fn a_queued_turn_without_replay_gets_its_own_reply() {
        let (rows, _) = replay_stream(vec![
            init(),
            echo(&["prompt"]),
            says("one"),
            Step::Send("first"),
            success(),
            init(),
            says(" reply"),
            success(),
        ]);
        assert_eq!(rows, ["A:one", "U:first", "A: reply"]);
    }

    /// The prompt's replay cannot claim the boundary of an early send.
    #[test]
    fn delivery_waits_for_the_turn_to_start_answering() {
        let (rows, queued) = replay_stream(vec![
            init(),
            Step::Send("early"),
            echo(&["prompt"]),
            says("one"),
            success(),
            init(),
            echo(&["early"]),
            says("reply"),
            success(),
        ]);
        assert_eq!(rows, ["A:one", "U:early", "A:reply"]);
        assert!(queued.is_empty());
    }

    #[test]
    fn plain_prompt_closes_at_its_result() {
        let (rows, _) = replay_stream(vec![init(), echo(&["prompt"]), says("hi"), success()]);
        assert_eq!(rows, ["A:hi"]);
    }

    // -----------------------------------------------------------------
    // Mid-run payload assembly
    // -----------------------------------------------------------------

    #[test]
    fn initial_claude_frame_requires_exclusively_automated_input() {
        let task = completed_review();
        let mut human = test_message("human", MessageRole::User, vec![text_part("hi")]);
        human.order_key = 2;
        let automated = std::slice::from_ref(&task);
        assert!(claude_prompt_is_synthetic(None, automated, None));
        let mixed = [task.clone(), human];
        assert!(!claude_prompt_is_synthetic(None, &mixed, None));
        assert!(!claude_prompt_is_synthetic(None, &[], None));
        let trigger = ProviderInputMessage {
            role: MessageRole::User,
            content: vec![text_part("trigger")],
        };
        assert!(!claude_prompt_is_synthetic(Some(&trigger), automated, None));
        let history = RunConversation::from_history(&mixed, None);
        assert!(claude_prompt_is_synthetic(
            None,
            automated,
            Some((&history, 2))
        ));
        assert!(!claude_prompt_is_synthetic(
            None,
            automated,
            Some((&history, 3))
        ));
    }

    #[test]
    fn midrun_lines_mark_only_automated_messages_as_synthetic() {
        let image = (String::from("image/png"), String::from("QUJD"));
        let task = completed_review();
        let human = test_message(
            "human",
            MessageRole::User,
            vec![text_part("[Automated event: quoted]")],
        );
        let mut sender = test_message("agent", MessageRole::User, vec![text_part("Ready")]);
        sender.origin = MessageOrigin::Agent {
            agent: reviewer(),
            session_id: None,
            run_id: None,
            reply_address: None,
        };
        let payload = [
            midrun_user_line(&task, &[]),
            midrun_user_line(&human, &[]),
            midrun_user_line(&sender, &[image]),
        ]
        .concat();
        let lines: Vec<Value> = payload
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "one line per message: {payload}");
        for index in [0, 2] {
            assert_eq!(lines[index]["isSynthetic"], true);
        }
        assert_eq!(
            lines[0]["message"]["content"][0]["text"],
            message_text(&task)
        );
        assert_eq!(lines[2]["message"]["content"][1]["source"]["data"], "QUJD");
        assert_eq!(
            lines[1],
            serde_json::json!({
                "type":"user", "message":{"role":"user", "content":[
                    {"type":"text", "text":"[Automated event: quoted]"}, {"type":"text", "text":"\n\n"}
                ]}
            })
        );
        for line in &lines {
            assert_eq!(line["type"], "user", "no control_request: {line}");
            assert!(line.get("priority").is_none(), "default priority: {line}");
        }
    }

    #[test]
    fn empty_messages_write_nothing_unless_they_have_images() {
        let blank = test_message("blank", MessageRole::User, vec![text_part(" \n")]);
        assert!(midrun_user_line(&blank, &[]).is_empty());
        let image = (String::from("image/png"), String::from("QUJD"));
        assert!(!midrun_user_line(&blank, &[image]).is_empty());
    }

    fn window() -> std::time::Duration {
        ASSISTANT_UPDATE_EMIT_THROTTLE
    }

    #[test]
    fn update_throttle_emits_first_offer_immediately() {
        let mut throttle = UpdateThrottle::default();
        let t0 = std::time::Instant::now();
        assert_eq!(throttle.offer(t0, 1), Some(1));
        assert_eq!(throttle.due(), None, "nothing held after an immediate emit");
    }

    #[test]
    fn update_throttle_holds_offer_inside_window_until_due() {
        let mut throttle = UpdateThrottle::default();
        let t0 = std::time::Instant::now();
        throttle.offer(t0, 1);
        let ms = std::time::Duration::from_millis;

        assert_eq!(throttle.offer(t0 + ms(5), 2), None);
        assert_eq!(throttle.offer(t0 + ms(40), 3), None);
        assert_eq!(throttle.due(), Some(t0 + window()));
        assert_eq!(
            throttle.take_due(t0 + window() - ms(1)),
            None,
            "not due yet"
        );

        assert_eq!(
            throttle.take_due(t0 + window()),
            Some(3),
            "latest held update"
        );
        assert_eq!(throttle.due(), None);
        assert_eq!(throttle.take_due(t0 + window() * 2), None, "emitted once");
    }

    #[test]
    fn update_throttle_trailing_emit_restarts_the_window() {
        let mut throttle = UpdateThrottle::default();
        let t0 = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        throttle.offer(t0, 1);
        throttle.offer(t0 + ms(10), 2);
        let t1 = t0 + window() + ms(30);
        assert_eq!(throttle.take_due(t1), Some(2));

        assert_eq!(throttle.offer(t1 + ms(10), 3), None);
        assert_eq!(throttle.due(), Some(t1 + window()));
        assert_eq!(throttle.offer(t1 + window(), 4), Some(4), "window elapsed");
        assert_eq!(
            throttle.due(),
            None,
            "an immediate emit supersedes the held one"
        );
    }

    #[test]
    fn update_throttle_take_pending_ignores_window() {
        let mut throttle = UpdateThrottle::default();
        let t0 = std::time::Instant::now();
        assert_eq!(throttle.take_pending(), None);
        throttle.offer(t0, 1);
        throttle.offer(t0, 2);
        assert_eq!(throttle.take_pending(), Some(2));
        assert_eq!(throttle.due(), None);
    }

    /// A held update must reach the UI before a delta for the same message:
    /// emitted after it, the update would wipe the streamed text.
    #[test]
    fn delta_events_emit_held_update_before_delta() {
        let mut throttle = UpdateThrottle::default();
        let t0 = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let snapshot = |text: &str| {
            test_message(
                "m1",
                MessageRole::Assistant,
                vec![ContentPart::Text {
                    text: text.to_string(),
                }],
            )
        };
        assert!(throttle.offer(t0, snapshot("a")).is_some());
        assert!(throttle.offer(t0 + ms(5), snapshot("ab")).is_none());

        let events: Vec<_> = delta_events(&mut throttle, t0 + ms(10), "m1", "c").collect();
        assert!(matches!(
            events.as_slice(),
            [
                AssistantUiEvent::AssistantMessageUpdated { message },
                AssistantUiEvent::AssistantDelta { message_id, text },
            ] if serde_json::to_value(&message.content).ok() == serde_json::to_value(snapshot("ab").content).ok() && message_id == "m1" && text == "c"
        ));
        assert_eq!(throttle.due(), None, "nothing left to emit after the delta");

        let events: Vec<_> = delta_events(&mut throttle, t0 + ms(15), "m1", "d").collect();
        assert!(matches!(
            events.as_slice(),
            [AssistantUiEvent::AssistantDelta { .. }]
        ));
    }

    /// Parallel tool calls persisted a few ms apart: the UI must end up with
    /// both, without waiting for another stream event.
    #[test]
    fn update_throttle_last_emit_carries_both_parallel_tool_calls() {
        let mut throttle = UpdateThrottle::default();
        let t0 = std::time::Instant::now();
        let mut emitted = Vec::new();
        emitted.extend(throttle.offer(t0, vec!["tool_a"]));
        emitted.extend(throttle.offer(
            t0 + std::time::Duration::from_millis(3),
            vec!["tool_a", "tool_b"],
        ));
        let due = throttle
            .due()
            .expect("second tool call is held, not dropped");
        emitted.extend(throttle.take_due(due));
        assert_eq!(emitted.last(), Some(&vec!["tool_a", "tool_b"]));
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_until_due_fires_at_deadline_and_never_without_one() {
        let deadline = std::time::Instant::now() + window();
        tokio::time::timeout(window() * 2, sleep_until_due(Some(deadline)))
            .await
            .expect("fires by its deadline");
        let never = tokio::time::timeout(window() * 50, sleep_until_due(None)).await;
        assert!(never.is_err(), "no deadline never fires");
    }
    #[tokio::test]
    async fn scheduled_and_manual_cli_markers_precede_their_reply() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        for trigger_name in ["scheduled", "manual"] {
            let session = repository::create_session(&pool, SessionContext::default())
                .await
                .unwrap();
            let trigger_kind = if trigger_name == "scheduled" {
                crate::assistant::types::RunTrigger::Scheduled
            } else {
                crate::assistant::types::RunTrigger::ManualAutomation
            };
            let run = repository::create_run(
                &pool,
                repository::CreateRunParams {
                    session_id: session.id.clone(),
                    status: RunStatus::Running,
                    trigger: trigger_kind,
                    connection_id: "connection".into(),
                    protocol_id: "codex".into(),
                    model_id: "model".into(),
                    error: None,
                },
            )
            .await
            .unwrap();
            let (mut conversation, run_input, _) =
                prepare_cli_input(&pool, &session, &run.id, true)
                    .await
                    .unwrap();
            assert!(run_input.is_empty());
            let trigger = ProviderInputMessage {
                role: MessageRole::User,
                content: vec![ContentPart::Text {
                    text: format!("{trigger_name} run"),
                }],
            };
            let marker = persist_cli_trigger_marker(
                &pool,
                &session,
                &run.id,
                &trigger,
                "cli",
                &mut conversation,
            )
            .await
            .unwrap();
            let reply_key = snapshot_cli_pending_for_reply(&pool, &session.id, &mut conversation)
                .await
                .unwrap();
            assert!(marker.order_key < reply_key, "{trigger_name}");
        }
    }

    #[tokio::test]
    async fn fresh_cli_prompt_includes_input_queued_after_initial_snapshot() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "original".into(), None)
            .await
            .unwrap();
        let (mut conversation, _, _) = prepare_cli_input(&pool, &session, "run", false)
            .await
            .unwrap();
        let queued = repository::create_user_message(
            &pool,
            session.id.clone(),
            "arrived during preparation".into(),
            Some("connection"),
        )
        .await
        .unwrap();
        let reply_key = snapshot_cli_pending_for_reply(&pool, &session.id, &mut conversation)
            .await
            .unwrap();
        let prompt = with_fresh_cli_session_context_prompt_before(
            &conversation,
            "original".into(),
            reply_key,
        );
        assert!(prompt.contains("arrived during preparation"), "{prompt}");
        assert!(queued.order_key < reply_key);

        let later = repository::create_user_message(
            &pool,
            session.id.clone(),
            "arrived after reply boundary".into(),
            Some("connection"),
        )
        .await
        .unwrap();
        conversation.upsert(later.clone());
        let retry_prompt = with_fresh_cli_session_context_prompt_before(
            &conversation,
            "original".into(),
            reply_key,
        );
        assert!(!retry_prompt.contains("arrived after reply boundary"));
        assert!(later.order_key > reply_key);
    }

    #[tokio::test]
    async fn queued_during_cli_compaction_precedes_reply() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        let first = repository::create_user_message(
            &pool,
            session.id.clone(),
            "original input".into(),
            None,
        )
        .await
        .unwrap();
        let (mut conversation, run_input, summary_key) =
            prepare_cli_input(&pool, &session, "run", false)
                .await
                .unwrap();
        assert_eq!(
            run_input.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec![first.id.as_str()]
        );

        // Hold compaction before its summary write while another send completes.
        let (resume, wait_for_send) = tokio::sync::oneshot::channel::<()>();
        let pool_for_send = pool.clone();
        let session_id = session.id.clone();
        let sender = tokio::spawn(async move {
            wait_for_send.await.unwrap();
            repository::create_user_message(
                &pool_for_send,
                session_id,
                "queued during compaction".into(),
                Some("connection"),
            )
            .await
            .unwrap()
        });
        resume.send(()).unwrap();
        let queued = sender.await.unwrap();

        let summary = conversation
            .create_message_at(
                &pool,
                CreateMessageParams {
                    session_id: session.id.clone(),
                    role: MessageRole::System,
                    content: vec![ContentPart::Text {
                        text: "summary".into(),
                    }],
                    provider_metadata: Some(serde_json::json!({"source": "clai-compaction"})),
                    run_id: None,
                },
                repository::now_ms(),
                summary_key,
            )
            .await
            .unwrap();
        let reply_key = snapshot_cli_pending_for_reply(&pool, &session.id, &mut conversation)
            .await
            .unwrap();
        let reply = conversation
            .create_message_at(
                &pool,
                CreateMessageParams {
                    session_id: session.id.clone(),
                    role: MessageRole::Assistant,
                    content: vec![ContentPart::Text {
                        text: "reply".into(),
                    }],
                    provider_metadata: None,
                    run_id: None,
                },
                repository::now_ms(),
                reply_key,
            )
            .await
            .unwrap();
        assert!(summary_key < queued.order_key);
        assert!(queued.order_key < reply_key);
        assert_eq!(
            run_input.len(),
            1,
            "the queued send was absent from this turn's input"
        );
        let history = repository::list_messages(&pool, &session.id).await.unwrap();
        assert_eq!(
            history.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec![
                first.id.as_str(),
                summary.id.as_str(),
                queued.id.as_str(),
                reply.id.as_str()
            ]
        );
    }

    async fn running_run(pool: &crate::db::DbPool, session_id: &str) -> String {
        repository::create_run(
            pool,
            repository::CreateRunParams {
                session_id: session_id.to_string(),
                status: RunStatus::Running,
                trigger: crate::assistant::types::RunTrigger::UserMessage,
                connection_id: "connection".into(),
                protocol_id: "codex".into(),
                model_id: "model".into(),
                error: None,
            },
        )
        .await
        .unwrap()
        .id
    }

    async fn claim_for_run(pool: &crate::db::DbPool, session_id: &str, run_id: &str) {
        let mut tx = pool.begin().await.unwrap();
        signals::claim_batch(&mut tx, session_id, run_id, "connection")
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    fn message_ids(messages: &[AssistantMessage]) -> Vec<&str> {
        messages.iter().map(|message| message.id.as_str()).collect()
    }

    /// Writes a compaction of `from..=to` and its summary message, not yet
    /// completed, the way `compaction_service` commits one.
    async fn stage_test_compaction(
        pool: &crate::db::DbPool,
        session_id: &str,
        from: &AssistantMessage,
        to: &AssistantMessage,
        text: &str,
    ) -> (String, AssistantMessage) {
        let compaction = repository::create_compaction(
            pool,
            repository::CreateCompactionParams {
                session_id: session_id.to_string(),
                trigger: CompactionTrigger::Manual,
                strategy: crate::assistant::types::CompactionStrategy::LocalSummary,
                source_from_message_id: Some(from.id.clone()),
                source_to_message_id: Some(to.id.clone()),
                created_run_id: None,
                protocol_id: "codex".into(),
                model_id: "model".into(),
                input_message_count: 2,
            },
        )
        .await
        .unwrap();
        let summary = repository::create_message(
            pool,
            CreateMessageParams {
                session_id: session_id.to_string(),
                role: MessageRole::System,
                content: vec![ContentPart::Text { text: text.into() }],
                provider_metadata: Some(serde_json::json!({
                    "source": crate::assistant::conversation::COMPACTION_METADATA_SOURCE,
                    "compactionId": compaction.id,
                })),
                run_id: None,
            },
        )
        .await
        .unwrap();
        (compaction.id, summary)
    }

    async fn commit_test_compaction(
        pool: &crate::db::DbPool,
        session_id: &str,
        from: &AssistantMessage,
        to: &AssistantMessage,
        text: &str,
    ) {
        let (compaction_id, summary) =
            stage_test_compaction(pool, session_id, from, to, text).await;
        repository::complete_compaction(pool, &compaction_id, &summary.id)
            .await
            .unwrap();
    }

    fn after_lock_released<'a>(
        hook: impl std::future::Future<Output = ()> + Send + 'a,
    ) -> CliInputHooks<'a> {
        CliInputHooks {
            connections_taken: None,
            lock_released: Some(Box::pin(hook)),
            loading: None,
        }
    }

    /// Everything a CLI run reads at its start, comparable across loads.
    fn cli_input_view(
        conversation: &RunConversation,
        run_input: &[AssistantMessage],
    ) -> serde_json::Value {
        serde_json::json!({
            "messages": conversation.messages(),
            "pending": conversation.pending_ids(),
            "runInput": run_input,
        })
    }

    /// [`cli_input_view`] of the committed state, read through the pool.
    async fn committed_cli_input(
        pool: &crate::db::DbPool,
        session: &AssistantSession,
        run_id: &str,
    ) -> serde_json::Value {
        let conversation = compaction_service::load_with_pending(pool, &session.id)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let run_input = run_input_messages(&mut conn, session, run_id, false, &conversation)
            .await
            .unwrap();
        cli_input_view(&conversation, &run_input)
    }

    /// A session whose running run has `delivered` claimed, with `pending`
    /// and `queued` still waiting.
    async fn session_with_queued_input(
        pool: &crate::db::DbPool,
    ) -> (AssistantSession, String, [AssistantMessage; 3]) {
        let session = repository::create_session(pool, SessionContext::default())
            .await
            .unwrap();
        let run_id = running_run(pool, &session.id).await;
        let user_message = |text: &str, connection: &'static str| {
            repository::create_user_message(pool, session.id.clone(), text.into(), Some(connection))
        };
        let delivered = user_message("delivered", "connection").await.unwrap();
        claim_for_run(pool, &session.id, &run_id).await;
        let pending = user_message("pending", "other-connection").await.unwrap();
        let queued = user_message("queued", "other-connection").await.unwrap();
        (session, run_id, [delivered, pending, queued])
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_input_load_does_not_hold_the_write_lock() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "prompt".into(), None)
            .await
            .unwrap();
        let mut other_runs = Vec::new();
        for _ in 0..2 {
            let other = repository::create_session(&pool, SessionContext::default())
                .await
                .unwrap();
            other_runs.push(running_run(&pool, &other.id).await);
        }
        let [after_reservation, during_load] = <[String; 2]>::try_from(other_runs).unwrap();
        let complete =
            |run_id| repository::complete_run(&pool, run_id, RunStatus::Completed, None, None);

        let (mut completed_after_reservation, mut completed_during_load) = (None, None);
        let hooks = CliInputHooks {
            connections_taken: None,
            lock_released: Some(Box::pin(async {
                completed_after_reservation = Some(complete(&after_reservation).await);
            })),
            loading: Some(Box::pin(async {
                completed_during_load = Some(complete(&during_load).await);
            })),
        };
        let (conversation, _, _) = prepare_cli_input_with(&pool, &session, "run", false, hooks)
            .await
            .unwrap();
        // Holding the write lock at either point makes `complete_run` fail
        // with `database is locked` once `busy_timeout` runs out.
        for completed in [completed_after_reservation, completed_during_load] {
            assert_eq!(completed.unwrap().unwrap().status, RunStatus::Completed);
        }
        assert_eq!(conversation.messages().len(), 1);
    }

    #[tokio::test]
    async fn cli_input_is_the_state_at_the_reservation() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let (session, run_id, [delivered, pending, queued]) =
            session_with_queued_input(&pool).await;
        let at_reservation = committed_cli_input(&pool, &session, &run_id).await;

        let (conversation, run_input, _) = prepare_cli_input_with(
            &pool,
            &session,
            &run_id,
            false,
            after_lock_released(async {
                for (connection, text) in [(None, "history"), (Some("connection"), "new input")] {
                    repository::create_user_message(
                        &pool,
                        session.id.clone(),
                        text.into(),
                        connection,
                    )
                    .await
                    .unwrap();
                }
                for (message, text) in [
                    (&delivered, "delivered, edited"),
                    (&pending, "pending, edited"),
                ] {
                    repository::update_message_content(
                        &pool,
                        &message.id,
                        &[ContentPart::Text { text: text.into() }],
                    )
                    .await
                    .unwrap();
                }
                repository::delete_message(&pool, &queued.id).await.unwrap();
            }),
        )
        .await
        .unwrap();

        assert_eq!(cli_input_view(&conversation, &run_input), at_reservation);
        assert_ne!(
            committed_cli_input(&pool, &session, &run_id).await,
            at_reservation
        );
        assert_eq!(
            message_ids(conversation.messages()),
            [
                delivered.id.as_str(),
                pending.id.as_str(),
                queued.id.as_str()
            ]
        );
        assert_eq!(
            crate::assistant::conversation::content_text(&run_input[0].content),
            "delivered"
        );
    }

    #[tokio::test]
    async fn cli_request_sends_the_input_pending_at_the_reply_boundary() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let (session, run_id, [_, pending, queued]) = session_with_queued_input(&pool).await;
        let mut added = None;
        let (mut conversation, _, _) = prepare_cli_input_with(
            &pool,
            &session,
            &run_id,
            false,
            after_lock_released(async {
                repository::update_message_content(
                    &pool,
                    &pending.id,
                    &[ContentPart::Text {
                        text: "pending, edited".into(),
                    }],
                )
                .await
                .unwrap();
                repository::delete_message(&pool, &queued.id).await.unwrap();
                added = Some(
                    repository::create_user_message(
                        &pool,
                        session.id.clone(),
                        "added".into(),
                        Some("other-connection"),
                    )
                    .await
                    .unwrap(),
                );
            }),
        )
        .await
        .unwrap();
        let added = added.unwrap();
        assert_eq!(
            conversation.pending_ids(),
            [pending.id.clone(), queued.id.clone()]
        );

        let reply_key = snapshot_cli_pending_for_reply(&pool, &session.id, &mut conversation)
            .await
            .unwrap();
        let open = signals::list_open_content(&pool, &session.id)
            .await
            .unwrap();
        let open_ids: Vec<&str> = open
            .iter()
            .map(|queued| queued.message.id.as_str())
            .collect();
        assert_eq!(open_ids, [pending.id.as_str(), added.id.as_str()]);
        assert_eq!(conversation.pending_ids(), open_ids);
        let sent = conversation
            .messages()
            .iter()
            .find(|message| message.id == pending.id)
            .unwrap();
        assert_eq!(
            crate::assistant::conversation::content_text(&sent.content),
            "pending, edited"
        );
        assert!(added.order_key < reply_key);
    }

    #[tokio::test]
    async fn concurrent_cli_input_loads_do_not_exhaust_the_pool() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "prompt".into(), None)
            .await
            .unwrap();
        // More loads than pool connections, each needing two at once.
        let loads = (0..8).map(|_| {
            let pool = pool.clone();
            let session = session.clone();
            tokio::spawn(async move {
                prepare_cli_input(&pool, &session, "run", false)
                    .await
                    .map(|_| ())
            })
        });
        // Below the pool's acquire timeout, which would end a deadlock.
        let results = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            futures::future::join_all(loads),
        )
        .await
        .expect("CLI input loads waited on each other for pool connections");
        for result in results {
            result.unwrap().unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn held_cli_input_loads_leave_connections_for_the_app() {
        use crate::db::test_support::workspace_pool;
        use std::time::Duration;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "prompt".into(), None)
            .await
            .unwrap();
        let other = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        let other_run = running_run(&pool, &other.id).await;
        // Below the pool's 30 s acquire timeout.
        let promptly = Duration::from_secs(10);

        let (arrived_tx, mut arrived) = tokio::sync::mpsc::unbounded_channel();
        let mut releases = Vec::new();
        let mut loads = Vec::new();
        for index in 0..crate::db::LONG_READS + 2 {
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            releases.push(Some(release));
            let (pool, session, arrived_tx) = (pool.clone(), session.clone(), arrived_tx.clone());
            loads.push(tokio::spawn(async move {
                let hooks = CliInputHooks {
                    connections_taken: None,
                    lock_released: None,
                    loading: Some(Box::pin(async move {
                        arrived_tx.send(index).unwrap();
                        let _ = released.await;
                    })),
                };
                prepare_cli_input_with(&pool, &session, "run", false, hooks)
                    .await
                    .map(|_| ())
            }));
        }
        async fn next_arrival(arrived: &mut tokio::sync::mpsc::UnboundedReceiver<usize>) -> usize {
            tokio::time::timeout(Duration::from_secs(10), arrived.recv())
                .await
                .expect("no load reached its pause point")
                .unwrap()
        }
        let mut held = Vec::new();
        for _ in 0..crate::db::LONG_READS {
            held.push(next_arrival(&mut arrived).await);
        }

        // A reader and a writer at once: the waiting loads hold no connection.
        let mut reader = tokio::time::timeout(promptly, pool.acquire())
            .await
            .expect("no connection left for a reader")
            .unwrap();
        let completed = tokio::time::timeout(
            promptly,
            repository::complete_run(&pool, &other_run, RunStatus::Completed, None, None),
        )
        .await
        .expect("no connection left for a writer")
        .unwrap();
        assert_eq!(completed.status, RunStatus::Completed);
        repository::list_messages_on(&mut *reader, &session.id)
            .await
            .unwrap();
        drop(reader);
        assert!(arrived.try_recv().is_err(), "a load beyond the limit began");

        // Dropping a held load mid-read, or letting one finish, lets a
        // waiting load begin.
        loads[held[0]].abort();
        held.push(next_arrival(&mut arrived).await);
        releases[held[1]].take().unwrap().send(()).unwrap();
        held.push(next_arrival(&mut arrived).await);

        releases.clear();
        for (index, load) in loads.into_iter().enumerate() {
            if index != held[0] {
                tokio::time::timeout(promptly, load)
                    .await
                    .expect("a load did not finish")
                    .unwrap()
                    .unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cli_input_loads_behind_a_writer_leave_a_connection_free() {
        use crate::db::test_support::workspace_pool;
        use std::time::Duration;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "prompt".into(), None)
            .await
            .unwrap();
        // No load can reserve its key while another writer holds the lock.
        let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();

        let started = Arc::new(tokio::sync::Barrier::new(crate::db::LONG_READS));
        let (taken_tx, mut taken) = tokio::sync::mpsc::unbounded_channel();
        let loads: Vec<_> = (0..crate::db::LONG_READS)
            .map(|_| {
                let (pool, session) = (pool.clone(), session.clone());
                let (started, taken_tx) = (started.clone(), taken_tx.clone());
                tokio::spawn(async move {
                    started.wait().await;
                    let hooks = CliInputHooks {
                        lock_released: None,
                        loading: None,
                        connections_taken: Some(Box::pin(async move {
                            let _ = taken_tx.send(());
                        })),
                    };
                    prepare_cli_input_with(&pool, &session, "run", false, hooks).await
                })
            })
            .collect();
        tokio::time::timeout(Duration::from_secs(10), taken.recv())
            .await
            .expect("no load took its connections")
            .unwrap();

        // Well below `busy_timeout`, after which a waiting reservation fails
        // and gives its connections back.
        let mut reader = tokio::time::timeout(Duration::from_secs(2), pool.acquire())
            .await
            .expect("loads waiting for the write lock took every connection")
            .unwrap();
        repository::list_messages_on(&mut *reader, &session.id)
            .await
            .unwrap();
        drop(reader);
        writer.commit().await.unwrap();

        let mut summary_keys = Vec::new();
        for load in loads {
            let (conversation, _, summary_key) =
                tokio::time::timeout(Duration::from_secs(10), load)
                    .await
                    .expect("a load did not finish")
                    .unwrap()
                    .unwrap();
            assert_eq!(conversation.messages().len(), 1);
            summary_keys.push(summary_key);
        }
        summary_keys.sort_unstable();
        summary_keys.dedup();
        assert_eq!(summary_keys.len(), crate::db::LONG_READS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelled_cli_reservation_leaves_capacity_for_a_reader() {
        reader_during_cancelled_cli_reservations(2, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn repeated_cli_cancellations_leave_capacity_for_a_reader() {
        reader_during_cancelled_cli_reservations(0, 3).await;
    }

    async fn reader_during_cancelled_cli_reservations(held_reads: usize, cancellations: usize) {
        use crate::db::test_support::workspace_pool;
        use sqlx::Connection;
        use std::time::Duration;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        repository::create_user_message(&pool, session.id.clone(), "prompt".into(), None)
            .await
            .unwrap();
        let load = |hooks| {
            let (pool, session) = (pool.clone(), session.clone());
            tokio::spawn(async move {
                prepare_cli_input_with(&pool, &session, "run", false, hooks).await
            })
        };
        let mut holders = Vec::new();
        for _ in 0..held_reads {
            let (ready, pinned) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let holder = load(CliInputHooks {
                loading: Some(Box::pin(async move {
                    ready.send(()).unwrap();
                    let _ = released.await;
                })),
                ..Default::default()
            });
            tokio::time::timeout(Duration::from_secs(5), pinned)
                .await
                .unwrap()
                .unwrap();
            holders.push((release, holder));
        }
        // Keep SQLite busy without occupying the fifth pool slot.
        let mut writer = sqlx::SqliteConnection::connect_with(&pool.connect_options())
            .await
            .unwrap();
        let writer = writer.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let blocked_load = || {
            let (taken, ready) = tokio::sync::oneshot::channel();
            let task = load(CliInputHooks {
                connections_taken: Some(Box::pin(async move {
                    let _ = taken.send(());
                })),
                ..Default::default()
            });
            (task, ready)
        };
        for attempt in 0..cancellations {
            let (blocked, ready) = blocked_load();
            if attempt == 0 {
                tokio::time::timeout(Duration::from_secs(5), ready)
                    .await
                    .expect("first reservation did not take its connections")
                    .unwrap();
            } else {
                // A replacement may be waiting for the busy connection to return.
                let _ = tokio::time::timeout(Duration::from_millis(200), ready).await;
            }
            // Allow an admitted reservation to reach SQLite's busy handler.
            tokio::time::sleep(Duration::from_millis(100)).await;
            blocked.abort();
            assert!(matches!(blocked.await, Err(error) if error.is_cancelled()));
        }
        let (replacement, ready) = blocked_load();
        let _ = tokio::time::timeout(Duration::from_millis(400), ready).await;
        let rows = tokio::time::timeout(Duration::from_secs(2), async {
            let mut reader = pool.acquire().await.unwrap();
            repository::list_messages_on(&mut *reader, &session.id)
                .await
                .unwrap()
        })
        .await
        .expect("cancelled reservation and replacement exhausted the pool");
        assert_eq!(rows.len(), 1);
        writer.commit().await.unwrap();
        for (release, holder) in holders {
            release.send(()).unwrap();
            holder.await.unwrap().unwrap();
        }
        replacement.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn failed_cli_input_loads_give_back_their_turn() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, SessionContext::default())
            .await
            .unwrap();
        let mut missing = session.clone();
        missing.id = "missing".into();
        for _ in 0..=crate::db::LONG_READS {
            assert!(prepare_cli_input(&pool, &missing, "run", true)
                .await
                .is_err());
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            prepare_cli_input(&pool, &session, "run", true),
        )
        .await
        .expect("failed loads kept their turns")
        .unwrap();
    }

    #[tokio::test]
    async fn cli_input_sees_writes_committed_before_the_reservation() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let (session, run_id, [delivered, pending, queued]) =
            session_with_queued_input(&pool).await;
        let before = committed_cli_input(&pool, &session, &run_id).await;
        repository::update_message_content(
            &pool,
            &pending.id,
            &[ContentPart::Text {
                text: "pending, edited".into(),
            }],
        )
        .await
        .unwrap();
        repository::delete_message(&pool, &queued.id).await.unwrap();
        commit_test_compaction(&pool, &session.id, &delivered, &pending, "summary").await;
        let committed = committed_cli_input(&pool, &session, &run_id).await;
        assert_ne!(committed, before);

        let (conversation, run_input, _) = prepare_cli_input(&pool, &session, &run_id, false)
            .await
            .unwrap();
        assert_eq!(cli_input_view(&conversation, &run_input), committed);
        assert!(conversation.summary().is_some());
    }

    /// A first exchange and a second user message, so a compaction of the
    /// first exchange leaves a tail.
    async fn session_for_compaction(
        pool: &crate::db::DbPool,
    ) -> (AssistantSession, [AssistantMessage; 3]) {
        let session = repository::create_session(pool, SessionContext::default())
            .await
            .unwrap();
        let first = repository::create_user_message(pool, session.id.clone(), "first".into(), None)
            .await
            .unwrap();
        let answer = repository::create_message(
            pool,
            CreateMessageParams {
                session_id: session.id.clone(),
                role: MessageRole::Assistant,
                content: vec![ContentPart::Text {
                    text: "answer".into(),
                }],
                provider_metadata: None,
                run_id: None,
            },
        )
        .await
        .unwrap();
        let second =
            repository::create_user_message(pool, session.id.clone(), "second".into(), None)
                .await
                .unwrap();
        (session, [first, answer, second])
    }

    #[tokio::test]
    async fn cli_input_ignores_a_compaction_completed_after_the_reservation() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let (session, [first, answer, _]) = session_for_compaction(&pool).await;
        // The summary message is ordered before the reservation; only the
        // completion is written after it.
        let (compaction_id, summary) =
            stage_test_compaction(&pool, &session.id, &first, &answer, "summary").await;
        let at_reservation = committed_cli_input(&pool, &session, "run").await;

        let (conversation, run_input, _) = prepare_cli_input_with(
            &pool,
            &session,
            "run",
            false,
            after_lock_released(async {
                repository::complete_compaction(&pool, &compaction_id, &summary.id)
                    .await
                    .unwrap();
            }),
        )
        .await
        .unwrap();

        assert_eq!(cli_input_view(&conversation, &run_input), at_reservation);
        assert_ne!(
            committed_cli_input(&pool, &session, "run").await,
            at_reservation
        );
        assert!(conversation.summary().is_none());
    }

    #[tokio::test]
    async fn cli_input_ignores_a_compaction_committed_after_the_reservation() {
        use crate::db::test_support::workspace_pool;

        let (_tmp, pool) = workspace_pool().await;
        let (session, [first, answer, second]) = session_for_compaction(&pool).await;
        commit_test_compaction(&pool, &session.id, &first, &answer, "early").await;
        let at_reservation = committed_cli_input(&pool, &session, "run").await;

        let (conversation, run_input, _) = prepare_cli_input_with(
            &pool,
            &session,
            "run",
            false,
            after_lock_released(async {
                commit_test_compaction(&pool, &session.id, &first, &second, "late").await;
            }),
        )
        .await
        .unwrap();

        assert_eq!(cli_input_view(&conversation, &run_input), at_reservation);
        assert_ne!(
            committed_cli_input(&pool, &session, "run").await,
            at_reservation
        );
        assert_eq!(
            conversation
                .summary()
                .map(|summary| crate::assistant::conversation::content_text(&summary.content)),
            Some("early".to_string())
        );
    }
}
