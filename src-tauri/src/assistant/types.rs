use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::assistant::providers::failure::{FailureKind, ProviderFailure};
use crate::assistant::workspace_tasks_repo::TaskStatus;
use crate::config::workspace_config::AgentAvatarRef;

pub type SessionId = String;
pub type MessageId = String;
pub type RunId = String;
pub type ToolCallId = String;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum ProtocolFamily {
    OpenAiCompatible,
    Anthropic,
    Custom,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum AuthMode {
    SubscriptionLogin,
    SubscriptionApiKey,
    DeveloperApiKey,
    WorkspaceToken,
}

impl std::fmt::Display for AuthMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthMode::SubscriptionLogin => write!(f, "subscription_login"),
            AuthMode::SubscriptionApiKey => write!(f, "subscription_api_key"),
            AuthMode::DeveloperApiKey => write!(f, "developer_api_key"),
            AuthMode::WorkspaceToken => write!(f, "workspace_token"),
        }
    }
}

/// How hard a model thinks before it answers. The settings file and every
/// provider CLAI sends a level to use these same words.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "bindings.ts")]
pub enum ThinkingLevel {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::XHigh => "xhigh",
            ThinkingLevel::Max => "max",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum RunStatus {
    Queued,
    Running,
    WaitingForTool,
    Completed,
    CompletedWithWarnings,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub fn is_active(&self) -> bool {
        match self {
            Self::Queued | Self::Running | Self::WaitingForTool => true,
            Self::Completed | Self::CompletedWithWarnings | Self::Failed | Self::Cancelled => false,
        }
    }

    pub fn is_terminal(&self) -> bool {
        !self.is_active()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum RunTrigger {
    UserMessage,
    Scheduled,
    ManualAutomation,
    WorkspaceTask,
    /// Started by the dispatcher for pending session signals.
    SignalWake,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WorkspaceAgentSummary {
    pub id: String,
    pub display_name: String,
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SessionContext {
    /// The agent that owns this session; its configuration is resolved when
    /// each run starts (`assistant::run_context`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_session_id: Option<String>,
    /// The provider connection that owns `cli_session_id`. A session id is
    /// meaningful only to the CLI, and the account, that created it, so
    /// switching connections must NOT reuse it. Sessions recorded before
    /// connections owned them hold the CLI protocol id; older ones `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_session_provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantSession {
    pub id: SessionId,
    pub context: SessionContext,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum ContentPart {
    Text {
        text: String,
    },
    /// Model "reasoning" / "thinking" content. OpenAI's o1/kimi/etc.
    /// stream this via `choices[0].delta.reasoning_content`; Anthropic
    /// streams it via `thinking` content blocks. We store it as a
    /// first-class content part so we can echo it back to providers
    /// that require it (LiteLLM-fronted OpenAI rejects assistant
    /// tool_call messages with `thinking enabled but reasoning_content
    /// missing` when this is absent).
    ///
    /// `signature` carries the Anthropic extended-thinking signature
    /// (from `signature_delta`). It must be replayed verbatim alongside
    /// the text when this block is sent back in history — required for
    /// tool-use turns, and improves output quality for MiniMax over the
    /// Anthropic protocol. `None` for providers that don't sign thinking
    /// (OpenAI `reasoning_content`, CLI-backed agents). Thinking blocks are
    /// kept in arrival order and each retains its own signature, so a turn
    /// with multiple (or interleaved) thinking blocks round-trips correctly.
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolUse {
        tool_call_id: ToolCallId,
        /// The id the provider gave this call, which requests to the provider
        /// carry in place of `tool_call_id`. `None` for calls stored before
        /// this field and calls whose CLI does not report the model's id,
        /// such as `codex exec`, which reuses its item ids.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_call_id: Option<String>,
        tool_name: String,
        #[serde(default)]
        arguments: serde_json::Value,
        /// Gemini's opaque `thought_signature` for this call, replayed
        /// verbatim on the same call. Gemini 3 and 4 reject a tool-call
        /// follow-up without it; of parallel calls only the first has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolResult {
        tool_call_id: ToolCallId,
        /// See `ToolUse::provider_call_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_call_id: Option<String>,
        payload: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed_at: Option<i64>,
    },
    /// An image: attached by the user, or in a Tool message the picture
    /// `view_image` showed. Bytes live on disk (see `assistant::images`);
    /// this part only carries a lightweight reference so `content_json` and
    /// the DB stay small and history replay does not re-embed megabytes of
    /// base64. CLI transports pass `path` directly (codex `--image`, claude
    /// image block); HTTP API transports read the file and base64-encode at
    /// send time. Gated by `connection_supports_images` — never constructed
    /// for a connection whose active model lacks vision.
    Image {
        /// Stable id for this image part (also the on-disk file stem).
        id: String,
        /// Path to the stored file, relative to the image-store root.
        path: String,
        /// MIME type, e.g. `image/png`.
        media_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
}

/// The id a provider request carries for a tool call and its result.
pub fn wire_call_id<'part>(
    tool_call_id: &'part str,
    provider_call_id: Option<&'part str>,
) -> &'part str {
    provider_call_id.unwrap_or(tool_call_id)
}

/// A new id for one tool invocation. Providers choose their call ids freely
/// and may repeat them, so CLAI never uses one to identify an invocation.
pub fn new_tool_call_id() -> ToolCallId {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantMessage {
    pub id: MessageId,
    pub session_id: SessionId,
    pub role: MessageRole,
    pub content: Vec<ContentPart>,
    pub created_at: i64,
    #[serde(default)]
    pub order_key: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub origin: MessageOrigin,
}

/// Who wrote a message. Everything a person typed, and every row a run
/// writes, is `User`; agent and task origins mark automated events.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "bindings.ts")]
pub enum MessageOrigin {
    #[default]
    User,
    /// Written by another agent's run, e.g. a task assignment.
    Agent {
        agent: Box<AgentRefSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_address: Option<String>,
    },
    /// The outcome of one cycle of a task this session assigned.
    Task {
        task_id: String,
        agent: Box<AgentRefSnapshot>,
        title: String,
        cycle_no: i64,
        status: TaskStatus,
    },
    /// Sent by the main agent of a connected workspace.
    Workspace { workspace_id: String, title: String },
    /// The outcome of one cycle of a task this session gave to a connected
    /// workspace.
    WorkspaceTask {
        workspace_id: String,
        workspace_title: String,
        task_id: String,
        title: String,
        cycle_no: i64,
        status: TaskStatus,
    },
}

/// An agent as it was when the message was written; never regenerated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AgentRefSnapshot {
    pub workspace_agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_definition_id: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<AgentAvatarRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantMessageCursor {
    pub session_id: SessionId,
    pub created_at: i64,
    #[serde(default)]
    pub order_key: i64,
    pub message_id: MessageId,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantMessagePage {
    pub messages: Vec<AssistantMessage>,
    #[serde(default)]
    pub tool_calls: Vec<ToolInvocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<AssistantMessageCursor>,
    pub has_more: bool,
    /// Total number of messages in the session — not just this page. Lets the
    /// UI show a true conversation count while only a window of messages is
    /// loaded.
    #[serde(default)]
    pub total_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantRun {
    pub id: RunId,
    pub session_id: SessionId,
    pub status: RunStatus,
    pub trigger: RunTrigger,
    pub connection_id: String,
    pub protocol_id: String,
    pub model_id: String,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What a failed run's provider error asks of the user; `None` when the
    /// failure was not classified, and for runs that predate classification.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error_kind: Option<FailureKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum CompactionTrigger {
    Manual,
    Automatic,
    ErrorRecovery,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum CompactionStrategy {
    LocalSummary,
    SessionRotationSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum CompactionStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AssistantCompaction {
    pub id: String,
    pub session_id: SessionId,
    pub trigger: CompactionTrigger,
    pub strategy: CompactionStrategy,
    pub status: CompactionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_from_message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_to_message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_message_id: Option<MessageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_run_id: Option<RunId>,
    pub protocol_id: String,
    pub model_id: String,
    pub input_message_count: i64,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum ToolCallStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ToolResultSummary {
    pub text: String,
    pub tone: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ToolInvocation {
    pub id: ToolCallId,
    pub run_id: RunId,
    pub session_id: SessionId,
    pub tool_name: String,
    pub params: serde_json::Value,
    pub status: ToolCallStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<ToolResultSummary>,
    #[serde(default)]
    pub has_full_result: bool,
    #[serde(default)]
    pub has_full_input: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    /// See `ContentPart::ToolUse::provider_call_id`. Not sent to the UI,
    /// which knows a call by `id` alone.
    #[serde(skip)]
    pub provider_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ProviderConnection {
    pub id: String,
    pub name: String,
    /// Wire/execution protocol adapter key: openai | anthropic | claude-code |
    /// codex | opencode. Drives adapter/CLI dispatch.
    ///
    /// `#[serde(default)]` so a *legacy* config (which stored the protocol
    /// under the old `providerId` key, now absorbed by the brand `provider_id`
    /// field below) still deserializes instead of crashing the app on load.
    /// `ConfigManager` backfills it in memory — see `normalize_provider_connections`.
    #[serde(default)]
    pub protocol_id: String,
    /// Brand/catalog id (`openai`, `ollama`, `minimax`, `claude-code`,
    /// …) — the `ProviderCatalogEntry::id` this connection was created from.
    /// Drives the logo, display grouping, and per-provider quirk data. For a
    /// vanilla OpenAI/Anthropic or CLI connection, brand == protocol value.
    #[serde(default)]
    pub provider_id: String,
    pub auth_mode: AuthMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub secret_ref: String,
    pub model_id: String,
    /// Sent with every request of the connection, except OpenCode's. `None`
    /// sends nothing, which leaves the provider's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// Environment variables for a CLI-backed connection's process (e.g.
    /// `CLAUDE_CONFIG_DIR` to pick an account). Secret entries carry only a
    /// vault `secretRef`, never the value. CLAI's own variables win over
    /// these; see `providers::cli::cli_command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<crate::config::McpEnvVar>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ProviderDescriptor {
    pub id: String,
    pub display_name: String,
    pub protocol_family: ProtocolFamily,
    #[serde(default)]
    pub supported_auth_modes: Vec<AuthMode>,
    pub configurable_base_url: bool,
    #[serde(default)]
    pub is_cli_backed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ModelInfo {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub supports_tools: bool,
    /// Whether this model accepts image input (vision). Drives capability
    /// gating of the composer's image-attach affordance: the UI only offers
    /// pasting/attaching images when the active connection's selected model
    /// reports `true`. Mirrors `supports_tools`.
    #[serde(default)]
    pub supports_images: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInputMessage {
    pub role: MessageRole,
    pub content: Vec<ContentPart>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
pub struct CompletionRequest {
    pub run_id: RunId,
    pub session_id: SessionId,
    pub model_id: String,
    pub messages: Vec<ProviderInputMessage>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Inline image bytes for this request, keyed by `ContentPart::Image.id`.
    /// Resolved from disk by the engine only for connections that accept images
    /// (otherwise empty). Never persisted or sent to the frontend — it carries
    /// megabytes of base64 that belong only on the outbound provider request.
    #[serde(skip, default)]
    pub images: std::collections::HashMap<String, ResolvedImage>,
}

/// An image resolved to inline base64 for a single outbound provider request.
/// Built by the engine from a `ContentPart::Image`'s on-disk file; the content
/// model itself only stores a lightweight file reference (see `image_store`).
#[derive(Debug, Clone)]
pub struct ResolvedImage {
    /// Canonical MIME type (e.g. `image/png`).
    pub media_type: String,
    /// Standard-base64-encoded file bytes.
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationDraft {
    pub tool_call_id: ToolCallId,
    /// See `ContentPart::ToolUse::provider_call_id`.
    pub provider_call_id: String,
    pub tool_name: String,
    pub params: serde_json::Value,
    /// See `ContentPart::ToolUse::thought_signature`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

impl ToolInvocationDraft {
    /// A call the provider reported, as a new invocation with its own id.
    pub fn new(
        provider_call_id: String,
        tool_name: String,
        params: serde_json::Value,
        thought_signature: Option<String>,
    ) -> Self {
        Self {
            tool_call_id: new_tool_call_id(),
            provider_call_id,
            tool_name,
            params,
            thought_signature,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderEvent {
    MessageStart,
    TextDelta {
        text: String,
    },
    /// Streamed "reasoning"/"thinking" text. Engines append to a
    /// `ContentPart::Thinking` block on the assistant message under
    /// construction. The same content gets serialized back on outbound
    /// so providers that enforce its presence (LiteLLM/OpenAI o1/kimi)
    /// accept the conversation history.
    ThinkingDelta {
        text: String,
    },
    /// Cryptographic signature for the preceding thinking block
    /// (Anthropic `signature_delta`). Arrives once, after the thinking
    /// text. Engines attach it to the finalized `ContentPart::Thinking`
    /// so it can be replayed verbatim in history.
    ThinkingSignature {
        signature: String,
    },
    ToolCallDelta {
        tool_call_id: ToolCallId,
        partial: serde_json::Value,
    },
    ToolCallReady {
        tool_call: ToolInvocationDraft,
    },
    /// Why the provider stopped generating, when it reports one, verbatim:
    /// Anthropic `message_delta.delta.stop_reason`, OpenAI
    /// `choices[0].finish_reason`. `max_tokens` / `length` mean the output
    /// was cut at its token budget: compaction rejects such a summary, and a
    /// turn cut before any text or tool call fails.
    StopReason {
        reason: String,
    },
    MessageComplete,
    /// An error the provider reported inside the stream, classified by the
    /// adapter that parsed it.
    ProviderError {
        failure: ProviderFailure,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Connections saved before `env` and `thinkingLevel` existed load with
    /// neither, and saving them again writes them back without the fields.
    #[test]
    fn provider_connection_without_env_round_trips_unchanged() {
        let stored = serde_json::json!({
            "id": "abc",
            "name": "Claude Code",
            "protocolId": "claude-code",
            "providerId": "claude-code",
            "authMode": "subscription_login",
            "secretRef": "provider-connection::abc",
            "modelId": "default",
            "enabled": true,
            "createdAt": 1,
            "updatedAt": 2
        });
        let connection: ProviderConnection = serde_json::from_value(stored.clone()).unwrap();
        assert!(connection.env.is_empty());
        assert!(connection.thinking_level.is_none());
        assert_eq!(serde_json::to_value(&connection).unwrap(), stored);
    }

    #[test]
    fn provider_connection_thinking_level_round_trips() {
        for level in ["low", "medium", "high", "xhigh", "max"] {
            let stored = serde_json::json!({
                "id": "abc",
                "name": "Claude Code",
                "protocolId": "claude-code",
                "providerId": "claude-code",
                "authMode": "subscription_login",
                "secretRef": "provider-connection::abc",
                "modelId": "default",
                "thinkingLevel": level,
                "enabled": true,
                "createdAt": 1,
                "updatedAt": 2
            });
            let connection: ProviderConnection = serde_json::from_value(stored.clone()).unwrap();
            assert_eq!(connection.thinking_level.unwrap().to_string(), level);
            assert_eq!(serde_json::to_value(&connection).unwrap(), stored);
        }
    }

    /// Tool calls stored before thought signatures existed load without
    /// one and are written back unchanged.
    #[test]
    fn tool_use_without_thought_signature_round_trips_unchanged() {
        let stored = serde_json::json!({
            "type": "tool_use",
            "tool_call_id": "call-1",
            "tool_name": "bash_exec",
            "arguments": { "cmd": "ls" }
        });
        let part: ContentPart = serde_json::from_value(stored.clone()).unwrap();
        assert!(matches!(
            &part,
            ContentPart::ToolUse {
                thought_signature: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&part).unwrap(), stored);
    }

    #[test]
    fn finished_run_statuses_are_terminal() {
        for status in [
            RunStatus::Completed,
            RunStatus::CompletedWithWarnings,
            RunStatus::Failed,
            RunStatus::Cancelled,
        ] {
            assert!(status.is_terminal(), "{status:?}");
        }
        for status in [
            RunStatus::Queued,
            RunStatus::Running,
            RunStatus::WaitingForTool,
        ] {
            assert!(!status.is_terminal(), "{status:?}");
        }
    }

    #[test]
    fn image_content_part_round_trips_with_type_tag() {
        let part = ContentPart::Image {
            id: "img-1".to_string(),
            path: "imgs/img-1.png".to_string(),
            media_type: "image/png".to_string(),
            filename: Some("paste.png".to_string()),
            width: Some(640),
            height: None,
        };
        let json = serde_json::to_value(&part).unwrap();
        // Internally tagged + snake_case: variant serializes as {"type":"image",...}.
        assert_eq!(json["type"], "image");
        assert_eq!(json["media_type"], "image/png");
        // None fields are skipped, present fields survive.
        assert_eq!(json["filename"], "paste.png");
        assert_eq!(json["width"], 640);
        assert!(json.get("height").is_none());

        let back: ContentPart = serde_json::from_value(json).unwrap();
        match back {
            ContentPart::Image {
                id,
                media_type,
                height,
                ..
            } => {
                assert_eq!(id, "img-1");
                assert_eq!(media_type, "image/png");
                assert_eq!(height, None);
            }
            other => panic!("expected Image, got {other:?}"),
        }
    }

    #[test]
    fn session_context_ignores_removed_keys() {
        let with_removed: SessionContext = serde_json::from_str(
            r#"{"workspaceId":"ws-1","agentWorkspaceId":"ws-1","mcpServerIds":["clai"],
                "toolScopes":["web"],"execution":{"web":{"enabled":true}},
                "automationId":"main","automationName":"Main",
                "workspaceAgents":[{"id":"a","agentDefinitionId":"a","displayName":"A",
                    "role":"member","isDefault":false}],
                "cliSessionId":"cli-1","cliSessionProvider":"claude",
                "interAgentCall":{"callerAgentId":"a","depth":1}}"#,
        )
        .unwrap();
        let without: SessionContext = serde_json::from_str(
            r#"{"automationId":"main","cliSessionId":"cli-1","cliSessionProvider":"claude"}"#,
        )
        .unwrap();
        assert_eq!(with_removed, without);
        let rewritten = serde_json::to_string(&with_removed).unwrap();
        assert_eq!(
            rewritten,
            r#"{"automationId":"main","cliSessionId":"cli-1","cliSessionProvider":"claude"}"#
        );
    }
}
