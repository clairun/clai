use std::path::Path;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use async_trait::async_trait;
use futures::{stream, Stream};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::assistant::auth::env_vars::{resolve_env_value, EnvSecrets};
use crate::assistant::auth::Vault;
use crate::assistant::codex_app_server;
use crate::assistant::providers::types::{
    read_off_worker, ProviderAdapter, ProviderError, ProviderStream, SessionlessSend,
};
use crate::assistant::types::{
    AuthMode, CompletionRequest, ContentPart, MessageRole, ModelInfo, ProtocolFamily,
    ProviderConnection, ProviderDescriptor, ProviderEvent, ProviderInputMessage,
};

pub const CLAUDE_CODE_PROVIDER_ID: &str = "claude-code";
pub const CODEX_PROVIDER_ID: &str = "codex";
pub const OPENCODE_PROVIDER_ID: &str = "opencode";

/// The CLIs run on the host with the workspace as their working directory,
/// which the sandboxed shell can write. These keep them from loading project
/// configuration from it (hooks, env, helper commands, plugins): Claude Code
/// reads only the user settings, OpenCode only its global configuration.
/// Codex reads a project `.codex` only for trusted projects; that directory is
/// read-only to the shell (`sandbox::filesystem::CLI_PROJECT_CONFIG`).
pub(crate) const CLAUDE_SETTING_SOURCES_ARGS: [&str; 2] = ["--setting-sources", "user"];
pub(crate) const OPENCODE_NO_PROJECT_CONFIG_ENV: (&str, &str) =
    ("OPENCODE_DISABLE_PROJECT_CONFIG", "true");

/// Bound of one summarizer exchange. Compaction also bounds the whole
/// attempt (`compaction::ATTEMPT_DEADLINE`, the same 600 s, started earlier)
/// and abandons the exchange when that expires; see `sandbox::runner::GroupKillOnDrop`.
const CLI_SUMMARY_TIMEOUT: Duration = Duration::from_secs(600);

pub fn provider_descriptors() -> Vec<ProviderDescriptor> {
    vec![
        ProviderDescriptor {
            id: CLAUDE_CODE_PROVIDER_ID.to_string(),
            display_name: "Claude Code".to_string(),
            protocol_family: ProtocolFamily::Custom,
            supported_auth_modes: vec![AuthMode::SubscriptionLogin],
            configurable_base_url: true,
            is_cli_backed: true,
        },
        ProviderDescriptor {
            id: CODEX_PROVIDER_ID.to_string(),
            display_name: "Codex CLI".to_string(),
            protocol_family: ProtocolFamily::Custom,
            supported_auth_modes: vec![AuthMode::SubscriptionLogin],
            configurable_base_url: true,
            is_cli_backed: true,
        },
        ProviderDescriptor {
            id: OPENCODE_PROVIDER_ID.to_string(),
            display_name: "OpenCode".to_string(),
            protocol_family: ProtocolFamily::Custom,
            supported_auth_modes: vec![AuthMode::SubscriptionLogin],
            configurable_base_url: true,
            is_cli_backed: true,
        },
    ]
}

pub fn is_cli_provider(provider_id: &str) -> bool {
    matches!(
        provider_id,
        CLAUDE_CODE_PROVIDER_ID | CODEX_PROVIDER_ID | OPENCODE_PROVIDER_ID
    )
}

fn command_for_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        CLAUDE_CODE_PROVIDER_ID => Some("claude"),
        CODEX_PROVIDER_ID => Some("codex"),
        OPENCODE_PROVIDER_ID => Some("opencode"),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum CliRuntime {
    ClaudeCode,
    Codex,
    OpenCode,
}

impl CliRuntime {
    fn for_provider_id(provider_id: &str) -> Option<Self> {
        match provider_id {
            CLAUDE_CODE_PROVIDER_ID => Some(Self::ClaudeCode),
            CODEX_PROVIDER_ID => Some(Self::Codex),
            OPENCODE_PROVIDER_ID => Some(Self::OpenCode),
            _ => None,
        }
    }

    fn provider_id(self) -> &'static str {
        match self {
            Self::ClaudeCode => CLAUDE_CODE_PROVIDER_ID,
            Self::Codex => CODEX_PROVIDER_ID,
            Self::OpenCode => OPENCODE_PROVIDER_ID,
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::OpenCode => "OpenCode",
        }
    }
}

pub struct CliAdapter {
    runtime: CliRuntime,
}

impl CliAdapter {
    pub fn new(provider_id: &str) -> Option<Self> {
        Some(Self {
            runtime: CliRuntime::for_provider_id(provider_id)?,
        })
    }
}

#[async_trait]
impl ProviderAdapter for CliAdapter {
    fn provider_id(&self) -> &'static str {
        self.runtime.provider_id()
    }

    fn protocol_family(&self) -> ProtocolFamily {
        ProtocolFamily::Custom
    }

    async fn list_models(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        models_for_provider(self.provider_id()).ok_or(ProviderError::NotConfigured)
    }

    async fn stream_completion(
        &self,
        _connection: &ProviderConnection,
        _request: CompletionRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>,
        ProviderError,
    > {
        Err(ProviderError::NotImplemented)
    }

    async fn prepare_sessionless_completion(
        &self,
        connection: &ProviderConnection,
        request: CompletionRequest,
        working_dir: Option<&Path>,
    ) -> Result<SessionlessSend, ProviderError> {
        prepare_cli_summary(self.runtime, connection, request, working_dir).await
    }
}

/// Builds the summarizer's command, reading the vault off the async worker,
/// and returns its launch unsent: no process starts on the blocking pool.
async fn prepare_cli_summary(
    runtime: CliRuntime,
    connection: &ProviderConnection,
    request: CompletionRequest,
    working_dir: Option<&Path>,
) -> Result<SessionlessSend, ProviderError> {
    if !request.tools.is_empty() {
        return Err(ProviderError::NotImplemented);
    }
    if !request.images.is_empty() {
        return Err(ProviderError::NotImplemented);
    }

    let (system_prompt, prompt) = sessionless_prompt_parts(&request);
    let connection = connection.clone();
    let working_dir = working_dir.map(Path::to_path_buf);
    let (command, prompt) = match runtime {
        CliRuntime::ClaudeCode => {
            let command = read_off_worker(move || {
                claude_summary_command(&connection, working_dir.as_deref(), &system_prompt)
            })
            .await?;
            (command, prompt)
        }
        CliRuntime::Codex => (
            codex_summary_command(&connection, working_dir.as_deref(), &system_prompt).await?,
            prompt,
        ),
        CliRuntime::OpenCode => {
            read_off_worker(move || {
                opencode_summary_command(
                    &connection,
                    working_dir.as_deref(),
                    &system_prompt,
                    &prompt,
                )
            })
            .await?
        }
    };
    Ok(Box::pin(async move {
        let summary = run_cli_summary(runtime, command, &prompt, CLI_SUMMARY_TIMEOUT).await?;
        let mut events = vec![Ok(ProviderEvent::TextDelta { text: summary.text })];
        if let Some(reason) = summary.stop_reason {
            events.push(Ok(ProviderEvent::StopReason { reason }));
        }
        events.push(Ok(ProviderEvent::MessageComplete));
        Ok::<ProviderStream, ProviderError>(Box::pin(stream::iter(events)))
    }))
}

fn claude_summary_command(
    connection: &ProviderConnection,
    working_dir: Option<&Path>,
    system_prompt: &str,
) -> Result<tokio::process::Command, ProviderError> {
    let (mut command, _) = cli_command(connection, &[("ENABLE_TOOL_SEARCH", "false")], working_dir)
        .map_err(ProviderError::RequestFailed)?;
    command
        .arg("-p")
        .arg("--safe-mode")
        .arg("--output-format")
        .arg("stream-json")
        .arg("--include-partial-messages")
        .arg("--verbose")
        .arg("--tools")
        .arg("")
        .arg("--permission-mode")
        .arg("bypassPermissions")
        .arg("--no-session-persistence")
        .arg("--disable-slash-commands")
        .args(CLAUDE_SETTING_SOURCES_ARGS);
    if !system_prompt.trim().is_empty() {
        command.arg("--system-prompt").arg(system_prompt);
    }
    let model = connection.model_id.trim();
    if !model.is_empty() && model != "default" {
        command.arg("--model").arg(model);
    }
    if let Some(level) = connection.thinking_level {
        command.arg("--effort").arg(level.to_string());
    }
    Ok(command)
}

/// Both commands read the vault, so they are built off the worker; the
/// version probe between them decides the isolation flags of the second.
async fn codex_summary_command(
    connection: &ProviderConnection,
    working_dir: Option<&Path>,
    system_prompt: &str,
) -> Result<tokio::process::Command, ProviderError> {
    // Codex reads project config from the cwd unless it is untrusted.
    let cwd = working_dir.ok_or_else(|| {
        ProviderError::RequestFailed("Codex summaries need the workspace folder".to_string())
    })?;
    let (reading, blocking_cwd) = (connection.clone(), cwd.to_path_buf());
    let (version_command, mut command) = read_off_worker(move || {
        let build = || {
            cli_command(&reading, &[], Some(&blocking_cwd))
                .map(|(command, _)| command)
                .map_err(ProviderError::RequestFailed)
        };
        Ok((build()?, build()?))
    })
    .await?;
    let codex = codex_app_server::check_codex_cli(version_command)
        .await
        .map_err(ProviderError::RequestFailed)?;
    command
        .arg("exec")
        .arg("--json")
        .arg("--ephemeral")
        .arg("--skip-git-repo-check")
        .args(codex_app_server::exec_isolation_args(
            &codex,
            &cwd.to_string_lossy(),
        ))
        .arg("-c")
        .arg(format!(
            "developer_instructions={}",
            codex_app_server::toml_string(system_prompt)
        ));
    let model = connection.model_id.trim();
    if !model.is_empty() && model != "default" {
        command.arg("--model").arg(model);
    }
    if let Some(level) = connection.thinking_level {
        command
            .arg("-c")
            .arg(format!("model_reasoning_effort=\"{level}\""));
    }
    command.arg("-");
    Ok(command)
}

/// The command and the prompt to feed it: OpenCode takes the system
/// instructions inside the prompt.
fn opencode_summary_command(
    connection: &ProviderConnection,
    working_dir: Option<&Path>,
    system_prompt: &str,
    prompt: &str,
) -> Result<(tokio::process::Command, String), ProviderError> {
    let config = opencode_summary_config_content();
    let (mut command, _) = cli_command(
        connection,
        &[
            ("OPENCODE_CONFIG_CONTENT", config.as_str()),
            ("OPENCODE_DISABLE_AUTOUPDATE", "true"),
            ("OPENCODE_DISABLE_PRUNE", "true"),
            ("OPENCODE_DISABLE_CLAUDE_CODE", "true"),
            ("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT", "true"),
            ("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "true"),
            ("OPENCODE_DISABLE_DEFAULT_PLUGINS", "true"),
            ("OPENCODE_DISABLE_LSP_DOWNLOAD", "true"),
            OPENCODE_NO_PROJECT_CONFIG_ENV,
        ],
        working_dir,
    )
    .map_err(ProviderError::RequestFailed)?;
    command.arg("--pure").arg("run").arg("--format").arg("json");
    let model = connection.model_id.trim();
    if !model.is_empty() && model != "default" {
        command.arg("--model").arg(model);
    }
    if let Some(root) = working_dir {
        command.arg("--dir").arg(root);
    }

    let prompt = if system_prompt.trim().is_empty() {
        prompt.to_string()
    } else {
        format!("System instructions:\n{system_prompt}\n\nUser request:\n{prompt}")
    };
    Ok((command, prompt))
}

/// Where a provider connection's env var secrets live in the vault.
pub(crate) fn connection_env_secrets(connection_id: &str) -> EnvSecrets {
    EnvSecrets::new(
        Vault::PROVIDERS,
        format!("provider-connection::{connection_id}::env"),
    )
}

/// Builds the host command for a CLI connection: its configured binary
/// (`base_url`) or its protocol's default one, resolved to an absolute host
/// path, run with the connection's env vars and CLAI's `clai_env`. Every CLI
/// spawn goes through here, so a connection's env (e.g. the config dir that
/// selects its account) applies to chat turns, summaries and the connection
/// test alike. Fails for a non-CLI connection, and rather than start the CLI
/// without part of its env, when a secret cannot be read or the env cannot be
/// handed over. Returns the resolved binary too, for error messages.
pub(crate) fn cli_command(
    connection: &ProviderConnection,
    clai_env: &[(&str, &str)],
    working_dir: Option<&Path>,
) -> Result<(tokio::process::Command, String), String> {
    let default_binary = command_for_provider(&connection.protocol_id)
        .ok_or_else(|| format!("Unsupported CLI provider: {}", connection.protocol_id))?;
    let configured_binary = connection
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_binary);
    let binary = crate::providers::resolve_command_path(configured_binary)
        .unwrap_or_else(|| configured_binary.to_string());
    let env = process_env(connection, clai_env)?;
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let command = crate::providers::build_host_cli_command(&binary, &env, working_dir)
        .map_err(|error| format!("Cannot pass the environment to `{binary}`: {error}"))?;
    Ok((command, binary))
}

/// The connection's env vars, secrets read from the vault, followed by
/// `clai_env`. A connection var that names one of CLAI's keys is left out,
/// so CLAI's value is the only one handed to the process, directly or
/// through the Flatpak env block.
fn process_env(
    connection: &ProviderConnection,
    clai_env: &[(&str, &str)],
) -> Result<Vec<(String, String)>, String> {
    let mut env = Vec::with_capacity(connection.env.len() + clai_env.len());
    for var in &connection.env {
        if clai_env.iter().any(|(key, _)| *key == var.key) {
            tracing::warn!(key = %var.key, "Connection env var is set by CLAI; ignoring it");
            continue;
        }
        if let Some(value) = resolve_env_value(Vault::PROVIDERS, var)? {
            env.push((var.key.clone(), value));
        }
    }
    env.extend(
        clai_env
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
    );
    Ok(env)
}

/// Runs a CLI summarizer and parses its answer. The outcome recorded for its
/// usage is the one returned, as a CLI can report a failure and exit with 0.
async fn run_cli_summary(
    runtime: CliRuntime,
    command: tokio::process::Command,
    prompt: &str,
    timeout: Duration,
) -> Result<CliSummary, ProviderError> {
    let mut observation = None;
    let summary = run_cli_json_command(runtime, command, prompt, timeout, &mut observation)
        .await
        .and_then(|output| parse_summary(runtime, &output));
    crate::assistant::usage::cli_finished(&mut observation, summary.is_ok());
    summary
}

/// Feed `prompt` to a CLI summarizer on stdin and collect its stdout.
///
/// The prompt reaches the standalone allowance (183,616 tokens on an unknown
/// route, hundreds of KB), far more than a pipe buffer holds, so the order
/// here is load-bearing: both output pipes are drained concurrently with
/// the write, and the whole exchange — write, wait, and both reads — sits
/// under one timeout. Writing first and reading afterwards deadlocks against
/// any child that stalls before consuming the prompt, and a timeout around
/// `wait()` alone cannot break it because the hang happens before `wait()`
/// is ever reached. The reads are inside the budget for the same reason:
/// `read_to_end` only sees EOF when the *last* holder of the write end closes
/// it, so a grandchild that inherited the pipe would otherwise hang us after
/// the child has already exited.
///
/// Timeout cleanup follows `sandbox::runner`: kill the process *group*, not the
/// direct child, then bound the reap. These CLIs spawn helpers of their own
/// (MCP servers, sandbox helpers, an OpenCode server), and orphaning them is
/// how the pipes stay open.
///
/// `observation` is armed here. A failed exchange finishes it before the
/// cleanup; after a clean one the caller does, once it has read the answer.
async fn run_cli_json_command(
    runtime: CliRuntime,
    mut command: tokio::process::Command,
    prompt: &str,
    timeout: Duration,
    observation: &mut Option<crate::assistant::usage::Attempt>,
) -> Result<String, ProviderError> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // If the caller's future is dropped mid-summary, don't leave the CLI
        // running with our pipes.
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| {
        ProviderError::RequestFailed(format!(
            "Failed to launch {} summarizer: {}",
            runtime.display_name(),
            e
        ))
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::RequestFailed("CLI stdout was not captured".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProviderError::RequestFailed("CLI stderr was not captured".to_string()))?;
    let stdin = child.stdin.take();
    *observation = stdin
        .as_ref()
        .and_then(|_| crate::assistant::usage::Attempt::arm("cli", None, false));
    // Dropping `stdin` when the write ends is the child's EOF.
    let write = async {
        let Some(mut stdin) = stdin else {
            return Ok(());
        };
        stdin.write_all(prompt.as_bytes()).await?;
        stdin.shutdown().await
    };

    // Capture the pid up front: `child.id()` is `None` once the child has been
    // reaped, and the timeout arm needs it to signal the group.
    let child_pid = child.id();
    let mut abandoned = crate::assistant::sandbox::runner::GroupKillOnDrop(child_pid);

    // The write, the wait and both reads are polled in place, never spawned:
    // dropping this call, as an expired attempt deadline or a Stop does,
    // drops the pipe ends with it, so nothing keeps reading for a helper
    // that inherited them and escaped the process group.
    let exchange = tokio::time::timeout(timeout, async {
        let observed = observation
            .as_mut()
            .filter(|_| matches!(runtime, CliRuntime::ClaudeCode));
        let stdout = read_stdout(stdout, observed);
        tokio::join!(write, child.wait(), stdout, read_pipe(stderr))
    })
    .await;
    // Finished or timed out: no longer abandoned. The timeout path below
    // kills the group itself.
    abandoned.0 = None;
    if !matches!(&exchange, Ok((Ok(()), Ok(status), Ok(_), Ok(_))) if status.success()) {
        crate::assistant::usage::cli_finished(observation, false);
    }
    let Ok((write_result, status, stdout, stderr)) = exchange else {
        crate::assistant::sandbox::runner::kill_process_tree(child_pid);
        let _ = child.start_kill();
        let _ = tokio::time::timeout(
            crate::assistant::sandbox::runner::POST_KILL_REAP_TIMEOUT,
            child.wait(),
        )
        .await;
        return Err(ProviderError::RequestFailed(format!(
            "{} summarizer timed out after {}s",
            runtime.display_name(),
            timeout.as_secs()
        )));
    };
    // A write error is usually the child having exited early, in which case
    // its status and stderr say why; keep it and only report it if the child
    // then claims success on input it never received.
    let write_error = write_result.err();

    let status = status.map_err(|e| ProviderError::RequestFailed(e.to_string()))?;
    let stdout = join_pipe(stdout)?;
    let stderr = join_pipe(stderr)?;

    if !status.success() {
        return Err(command_failed(runtime, status, &stdout, &stderr));
    }
    if let Some(error) = write_error {
        return Err(ProviderError::RequestFailed(format!(
            "Failed to write prompt: {}",
            error
        )));
    }

    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

fn join_pipe(result: std::io::Result<Vec<u8>>) -> Result<Vec<u8>, ProviderError> {
    result.map_err(|e| ProviderError::RequestFailed(e.to_string()))
}

async fn read_pipe<R>(mut pipe: R) -> Result<Vec<u8>, std::io::Error>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = Vec::new();
    pipe.read_to_end(&mut buffer).await?;
    Ok(buffer)
}

/// Reads like [`read_pipe`], but shows each line to a Claude Code usage
/// observation as it arrives: a timeout, a failed exit or a Stop after the
/// `result` keeps its counts, and so does the gap of a line that grew too long
/// before it ended.
async fn read_stdout<R>(
    mut pipe: R,
    mut observation: Option<&mut crate::assistant::usage::Attempt>,
) -> Result<Vec<u8>, std::io::Error>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer: Vec<u8> = Vec::new();
    let mut line = 0;
    loop {
        buffer.reserve(8 * 1024);
        let mut unread = buffer.len();
        let ended = pipe.read_buf(&mut buffer).await? == 0;
        if let Some(observation) = observation.as_deref_mut() {
            while let Some(length) = buffer[unread..].iter().position(|byte| *byte == b'\n') {
                let end = unread + length;
                observation.claude_line(&buffer[line..end]);
                line = end + 1;
                unread = line;
            }
            if ended {
                observation.claude_line(&buffer[line..]);
            } else {
                observation.claude_partial_line(buffer.len() - line);
            }
        }
        if ended {
            return Ok(buffer);
        }
    }
}

fn command_failed(
    runtime: CliRuntime,
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> ProviderError {
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        "no output".to_string()
    };
    ProviderError::RequestFailed(format!(
        "{} summarizer exited with status {}: {}",
        runtime.display_name(),
        status,
        detail
    ))
}

fn sessionless_prompt_parts(request: &CompletionRequest) -> (String, String) {
    let mut system = Vec::new();
    let mut prompt = Vec::new();
    for message in &request.messages {
        let text = input_message_text(message);
        if text.trim().is_empty() {
            continue;
        }
        if matches!(&message.role, MessageRole::System) {
            system.push(text);
        } else {
            prompt.push(format!("{} message:\n{}", role_label(&message.role), text));
        }
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        prompt.push(format!(
            "Write the answer within roughly {max_output_tokens} output tokens."
        ));
    }
    (system.join("\n\n"), prompt.join("\n\n"))
}

fn input_message_text(message: &ProviderInputMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.clone()),
            ContentPart::Thinking { .. } => None,
            ContentPart::ToolUse {
                tool_name,
                arguments,
                ..
            } => Some(format!(
                "[tool call: {} {}]",
                tool_name,
                serde_json::to_string(arguments).unwrap_or_else(|_| arguments.to_string())
            )),
            ContentPart::ToolResult { payload, .. } => Some(format!(
                "[tool result: {}]",
                serde_json::to_string(payload).unwrap_or_else(|_| payload.to_string())
            )),
            ContentPart::Image { .. } => Some("[image omitted]".to_string()),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn role_label(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    }
}

/// A CLI summarizer's answer once the CLI reported a successful finish,
/// with the stop reason it gave; the caller rejects an unfinished one.
#[derive(Debug, PartialEq, Eq)]
struct CliSummary {
    text: String,
    stop_reason: Option<String>,
}

fn parse_summary(runtime: CliRuntime, stdout: &str) -> Result<CliSummary, ProviderError> {
    match runtime {
        CliRuntime::ClaudeCode => parse_claude_summary(stdout),
        CliRuntime::Codex => parse_codex_summary(stdout),
        CliRuntime::OpenCode => parse_opencode_summary(stdout),
    }
}

/// Claude Code finishes with a `result` event: `subtype` `success` and not
/// `is_error`; an error subtype or `is_error` is a failure, and any other
/// `result` is no finish, so the summary stays incomplete. Its
/// `stop_reason`, or a streamed `message_delta` one, tells whether the
/// text was finished.
fn parse_claude_summary(stdout: &str) -> Result<CliSummary, ProviderError> {
    let mut text = String::new();
    let mut final_result = None;
    let mut stop_reason = None;
    let mut error = None;
    for value in json_lines(stdout)? {
        match value.get("type").and_then(Value::as_str) {
            Some("stream_event") => {
                let event = value.get("event").unwrap_or(&Value::Null);
                let delta = event.get("delta").unwrap_or(&Value::Null);
                match event.get("type").and_then(Value::as_str) {
                    Some("content_block_delta")
                        if delta.get("type").and_then(Value::as_str) == Some("text_delta") =>
                    {
                        if let Some(delta_text) = delta.get("text").and_then(Value::as_str) {
                            text.push_str(delta_text);
                        }
                    }
                    Some("message_delta") => {
                        if let Some(reason) = delta.get("stop_reason").and_then(Value::as_str) {
                            stop_reason = Some(reason.to_string());
                        }
                    }
                    _ => {}
                }
            }
            Some("result") => {
                let subtype = value.get("subtype").and_then(Value::as_str);
                let is_error = value.get("is_error").and_then(Value::as_bool);
                if subtype == Some("success") && is_error == Some(false) {
                    final_result = Some(
                        value
                            .get("result")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    );
                    if let Some(reason) = value.get("stop_reason").and_then(Value::as_str) {
                        stop_reason = Some(reason.to_string());
                    }
                } else if is_error == Some(true) || subtype.is_some_and(|s| s != "success") {
                    error = Some(
                        value
                            .get("errors")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(Value::as_str)
                            .or_else(|| value.get("result").and_then(Value::as_str))
                            .or_else(|| value.get("error").and_then(Value::as_str))
                            .unwrap_or("Claude Code summarizer failed")
                            .to_string(),
                    );
                }
            }
            Some("error") => {
                error = Some(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Claude Code summarizer failed")
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    let final_result = finished(error, final_result)?;
    let text = if text.trim().is_empty() {
        final_result
    } else {
        text
    };
    Ok(CliSummary { text, stop_reason })
}

/// `codex exec --json` finishes with `turn.completed`; it reports a cut
/// response (`Incomplete response returned`) as `turn.failed`.
fn parse_codex_summary(stdout: &str) -> Result<CliSummary, ProviderError> {
    let mut text = String::new();
    let mut completed = None;
    let mut error = None;
    for value in json_lines(stdout)? {
        match value.get("type").and_then(Value::as_str) {
            Some("item.completed") => {
                if let Some(item) = value.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("agent_message") {
                        if let Some(item_text) = item.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push_str("\n\n");
                            }
                            text.push_str(item_text);
                        }
                    }
                }
            }
            Some("turn.completed") => completed = Some(()),
            Some("turn.failed") => {
                error = Some(
                    value
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Codex summarizer failed")
                        .to_string(),
                );
            }
            Some("error") => {
                error = Some(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex summarizer failed")
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    finished(error, completed)?;
    Ok(CliSummary {
        text,
        stop_reason: None,
    })
}

/// The AI SDK finish reasons OpenCode reports that name an outcome: `stop`
/// is a finished answer, and the summary's caller rejects the others by
/// name. `other` and `unknown` name none.
const OPENCODE_FINISH_REASONS: [&str; 5] =
    ["stop", "length", "content-filter", "tool-calls", "error"];

/// `opencode run --format json` ends each model step with `step_finish`,
/// whose `part.reason` is the step's finish reason (`length` when cut). The
/// summarizer has no tools, so the last step is the answer. A missing,
/// non-text or unrecognized reason (not in [`OPENCODE_FINISH_REASONS`])
/// leaves the output incomplete, so partial text is never a summary.
fn parse_opencode_summary(stdout: &str) -> Result<CliSummary, ProviderError> {
    let mut text = String::new();
    let mut finish_reason = None;
    let mut error = None;
    for value in json_lines(stdout)? {
        match value.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(part_text) = value
                    .get("part")
                    .and_then(|part| part.get("text"))
                    .and_then(Value::as_str)
                {
                    text.push_str(part_text);
                }
            }
            Some("step_finish") => {
                finish_reason = Some(
                    value
                        .get("part")
                        .and_then(|part| part.get("reason"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                );
            }
            Some("error") => {
                error = Some(
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("OpenCode summarizer failed")
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    let stop_reason = finished(error, finish_reason)?
        .filter(|reason| OPENCODE_FINISH_REASONS.contains(&reason.as_str()))
        .ok_or_else(ProviderError::incomplete_stream)?;
    Ok(CliSummary {
        text,
        stop_reason: Some(stop_reason),
    })
}

/// A reported error wins; without one, the CLI's own finish marker must be
/// present, or the output is incomplete however much text it carries.
fn finished<T>(error: Option<String>, finish: Option<T>) -> Result<T, ProviderError> {
    if let Some(error) = error {
        return Err(ProviderError::RequestFailed(error));
    }
    finish.ok_or_else(ProviderError::incomplete_stream)
}

fn json_lines(stdout: &str) -> Result<Vec<Value>, ProviderError> {
    let mut values = Vec::new();
    for line in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        values.push(
            serde_json::from_str(line).map_err(|e| {
                ProviderError::RequestFailed(format!("Invalid CLI JSON event: {}", e))
            })?,
        );
    }
    Ok(values)
}

fn opencode_summary_config_content() -> String {
    serde_json::json!({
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
            "todowrite": false
        }
    })
    .to_string()
}

pub fn models_for_provider(provider_id: &str) -> Option<Vec<ModelInfo>> {
    let models = match provider_id {
        CLAUDE_CODE_PROVIDER_ID => vec![
            ModelInfo {
                id: "fable".to_string(),
                display_name: "Fable".to_string(),
                supports_tools: true,
                supports_images: true,
            },
            ModelInfo {
                id: "sonnet".to_string(),
                display_name: "Sonnet".to_string(),
                supports_tools: true,
                supports_images: true,
            },
            ModelInfo {
                id: "opus".to_string(),
                display_name: "Opus".to_string(),
                supports_tools: true,
                supports_images: true,
            },
            ModelInfo {
                id: "haiku".to_string(),
                display_name: "Haiku".to_string(),
                supports_tools: true,
                supports_images: true,
            },
        ],
        // The current-generation models of Codex 0.170's bundled catalog
        // (`codex debug models --bundled`, checked 2026-11-19), without the
        // hidden ones and those it marks previous-generation or legacy.
        CODEX_PROVIDER_ID => vec![
            ModelInfo {
                id: "gpt-6.2-sol".to_string(),
                display_name: "GPT-6.2 Sol".to_string(),
                supports_tools: true,
                supports_images: true,
            },
            ModelInfo {
                id: "gpt-6.2-astra".to_string(),
                display_name: "GPT-6.2 Astra".to_string(),
                supports_tools: true,
                supports_images: true,
            },
            ModelInfo {
                id: "gpt-6.1-terra".to_string(),
                display_name: "GPT-6.1 Terra".to_string(),
                supports_tools: true,
                supports_images: true,
            },
            ModelInfo {
                id: "gpt-6-luna".to_string(),
                display_name: "GPT-6 Luna".to_string(),
                supports_tools: true,
                supports_images: true,
            },
        ],
        OPENCODE_PROVIDER_ID => vec![ModelInfo {
            id: "default".to_string(),
            display_name: "Default".to_string(),
            supports_tools: true,
            // OpenCode fronts arbitrary models via Models.dev; the "default"
            // id can't tell us if the active model is vision-capable, so gate
            // images OFF until per-model capability is resolvable.
            supports_images: false,
        }],
        _ => return None,
    };
    Some(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::assistant::types::ThinkingLevel;

    fn cli_connection(provider_id: &str) -> ProviderConnection {
        ProviderConnection {
            id: "connection".to_string(),
            name: "CLI".to_string(),
            protocol_id: provider_id.to_string(),
            provider_id: provider_id.to_string(),
            auth_mode: AuthMode::SubscriptionLogin,
            base_url: None,
            secret_ref: String::new(),
            model_id: "default".to_string(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        }
    }

    /// A secret connection var is read from the vault when the command is
    /// built; the config entry carries only its reference. One that cannot
    /// be read stops the command, so the CLI never starts on the account it
    /// would use without it.
    #[test]
    fn cli_command_reads_secret_env_from_the_vault_or_fails() {
        let secrets = connection_env_secrets("cli-secret-env");
        let mut connection = cli_connection(CODEX_PROVIDER_ID);
        connection.env = secrets
            .store(
                vec![crate::config::McpEnvVar {
                    key: "API_TOKEN".to_string(),
                    value: Some("vault-value".to_string()),
                    secret_ref: None,
                    secret: true,
                }],
                &[],
            )
            .unwrap();

        let (command, _) = cli_command(&connection, &[], None).unwrap();
        let value = command
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == "API_TOKEN")
            .and_then(|(_, value)| value);
        assert_eq!(value, Some(std::ffi::OsStr::new("vault-value")));

        secrets.clear(&connection.env);
        let error = cli_command(&connection, &[], None).unwrap_err();
        assert!(error.contains("`API_TOKEN`"), "{error}");
    }

    /// Without a configured binary, a connection runs its protocol's CLI.
    #[test]
    fn cli_command_runs_the_protocols_binary() {
        for (protocol_id, binary) in [
            (CLAUDE_CODE_PROVIDER_ID, "claude"),
            (CODEX_PROVIDER_ID, "codex"),
            (OPENCODE_PROVIDER_ID, "opencode"),
        ] {
            let (_, resolved) = cli_command(&cli_connection(protocol_id), &[], None).unwrap();
            assert_eq!(
                Path::new(&resolved).file_name(),
                Some(std::ffi::OsStr::new(binary)),
                "{protocol_id}"
            );
        }
        assert!(cli_command(&cli_connection("openai"), &[], None).is_err());
    }

    /// Each key reaches the process once, with CLAI's value. The Flatpak path
    /// hands this list over as-is in an env block, so the list itself must
    /// hold one value per key.
    #[test]
    fn process_env_lists_each_key_once_with_clai_values_last() {
        let mut connection = cli_connection(OPENCODE_PROVIDER_ID);
        let var = |key: &str, value: &str| crate::config::McpEnvVar {
            key: key.to_string(),
            value: Some(value.to_string()),
            secret_ref: None,
            secret: false,
        };
        connection.env = vec![
            var("XDG_CONFIG_HOME", "work"),
            var(OPENCODE_NO_PROJECT_CONFIG_ENV.0, "false"),
        ];

        let env = process_env(&connection, &[OPENCODE_NO_PROJECT_CONFIG_ENV]).unwrap();

        assert_eq!(
            env,
            vec![
                ("XDG_CONFIG_HOME".to_string(), "work".to_string()),
                (
                    OPENCODE_NO_PROJECT_CONFIG_ENV.0.to_string(),
                    OPENCODE_NO_PROJECT_CONFIG_ENV.1.to_string()
                ),
            ]
        );
    }

    #[cfg(unix)]
    fn args(command: &tokio::process::Command) -> Vec<String> {
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn summary_commands_carry_the_thinking_level_only_when_set() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = Some(dir.path());
        // Written by another process: a script this one holds open for
        // writing can be busy (ETXTBSY) when it is run.
        let codex_cli = dir.path().join("codex");
        let written = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#"printf '#!/bin/sh\necho codex-cli 0.170.0\n' > "$0" && chmod +x "$0""#)
            .arg(&codex_cli)
            .status()
            .unwrap();
        assert!(written.success());

        let mut claude = cli_connection(CLAUDE_CODE_PROVIDER_ID);
        let mut codex = cli_connection(CODEX_PROVIDER_ID);
        codex.base_url = Some(codex_cli.to_string_lossy().into_owned());
        let mut opencode = cli_connection(OPENCODE_PROVIDER_ID);

        let claude_default = args(&claude_summary_command(&claude, cwd, "system").unwrap());
        let codex_default = args(&codex_summary_command(&codex, cwd, "system").await.unwrap());
        let (command, _) = opencode_summary_command(&opencode, cwd, "system", "prompt").unwrap();
        let opencode_default = args(&command);
        assert!(!claude_default.iter().any(|arg| arg == "--effort"));
        assert!(!codex_default
            .iter()
            .any(|arg| arg.contains("model_reasoning_effort")));

        for connection in [&mut claude, &mut codex, &mut opencode] {
            connection.thinking_level = Some(ThinkingLevel::XHigh);
        }
        let claude_args = args(&claude_summary_command(&claude, cwd, "system").unwrap());
        assert!(
            claude_args
                .windows(2)
                .any(|pair| pair == ["--effort", "xhigh"]),
            "{claude_args:?}"
        );
        let codex_args = args(&codex_summary_command(&codex, cwd, "system").await.unwrap());
        assert!(
            codex_args
                .windows(2)
                .any(|pair| pair == ["-c", r#"model_reasoning_effort="xhigh""#]),
            "{codex_args:?}"
        );
        // OpenCode is given no level.
        let (command, _) = opencode_summary_command(&opencode, cwd, "system", "prompt").unwrap();
        assert_eq!(args(&command), opencode_default);
    }

    fn summary_request() -> CompletionRequest {
        CompletionRequest {
            run_id: "r".to_string(),
            session_id: "s".to_string(),
            model_id: "default".to_string(),
            messages: vec![ProviderInputMessage {
                role: MessageRole::User,
                content: vec![ContentPart::Text {
                    text: "summarize this".to_string(),
                }],
            }],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: Some(128),
            images: Default::default(),
        }
    }

    #[test]
    fn claude_code_offers_an_alias_per_claude_family() {
        let ids: Vec<String> = models_for_provider(CLAUDE_CODE_PROVIDER_ID)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["fable", "sonnet", "opus", "haiku"]);
    }

    #[test]
    fn image_capability_gated_per_provider() {
        // Codex CLI ingests images via `codex exec --image <FILE>`; Claude Code
        // accepts image content blocks — both report vision-capable.
        for provider in [CODEX_PROVIDER_ID, CLAUDE_CODE_PROVIDER_ID] {
            let models = models_for_provider(provider).unwrap();
            assert!(!models.is_empty());
            assert!(
                models.iter().all(|m| m.supports_images),
                "{provider} models should support images"
            );
        }
        // OpenCode fronts arbitrary models; gated off until per-model vision
        // capability is resolvable.
        let opencode = models_for_provider(OPENCODE_PROVIDER_ID).unwrap();
        assert!(opencode.iter().all(|m| !m.supports_images));
    }

    #[test]
    fn sessionless_prompt_splits_system_from_user_messages() {
        let request = CompletionRequest {
            run_id: "r".to_string(),
            session_id: "s".to_string(),
            model_id: "default".to_string(),
            messages: vec![
                ProviderInputMessage {
                    role: MessageRole::System,
                    content: vec![ContentPart::Text {
                        text: "summarize compactly".to_string(),
                    }],
                },
                ProviderInputMessage {
                    role: MessageRole::User,
                    content: vec![ContentPart::Text {
                        text: "transcript".to_string(),
                    }],
                },
            ],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: Some(128),
            images: Default::default(),
        };

        let (system, prompt) = sessionless_prompt_parts(&request);

        assert_eq!(system, "summarize compactly");
        assert!(prompt.contains("user message:\ntranscript"));
        assert!(prompt.contains("128 output tokens"));
        assert!(!prompt.contains("system message"));
    }

    #[tokio::test]
    async fn sessionless_cli_summary_rejects_tool_requests() {
        let adapter = CliAdapter::new(CODEX_PROVIDER_ID).expect("adapter");
        let connection = cli_connection(CODEX_PROVIDER_ID);
        let mut request = summary_request();
        request.tools.push(crate::assistant::types::ToolDefinition {
            name: "probe".to_string(),
            description: "not allowed in summarizer".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
        });

        let result = adapter
            .prepare_sessionless_completion(&connection, request, None)
            .await;

        assert!(matches!(result, Err(ProviderError::NotImplemented)));
    }

    #[tokio::test]
    async fn sessionless_cli_summary_rejects_image_requests() {
        let adapter = CliAdapter::new(CLAUDE_CODE_PROVIDER_ID).expect("adapter");
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID);
        let mut request = summary_request();
        request.images.insert(
            "img".to_string(),
            crate::assistant::types::ResolvedImage {
                media_type: "image/png".to_string(),
                data_base64: "AA==".to_string(),
            },
        );

        let result = adapter
            .prepare_sessionless_completion(&connection, request, None)
            .await;

        assert!(matches!(result, Err(ProviderError::NotImplemented)));
    }

    #[test]
    fn parse_claude_summary_prefers_streamed_text_over_final_result() {
        let stdout = r#"
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello "}}}
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"world"}}}
{"type":"result","subtype":"success","is_error":false,"result":"duplicate final","stop_reason":"end_turn"}
"#;

        assert_eq!(
            parse_claude_summary(stdout).unwrap(),
            CliSummary {
                text: "hello world".into(),
                stop_reason: Some("end_turn".into())
            }
        );
    }

    #[test]
    fn parse_codex_summary_reads_completed_agent_message() {
        let stdout = r#"
{"type":"item.started","item":{"type":"agent_message","text":"partial"}}
{"type":"item.completed","item":{"type":"agent_message","text":"final summary"}}
{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}
"#;

        assert_eq!(
            parse_codex_summary(stdout).unwrap(),
            CliSummary {
                text: "final summary".into(),
                stop_reason: None
            }
        );
    }

    #[test]
    fn parse_opencode_summary_reads_text_parts() {
        let stdout = r#"
{"type":"text","part":{"text":"final "}}
{"type":"text","part":{"text":"summary"}}
{"type":"step_finish","part":{"type":"step-finish","reason":"stop"}}
"#;

        assert_eq!(
            parse_opencode_summary(stdout).unwrap(),
            CliSummary {
                text: "final summary".into(),
                stop_reason: Some("stop".into())
            }
        );
    }

    /// OpenCode's last `step_finish` must name an outcome: a reason that is
    /// missing, not text, or names none leaves the partial text unfinished.
    #[test]
    fn opencode_summaries_need_a_recognized_finish_reason() {
        let text = r#"{"type":"text","part":{"text":"PARTIAL-ONLY"}}"#;
        for part in [
            r#"{"type":"step-finish"}"#,
            r#"{"type":"step-finish","reason":42}"#,
            r#"{"type":"step-finish","reason":"unknown-fixture"}"#,
            r#"{"type":"step-finish","reason":"other"}"#,
        ] {
            let stdout = format!("{text}\n{{\"type\":\"step_finish\",\"part\":{part}}}");
            let error = parse_opencode_summary(&stdout).unwrap_err();
            assert!(error.is_incomplete_stream(), "{part}: {error}");
        }
    }

    /// Exit status 0 and text are not enough: without the CLI's own finish
    /// marker the summary may be cut, so it is incomplete.
    #[test]
    fn cli_summaries_without_a_successful_finish_are_incomplete() {
        let claude_text = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}}"#;
        type Parse = fn(&str) -> Result<CliSummary, ProviderError>;
        let cases: [(&str, Parse, String); 4] = [
            (
                "claude, no result",
                parse_claude_summary,
                claude_text.to_string(),
            ),
            (
                "claude, result without success subtype",
                parse_claude_summary,
                format!(
                    "{claude_text}\n{}",
                    r#"{"type":"result","is_error":false,"result":"partial"}"#
                ),
            ),
            (
                "codex, no turn.completed",
                parse_codex_summary,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"partial"}}"#
                    .to_string(),
            ),
            (
                "opencode, no step_finish",
                parse_opencode_summary,
                r#"{"type":"text","part":{"text":"partial"}}"#.to_string(),
            ),
        ];
        for (case, parse, stdout) in cases {
            let error = parse(&stdout).unwrap_err();
            assert!(error.is_incomplete_stream(), "{case}: {error}");
        }
    }

    /// A budget stop the CLI reports is passed on for the summary check to
    /// reject, wherever the CLI reports it, as is any other unfinished one.
    #[test]
    fn cli_summaries_report_the_budget_stop() {
        let claude_result = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"cut"}}}
{"type":"result","subtype":"success","is_error":false,"result":"cut","stop_reason":"max_tokens"}"#;
        let claude_delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"cut"}}}
{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}}
{"type":"result","subtype":"success","is_error":false,"result":"cut"}"#;
        let claude_window = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"cut"}}}
{"type":"result","subtype":"success","is_error":false,"result":"cut","stop_reason":"model_context_window_exceeded"}"#;
        let opencode = r#"{"type":"text","part":{"text":"cut"}}
{"type":"step_finish","part":{"type":"step-finish","reason":"length"}}"#;
        let opencode_error = r#"{"type":"text","part":{"text":"cut"}}
{"type":"step_finish","part":{"type":"step-finish","reason":"error"}}"#;
        for (parse, stdout, reason) in [
            (
                parse_claude_summary as fn(&str) -> _,
                claude_result,
                "max_tokens",
            ),
            (parse_claude_summary, claude_delta, "max_tokens"),
            (
                parse_claude_summary,
                claude_window,
                "model_context_window_exceeded",
            ),
            (parse_opencode_summary, opencode, "length"),
            (parse_opencode_summary, opencode_error, "error"),
        ] {
            let summary = parse(stdout).unwrap();
            assert_eq!(summary.stop_reason.as_deref(), Some(reason), "{stdout}");
            assert!(crate::assistant::compaction::unusable_stop_reason(reason).is_some());
        }
    }

    #[test]
    fn parse_claude_summary_errors_even_with_partial_text() {
        let stdout = r#"
{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}}
{"type":"result","is_error":true,"error":"context limit"}
"#;

        let err = parse_claude_summary(stdout).unwrap_err().to_string();

        assert!(err.contains("context limit"), "got: {err}");
    }

    #[test]
    fn parse_codex_summary_errors_even_after_agent_message() {
        let stdout = r#"
{"type":"item.completed","item":{"type":"agent_message","text":"partial summary"}}
{"type":"turn.failed","error":{"message":"input too large"}}
"#;

        let err = parse_codex_summary(stdout).unwrap_err().to_string();

        assert!(err.contains("input too large"), "got: {err}");
    }

    #[test]
    fn parse_opencode_summary_errors_even_after_text() {
        let stdout = r#"
{"type":"text","part":{"text":"partial summary"}}
{"type":"error","message":"provider failed"}
"#;

        let err = parse_opencode_summary(stdout).unwrap_err().to_string();

        assert!(err.contains("provider failed"), "got: {err}");
    }

    /// A prompt bigger than any pipe buffer, which is the whole point of
    /// these tests; production prompts reach the standalone allowance
    /// (183,616 tokens on an unknown route), several times this.
    #[cfg(unix)]
    fn oversized_prompt() -> String {
        "x".repeat(96_300)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_summary_survives_a_child_that_writes_before_reading() {
        // The reachable deadlock shape, at the real prompt size: the child
        // fills its own 64 KiB stdout pipe before it drains stdin, so nothing
        // moves unless we are reading while we write.
        let prompt = oversized_prompt();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("head -c 70000 /dev/zero; exec cat");

        let output = tokio::time::timeout(
            Duration::from_secs(30),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                &prompt,
                CLI_SUMMARY_TIMEOUT,
                &mut None,
            ),
        )
        .await
        .expect("writing and draining must be concurrent, not sequential")
        .expect("the child should succeed");

        assert_eq!(output.len(), prompt.len() + 70_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_summary_times_out_while_the_prompt_is_still_being_written() {
        // A child that never reads stdin blocks our write forever; the timeout
        // has to cover the write, not just `wait()`.
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("sleep 60");

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                &oversized_prompt(),
                Duration::from_millis(250),
                &mut None,
            ),
        )
        .await
        .expect("the timeout must fire even though the write never finished");

        match result {
            Err(ProviderError::RequestFailed(message)) => {
                assert!(
                    message.contains("timed out"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected a timeout error, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_summary_is_bounded_when_a_grandchild_holds_the_pipes_open() {
        // The child exits immediately but leaves a backgrounded grandchild
        // holding the write end of both pipes, so `read_to_end` never sees EOF.
        // Two properties at once: the timeout still bounds the call, and the
        // cleanup kills the process *group* rather than the direct child - the
        // grandchild's marker must never appear.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-ran");
        let script = format!("( sleep 2; touch '{}' ) & exit 0", marker.to_str().unwrap());
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(&script);

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                "small prompt",
                Duration::from_millis(250),
                &mut None,
            ),
        )
        .await
        .expect("an inherited pipe must not outlive the timeout");

        match result {
            Err(ProviderError::RequestFailed(message)) => {
                assert!(
                    message.contains("timed out"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected a timeout error, got {other:?}"),
        }

        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !marker.exists(),
            "grandchild survived the timeout - its process group was not reaped"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_cli_summary_kills_its_process_group() {
        // The compaction deadline or a Stop drops the exchange from outside,
        // before its own timeout: helpers must not outlive it.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-ran");
        let script = format!(
            "( sleep 2; touch '{}' ) & sleep 60",
            marker.to_str().unwrap()
        );
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(&script);

        let abandoned = tokio::time::timeout(
            Duration::from_millis(250),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                "small prompt",
                Duration::from_secs(30),
                &mut None,
            ),
        )
        .await;
        assert!(abandoned.is_err(), "the outer bound must fire first");

        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !marker.exists(),
            "grandchild survived the abandoned exchange"
        );
    }

    /// A helper that left the summarizer's process group survives the group
    /// kill and keeps writing to the stdout it inherited. Abandoning the
    /// exchange must close our read end anyway: a reader left running
    /// elsewhere would keep the pipe, and its buffers, alive for as long as
    /// the helper runs. The helper's writes then fail, which it records.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_abandoned_cli_summary_closes_pipes_a_helper_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pipe-closed");
        let helper = dir.path().join("helper.sh");
        // The inner loop ends on its own after about 20 s with status 0; a
        // write to a pipe nobody reads kills it (SIGPIPE) or fails, either
        // way a non-zero status.
        std::fs::write(
            &helper,
            "sh -c 'i=0; while [ $i -lt 400 ]; do echo x || exit 1; sleep 0.05; i=$((i+1)); done' || touch \"$1\"\n",
        )
        .unwrap();
        let script = format!(
            "setsid sh '{}' '{}' & sleep 60",
            helper.to_str().unwrap(),
            marker.to_str().unwrap()
        );
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(&script);

        let abandoned = tokio::time::timeout(
            Duration::from_millis(500),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                "small prompt",
                Duration::from_secs(30),
                &mut None,
            ),
        )
        .await;
        assert!(abandoned.is_err(), "the outer bound must fire first");

        let closed_by = tokio::time::Instant::now() + Duration::from_secs(5);
        while !marker.exists() && tokio::time::Instant::now() < closed_by {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            marker.exists(),
            "the helper could still write: the abandoned exchange left its pipe open"
        );
    }

    /// Counts are kept once the `result` line is complete, however the
    /// process ends. A newline completes it, or the end of the output.
    #[cfg(unix)]
    #[tokio::test]
    async fn usage_claude_summary_keeps_reported_counts_when_the_process_fails() {
        use crate::assistant::usage;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let init = r#"{"type":"system","subtype":"init","claude_code_version":"2.1.355"}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","result_index":0,"model_usage_since_last_result":{"m":{"inputTokens":100,"cacheCreationInputTokens":200,"cacheReadInputTokens":300,"outputTokens":80}},"usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":300,"output_tokens":80}}"#;
        let init = &format!("{init}\n");
        let line = &format!("{result}\n");
        let rejected = &line.replace(r#""is_error":false"#, r#""is_error":true"#);
        let conflicting = &line.replace(r#"{"m":"#, r#"{"n":"#);
        let another = &line.replace(r#""result_index":0"#, r#""result_index":1"#);
        let unnumbered = &line.replace(r#""result_index":0,"#, "");
        let open = &format!("\"{}\"", "x".repeat(1 << 20));
        let oversized = &format!("{open}\n");
        for (run, stdout, end) in [
            ("finished", format!("{init}{line}"), "exit 0"),
            ("ended by EOF", format!("{init}{result}"), "exit 0"),
            ("cut off", format!("{init}{result}"), "sleep 60"),
            ("rejected", format!("{init}{rejected}"), "exit 0"),
            ("failed", format!("{init}{line}"), "exit 3"),
            ("timed out", format!("{init}{line}"), "sleep 60"),
            ("dropped", format!("{init}{line}"), "sleep 60"),
            ("unreported", init.clone(), "sleep 60"),
            ("conflict", format!("{init}{line}{conflicting}"), "exit 0"),
            (
                "two more",
                format!("{init}{line}{unnumbered}{another}"),
                "exit 0",
            ),
            ("another first", format!("{init}{another}{line}"), "exit 0"),
            ("unnumbered", format!("{init}{unnumbered}{line}"), "exit 0"),
            ("long first", format!("{oversized}{init}{line}"), "exit 0"),
            ("long last", format!("{init}{line}{oversized}"), "exit 0"),
            ("long open", format!("{init}{line}{open}"), "sleep 60"),
            ("no init", format!("{line}{another}{oversized}"), "exit 0"),
        ] {
            // Seconds until the exchange times out and until its caller drops it.
            let (timeout, deadline) = match (run, end) {
                ("dropped", _) => (30, 2),
                (_, "sleep 60") => (2, 60),
                _ => (30, 60),
            };
            let dir = tempfile::tempdir().unwrap();
            let output = dir.path().join("output");
            std::fs::write(&output, &stdout).unwrap();
            let mut command = tokio::process::Command::new("sh");
            command
                .arg("-c")
                .arg(format!("cat >/dev/null; cat \"$1\"; {end}"))
                .arg("sh")
                .arg(&output);
            let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID);
            let scope = usage::dispatched(&pool, "s", Some(run), "auto", &connection).await;
            let summary = run_cli_summary(
                CliRuntime::ClaudeCode,
                command,
                "prompt",
                Duration::from_secs(timeout),
            );
            let deadline = tokio::time::Instant::now() + Duration::from_secs(deadline);
            let delivered = scope
                .run(usage::summary_call(deadline, summary))
                .await
                .and_then(Result::ok)
                .map(|summary| summary.text);
            let accepted = end == "exit 0" && run != "rejected";
            assert_eq!(delivered.as_deref(), accepted.then_some("ok"));
        }
        usage::drain(&pool).await;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT concat_ws(' ', run_id || ':', outcome, reported_model, gap, input || '/' || output)
             FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                "finished: ok m 600/80",
                "ended by EOF: ok m 600/80",
                "cut off: error interrupted",
                "rejected: error m 600/80",
                "failed: error m 600/80",
                "timed out: error m 600/80",
                "dropped: error m 600/80",
                "unreported: error interrupted",
                "conflict: ok m 600/80",
                "two more: ok m 600/80",
                "two more: ok ambiguous",
                "another first: ok ambiguous",
                "unnumbered: ok ambiguous",
                "long first: ok ambiguous",
                "long last: ok m 600/80",
                "long last: ok ambiguous",
                "long open: error m 600/80",
                "long open: error ambiguous",
                "no init: ok unsupported",
            ]
        );
    }

    /// A line is too long from its first byte over 1 MiB, not counting the
    /// newline, even if the caller gives up before it ends.
    #[tokio::test]
    async fn usage_claude_summary_notices_a_long_line_before_it_ends() {
        use crate::assistant::usage;
        use futures::FutureExt;
        const LIMIT: usize = 1 << 20;
        const BEFORE: i64 = 1_796_169_599_900;
        const AFTER: i64 = 1_796_169_602_000;
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let init = r#"{"type":"system","subtype":"init","claude_code_version":"2.1.355"}"#;
        let result = r#"{"type":"result","result_index":0,"model_usage_since_last_result":{"m":{"inputTokens":100,"cacheCreationInputTokens":200,"cacheReadInputTokens":300,"outputTokens":80}}}"#;
        let padding = " ".repeat(LIMIT - result.len());
        let connection = cli_connection(CLAUDE_CODE_PROVIDER_ID);
        for (run, stdout) in [
            ("full result", format!("{init}\n{result}{padding}\n")),
            (
                "full line",
                format!("{init}\n{result}\n{}", "x".repeat(LIMIT)),
            ),
            (
                "long line",
                format!("{init}\n{result}\n{}", "x".repeat(LIMIT + 1)),
            ),
            ("long first", format!("{init}\n{}", "x".repeat(LIMIT + 1))),
        ] {
            let scope = usage::dispatched(&pool, "s", Some(run), "auto", &connection).await;
            let mut observation = scope.cli();
            // The writer stays open, so the reader never sees the end.
            let (mut writer, reader) = tokio::io::duplex(4 * LIMIT);
            writer.write_all(stdout.as_bytes()).await.unwrap();
            {
                let mut read = Box::pin(read_stdout(reader, observation.as_mut()));
                let read = usage::TEST_TIME.sync_scope(BEFORE, || read.as_mut().now_or_never());
                assert!(read.is_none());
            }
            usage::TEST_TIME.sync_scope(AFTER, || usage::finish(&mut observation, "cancelled"));
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT concat_ws(' ', run_id || ':', gap, input || '/' || output), received_ms
             FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                "full result: 600/80",
                "full line: 600/80",
                "long line: 600/80",
                "long line: ambiguous",
                "long first: ambiguous",
            ]
            .map(|row| (row.to_owned(), BEFORE))
        );
    }

    #[test]
    fn the_cli_summary_bound_matches_the_attempt_deadline() {
        assert_eq!(
            CLI_SUMMARY_TIMEOUT,
            crate::assistant::compaction::ATTEMPT_DEADLINE
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_summary_reports_the_child_failure_not_the_broken_pipe() {
        // Exiting before reading the prompt breaks our write; the useful
        // diagnosis is the child's own stderr, not "Failed to write prompt".
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("echo 'boom' >&2; exit 3");

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                &oversized_prompt(),
                CLI_SUMMARY_TIMEOUT,
                &mut None,
            ),
        )
        .await
        .expect("an early exit must not hang the write");

        match result {
            Err(ProviderError::RequestFailed(message)) => {
                assert!(message.contains("boom"), "unexpected message: {message}");
                assert!(
                    message.contains("exited with status"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected the child failure, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_summary_reports_a_write_failure_when_the_child_claims_success() {
        // Success on input the child never received is not success: it would
        // summarize a prompt that was never delivered.
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("exit 0");

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_cli_json_command(
                CliRuntime::Codex,
                command,
                &oversized_prompt(),
                CLI_SUMMARY_TIMEOUT,
                &mut None,
            ),
        )
        .await
        .expect("a silent early exit must not hang the write");

        match result {
            Err(ProviderError::RequestFailed(message)) => {
                assert!(
                    message.contains("Failed to write prompt"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected a write failure, got {other:?}"),
        }
    }
}
