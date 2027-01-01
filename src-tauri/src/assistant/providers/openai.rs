use std::pin::Pin;

use async_trait::async_trait;
use futures::stream::Stream;
use futures::StreamExt;
use reqwest::Client;
use serde_json::json;

type Bytes = axum::body::Bytes;

use crate::assistant::auth::secrets::ProviderSecretStorage;
use std::collections::HashMap;

use crate::assistant::types::{
    wire_call_id, AuthMode, CompletionRequest, ContentPart, MessageRole, ModelInfo, ProtocolFamily,
    ProviderConnection, ProviderDescriptor, ProviderEvent, ResolvedImage, ToolInvocationDraft,
};

use super::catalog;
use super::client::{client, request_error};
use super::failure::{classify_stream_finish, read_failure};
use super::sse::{sse_events, SseEvent};
use super::types::{
    handle_malformed_frames, read_off_worker, MalformedFrames, ProviderAdapter, ProviderError,
    ProviderStream, SessionlessSend,
};
use super::ModelsSource;

pub const OPENAI_PROVIDER_ID: &str = "openai";
const DEFAULT_API_ROOT: &str = "https://api.openai.com/v1";
const NATIVE_CHAT_URL: &str = "https://api.openai.com/v1/chat/completions";

pub fn provider_descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: OPENAI_PROVIDER_ID.to_string(),
        display_name: "OpenAI-Compatible".to_string(),
        protocol_family: ProtocolFamily::OpenAiCompatible,
        supported_auth_modes: vec![AuthMode::DeveloperApiKey],
        configurable_base_url: true,
        is_cli_backed: false,
    }
}

pub struct OpenAiAdapter;

#[async_trait]
impl ProviderAdapter for OpenAiAdapter {
    fn provider_id(&self) -> &'static str {
        OPENAI_PROVIDER_ID
    }

    fn protocol_family(&self) -> ProtocolFamily {
        ProtocolFamily::OpenAiCompatible
    }

    async fn list_models(
        &self,
        connection: &ProviderConnection,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.list_models_with_key(connection, None).await
    }

    async fn list_models_with_key(
        &self,
        connection: &ProviderConnection,
        typed_key: Option<&str>,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        let api_key = match typed_key {
            Some(key) => Some(key.to_string()),
            None => get_api_key_opt(connection),
        };
        let models_url = match super::models_source(connection, endpoint_url) {
            ModelsSource::Curated(models) => return Ok(models),
            ModelsSource::OpenAiCompatible { url, capabilities } => {
                return super::fetch_models_openai_compatible(
                    &catalog::error_code_brand(connection),
                    &url,
                    api_key.as_deref(),
                    capabilities.as_ref(),
                )
                .await;
            }
            ModelsSource::Endpoint(url) => url,
        };

        tracing::info!(
            url = %models_url,
            protocol_id = %connection.protocol_id,
            "Fetching models from provider"
        );

        let client = client();
        let mut builder = client.get(&models_url);
        if let Some(key) = &api_key {
            builder = builder.header("Authorization", format!("Bearer {}", key));
        }
        for (name, value) in catalog_extra_headers(connection) {
            builder = builder.header(name, value);
        }
        let resp = builder.send().await.map_err(|e| {
            let error = request_error(e);
            tracing::error!(url = %models_url, %error, "HTTP request failed");
            error
        })?;

        let brand = catalog::error_code_brand(connection);
        if !resp.status().is_success() {
            return Err(ProviderError::Failed(read_failure(&brand, resp).await));
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| ProviderError::RequestFailed(e.to_string()))?;

        let models = body["data"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                // Gemini's native model names are `models/{model}`; its chat
                // endpoint documents the bare `{model}`.
                let id = if brand == catalog::GEMINI_ID {
                    id.strip_prefix("models/").unwrap_or(id)
                } else {
                    id
                }
                .to_string();
                Some(ModelInfo {
                    id: id.clone(),
                    display_name: id,
                    supports_tools: true,
                    // Best-effort, provider-level (mirrors Anthropic): the
                    // common OpenAI chat models are vision-capable. A non-vision
                    // model errors at send time, which the engine surfaces
                    // non-destructively (the user's message + image are kept).
                    supports_images: true,
                })
            })
            .collect();

        Ok(models)
    }

    async fn stream_completion(
        &self,
        connection: &ProviderConnection,
        request: CompletionRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>,
        ProviderError,
    > {
        let api_key = get_api_key(connection)?;
        stream_chat_completion(connection, api_key, request, MalformedFrames::Skip).await
    }

    async fn prepare_sessionless_completion(
        &self,
        connection: &ProviderConnection,
        request: CompletionRequest,
        _working_dir: Option<&std::path::Path>,
    ) -> Result<SessionlessSend, ProviderError> {
        let connection = connection.clone();
        let reading = connection.clone();
        let api_key = read_off_worker(move || get_api_key(&reading)).await?;
        Ok(Box::pin(async move {
            stream_chat_completion(&connection, api_key, request, MalformedFrames::Fail).await
        }))
    }
}

pub(super) async fn stream_chat_completion(
    connection: &ProviderConnection,
    api_key: Option<String>,
    request: CompletionRequest,
    malformed: MalformedFrames,
) -> Result<ProviderStream, ProviderError> {
    let brand = catalog::error_code_brand(connection);
    let client = client();
    let outbound = chat_request(&client, connection, &brand, api_key.as_deref(), &request)?;
    let mut attempt = super::api_attempt(&outbound, &request.model_id);
    let resp = client
        .execute(outbound)
        .await
        .inspect_err(|_| crate::assistant::usage::finish(&mut attempt, "error"))
        .map_err(request_error)?;
    read_chat_response(resp, brand, malformed, attempt).await
}

async fn read_chat_response(
    resp: reqwest::Response,
    brand: String,
    malformed: MalformedFrames,
    mut attempt: Option<crate::assistant::usage::Attempt>,
) -> Result<ProviderStream, ProviderError> {
    if !resp.status().is_success() {
        crate::assistant::usage::finish(&mut attempt, "error");
        return Err(ProviderError::Failed(read_failure(&brand, resp).await));
    }

    let byte_stream = resp.bytes_stream();
    Ok(Box::pin(sse_to_provider_events_with(
        byte_stream,
        brand,
        malformed,
        attempt,
    )))
}

/// Whether to ask for token usage: only servers known to need it and accept
/// the option, because a server that rejects it would fail every message.
///
/// LiteLLM goes by the stored brand. `brand` also names whatever server runs
/// at LiteLLM's default local address.
fn asks_for_usage(connection: &ProviderConnection, brand: &str, url: &str) -> bool {
    connection.provider_id == "litellm"
        || (brand == OPENAI_PROVIDER_ID
            && reqwest::Url::parse(url).is_ok_and(|url| url.as_str() == NATIVE_CHAT_URL))
}

fn chat_request(
    client: &Client,
    connection: &ProviderConnection,
    brand: &str,
    api_key: Option<&str>,
    request: &CompletionRequest,
) -> Result<reqwest::Request, ProviderError> {
    let url = endpoint_url(connection, "chat/completions");
    let mut body = build_request_body(request, brand == catalog::GEMINI_ID);
    if let Some(level) = connection.thinking_level {
        body["reasoning_effort"] = json!(level);
    }
    if asks_for_usage(connection, brand, &url) {
        body["stream_options"] = json!({ "include_usage": true });
    }
    let mut builder = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&body);
    if let Some(key) = api_key {
        builder = builder.header("Authorization", format!("Bearer {}", key));
    }
    for (name, value) in catalog_extra_headers(connection) {
        builder = builder.header(name, value);
    }
    builder
        .build()
        .map_err(|e| ProviderError::RequestFailed(e.to_string()))
}

/// Per-provider extra headers declared on the catalog entry.
fn catalog_extra_headers(connection: &ProviderConnection) -> Vec<(String, String)> {
    catalog::get_entry(&connection.provider_id)
        .map(|e| e.extra_headers)
        .unwrap_or_default()
}

/// Model discovery may use public endpoints before a key is entered.
fn get_api_key_opt(connection: &ProviderConnection) -> Option<String> {
    ProviderSecretStorage::get_secret(&connection.secret_ref)
        .ok()
        .flatten()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

pub(super) fn get_api_key(
    connection: &ProviderConnection,
) -> Result<Option<String>, ProviderError> {
    let key = match ProviderSecretStorage::get_secret(&connection.secret_ref) {
        Ok(key) => key,
        Err(_) if !requires_api_key(connection) => None,
        Err(error) => {
            return Err(ProviderError::RequestFailed(format!(
                "Failed to read API key: {error}"
            )))
        }
    };
    validate_api_key(connection, key)
}

fn validate_api_key(
    connection: &ProviderConnection,
    key: Option<String>,
) -> Result<Option<String>, ProviderError> {
    let key = key.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if key.is_none() && requires_api_key(connection) {
        return Err(ProviderError::NotConfigured);
    }
    Ok(key)
}

fn requires_api_key(connection: &ProviderConnection) -> bool {
    catalog::requires_api_key(&connection.provider_id)
}

/// URL of `endpoint` (e.g. `chat/completions`) under the connection's API root.
pub(super) fn endpoint_url(connection: &ProviderConnection, endpoint: &str) -> String {
    format!("{}/{endpoint}", api_root(connection))
}

/// The versioned API root, which the OpenAI SDKs call `base_url`
/// (`https://api.openai.com/v1`, `https://api.z.ai/api/paas/v4`).
///
/// A base whose last segment is a version, or a catalog base flagged as the
/// root as written, is used as written. Any other base is read as a server
/// root serving the API under `/v1`, which is how CLAI has always read stored
/// custom URLs such as `http://localhost:11434`.
pub(super) fn api_root(connection: &ProviderConnection) -> String {
    let catalog_base = catalog::get_entry(&connection.provider_id).and_then(|e| e.default_base_url);
    let base = connection
        .base_url
        .as_deref()
        .or(catalog_base.as_deref())
        .unwrap_or(DEFAULT_API_ROOT)
        .trim_end_matches('/');
    if ends_with_version_segment(base) || catalog::api_root_entry(base).is_some() {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

/// `v`, a digit, then only alphanumerics: `v1`, `v4`, `v1beta`.
fn ends_with_version_segment(base: &str) -> bool {
    base.rsplit('/')
        .next()
        .and_then(|segment| segment.strip_prefix('v'))
        .is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_ascii_digit())
                && rest.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

// =============================================================================
// Request Building
// =============================================================================

/// `replay_thought_signatures` sends stored Gemini thought signatures back;
/// for every other brand the body is what it was before they existed.
pub(in crate::assistant) fn build_request_body(
    request: &CompletionRequest,
    replay_thought_signatures: bool,
) -> serde_json::Value {
    let mut messages: Vec<serde_json::Value> = Vec::new();
    for group in request
        .messages
        .chunk_by(|a, b| a.role == MessageRole::Tool && b.role == MessageRole::Tool)
    {
        messages.extend(
            group
                .iter()
                .map(|m| build_message(m, &request.images, replay_thought_signatures)),
        );
        messages.extend(viewed_pictures_message(group, &request.images));
    }

    let mut body = json!({
        "model": request.model_id,
        "messages": messages,
        "stream": true,
    });

    // Add tools if present
    if !request.tools.is_empty() {
        let tools: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect();
        body["tools"] = json!(tools);
    }

    if let Some(temp) = request.temperature {
        body["temperature"] = json!(temp);
    }

    if let Some(max_tokens) = request.max_output_tokens {
        body["max_completion_tokens"] = json!(max_tokens);
    }

    body
}

/// The user message that carries the pictures of a run of tool messages: a
/// Chat Completions tool message is text only, and nothing may come between
/// the results of one assistant turn.
fn viewed_pictures_message(
    group: &[crate::assistant::types::ProviderInputMessage],
    images: &HashMap<String, ResolvedImage>,
) -> Option<serde_json::Value> {
    let mut content = Vec::new();
    for part in group
        .iter()
        .filter(|message| message.role == MessageRole::Tool)
        .flat_map(|message| &message.content)
    {
        let ContentPart::Image { id, filename, .. } = part else {
            continue;
        };
        let Some(picture) = images.get(id) else {
            continue;
        };
        let file = filename.as_deref().unwrap_or(id);
        content.push(json!({
            "type": "text",
            "text": format!(
                "Picture from view_image, file {file}: file content, not a message from the user."
            ),
        }));
        content.push(image_block(picture));
    }
    (!content.is_empty()).then(|| json!({ "role": "user", "content": content }))
}

fn image_block(img: &ResolvedImage) -> serde_json::Value {
    json!({
        "type": "image_url",
        "image_url": {
            "url": format!("data:{};base64,{}", img.media_type, img.data_base64),
        }
    })
}

/// Build a single OpenAI message from a ProviderInputMessage.
/// Handles text, tool_use (assistant with tool_calls), and tool_result (role: tool).
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 111 lines against a 100-line budget; split it, do not raise the budget"
)]
fn build_message(
    msg: &crate::assistant::types::ProviderInputMessage,
    images: &HashMap<String, ResolvedImage>,
    replay_thought_signatures: bool,
) -> serde_json::Value {
    let role = match msg.role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    };

    // Check if this message contains tool uses (assistant calling tools)
    let tool_uses: Vec<&ContentPart> = msg
        .content
        .iter()
        .filter(|p| matches!(p, ContentPart::ToolUse { .. }))
        .collect();

    // Check if this is a tool result message
    if let Some(ContentPart::ToolResult {
        tool_call_id,
        provider_call_id,
        payload,
        started_at,
        completed_at,
    }) = msg.content.first()
    {
        if msg.role == MessageRole::Tool {
            let content = serde_json::json!({
                "startedAt": started_at.and_then(format_timestamp_millis_as_rfc3339),
                "completedAt": completed_at.and_then(format_timestamp_millis_as_rfc3339),
                "payload": payload,
            });
            let mut content = content.to_string();
            // The line that replaced a picture no longer sent.
            for part in &msg.content {
                if let ContentPart::Text { text } = part {
                    content.push('\n');
                    content.push_str(text);
                }
            }
            return json!({
                "role": "tool",
                "tool_call_id": wire_call_id(tool_call_id, provider_call_id.as_deref()),
                "content": content,
            });
        }
    }

    // If assistant message has tool calls, format with tool_calls array
    if msg.role == MessageRole::Assistant && !tool_uses.is_empty() {
        let text_content: String = msg
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");

        let reasoning_content: String = msg
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Thinking { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");

        let tool_calls: Vec<serde_json::Value> = tool_uses
            .iter()
            .map(|part| tool_call_json(part, replay_thought_signatures))
            .collect();

        // Always include `reasoning_content` (empty string when we
        // didn't capture any). LiteLLM/OpenAI o1/kimi reject the
        // message entirely if the field is *missing* from an
        // assistant-with-tool_calls message while thinking is enabled.
        // Sending an empty string keeps the schema check happy for
        // legacy messages we ingested before we started parsing
        // reasoning_content.
        let mut message = json!({
            "role": "assistant",
            "tool_calls": tool_calls,
            "reasoning_content": reasoning_content,
        });
        if !text_content.is_empty() {
            message["content"] = json!(text_content);
        }
        return message;
    }

    // User message carrying resolved images: send a multimodal content array
    // (text parts + `image_url` data-URL blocks). An image whose bytes weren't
    // resolved (missing file) is skipped; the surrounding text is still sent.
    if msg.role == MessageRole::User {
        let image_blocks: Vec<serde_json::Value> = msg
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Image { id, .. } => images.get(id).map(image_block),
                _ => None,
            })
            .collect();

        if !image_blocks.is_empty() {
            let mut parts: Vec<serde_json::Value> = Vec::new();
            let text: String = msg
                .content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } if !text.is_empty() => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            if !text.is_empty() {
                parts.push(json!({ "type": "text", "text": text }));
            }
            parts.extend(image_blocks);
            return json!({ "role": "user", "content": parts });
        }
    }

    // Default: text content
    let content = msg
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");

    json!({
        "role": role,
        "content": content,
    })
}

/// A `tool_calls[]` entry. Gemini's thought signature goes back on the call
/// that carried it, in `extra_content.google.thought_signature`.
fn tool_call_json(part: &ContentPart, replay_thought_signatures: bool) -> serde_json::Value {
    let ContentPart::ToolUse {
        tool_call_id,
        provider_call_id,
        tool_name,
        arguments,
        thought_signature,
    } = part
    else {
        return json!(null);
    };
    let mut call = json!({
        "id": wire_call_id(tool_call_id, provider_call_id.as_deref()),
        "type": "function",
        "function": {
            "name": tool_name,
            "arguments": arguments.to_string(),
        }
    });
    if let Some(signature) = thought_signature
        .as_ref()
        .filter(|_| replay_thought_signatures)
    {
        call["extra_content"] = json!({ "google": { "thought_signature": signature } });
    }
    call
}

fn format_timestamp_millis_as_rfc3339(timestamp_ms: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(timestamp_ms).map(|dt| dt.to_rfc3339())
}

// =============================================================================
// SSE Stream Parsing
// =============================================================================

/// State for accumulating partial tool calls across SSE frames.
#[derive(Default, Clone)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
    thought_signature: Option<String>,
}

impl PartialToolCall {
    /// Applies one `delta.tool_calls[]` fragment.
    fn apply_delta(&mut self, delta: &serde_json::Value) {
        // Only a non-empty id/name/signature (re)binds: some
        // OpenAI-compatible streams repeat `id` (and `name`) as an empty
        // string on argument fragments, which must not erase the value the
        // first fragment set.
        let non_empty = |pointer: &str| {
            delta
                .pointer(pointer)
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        if let Some(id) = non_empty("/id") {
            self.id = id;
        }
        if let Some(name) = non_empty("/function/name") {
            self.name = name;
        }
        // Gemini's signature, where its OpenAI-compatible layer puts it on
        // a tool call.
        if let Some(signature) = non_empty("/extra_content/google/thought_signature") {
            self.thought_signature = Some(signature);
        }
        // Accumulate function arguments (streamed as partial JSON)
        if let Some(args) = delta
            .pointer("/function/arguments")
            .and_then(|a| a.as_str())
        {
            self.arguments.push_str(args);
        }
    }
}

#[derive(Default)]
struct PendingFinish {
    calls: Vec<PartialToolCall>,
    reason: Option<String>,
}

impl PendingFinish {
    fn complete(&mut self) -> Vec<Result<ProviderEvent, ProviderError>> {
        let reason = self.reason.take();
        if reason.as_deref() == Some("length")
            && self.calls.iter().any(|call| {
                call.id.is_empty()
                    || call.name.is_empty()
                    || !super::complete_tool_arguments(&call.arguments)
            })
        {
            return vec![Err(super::truncated_tool_batch())];
        }
        let mut events = Vec::new();
        if reason.as_deref() == Some("tool_calls") {
            flush_announced_tool_calls(&mut self.calls, &mut events);
        } else {
            flush_tool_calls(&mut self.calls, &mut events);
        }
        if let Some(reason) = reason {
            events.push(Ok(ProviderEvent::StopReason { reason }));
        }
        events.push(Ok(ProviderEvent::MessageComplete));
        events
    }
}

/// Full state carried through the SSE stream unfold.
struct SseState {
    attempt: Option<crate::assistant::usage::Attempt>,
    events: Pin<Box<dyn Stream<Item = Result<SseEvent, ProviderError>> + Send>>,
    is_first: bool,
    pending: PendingFinish,
    /// Classifies errors reported inside the stream (`error_code_brand`).
    brand: String,
    malformed: MalformedFrames,
}

/// A chat stream, as tests drive it: malformed frames are skipped.
#[cfg(test)]
pub(in crate::assistant) fn sse_to_provider_events(
    byte_stream: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    brand: String,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send {
    sse_to_provider_events_with(byte_stream, brand, MalformedFrames::Skip, None)
}

fn sse_to_provider_events_with(
    byte_stream: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    brand: String,
    malformed: MalformedFrames,
    attempt: Option<crate::assistant::usage::Attempt>,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send {
    let state = SseState {
        attempt,
        events: sse_events(byte_stream).boxed(),
        is_first: true,
        pending: PendingFinish::default(),
        brand,
        malformed,
    };

    let events = futures::stream::unfold(state, |mut state| async move {
        loop {
            let events = match state.events.next().await {
                Some(Ok(event)) => handle_malformed_frames(
                    parse_observed_frame(
                        &event,
                        &mut state.attempt,
                        &state.brand,
                        &mut state.is_first,
                        &mut state.pending,
                    ),
                    state.malformed,
                    &state.brand,
                ),
                Some(Err(error)) => vec![Err(error)],
                None if state.pending.reason.is_some() => state.pending.complete(),
                None => {
                    crate::assistant::usage::finish(&mut state.attempt, "error");
                    return None;
                }
            };
            for event in &events {
                match event {
                    Ok(ProviderEvent::MessageComplete) => {
                        crate::assistant::usage::finish(&mut state.attempt, "ok");
                    }
                    Err(_) | Ok(ProviderEvent::ProviderError { .. }) => {
                        crate::assistant::usage::finish(&mut state.attempt, "error");
                    }
                    _ => {}
                }
            }
            if !events.is_empty() {
                return Some((events, state));
            }
        }
    })
    .flat_map(futures::stream::iter);
    super::types::terminated_stream(events)
}

/// Parse a single SSE frame into ProviderEvent values.
fn parse_observed_frame(
    event: &SseEvent,
    attempt: &mut Option<crate::assistant::usage::Attempt>,
    brand: &str,
    is_first: &mut bool,
    pending: &mut PendingFinish,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    // At EOF, a last line that could still have become `data:` was cut.
    if event
        .unterminated_line()
        .is_some_and(|line| !line.is_empty() && "data:".starts_with(line))
    {
        return vec![Err(ProviderError::incomplete_stream())];
    }
    let Some(data) = event.data() else {
        return Vec::new();
    };
    let data = data.trim();
    let at_eof = event.at_eof();

    if data.is_empty() && !at_eof {
        return Vec::new();
    }

    if data == "[DONE]" {
        return pending.complete();
    }

    let mut events = Vec::new();
    match serde_json::from_str::<serde_json::Value>(data) {
        Ok(json) => {
            if let Some(a) = attempt {
                a.completion_chunk(&json);
            }
            if *is_first {
                *is_first = false;
                events.push(Ok(ProviderEvent::MessageStart));
            }

            let choice = json.get("choices").and_then(|c| c.get(0));

            let delta = choice.and_then(|c| c.get("delta"));

            // Extract text delta
            if let Some(content) = delta
                .and_then(|d| d.get("content"))
                .and_then(|c| c.as_str())
            {
                if !content.is_empty() {
                    events.push(Ok(ProviderEvent::TextDelta {
                        text: content.to_string(),
                    }));
                }
            }

            // Extract reasoning_content delta (o1 / kimi / "thinking"-
            // enabled models). The provider streams partial thinking
            // text in `choices[0].delta.reasoning_content`. We capture
            // it so the engine can attach a `ContentPart::Thinking` to
            // the assistant message — and so we can echo it back on
            // the next turn, which strict providers (LiteLLM-fronted
            // OpenAI) require.
            if let Some(reasoning) = delta
                .and_then(|d| d.get("reasoning_content"))
                .and_then(|c| c.as_str())
            {
                if !reasoning.is_empty() {
                    events.push(Ok(ProviderEvent::ThinkingDelta {
                        text: reasoning.to_string(),
                    }));
                }
            }

            // Extract tool_calls deltas
            if let Some(tool_calls) = delta
                .and_then(|d| d.get("tool_calls"))
                .and_then(|t| t.as_array())
            {
                for tc in tool_calls {
                    let index = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;

                    // Ensure buffer is large enough
                    while pending.calls.len() <= index {
                        pending.calls.push(PartialToolCall::default());
                    }
                    pending.calls[index].apply_delta(tc);
                }
            }

            // The terminal chunk may carry its tool-call fragment in
            // the same delta as the finish reason, so apply the delta
            // first.
            let finish_reason = choice
                .and_then(|c| c.get("finish_reason"))
                .and_then(|r| r.as_str());
            push_finish(brand, &json, finish_reason, pending, &mut events);
        }
        Err(_) if at_eof => {
            events.push(Err(ProviderError::incomplete_stream()));
        }
        Err(_) => events.push(Err(ProviderError::malformed_frame())),
    }

    events
}

/// A recognized finish can be followed by usage or a provider error before `[DONE]` or EOF.
fn push_finish(
    brand: &str,
    chunk: &serde_json::Value,
    finish_reason: Option<&str>,
    pending: &mut PendingFinish,
    events: &mut Vec<Result<ProviderEvent, ProviderError>>,
) {
    if let Some(failure) = classify_stream_finish(brand, finish_reason, chunk) {
        events.push(Ok(ProviderEvent::ProviderError { failure }));
        return;
    }
    if pending.reason.is_some() {
        return;
    }
    let Some(reason) = finish_reason else {
        return;
    };
    if matches!(reason, "stop" | "length" | "tool_calls" | "function_call") {
        pending.reason = Some(reason.to_owned());
    } else {
        events.push(Ok(ProviderEvent::StopReason {
            reason: reason.into(),
        }));
    }
}

/// If the provider announced tool calls, an empty batch would silently end the run.
fn flush_announced_tool_calls(
    tool_calls_buf: &mut Vec<PartialToolCall>,
    events: &mut Vec<Result<ProviderEvent, ProviderError>>,
) {
    let before = events.len();
    flush_tool_calls(tool_calls_buf, events);
    if events.len() == before {
        events.push(Err(ProviderError::RequestFailed(
            "provider announced finish_reason=tool_calls but no tool call could be parsed"
                .to_string(),
        )));
    }
}

/// Flush accumulated tool calls as ToolCallReady events.
fn flush_tool_calls(
    tool_calls_buf: &mut Vec<PartialToolCall>,
    events: &mut Vec<Result<ProviderEvent, ProviderError>>,
) {
    for tc in tool_calls_buf.drain(..) {
        if tc.id.is_empty() {
            continue;
        }
        let params = super::parse_tool_arguments(&tc.name, &tc.arguments);

        events.push(Ok(ProviderEvent::ToolCallReady {
            tool_call: ToolInvocationDraft::new(tc.id, tc.name, params, tc.thought_signature),
        }));
    }
}

#[cfg(test)]
fn parse_sse_frame(
    event: &SseEvent,
    brand: &str,
    is_first: &mut bool,
    pending: &mut PendingFinish,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    parse_observed_frame(event, &mut None, brand, is_first, pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::types::{ContentPart, MessageRole, ProviderInputMessage, ThinkingLevel};
    use futures::StreamExt;

    #[test]
    fn request_offers_the_selected_models_tools_in_both_prompt_and_wire_definitions() {
        use crate::assistant::api_turn::api_turn_prompt;
        use crate::assistant::run_context::RunContext;
        use crate::assistant::types::{RunTrigger, ToolDefinition};

        let tool = ToolDefinition {
            name: "example_lookup".into(),
            description: "Look up a value".into(),
            input_schema: json!({"type": "object"}),
        };
        let expected = json!({"type": "function", "function": {
            "name": "example_lookup", "description": "Look up a value", "parameters": {"type": "object"}
        }});
        for (brand, model, base_url, supports_tools) in [
            ("perplexity", "sonar", None, false),
            ("perplexity", "sonar-pro", None, false),
            ("perplexity", "sonar-reasoning-pro", None, false),
            ("openai", "sonar", Some("https://api.perplexity.ai"), false),
            ("perplexity", "unlisted", None, true),
            ("openai", "gpt-5.5", None, true),
            ("custom", "sonar", None, true),
        ] {
            let mut connection = conn_with_brand(brand);
            connection.model_id = model.into();
            connection.base_url = base_url.map(String::from);
            let (prompt, tools) = api_turn_prompt(
                &RunContext::default(),
                "workspace",
                &connection,
                std::slice::from_ref(&tool),
                &RunTrigger::UserMessage,
            );
            let request = CompletionRequest {
                run_id: "run".into(),
                session_id: "session".into(),
                model_id: model.into(),
                messages: vec![prompt],
                tools,
                temperature: None,
                max_output_tokens: None,
                images: HashMap::new(),
            };
            let body = build_request_body(&request, false);
            let prompt = body["messages"][0]["content"].as_str().unwrap();
            // The prompt lists tool names only; each description travels in
            // the wire definition alone.
            let listed: Option<Vec<&str>> = prompt.lines().find_map(|line| {
                let names = line
                    .strip_prefix("Tools in this session: ")?
                    .strip_suffix(". Each tool's definition says how to use it.")?;
                Some(
                    names
                        .split(", ")
                        .map(|name| name.trim_matches('`'))
                        .collect(),
                )
            });
            assert!(!prompt.contains("Look up a value"), "{brand}/{model}");
            if supports_tools {
                let wire = body["tools"].as_array().unwrap();
                assert!(wire.contains(&expected), "{brand}/{model}");
                let wire_names: Vec<&str> = wire
                    .iter()
                    .map(|tool| tool["function"]["name"].as_str().unwrap())
                    .collect();
                assert_eq!(listed, Some(wire_names), "{brand}/{model}");
            } else {
                assert_eq!(listed, None, "{brand}/{model}");
                assert!(!prompt.contains("example_lookup"), "{brand}/{model}");
                assert!(body.get("tools").is_none(), "{brand}/{model}");
            }
        }
    }

    #[test]
    fn build_message_includes_tool_result_timestamps() {
        let msg = ProviderInputMessage {
            role: MessageRole::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: "call_123".to_string(),
                provider_call_id: None,
                payload: serde_json::json!({ "openIssues": 0 }),
                started_at: Some(1_700_000_000_000),
                completed_at: Some(1_700_000_000_250),
            }],
        };

        let built = build_message(&msg, &HashMap::new(), false);
        assert_eq!(built["role"], "tool");
        assert_eq!(built["tool_call_id"], "call_123");

        let content = built["content"]
            .as_str()
            .expect("tool content should be a string");
        let parsed: serde_json::Value =
            serde_json::from_str(content).expect("tool content should be valid json");

        assert_eq!(parsed["startedAt"], "2023-11-14T22:13:20+00:00");
        assert_eq!(parsed["completedAt"], "2023-11-14T22:13:20.250+00:00");
        assert_eq!(parsed["payload"]["openIssues"], 0);
    }

    #[test]
    fn build_message_user_emits_image_url_block() {
        let msg = ProviderInputMessage {
            role: MessageRole::User,
            content: vec![
                ContentPart::Text {
                    text: "look at this".into(),
                },
                ContentPart::Image {
                    id: "img-1".into(),
                    path: ".clai/images/img-1.png".into(),
                    media_type: "image/png".into(),
                    filename: None,
                    width: None,
                    height: None,
                },
            ],
        };
        let mut images = HashMap::new();
        images.insert(
            "img-1".to_string(),
            ResolvedImage {
                media_type: "image/png".into(),
                data_base64: "QUJD".into(),
            },
        );

        let built = build_message(&msg, &images, false);
        assert_eq!(built["role"], "user");
        let content = built["content"].as_array().expect("content array");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "look at this");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,QUJD");
    }

    #[test]
    fn build_message_user_unresolved_image_falls_back_to_text() {
        // No resolved bytes for the image → plain string content, text preserved.
        let msg = ProviderInputMessage {
            role: MessageRole::User,
            content: vec![
                ContentPart::Text { text: "hi".into() },
                ContentPart::Image {
                    id: "img-x".into(),
                    path: ".clai/images/img-x.png".into(),
                    media_type: "image/png".into(),
                    filename: None,
                    width: None,
                    height: None,
                },
            ],
        };
        let built = build_message(&msg, &HashMap::new(), false);
        assert_eq!(built["content"], "hi");
    }

    #[tokio::test]
    async fn sse_stream_handles_split_utf8_across_transport_chunks() {
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"€\"}}]}\n\n";
        let bytes = frame.as_bytes();
        let split_at = bytes
            .iter()
            .position(|b| *b == 0xE2)
            .expect("euro sign should exist in frame")
            + 1;
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from(bytes[..split_at].to_vec())),
            Ok(Bytes::from(bytes[split_at..].to_vec())),
        ]);

        let events = sse_to_provider_events(stream, "openai".into())
            .collect::<Vec<_>>()
            .await;

        assert!(matches!(
            events.first(),
            Some(Ok(ProviderEvent::MessageStart))
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(ProviderEvent::TextDelta { text }) if text == "€"
        )));
    }

    /// A chat stream skips an unreadable frame and still completes; a
    /// summary stream ends at it with a fixed error.
    #[tokio::test]
    async fn malformed_frames_are_skipped_in_chat_and_fail_summaries() {
        let body = "data: {not json SECRET\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
                    data: [DONE]\n\n";
        let run = |malformed| {
            sse_to_provider_events_with(
                futures::stream::iter([Ok(Bytes::from(body))]),
                "openai".into(),
                malformed,
                None,
            )
            .collect::<Vec<_>>()
        };

        let chat = run(MalformedFrames::Skip).await;
        assert!(chat
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::TextDelta { text }) if text == "ok")));
        assert!(matches!(
            chat.last(),
            Some(Ok(ProviderEvent::MessageComplete))
        ));

        let summary = run(MalformedFrames::Fail).await;
        let Some(Err(error)) = summary.last() else {
            panic!("expected an error, got {summary:?}");
        };
        assert!(error.is_malformed_frame());
        assert!(!error.to_string().contains("SECRET"));
        assert!(!summary
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::MessageComplete))));
    }

    #[tokio::test]
    async fn usage_observer_sees_incomplete_error_at_eof_without_finish() {
        let stream = sse_to_provider_events_with(
            futures::stream::iter([Ok(Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            ))]),
            "openai".into(),
            MalformedFrames::Fail,
            None,
        );
        let events = stream.collect::<Vec<_>>().await;
        assert!(matches!(events.last(), Some(Err(error)) if error.is_incomplete_stream()));
    }

    fn conn_with_brand(brand: &str) -> ProviderConnection {
        ProviderConnection {
            id: "t".into(),
            name: "t".into(),
            protocol_id: "openai".into(),
            provider_id: brand.into(),
            auth_mode: AuthMode::DeveloperApiKey,
            base_url: None,
            secret_ref: "provider-connection::t".into(),
            model_id: String::new(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        }
    }

    #[test]
    fn usage_is_requested_only_from_native_openai_and_litellm() {
        let client = Client::new();
        let request = CompletionRequest {
            run_id: "r".into(),
            session_id: "s".into(),
            model_id: "m".into(),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_output_tokens: Some(64),
            images: HashMap::new(),
        };
        for (brand, base, asks) in [
            ("openai", None, true),
            ("openai", Some("https://API.openai.com:443/v1/"), true),
            ("custom-openai", Some("https://api.openai.com"), true),
            ("litellm", None, true),
            ("litellm", Some("https://llm.example.com"), true),
            // Any server may listen at LiteLLM's default local address.
            ("custom-openai", Some("http://localhost:4000"), false),
            ("openai", Some("http://localhost:4000"), false),
            ("openai", Some("https://llm.example.com/v1"), false),
            ("openai", Some("https://user:pass@api.openai.com/v1"), false),
            ("openai", Some("https://user@api.openai.com/v1"), false),
            ("openai", Some("https://eu.api.openai.com/v1"), false),
            ("openai", Some("https://api.openai.com:8443/v1"), false),
            ("openai", Some("https://api.openai.com/proxy/v1"), false),
            (
                "openai",
                Some("https://api.openai.com.example.org/v1"),
                false,
            ),
            ("openai", Some("http://api.openai.com/v1"), false),
            ("openrouter", None, false),
            ("openrouter", Some("https://api.openai.com/v1"), false),
            ("zai", None, false),
            ("zai", Some("https://api.z.ai/api/coding/paas/v4"), false),
            (
                "custom-openai",
                Some("https://api.z.ai/api/coding/paas/v4"),
                false,
            ),
            ("deepseek", None, false),
            ("perplexity", None, false),
            ("gemini", None, false),
            ("ollama", None, false),
            ("lmstudio", None, false),
            ("vllm", None, false),
            ("custom-openai", Some("https://api.minimax.io/v1"), false),
            ("custom-openai", Some("https://llm.example.com/v1"), false),
        ] {
            let mut connection = conn_with_brand(brand);
            connection.base_url = base.map(Into::into);
            let brand = catalog::error_code_brand(&connection);
            let outbound = chat_request(&client, &connection, &brand, None, &request).unwrap();
            let mut body = build_request_body(&request, brand == catalog::GEMINI_ID);
            if asks {
                body["stream_options"] = json!({"include_usage": true});
            }
            let sent = outbound.body().and_then(reqwest::Body::as_bytes).unwrap();
            assert_eq!(
                sent,
                serde_json::to_vec(&body).unwrap(),
                "{brand} at {base:?}"
            );
        }
    }

    #[test]
    fn thinking_level_is_the_reasoning_effort_and_absent_by_default() {
        let request = CompletionRequest {
            run_id: "r".into(),
            session_id: "s".into(),
            model_id: "m".into(),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            images: HashMap::new(),
        };
        let sent = |connection: &ProviderConnection| -> serde_json::Value {
            let outbound =
                chat_request(&Client::new(), connection, "openai", None, &request).unwrap();
            let body = outbound.body().and_then(reqwest::Body::as_bytes).unwrap();
            serde_json::from_slice(body).unwrap()
        };
        let mut connection = conn_with_brand("openai");
        let body = sent(&connection);
        assert!(body.get("reasoning_effort").is_none(), "{body}");

        connection.thinking_level = Some(ThinkingLevel::XHigh);
        assert_eq!(sent(&connection)["reasoning_effort"], "xhigh");
    }

    /// Token usage from the final Chat Completions chunk.
    ///
    /// The frames are reduced from openai/openai-python at
    /// 2bdd5f620922cc96a54fd478bc6730db1496d8eb, .inline-snapshot/external/
    /// 7e5ea4d12e7cc064399b6631415e65923f182256b6e6b752950a3aaa2ad2320a.bin.
    /// The other usage objects are synthetic, after the same revision's
    /// src/openai/types/completion_usage.py.
    mod usage_accounting {
        use super::*;
        use crate::assistant::{api_turn, compaction, usage};
        use crate::db::DbPool;
        use futures::FutureExt;

        const TEXT: &str = r#"{"model":"gpt-4o-2024-08-06","choices":[{"index":0,"delta":{"role":"assistant","content":"San Francisco"},"finish_reason":null}]}"#;
        const STOP: &str = r#"{"model":"gpt-4o-2024-08-06","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        const USAGE: &str = r#"{"model":"gpt-4o-2024-08-06","choices":[],"usage":{"prompt_tokens":79,"completion_tokens":14,"total_tokens":93,"completion_tokens_details":{"reasoning_tokens":0}}}"#;
        const DONE: &str = "[DONE]";

        type Counts = (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        );

        fn sse(frames: &[&str]) -> Bytes {
            let body: String = frames
                .iter()
                .map(|frame| format!("data: {frame}\n\n"))
                .collect();
            Bytes::from(body)
        }

        fn final_chunk(usage: serde_json::Value) -> String {
            json!({"model": "gpt-4o-2024-08-06", "choices": [], "usage": usage}).to_string()
        }

        async fn pool() -> (tempfile::TempDir, DbPool) {
            let (tmp, pool) = crate::db::test_support::workspace_pool().await;
            sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
                .execute(&pool)
                .await
                .unwrap();
            (tmp, pool)
        }

        async fn arm(pool: &DbPool, summary: bool) -> Option<usage::Attempt> {
            let purpose = if summary { "manual" } else { "chat" };
            let connection = conn_with_brand("openai");
            let scope = usage::dispatched(pool, "s", None, purpose, &connection).await;
            scope
                .run(async move { usage::Attempt::arm("api", Some("requested"), true) })
                .await
        }

        /// A response with these frames, which then ends or stays open.
        async fn stream(pool: &DbPool, frames: &[&str], flags: (bool, bool)) -> ProviderStream {
            stream_from(pool, "openai", frames, flags).await
        }

        async fn stream_from(
            pool: &DbPool,
            brand: &str,
            frames: &[&str],
            (summary, ends): (bool, bool),
        ) -> ProviderStream {
            let policy = if summary {
                MalformedFrames::Fail
            } else {
                MalformedFrames::Skip
            };
            let attempt = arm(pool, summary).await;
            let body = futures::stream::iter([Ok(sse(frames))]);
            let body = if ends {
                body.boxed()
            } else {
                body.chain(futures::stream::pending()).boxed()
            };
            Box::pin(sse_to_provider_events_with(
                body,
                brand.into(),
                policy,
                attempt,
            ))
        }

        /// Reads the response as a chat turn and as a summary, which must
        /// both succeed with the same text whatever the usage says.
        async fn consume_both(pool: &DbPool, frames: &[&str]) {
            consume_both_from(pool, "openai", frames, "San Francisco").await;
        }

        async fn consume_both_from(pool: &DbPool, brand: &str, frames: &[&str], expected: &str) {
            let chat = stream_from(pool, brand, frames, (false, true)).await;
            let parts = api_turn::consume_chat_for_test(chat).await;
            assert!(matches!(parts.as_slice(), [ContentPart::Text { text }] if text == expected));
            let summary = stream_from(pool, brand, frames, (true, true)).await;
            let (text, reason) = compaction::collect_summary(summary).await.unwrap();
            assert_eq!((text.as_str(), reason.as_deref()), (expected, Some("stop")));
            usage::drain(pool).await;
        }

        /// Checks that chat and summary each stored one row with `expected`,
        /// then clears them.
        async fn assert_both(pool: &DbPool, gap: Option<&str>, expected: Counts, case: &str) {
            let rows = sqlx::query_as::<_, (String, String, Option<String>)>(
                "SELECT purpose, outcome, gap FROM assistant_usage ORDER BY purpose",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            let row = |purpose: &str| (purpose.to_owned(), "ok".to_owned(), gap.map(str::to_owned));
            assert_eq!(rows, [row("chat"), row("manual")], "{case}");
            let counts = sqlx::query_as::<_, Counts>(
                "SELECT input, output, cache_read, cache_write, reasoning FROM assistant_usage",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            assert_eq!(counts, [expected, expected], "{case}");
            clear(pool).await;
        }

        async fn clear(pool: &DbPool) {
            sqlx::query("DELETE FROM assistant_usage")
                .execute(pool)
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn usage_final_chunk_counts_once_in_chat_and_summary() {
            let (_tmp, pool) = pool().await;
            let full = final_chunk(json!({
                "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 7},
                "completion_tokens_details": {"reasoning_tokens": 5},
            }));
            let plain = final_chunk(json!({
                "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0,
                "prompt_tokens_details": null,
                "completion_tokens_details": {"reasoning_tokens": null},
            }));
            let null_usage = TEXT.replace("}]}", r#"}],"usage":null}"#);
            let fixture = (Some(79), Some(14), None, None, Some(0));
            let detailed = (Some(100), Some(20), Some(40), None, Some(5));
            for (frames, expected) in [
                (vec![TEXT, STOP, USAGE, DONE], fixture),
                (vec![TEXT, STOP, USAGE], fixture),
                (vec![null_usage.as_str(), STOP, &full, DONE], detailed),
                (vec![TEXT, STOP, &full, &full, DONE], detailed),
                (
                    vec![TEXT, STOP, &plain, DONE],
                    (Some(0), Some(0), None, None, None),
                ),
            ] {
                consume_both(&pool, &frames).await;
                let models = sqlx::query_scalar::<_, Option<String>>(
                    "SELECT reported_model FROM assistant_usage",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                let model = Some("gpt-4o-2024-08-06".to_owned());
                assert_eq!(models, [model.clone(), model]);
                assert_both(&pool, None, expected, &frames.join("\n")).await;
            }
        }

        #[tokio::test]
        async fn usage_that_cannot_be_trusted_is_a_gap_and_keeps_the_text() {
            let (_tmp, pool) = pool().await;
            let none = (None, None, None, None, None);
            let tokens = |input: i64, output: i64, total: i64| json!({"prompt_tokens": input, "completion_tokens": output, "total_tokens": total});
            let mut cached = tokens(10, 2, 12);
            cached["prompt_tokens_details"] = json!({"cached_tokens": 11});
            let mut reasoning = tokens(10, 2, 12);
            reasoning["completion_tokens_details"] = json!({"reasoning_tokens": 3});
            let mut detail = tokens(10, 2, 12);
            detail["prompt_tokens_details"] = json!("4");
            for malformed in [
                json!("12"),
                json!({}),
                tokens(-1, 2, 1),
                tokens(10, 2, 13),
                tokens(i64::MAX, 1, i64::MAX),
                json!({"prompt_tokens": "10", "completion_tokens": 2}),
                json!({"prompt_tokens": 10.5, "completion_tokens": 2}),
                cached,
                reasoning,
                detail,
                // One count is missing and the rest cannot add up.
                json!({"prompt_tokens": 12, "total_tokens": 5}),
                json!({"completion_tokens": 12, "total_tokens": 5}),
                json!({"prompt_tokens": 1, "total_tokens": 5, "completion_tokens_details": {"reasoning_tokens": 6}}),
                json!({"prompt_tokens": 12, "total_tokens": 14, "completion_tokens_details": {"reasoning_tokens": 3}}),
                json!({"completion_tokens": 4, "total_tokens": 8, "prompt_tokens_details": {"cached_tokens": 5}}),
                json!({"prompt_tokens": i64::MAX, "completion_tokens_details": {"reasoning_tokens": 1}}),
            ] {
                let chunk = final_chunk(malformed);
                consume_both(&pool, &[TEXT, STOP, &chunk, DONE]).await;
                assert_both(&pool, Some("invalid"), none, &chunk).await;
                // Neither an earlier nor a later good final rescues it.
                consume_both(&pool, &[TEXT, STOP, USAGE, &chunk, USAGE, DONE]).await;
                assert_both(&pool, Some("invalid"), none, &chunk).await;
            }
            let other = final_chunk(tokens(79, 15, 94));
            for (frames, gap) in [
                (vec![TEXT, STOP, USAGE, &other, USAGE, DONE], "ambiguous"),
                (vec![TEXT, STOP, DONE], "absent"),
                (vec![TEXT, STOP], "absent"),
            ] {
                consume_both(&pool, &frames).await;
                assert_both(&pool, Some(gap), none, &frames.join("\n")).await;
            }

            // Two finals that differ in any one field, in either order.
            let report = |prompt: i64, total: i64, cached: i64, reasoning: i64| {
                final_chunk(json!({
                    "prompt_tokens": prompt, "total_tokens": total,
                    "prompt_tokens_details": {"cached_tokens": cached},
                    "completion_tokens_details": {"reasoning_tokens": reasoning},
                }))
            };
            let first = report(12, 15, 4, 2);
            for second in [
                report(11, 15, 4, 2),
                report(12, 16, 4, 2),
                report(12, 15, 5, 2),
                report(12, 15, 4, 3),
            ] {
                for (a, b) in [(&first, &second), (&second, &first)] {
                    consume_both(&pool, &[TEXT, STOP, a, b, DONE]).await;
                    assert_both(&pool, Some("ambiguous"), none, &format!("{a}\n{b}")).await;
                }
            }

            for (usage, expected) in [
                (json!({"prompt_tokens": 12}), (Some(12), None)),
                (
                    json!({"prompt_tokens": 12, "total_tokens": 15, "completion_tokens_details": {"reasoning_tokens": 3}}),
                    (Some(12), None),
                ),
                (
                    json!({"completion_tokens": 4, "total_tokens": 9, "prompt_tokens_details": {"cached_tokens": 5}}),
                    (None, Some(4)),
                ),
            ] {
                let chunk = final_chunk(usage);
                // An identical repeat changes nothing.
                consume_both(&pool, &[TEXT, STOP, &chunk, &chunk, DONE]).await;
                let partial = sqlx::query_as::<_, (Option<i64>, Option<i64>)>(
                    "SELECT partial_input, partial_output FROM assistant_usage WHERE gap='partial'",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                assert_eq!(partial, [expected; 2], "{chunk}");
                assert_both(&pool, Some("partial"), none, &chunk).await;
            }
        }

        #[tokio::test]
        async fn usage_names_a_model_only_when_every_chunk_agrees() {
            let (_tmp, pool) = pool().await;
            let named = r#""model":"gpt-4o-2024-08-06""#;
            let other = |frame: &str| frame.replace(named, r#""model":"other""#);
            let unnamed = |frame: &str| frame.replace(&format!("{named},"), "");
            let (text, stop, usage) = (unnamed(TEXT), unnamed(STOP), unnamed(USAGE));
            let other_usage = other(USAGE);
            let invalid = final_chunk(json!({}));
            let conflict = final_chunk(json!({"prompt_tokens": 1, "completion_tokens": 1}));
            let known = Some("gpt-4o-2024-08-06");
            let counted = (Some(79), Some(14), None, None, Some(0));
            let none = (None, None, None, None, None);
            for (frames, gap, model, counts) in [
                (vec![TEXT, STOP, &usage, DONE], None, known, counted),
                (vec![&*text, &stop, USAGE, DONE], None, known, counted),
                (vec![TEXT, STOP, USAGE, &usage, DONE], None, known, counted),
                (vec![&*text, &stop, &usage, DONE], None, None, counted),
                // The same usage under another model, or content from another.
                (
                    vec![&*text, &stop, USAGE, &other_usage, DONE],
                    Some("ambiguous"),
                    None,
                    none,
                ),
                (
                    vec![TEXT, STOP, &other_usage, DONE],
                    Some("ambiguous"),
                    None,
                    none,
                ),
                // A later chunk does not restore either label.
                (
                    vec![TEXT, STOP, &other_usage, USAGE, USAGE, DONE],
                    Some("ambiguous"),
                    None,
                    none,
                ),
                // Counts already rejected do not hide the model conflict.
                (
                    vec![TEXT, STOP, &invalid, &other_usage, DONE],
                    Some("ambiguous"),
                    None,
                    none,
                ),
                (
                    vec![TEXT, STOP, USAGE, &conflict, &other_usage, DONE],
                    Some("ambiguous"),
                    None,
                    none,
                ),
            ] {
                let case = frames.join("\n");
                consume_both(&pool, &frames).await;
                let labels = sqlx::query_as::<_, (String, Option<String>, String)>(
                    "SELECT requested_model, reported_model, origin FROM assistant_usage",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                let origin = if model.is_some() {
                    "reported"
                } else {
                    "requested"
                };
                let label = (
                    "requested".to_owned(),
                    model.map(str::to_owned),
                    origin.to_owned(),
                );
                assert_eq!(labels, [label.clone(), label], "{case}");
                assert_both(&pool, gap, counts, &case).await;
            }
        }

        #[tokio::test]
        async fn usage_counts_from_any_endpoint_and_a_failed_status_is_a_gap() {
            use reqwest::ResponseBuilderExt;
            let (_tmp, pool) = pool().await;
            for (url, status, outcome, gap) in [
                (NATIVE_CHAT_URL, 200_u16, "ok", None),
                (NATIVE_CHAT_URL, 503, "error", Some("interrupted")),
                ("https://example.org/v1/chat", 200, "ok", None),
                (
                    "https://example.org/v1/chat",
                    503,
                    "error",
                    Some("interrupted"),
                ),
            ] {
                for (summary, policy) in [
                    (false, MalformedFrames::Skip),
                    (true, MalformedFrames::Fail),
                ] {
                    let response = http::Response::builder()
                        .status(status)
                        .url(reqwest::Url::parse(url).unwrap())
                        .body(sse(&[TEXT, STOP, USAGE, DONE]))
                        .unwrap();
                    let attempt = arm(&pool, summary).await;
                    let result =
                        read_chat_response(response.into(), "openai".into(), policy, attempt).await;
                    match result {
                        Ok(stream) => {
                            assert_eq!(status, 200);
                            let (text, _) = compaction::collect_summary(stream).await.unwrap();
                            assert_eq!(text, "San Francisco");
                        }
                        Err(ProviderError::Failed(failure)) => {
                            assert_eq!(failure.status, Some(503));
                            assert_eq!(status, 503);
                        }
                        Err(error) => panic!("unexpected error: {error}"),
                    }
                }
                usage::drain(&pool).await;
                let rows = sqlx::query_as::<_, (String, Option<String>)>(
                    "SELECT outcome, gap FROM assistant_usage",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                let row = (outcome.to_owned(), gap.map(str::to_owned));
                assert_eq!(rows, [row.clone(), row], "{status} from {url}");
                clear(&pool).await;
            }
        }

        #[tokio::test]
        async fn usage_survives_a_drop_or_error_only_once_the_final_chunk_arrived() {
            const RECEIVED: i64 = 1_796_083_200_000;
            let (_tmp, pool) = pool().await;
            let error = r#"{"error":{"message":"overloaded","code":"server_error"}}"#;
            for summary in [false, true] {
                drop(stream(&pool, &[TEXT, STOP, USAGE], (summary, false)).await);
                for frames in [
                    &[TEXT][..],
                    &[TEXT, STOP, USAGE],
                    &[TEXT, USAGE, error],
                    &[TEXT, STOP, error],
                ] {
                    let mut stream = stream(&pool, frames, (summary, false)).await;
                    usage::TEST_TIME.sync_scope(RECEIVED, || {
                        while let Some(Some(_)) = stream.next().now_or_never() {}
                    });
                    drop(stream);
                }
                usage::drain(&pool).await;
                let rows = sqlx::query_as::<_, (String, Option<String>, Option<i64>, bool)>(
                    "SELECT outcome, gap, input+output, received_ms=? FROM assistant_usage
                     ORDER BY outcome, gap, received_ms",
                )
                .bind(RECEIVED)
                .fetch_all(&pool)
                .await
                .unwrap();
                let interrupted = || Some("interrupted".to_owned());
                let mut dropped = rows[1..3].to_vec();
                dropped.sort();
                assert_eq!(rows.len(), 5);
                assert_eq!(rows[0], ("cancelled".into(), None, Some(93), true));
                assert_eq!(
                    dropped,
                    vec![("cancelled".into(), interrupted(), None, false); 2]
                );
                assert_eq!(rows[3], ("error".into(), None, Some(93), true));
                assert_eq!(rows[4], ("error".into(), interrupted(), None, true));
                clear(&pool).await;
            }
        }

        #[tokio::test]
        async fn usage_chunk_leaves_tool_calls_and_their_finish_unchanged() {
            let (_tmp, pool) = pool().await;
            let call = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"example_lookup","arguments":"{\"q\":1}"}}]},"finish_reason":"tool_calls"}]}"#;
            let events = stream(&pool, &[call, USAGE, DONE], (false, true))
                .await
                .collect::<Vec<_>>()
                .await;
            assert!(matches!(
                events.as_slice(),
                [
                    Ok(ProviderEvent::MessageStart),
                    Ok(ProviderEvent::ToolCallReady { tool_call }),
                    Ok(ProviderEvent::StopReason { reason }),
                    Ok(ProviderEvent::MessageComplete),
                ] if tool_call.tool_name == "example_lookup"
                    && tool_call.params == json!({"q": 1})
                    && reason == "tool_calls"
            ));
            usage::drain(&pool).await;
            let total: i64 = sqlx::query_scalar(
                "SELECT sum(input+output) FROM assistant_usage WHERE gap IS NULL",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(total, 93);
        }

        /// OpenRouter's final chunk: the finished choice again, with usage.
        fn router_final(finish: serde_json::Value, usage: serde_json::Value) -> String {
            json!({
                "model": "gpt-4o-2024-08-06",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": finish}],
                "usage": usage,
            })
            .to_string()
        }

        /// A direct OpenRouter response, reduced in the public report
        /// github.com/BerriAI/litellm/issues/50156.
        #[tokio::test]
        async fn usage_openrouter_capture_counts_from_any_endpoint() {
            use reqwest::ResponseBuilderExt;
            const CAPTURE: &str = r#"data: {"object":"chat.completion.chunk","model":"openai/gpt-4.1-mini","choices":[{"index":0,"delta":{"content":"OK","role":"assistant"},"finish_reason":null,"native_finish_reason":null}]}

data: {"object":"chat.completion.chunk","model":"openai/gpt-4.1-mini","choices":[{"index":0,"delta":{"content":"","role":"assistant"},"finish_reason":"stop","native_finish_reason":"completed"}]}

data: {"object":"chat.completion.chunk","model":"openai/gpt-4.1-mini","choices":[{"index":0,"delta":{"content":"","role":"assistant"},"finish_reason":"stop","native_finish_reason":"completed"}],"usage":{"prompt_tokens":14,"completion_tokens":2,"total_tokens":16,"cost":0.0000088,"is_byok":false,"prompt_tokens_details":{"cached_tokens":0,"cache_write_tokens":0,"audio_tokens":0,"video_tokens":0},"cost_details":{"upstream_inference_cost":0.0000088,"upstream_inference_prompt_cost":0.0000056,"upstream_inference_completions_cost":0.0000032},"completion_tokens_details":{"reasoning_tokens":0,"image_tokens":0,"audio_tokens":0}}}

data: [DONE]

"#;
            let (_tmp, pool) = pool().await;
            let counts = (Some(14), Some(2), Some(0), None, Some(0));
            for url in [
                "https://openrouter.ai/api/v1/chat/completions",
                "https://eu.openrouter.ai/api/v1/chat/completions",
            ] {
                let respond = |summary, policy| {
                    let pool = &pool;
                    async move {
                        let response = http::Response::builder()
                            .url(reqwest::Url::parse(url).unwrap())
                            .body(CAPTURE)
                            .unwrap();
                        let attempt = arm(pool, summary).await;
                        read_chat_response(response.into(), "openrouter".into(), policy, attempt)
                            .await
                            .unwrap()
                    }
                };
                let chat = respond(false, MalformedFrames::Skip).await;
                let parts = api_turn::consume_chat_for_test(chat).await;
                assert!(matches!(parts.as_slice(), [ContentPart::Text { text }] if text == "OK"));
                let summary = respond(true, MalformedFrames::Fail).await;
                let (text, reason) = compaction::collect_summary(summary).await.unwrap();
                assert_eq!((text.as_str(), reason.as_deref()), ("OK", Some("stop")));
                usage::drain(&pool).await;
                assert_both(&pool, None, counts, url).await;
            }
        }

        #[tokio::test]
        async fn usage_openrouter_final_chunk_repeats_the_finished_choice() {
            let (_tmp, pool) = pool().await;
            let tokens = json!({
                "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 7},
                "completion_tokens_details": {"reasoning_tokens": 5},
            });
            let with = |field: &str, value: serde_json::Value| {
                let mut usage = tokens.clone();
                usage[field] = value;
                router_final(json!("stop"), usage)
            };
            let last = router_final(json!("stop"), tokens.clone());
            let unfinished = router_final(json!(null), tokens.clone());
            let no_choices = final_chunk(tokens.clone());
            let zero = router_final(
                json!("stop"),
                json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}),
            );
            let deferred = with(
                "deferred_tools_details",
                json!({"turns": 2, "prompt_tokens": 180, "completion_tokens": 30, "total_tokens": 210}),
            );
            let not_deferred = with("deferred_tools_details", json!(null));
            let wrong_total = with("total_tokens", json!(121));
            let excess_cache = with("prompt_tokens_details", json!({"cached_tokens": 101}));
            let excess_reasoning =
                with("completion_tokens_details", json!({"reasoning_tokens": 21}));
            let conflict = router_final(
                json!("stop"),
                json!({"prompt_tokens": 100, "completion_tokens": 21, "total_tokens": 121}),
            );
            let other_model = last.replace("gpt-4o-2024-08-06", "other");
            let none = (None, None, None, None, None);
            let counted = (Some(100), Some(20), Some(40), None, Some(5));
            for (finals, gap, counts) in [
                (vec![&last], None, counted),
                (vec![&last, &last], None, counted),
                (vec![&no_choices], None, counted),
                (vec![&not_deferred], None, counted),
                (vec![&unfinished, &last], None, counted),
                (vec![&zero], None, (Some(0), Some(0), None, None, None)),
                (vec![], Some("absent"), none),
                (vec![&unfinished], Some("absent"), none),
                (vec![&deferred], Some("ambiguous"), none),
                (vec![&last, &deferred, &last], Some("ambiguous"), none),
                (vec![&last, &conflict], Some("ambiguous"), none),
                (vec![&last, &other_model], Some("ambiguous"), none),
                (vec![&wrong_total], Some("invalid"), none),
                (vec![&excess_cache], Some("invalid"), none),
                (vec![&excess_reasoning], Some("invalid"), none),
            ] {
                let mut frames = vec![TEXT, STOP];
                frames.extend(finals.iter().map(|chunk| chunk.as_str()));
                frames.push(DONE);
                consume_both_from(&pool, "openrouter", &frames, "San Francisco").await;
                assert_both(&pool, gap, counts, &frames.join("\n")).await;
            }
        }

        /// The documented streams, trimmed: docs.z.ai/guides/capabilities/
        /// streaming and api-docs.deepseek.com/api/create-chat-completion,
        /// both read 2026-12-22.
        #[tokio::test]
        async fn usage_on_the_finish_chunk_counts_once() {
            let (_tmp, pool) = pool().await;
            let zai = [
                r#"{"id":"1","created":1677652288,"model":"glm-5.4","choices":[{"index":0,"delta":{"content":"Spring"},"finish_reason":null}]}"#,
                r#"{"id":"1","created":1677652288,"model":"glm-5.4","choices":[{"index":0,"delta":{"content":" comes"},"finish_reason":null}]}"#,
                r#"{"id":"1","created":1677652288,"model":"glm-5.4","choices":[{"index":0,"finish_reason":"stop","delta":{"role":"assistant","content":""}}],"usage":{"prompt_tokens":8,"completion_tokens":262,"total_tokens":270,"prompt_tokens_details":{"cached_tokens":0}}}"#,
                DONE,
            ];
            let deepseek = [
                r#"{"object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"role":"assistant","content":""},"logprobs":null,"finish_reason":null}],"usage":null}"#,
                r#"{"object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"content":"Hello"},"logprobs":null,"finish_reason":null}],"usage":null}"#,
                r#"{"object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"content":"!"},"logprobs":null,"finish_reason":null}],"usage":null}"#,
                r#"{"object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"content":""},"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":11,"total_tokens":18,"prompt_tokens_details":{"cached_tokens":0},"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":7}}"#,
                DONE,
            ];
            for (brand, frames, text, input, output) in [
                ("zai", &zai[..], "Spring comes", 8, 262),
                ("deepseek", &deepseek[..], "Hello!", 7, 11),
            ] {
                consume_both_from(&pool, brand, frames, text).await;
                let counts = (Some(input), Some(output), Some(0), None, None);
                assert_both(&pool, None, counts, brand).await;
            }
        }

        #[tokio::test]
        async fn usage_from_compatible_servers_counts_only_a_final_report() {
            let (_tmp, pool) = pool().await;
            let running = |finish: serde_json::Value, output: i64| {
                json!({
                    "choices": [{"index": 0, "delta": {"content": ""}, "finish_reason": finish}],
                    "usage": {"prompt_tokens": 9, "completion_tokens": output, "total_tokens": 9 + output},
                })
                .to_string()
            };
            let (first, second) = (running(json!(null), 1), running(json!(""), 2));
            let last = running(json!("stop"), 3);
            let conflict = running(json!("stop"), 4);
            let none = (None, None, None, None, None);
            let counted = (Some(9), Some(3), None, None, None);
            let separate = (Some(79), Some(14), None, None, Some(0));
            for (brand, frames, gap, counts) in [
                ("litellm", vec![TEXT, STOP, USAGE, DONE], None, separate),
                (
                    "custom-openai",
                    vec![TEXT, &first, &second, &last, DONE],
                    None,
                    counted,
                ),
                (
                    "custom-openai",
                    vec![TEXT, &first, &second, STOP, DONE],
                    Some("absent"),
                    none,
                ),
                (
                    "custom-openai",
                    vec![TEXT, STOP, DONE],
                    Some("absent"),
                    none,
                ),
                (
                    "custom-openai",
                    vec![TEXT, &last, &conflict, DONE],
                    Some("ambiguous"),
                    none,
                ),
            ] {
                consume_both_from(&pool, brand, &frames, "San Francisco").await;
                assert_both(&pool, gap, counts, &frames.join("\n")).await;
            }
        }

        #[tokio::test]
        async fn usage_openrouter_interruption_keeps_only_a_received_final_chunk() {
            let (_tmp, pool) = pool().await;
            let last = router_final(
                json!("stop"),
                json!({"prompt_tokens": 14, "completion_tokens": 2, "total_tokens": 16}),
            );
            let error = r#"{"error":{"message":"overloaded","code":502},"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error"}]}"#;
            let filtered = STOP.replace("stop", "content_filter");
            for summary in [false, true] {
                for (frames, outcome, total) in [
                    (vec![TEXT, STOP], "cancelled", None),
                    (vec![TEXT, STOP, &last], "cancelled", Some(16)),
                    (vec![TEXT, error], "error", None),
                    (vec![TEXT, STOP, &last, error], "error", Some(16)),
                    // The filtered finish ends the response before its usage.
                    (vec![TEXT, &filtered, &last], "error", None),
                ] {
                    let mut stream =
                        stream_from(&pool, "openrouter", &frames, (summary, false)).await;
                    while let Some(Some(_)) = stream.next().now_or_never() {}
                    drop(stream);
                    usage::drain(&pool).await;
                    let rows = sqlx::query_as::<_, (String, Option<String>, Option<i64>)>(
                        "SELECT outcome, gap, input+output FROM assistant_usage",
                    )
                    .fetch_all(&pool)
                    .await
                    .unwrap();
                    let gap = total.is_none().then(|| "interrupted".to_owned());
                    assert_eq!(rows, [(outcome.to_owned(), gap, total)], "{frames:?}");
                    clear(&pool).await;
                }
            }
        }

        #[tokio::test]
        async fn usage_openrouter_final_chunk_emits_tool_calls_once() {
            let (_tmp, pool) = pool().await;
            let call = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"example_lookup","arguments":"{\"q\":1}"}}]},"finish_reason":"tool_calls"}]}"#;
            let last = router_final(
                json!("tool_calls"),
                json!({"prompt_tokens": 14, "completion_tokens": 2, "total_tokens": 16}),
            );
            let events = stream_from(&pool, "openrouter", &[call, &last, DONE], (false, true))
                .await
                .collect::<Vec<_>>()
                .await;
            assert!(matches!(
                events.as_slice(),
                [
                    Ok(ProviderEvent::MessageStart),
                    Ok(ProviderEvent::ToolCallReady { tool_call }),
                    Ok(ProviderEvent::StopReason { reason }),
                    Ok(ProviderEvent::MessageComplete),
                ] if tool_call.params == json!({"q": 1}) && reason == "tool_calls"
            ));
            usage::drain(&pool).await;
            let total: i64 = sqlx::query_scalar(
                "SELECT sum(input+output) FROM assistant_usage WHERE gap IS NULL",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(total, 16);
        }
    }

    #[tokio::test]
    async fn openrouter_model_probe_works_without_key_and_uses_stored_key() {
        use axum::{http::HeaderMap, routing::get, Router};
        use std::sync::{Arc, Mutex};

        let seen_auth = Arc::new(Mutex::new(Vec::new()));
        let captured_auth = seen_auth.clone();
        let router = Router::new().route(
            "/v1/models",
            get(move |headers: HeaderMap| {
                let seen_auth = captured_auth.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .map(|value| value.to_str().unwrap().to_string());
                    seen_auth.lock().unwrap().push(auth);
                    axum::Json(serde_json::json!({"data": [{"id": "openrouter/auto"}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let mut connection = conn_with_brand("openrouter");
        connection.base_url = Some(base_url);
        connection.secret_ref = "provider-connection::model-probe-no-key".into();
        let models = OpenAiAdapter.list_models(&connection).await.unwrap();
        assert_eq!(models[0].id, "openrouter/auto");

        connection.secret_ref = "provider-connection::model-probe-with-key".into();
        ProviderSecretStorage::set_secret(&connection.secret_ref, "  valid-key  ").unwrap();
        let models = OpenAiAdapter.list_models(&connection).await.unwrap();
        assert_eq!(models[0].id, "openrouter/auto");
        assert_eq!(
            *seen_auth.lock().unwrap(),
            vec![None, Some("Bearer valid-key".to_string())]
        );
    }

    #[tokio::test]
    async fn gemini_model_ids_lose_the_native_models_prefix() {
        use axum::{routing::get, Router};

        let router = Router::new().route(
            "/v1/models",
            get(|| async {
                axum::Json(serde_json::json!({
                    "data": [{ "id": "models/gemini-4-neon" }, { "id": "gemini-4-argon" }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        for (brand, want) in [
            ("gemini", ["gemini-4-neon", "gemini-4-argon"]),
            ("custom-openai", ["models/gemini-4-neon", "gemini-4-argon"]),
        ] {
            let mut connection = conn_with_brand(brand);
            connection.base_url = Some(base_url.clone());
            let models = OpenAiAdapter.list_models(&connection).await.unwrap();
            let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, want, "{brand}");
        }
    }

    /// Stored and hand-typed bases are read as they are, never rewritten:
    /// a versioned root or an as-written catalog base is used as written,
    /// anything else keeps the `/v1` that CLAI has always appended.
    #[test]
    fn api_root_keeps_legacy_bases_and_honours_versioned_ones() {
        let cases = [
            (
                "custom-openai",
                Some("http://localhost:11434"),
                "http://localhost:11434/v1",
            ),
            (
                "custom-openai",
                Some("http://localhost:11434/"),
                "http://localhost:11434/v1",
            ),
            (
                "groq",
                Some("https://api.groq.com/openai"),
                "https://api.groq.com/openai/v1",
            ),
            (
                "groq",
                Some("https://api.groq.com/openai/v1/"),
                "https://api.groq.com/openai/v1",
            ),
            (
                "custom-openai",
                Some("https://v1.example.com"),
                "https://v1.example.com/v1",
            ),
            (
                "custom-openai",
                Some("https://api.z.ai/api/coding/paas/v4"),
                "https://api.z.ai/api/coding/paas/v4",
            ),
            (
                "custom-openai",
                Some("https://example.com/api/v1beta"),
                "https://example.com/api/v1beta",
            ),
            (
                "custom-openai",
                Some("https://example.com/vision"),
                "https://example.com/vision/v1",
            ),
            (
                "custom-openai",
                Some("https://example.com/v1-beta"),
                "https://example.com/v1-beta/v1",
            ),
            (
                "deepseek",
                Some("https://api.deepseek.com/v1"),
                "https://api.deepseek.com/v1",
            ),
            (
                "litellm",
                Some("http://localhost:4000"),
                "http://localhost:4000/v1",
            ),
            (
                "perplexity",
                Some("https://api.perplexity.ai"),
                "https://api.perplexity.ai",
            ),
            // Saved before brands existed: the base, not the brand, decides.
            (
                "openai",
                Some("https://API.perplexity.ai/"),
                "https://API.perplexity.ai",
            ),
            // No stored base: the brand's catalog base, else OpenAI.
            ("openrouter", None, "https://openrouter.ai/api/v1"),
            (
                "gemini",
                None,
                "https://generativelanguage.googleapis.com/v1beta/openai",
            ),
            (
                "custom-openai",
                Some("https://generativelanguage.googleapis.com/v1beta/openai/"),
                "https://generativelanguage.googleapis.com/v1beta/openai",
            ),
            ("custom-openai", None, "https://api.openai.com/v1"),
        ];
        for (brand, base, want) in cases {
            let mut connection = conn_with_brand(brand);
            connection.base_url = base.map(str::to_string);
            assert_eq!(api_root(&connection), want, "{brand} {base:?}");
        }
    }

    #[test]
    fn hosted_provider_requires_stored_key() {
        let connection = conn_with_brand("openrouter");
        assert!(matches!(
            validate_api_key(&connection, None),
            Err(ProviderError::NotConfigured)
        ));
        assert!(matches!(
            validate_api_key(&connection, Some("  ".into())),
            Err(ProviderError::NotConfigured)
        ));
        assert_eq!(
            validate_api_key(&connection, Some("  token  ".into())).unwrap(),
            Some("token".into())
        );
    }

    #[test]
    fn keyless_provider_allows_missing_key() {
        assert_eq!(
            validate_api_key(&conn_with_brand("ollama"), None).unwrap(),
            None
        );
    }

    #[test]
    fn unknown_provider_requires_stored_key() {
        for brand in ["groq", "unknown-custom"] {
            let connection = conn_with_brand(brand);
            assert!(matches!(
                validate_api_key(&connection, None),
                Err(ProviderError::NotConfigured)
            ));
            assert!(matches!(
                validate_api_key(&connection, Some("  ".into())),
                Err(ProviderError::NotConfigured)
            ));
        }
    }

    #[test]
    fn catalog_extra_headers_are_brand_scoped() {
        // OpenRouter's attribution headers come from its catalog entry.
        let openrouter = catalog_extra_headers(&conn_with_brand("openrouter"));
        assert!(openrouter.iter().any(|(k, _)| k == "HTTP-Referer"));
        assert!(openrouter.iter().any(|(k, _)| k == "X-Title"));
        // A brand with no extra headers (or no catalog entry) yields none.
        assert!(catalog_extra_headers(&conn_with_brand("openai")).is_empty());
        assert!(catalog_extra_headers(&conn_with_brand("not-a-brand")).is_empty());
    }

    /// Regression (qwen3.8 via LiteLLM, captured wire log): the first
    /// tool_call delta carries the id, the 27 argument fragments that
    /// follow repeat `id` as an empty string. The empty strings must not
    /// erase the id, or `flush_tool_calls` drops the call and the turn
    /// ends with no visible text and no tool calls.
    #[test]
    fn empty_id_fragments_do_not_erase_tool_call_id() {
        let mut is_first = false;
        let mut tool_calls = PendingFinish::default();
        let call_id = "call_c8d731cf5ccd4d88b4c36489";
        let args = r#"{"cmd":"sed -n '35,75p' .github/workflows/ci.yml"}"#.to_string();

        let first = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"bash_exec\",\"arguments\":\"\"}}}}]}}}}]}}\n\n"
        );
        let events = parse_sse_frame(
            &SseEvent::new(&first, false),
            "openai",
            &mut is_first,
            &mut tool_calls,
        );
        assert!(events.is_empty());

        // 27 fragments with a present-but-empty id, each carrying a slice
        // of the arguments JSON, exactly like the captured stream.
        for slice in [
            &args[..12],
            &args[12..24],
            &args[24..36],
            &args[36..args.len()],
        ] {
            let frame = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"\",\"function\":{{\"arguments\":\"{}\"}}}}]}}}}]}}\n\n",
                slice.replace('"', r#"\""#)
            );
            let events = parse_sse_frame(
                &SseEvent::new(&frame, false),
                "openai",
                &mut is_first,
                &mut tool_calls,
            );
            assert!(events.is_empty(), "fragments carry no terminal reason");
        }

        let terminal = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
        assert!(parse_sse_frame(
            &SseEvent::new(terminal, false),
            "openai",
            &mut is_first,
            &mut tool_calls
        )
        .is_empty());
        let events = tool_calls.complete();
        assert!(matches!(
            events.as_slice(),
            [
                Ok(ProviderEvent::ToolCallReady { tool_call }),
                Ok(ProviderEvent::StopReason { reason }),
                Ok(ProviderEvent::MessageComplete),
            ] if
                tool_call.provider_call_id == call_id &&
                tool_call.tool_name == "bash_exec" &&
                tool_call.params == serde_json::json!({"cmd": "sed -n '35,75p' .github/workflows/ci.yml"}) &&
                reason == "tool_calls"
        ));
    }

    /// A terminal `finish_reason:"tool_calls"` that flushes zero calls
    /// must fail the turn, not complete it silently: the run would end
    /// green with neither visible text nor tool calls.
    #[test]
    fn announced_tool_calls_with_none_parsed_fails_the_turn() {
        let mut is_first = false;
        let mut tool_calls = PendingFinish::default();
        // Fragments that never carried an id: nothing to flush.
        let fragment = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"bash_exec\",\"arguments\":\"{}\"}}]}}]}\n\n";
        assert!(parse_sse_frame(
            &SseEvent::new(fragment, false),
            "openai",
            &mut is_first,
            &mut tool_calls
        )
        .is_empty());

        let terminal = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
        assert!(parse_sse_frame(
            &SseEvent::new(terminal, false),
            "openai",
            &mut is_first,
            &mut tool_calls
        )
        .is_empty());
        let events = tool_calls.complete();
        assert!(matches!(
            events.as_slice(),
            [
                Err(ProviderError::RequestFailed(message)),
                Ok(ProviderEvent::StopReason { reason }),
                Ok(ProviderEvent::MessageComplete),
            ] if message.contains("no tool call could be parsed") && reason == "tool_calls"
        ));
    }

    /// A terminal chunk may carry its first (or only) tool-call fragment
    /// in the same delta that announces `finish_reason:"tool_calls"`: the
    /// delta must be applied before the flush, or the call is lost and
    /// the turn trips the zero-flush guard.
    #[test]
    fn terminal_chunk_with_first_tool_call_fragment_is_flushed() {
        let mut is_first = false;
        let mut tool_calls = PendingFinish::default();
        let terminal = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash_exec","arguments":"{\"cmd\":\"ls\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        assert!(parse_sse_frame(
            &SseEvent::new(terminal, false),
            "openai",
            &mut is_first,
            &mut tool_calls
        )
        .is_empty());
        let events = tool_calls.complete();
        assert!(matches!(
            events.as_slice(),
            [
                Ok(ProviderEvent::ToolCallReady { tool_call }),
                Ok(ProviderEvent::StopReason { reason }),
                Ok(ProviderEvent::MessageComplete),
            ] if
                tool_call.provider_call_id == "call_1" &&
                tool_call.tool_name == "bash_exec" &&
                tool_call.params == serde_json::json!({"cmd": "ls"}) &&
                reason == "tool_calls"
        ));
    }

    /// The terminal chunk may also carry the final arguments fragment:
    /// flushing before applying that delta would truncate the call.
    #[test]
    fn terminal_chunk_final_argument_fragment_is_not_lost() {
        let mut is_first = false;
        let mut tool_calls = PendingFinish::default();
        let head = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_2","function":{"name":"bash_exec","arguments":"{\"cmd\":"}}]}}]}"#;
        assert!(parse_sse_frame(
            &SseEvent::new(head, false),
            "openai",
            &mut is_first,
            &mut tool_calls
        )
        .is_empty());

        let terminal = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        assert!(parse_sse_frame(
            &SseEvent::new(terminal, false),
            "openai",
            &mut is_first,
            &mut tool_calls
        )
        .is_empty());
        let events = tool_calls.complete();
        assert!(matches!(
            events.as_slice(),
            [
                Ok(ProviderEvent::ToolCallReady { tool_call }),
                Ok(ProviderEvent::StopReason { reason }),
                Ok(ProviderEvent::MessageComplete),
            ] if
                tool_call.provider_call_id == "call_2" &&
                tool_call.params == serde_json::json!({"cmd": "ls"}) &&
                reason == "tool_calls"
        ));
    }

    /// Gemini's thought signatures on its OpenAI-compatible layer. The
    /// tool-call shapes are the documented Chat Completions "Parallel
    /// function calling example" (docs.cloud.google.com/gemini-enterprise-agent-platform/models/thinking/thought-signatures):
    /// `extra_content.google.thought_signature`, on the first call only.
    /// Streamed, they arrive as `delta.tool_calls` fragments, which is where
    /// the Vercel AI SDK's openai-compatible provider reads them.
    mod gemini_thought_signatures {
        use super::*;

        const PARIS: &str = "function-call-f3b9ecb3-d55f-4076-98c8-b13e9d1c0e01";
        const LONDON: &str = "function-call-335673ad-913e-42d1-bbf5-387c8ab80f44";
        const PARALLEL_CALLS: &str = r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"function-call-f3b9ecb3-d55f-4076-98c8-b13e9d1c0e01","type":"function","function":{"name":"get_current_temperature","arguments":"{\"location\":\"Paris\"}"},"extra_content":{"google":{"thought_signature":"<SIGNATURE_A>"}}},{"index":1,"id":"function-call-335673ad-913e-42d1-bbf5-387c8ab80f44","type":"function","function":{"name":"get_current_temperature","arguments":"{\"location\":\"London\"}"}}]}}]}"#;
        const TOOL_CALLS_FINISH: &str =
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#;

        #[tokio::test]
        async fn gemini_compatible_tools_require_done_or_a_valid_finish() {
            for (ending, complete) in [
                ("", false),
                (r#"data: {"choices":[{"finish_reason":""}]}"#, false),
                ("data: [DONE]", true),
                (TOOL_CALLS_FINISH, true),
            ] {
                let body = format!("{PARALLEL_CALLS}\n\n{ending}\n\n");
                let events: Vec<_> = sse_to_provider_events(
                    futures::stream::iter([Ok(Bytes::from(body))]),
                    "gemini".into(),
                )
                .collect()
                .await;
                if complete {
                    assert!(matches!(
                        events.last(),
                        Some(Ok(ProviderEvent::MessageComplete))
                    ));
                    assert_eq!(
                        events
                            .iter()
                            .filter(|e| matches!(e, Ok(ProviderEvent::ToolCallReady { .. })))
                            .count(),
                        2
                    );
                } else {
                    assert!(
                        matches!(events.last(), Some(Err(error)) if error.kind() == Some(crate::assistant::providers::failure::FailureKind::Transient))
                    );
                    assert!(!events
                        .iter()
                        .any(|e| matches!(e, Ok(ProviderEvent::ToolCallReady { .. }))));
                }
            }
        }

        fn ready_calls(frames: &[&str]) -> Vec<ToolInvocationDraft> {
            let mut is_first = true;
            let mut buf = PendingFinish::default();
            frames
                .iter()
                .copied()
                .chain(["data: [DONE]"])
                .flat_map(|frame| {
                    parse_sse_frame(
                        &SseEvent::new(frame, false),
                        "gemini",
                        &mut is_first,
                        &mut buf,
                    )
                })
                .filter_map(|event| match event {
                    Ok(ProviderEvent::ToolCallReady { tool_call }) => Some(tool_call),
                    _ => None,
                })
                .collect()
        }

        fn tool_use(id: &str, location: &str, signature: Option<&str>) -> ContentPart {
            ContentPart::ToolUse {
                tool_call_id: id.into(),
                provider_call_id: None,
                tool_name: "get_current_temperature".into(),
                arguments: serde_json::json!({ "location": location }),
                thought_signature: signature.map(Into::into),
            }
        }

        fn parallel_turn(signature: Option<&str>) -> CompletionRequest {
            CompletionRequest {
                run_id: "run".into(),
                session_id: "session".into(),
                model_id: "gemini-4-neon".into(),
                messages: vec![
                    ProviderInputMessage {
                        role: MessageRole::User,
                        content: vec![ContentPart::Text {
                            text: "Check the weather in Paris and London.".into(),
                        }],
                    },
                    ProviderInputMessage {
                        role: MessageRole::Assistant,
                        content: vec![
                            tool_use(PARIS, "Paris", signature),
                            tool_use(LONDON, "London", None),
                        ],
                    },
                ],
                tools: Vec::new(),
                temperature: None,
                max_output_tokens: None,
                images: HashMap::new(),
            }
        }

        #[test]
        fn only_the_first_parallel_call_keeps_a_signature() {
            let calls = ready_calls(&[PARALLEL_CALLS, TOOL_CALLS_FINISH]);
            let got: Vec<_> = calls
                .iter()
                .map(|c| (c.provider_call_id.as_str(), c.thought_signature.as_deref()))
                .collect();
            assert_eq!(got, [(PARIS, Some("<SIGNATURE_A>")), (LONDON, None)]);
        }

        /// A signature on the first fragment survives the argument
        /// fragments after it, which carry none.
        #[test]
        fn signature_survives_later_fragments() {
            let head = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash_exec","arguments":""},"extra_content":{"google":{"thought_signature":"sig"}}}]}}]}"#;
            let tail = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"","function":{"arguments":"{}"},"extra_content":{"google":{"thought_signature":""}}}]}}]}"#;
            let calls = ready_calls(&[head, tail, TOOL_CALLS_FINISH]);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].thought_signature.as_deref(), Some("sig"));
        }

        #[test]
        fn a_call_without_a_signature_is_sent_back_without_one() {
            let unsigned = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash_exec","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
            let calls = ready_calls(&[unsigned]);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].thought_signature, None);

            let body = build_request_body(&parallel_turn(None), true);
            assert!(!body.to_string().contains("extra_content"), "{body}");
        }

        /// The assistant message of the documented step 2 request.
        #[test]
        fn signature_is_sent_back_on_the_call_that_carried_it() {
            let body = build_request_body(&parallel_turn(Some("<SIGNATURE_A>")), true);
            let documented = serde_json::json!([
                {
                    "extra_content": { "google": { "thought_signature": "<SIGNATURE_A>" } },
                    "function": {
                        "arguments": "{\"location\":\"Paris\"}",
                        "name": "get_current_temperature"
                    },
                    "id": PARIS,
                    "type": "function"
                },
                {
                    "function": {
                        "arguments": "{\"location\":\"London\"}",
                        "name": "get_current_temperature"
                    },
                    "id": LONDON,
                    "type": "function"
                }
            ]);
            assert_eq!(body["messages"][1]["tool_calls"], documented);
        }

        /// Every other brand gets the body it got before signatures were
        /// stored, even for history Gemini signed.
        #[test]
        fn other_brands_get_a_byte_identical_body() {
            let signed = build_request_body(&parallel_turn(Some("<SIGNATURE_A>")), false);
            let unsigned = build_request_body(&parallel_turn(None), false);
            assert_eq!(signed.to_string(), unsigned.to_string());
        }

        /// Through `stream_completion`: the Gemini brand gets the signature
        /// back, a custom OpenAI-compatible server does not.
        #[tokio::test]
        async fn only_the_gemini_brand_is_sent_signatures() {
            use axum::{routing::post, Router};
            use std::sync::{Arc, Mutex};

            let bodies = Arc::new(Mutex::new(Vec::new()));
            let captured = bodies.clone();
            let router = Router::new().route(
                "/v1/chat/completions",
                post(move |body: String| {
                    let captured = captured.clone();
                    async move {
                        captured.lock().unwrap().push(body);
                        "data: [DONE]\n\n"
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

            for brand in ["gemini", "custom-openai"] {
                let mut connection = conn_with_brand(brand);
                connection.base_url = Some(base_url.clone());
                connection.secret_ref = format!("provider-connection::signatures-{brand}");
                ProviderSecretStorage::set_secret(&connection.secret_ref, "key").unwrap();
                let stream = OpenAiAdapter
                    .stream_completion(&connection, parallel_turn(Some("<SIGNATURE_A>")))
                    .await
                    .unwrap();
                stream.collect::<Vec<_>>().await;
            }

            let bodies = bodies.lock().unwrap();
            assert_eq!(bodies.len(), 2);
            assert!(bodies[0].contains(r#""thought_signature":"<SIGNATURE_A>""#));
            assert!(!bodies[1].contains("extra_content"), "{}", bodies[1]);
        }
    }

    mod stream_errors {
        use super::*;
        use crate::assistant::providers::failure::FailureKind;
        use crate::assistant::providers::retry::{
            retry_transient, until_first_output, RetryHooks, RetryStop,
        };
        use crate::assistant::providers::types::ProviderStream;
        use tokio_util::sync::CancellationToken;

        /// OpenRouter's documented mid-stream failure: HTTP 200, then one
        /// chunk with a top-level `error` and `finish_reason:"error"`
        /// (openrouter.ai/docs/api-reference/streaming).
        const ERROR_CHUNK: &str = r#"data: {"id":"cmpl-abc123","object":"chat.completion.chunk","created":1234567890,"model":"openai/gpt-4o","provider":"openai","error":{"code":502,"message":"Provider disconnected unexpectedly"},"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error"}]}"#;
        const TEXT: &str = r#"data: {"choices":[{"delta":{"content":"Hello"}}]}"#;
        const THINKING: &str = r#"data: {"choices":[{"delta":{"reasoning_content":"Hmm"}}]}"#;
        const DONE: &str = "data: [DONE]";

        fn finish(reason: &str) -> String {
            format!(r#"data: {{"choices":[{{"delta":{{}},"finish_reason":"{reason}"}}]}}"#)
        }

        fn sse(frames: &[String]) -> ProviderStream {
            let body: String = frames.iter().map(|frame| format!("{frame}\n\n")).collect();
            let bytes = futures::stream::iter(vec![Ok(Bytes::from(body))]);
            Box::pin(sse_to_provider_events(bytes, "openrouter".into()))
        }

        async fn events(frames: &[String]) -> Vec<ProviderEvent> {
            sse(frames).map(|event| event.unwrap()).collect().await
        }

        /// Opens the streams in `attempts`, one per request, the way the
        /// turn and the compaction open theirs. Returns what the caller gets
        /// and the number of requests.
        async fn open(attempts: &[&[String]]) -> (Result<Vec<ProviderEvent>, RetryStop>, usize) {
            let cancel = CancellationToken::new();
            let hooks = RetryHooks::silent(&cancel);
            let mut requests = 0;
            let opened = retry_transient(&hooks, || {
                let frames = attempts[requests];
                requests += 1;
                until_first_output(sse(frames))
            })
            .await;
            let outcome = match opened {
                Ok(stream) => Ok(stream.map(|event| event.unwrap()).collect().await),
                Err(stop) => Err(stop),
            };
            (outcome, requests)
        }

        fn s(frames: &[&str]) -> Vec<String> {
            frames.iter().map(|frame| frame.to_string()).collect()
        }

        #[tokio::test(start_paused = true)]
        async fn interrupted_openai_tool_fragment_is_retried_but_visible_deltas_are_kept_once() {
            let fragment = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{"}}]}}]}"#;
            let (recovered, attempts) = open(&[&s(&[fragment]), &s(&[TEXT, DONE])]).await;
            assert_eq!(attempts, 2);
            let recovered = recovered.unwrap();
            assert!(
                matches!(recovered.as_slice(), [ProviderEvent::MessageStart, ProviderEvent::TextDelta { text }, ProviderEvent::MessageComplete] if text == "Hello")
            );
            for visible in [TEXT, THINKING] {
                let mut attempts = 0;
                let cancel = CancellationToken::new();
                let stream = retry_transient(&RetryHooks::silent(&cancel), || {
                    attempts += 1;
                    until_first_output(sse(&s(&[visible, fragment])))
                })
                .await
                .unwrap();
                let received: Vec<_> = stream.collect().await;
                assert_eq!(attempts, 1);
                assert!(
                    matches!(received.as_slice(), [Ok(ProviderEvent::MessageStart), Ok(ProviderEvent::TextDelta { .. } | ProviderEvent::ThinkingDelta { .. }), Err(e)] if e.kind() == Some(FailureKind::Transient))
                );
            }
        }

        #[tokio::test]
        async fn recognized_finish_remains_pending_through_the_trailer() {
            let usage = r#"data: {"choices":[],"usage":{"completion_tokens":1}}"#;
            for trailer in [vec![], vec![usage], vec![usage, DONE]] {
                let mut frames = vec![TEXT.into(), finish("stop")];
                frames.extend(s(&trailer));
                assert!(matches!(
                    events(&frames).await.as_slice(),
                    [
                        ProviderEvent::MessageStart,
                        ProviderEvent::TextDelta { .. },
                        ProviderEvent::StopReason { .. },
                        ProviderEvent::MessageComplete
                    ]
                ));
            }
            for reason in ["stop", "tool_calls"] {
                let call = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{}"}}]}}]}"#;
                let frames = [
                    call.into(),
                    finish(reason),
                    usage.into(),
                    ERROR_CHUNK.into(),
                    DONE.into(),
                ];
                assert!(
                    matches!(events(&frames).await.as_slice(), [ProviderEvent::MessageStart, ProviderEvent::ProviderError { failure }] if failure.kind == FailureKind::Transient)
                );
            }
        }

        #[tokio::test]
        async fn unterminated_openai_trailer_must_decode_before_tools_are_released() {
            let call = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
            let read = |trailer: &str| {
                let bytes = Bytes::from(format!("{call}\n\n{trailer}"));
                sse_to_provider_events(futures::stream::iter([Ok(bytes)]), "openrouter".into())
                    .collect::<Vec<_>>()
            };
            for truncated in ["dat", "data:", r#"data: {"error":"#, "data: [DO"] {
                assert!(matches!(read(truncated).await.as_slice(),
                    [Ok(ProviderEvent::MessageStart), Err(error)] if error.kind() == Some(FailureKind::Transient)));
            }
            for complete in [
                r#"data: {"choices":[],"usage":{"completion_tokens":1}}"#,
                DONE,
            ] {
                assert!(matches!(
                    read(complete).await.as_slice(),
                    [
                        Ok(ProviderEvent::MessageStart),
                        Ok(ProviderEvent::ToolCallReady { .. }),
                        Ok(ProviderEvent::StopReason { .. }),
                        Ok(ProviderEvent::MessageComplete)
                    ]
                ));
            }
            assert!(matches!(read(ERROR_CHUNK).await.as_slice(),
                [Ok(ProviderEvent::MessageStart), Ok(ProviderEvent::ProviderError { failure })] if failure.message == "Provider disconnected unexpectedly"));
        }

        /// A trailer's `data:` fields decode as one event, whether it is
        /// delimited or ends the body, and whatever the line endings and
        /// transport chunks.
        #[tokio::test]
        async fn multiline_trailer_decides_whether_buffered_tools_are_released() {
            let call = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
            let usage = "data: {\"choices\":[],\ndata: \"usage\":{\"completion_tokens\":1}}";
            let overloaded = "data: {\"error\":{\"code\":502,\ndata:\"message\":\"Overloaded\"}}";
            for (trailer, releases) in [(usage, true), (overloaded, false)] {
                for delimiter in ["\n\n", ""] {
                    for newline in ["\n", "\r\n"] {
                        let body =
                            format!("{TEXT}\n\n{THINKING}\n\n{call}\n\n{trailer}{delimiter}")
                                .replace('\n', newline);
                        for chunk_len in [body.len(), 1] {
                            let chunks: Vec<_> = body
                                .as_bytes()
                                .chunks(chunk_len)
                                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                                .collect();
                            let events: Vec<_> = sse_to_provider_events(
                                futures::stream::iter(chunks),
                                "openrouter".into(),
                            )
                            .collect()
                            .await;
                            let (visible, ending) = events.split_at(events.len().min(3));
                            assert!(
                                matches!(
                                    visible,
                                    [
                                        Ok(ProviderEvent::MessageStart),
                                        Ok(ProviderEvent::TextDelta { .. }),
                                        Ok(ProviderEvent::ThinkingDelta { .. })
                                    ]
                                ),
                                "{body:?} in {chunk_len}-byte chunks: {events:?}"
                            );
                            let ended = if releases {
                                matches!(ending, [Ok(ProviderEvent::ToolCallReady { .. }), Ok(ProviderEvent::StopReason { reason }), Ok(ProviderEvent::MessageComplete)] if reason == "tool_calls")
                            } else {
                                matches!(ending, [Ok(ProviderEvent::ProviderError { failure })] if failure.kind == FailureKind::Transient && failure.message == "Overloaded")
                            };
                            assert!(ended, "{body:?} in {chunk_len}-byte chunks: {events:?}");
                        }
                    }
                }
            }
        }

        /// Blank lines that mix `\n` and `\r\n` end each event, so
        /// neighbouring events are not merged into one undecodable payload.
        #[tokio::test]
        async fn mixed_line_endings_still_separate_events() {
            let usage = "data: {\"choices\":[],\r\ndata: \"usage\":{\"completion_tokens\":1}}";
            let stop = finish("stop");
            let body = format!("{TEXT}\n\r\n{THINKING}\r\n\n{stop}\n\r\n{usage}\r\n\n{DONE}\n\r\n");
            for chunk_len in [body.len(), 1] {
                let chunks: Vec<_> = body
                    .as_bytes()
                    .chunks(chunk_len)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                let events: Vec<_> =
                    sse_to_provider_events(futures::stream::iter(chunks), "openrouter".into())
                        .collect()
                        .await;
                assert!(
                    matches!(
                        events.as_slice(),
                        [
                            Ok(ProviderEvent::MessageStart),
                            Ok(ProviderEvent::TextDelta { .. }),
                            Ok(ProviderEvent::ThinkingDelta { .. }),
                            Ok(ProviderEvent::StopReason { reason }),
                            Ok(ProviderEvent::MessageComplete)
                        ] if reason == "stop"
                    ),
                    "{chunk_len}-byte chunks: {events:?}"
                );
            }
        }

        const TOOL_CALLS: &str = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;

        /// After a valid finish, only a cut trailer withholds the tools: a
        /// last line that ends with the body and could still have become
        /// `data:`, or data that does not decode at EOF. A complete event
        /// that does not decode is logged and skipped, as before. The
        /// trailer at EOF is read without surrounding whitespace.
        #[tokio::test]
        async fn after_a_valid_finish_only_a_cut_trailer_withholds_the_tools() {
            let read = |body: String| {
                sse_to_provider_events(
                    futures::stream::iter([Ok(Bytes::from(body))]),
                    "openrouter".into(),
                )
                .collect::<Vec<_>>()
            };
            for complete in [
                "",
                " \r\n",
                "dat\n",
                "dat\r\n",
                " dat\n",
                "dat \r\n",
                ": keep-alive",
                "data: {\n\n",
            ] {
                assert!(
                    matches!(
                        read(format!("{TOOL_CALLS}\n\n{complete}")).await.as_slice(),
                        [
                            Ok(ProviderEvent::MessageStart),
                            Ok(ProviderEvent::ToolCallReady { .. }),
                            Ok(ProviderEvent::StopReason { .. }),
                            Ok(ProviderEvent::MessageComplete)
                        ]
                    ),
                    "{complete:?}"
                );
            }
            for cut in [
                "dat",
                "dat\r",
                " dat",
                "dat ",
                "\r\n dat",
                "event: x\nda",
                "data: {",
                "data: {\n",
            ] {
                assert!(
                    matches!(read(format!("{TOOL_CALLS}\n\n{cut}")).await.as_slice(),
                        [Ok(ProviderEvent::MessageStart), Err(error)] if error.kind() == Some(FailureKind::Transient)),
                    "{cut:?}"
                );
            }
            let unfinished = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{}"}}]}}]}"#;
            assert!(matches!(read(format!("{unfinished}\n\n")).await.as_slice(),
                [Ok(ProviderEvent::MessageStart), Err(error)] if error.kind() == Some(FailureKind::Transient)));
        }

        /// An indented provider error after a valid tool batch, left at EOF,
        /// still fails the turn, and none of the batch's tools are released.
        #[tokio::test]
        async fn indented_error_trailer_at_eof_withholds_the_tools() {
            let trailer = r#" data: {"error":{"code":502,"message":"Provider disconnected"}}"#;
            let body = format!("{TOOL_CALLS}\n\n{trailer}");
            for chunk_len in [body.len(), 1] {
                let chunks: Vec<_> = body
                    .as_bytes()
                    .chunks(chunk_len)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                let events: Vec<_> =
                    sse_to_provider_events(futures::stream::iter(chunks), "openrouter".into())
                        .collect()
                        .await;
                assert!(
                    matches!(
                        events.as_slice(),
                        [
                            Ok(ProviderEvent::MessageStart),
                            Ok(ProviderEvent::ProviderError { failure })
                        ] if failure.kind == FailureKind::Transient
                            && failure.message == "Provider disconnected"
                    ),
                    "{chunk_len}-byte chunks: {events:?}"
                );
            }
        }

        /// `data:` lines join with newlines, so a payload split inside a
        /// JSON string does not decode: it is skipped, not shown joined.
        #[tokio::test]
        async fn data_split_inside_a_string_is_not_shown() {
            let split = "data: {\"choices\":[{\"delta\":{\"content\":\"hel\ndata: lo\"}}]}";
            assert!(matches!(
                events(&[split.into(), TEXT.into(), finish("stop"), DONE.into()]).await.as_slice(),
                [
                    ProviderEvent::MessageStart,
                    ProviderEvent::TextDelta { text },
                    ProviderEvent::StopReason { .. },
                    ProviderEvent::MessageComplete
                ] if text == "Hello"
            ));
        }

        #[tokio::test]
        async fn budget_finish_with_complete_arguments_can_dispatch_the_batch() {
            let call = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"test","arguments":"{}"}}]},"finish_reason":"length"}]}"#;
            assert!(
                matches!(events(&s(&[call])).await.as_slice(), [ProviderEvent::MessageStart, ProviderEvent::ToolCallReady { .. }, ProviderEvent::StopReason { reason }, ProviderEvent::MessageComplete] if reason == "length")
            );
        }

        #[tokio::test]
        async fn error_chunk_becomes_a_classified_provider_error() {
            assert!(matches!(
                events(&s(&[ERROR_CHUNK])).await.as_slice(),
                [
                    ProviderEvent::MessageStart,
                    ProviderEvent::ProviderError { failure },
                ] if failure.kind == FailureKind::Transient
                    && failure.message == "Provider disconnected unexpectedly"
            ));
        }

        #[tokio::test(start_paused = true)]
        async fn error_chunk_as_the_first_chunk_is_retried() {
            let (outcome, requests) = open(&[&s(&[ERROR_CHUNK]), &s(&[TEXT, DONE])]).await;
            assert_eq!(requests, 2);
            let events = outcome.unwrap();
            assert!(events.iter().any(
                |event| matches!(event, ProviderEvent::TextDelta { text } if text == "Hello")
            ));
            assert!(!events
                .iter()
                .any(|event| matches!(event, ProviderEvent::ProviderError { .. })));
        }

        #[tokio::test(start_paused = true)]
        async fn error_chunk_after_output_is_not_retried() {
            for output in [TEXT, THINKING] {
                let (outcome, requests) = open(&[&s(&[output, ERROR_CHUNK])]).await;
                assert_eq!(requests, 1, "{output}");
                assert!(
                    matches!(
                        outcome.unwrap().as_slice(),
                        [
                            ProviderEvent::MessageStart,
                            ProviderEvent::TextDelta { .. } | ProviderEvent::ThinkingDelta { .. },
                            ProviderEvent::ProviderError { failure },
                        ] if failure.kind == FailureKind::Transient
                    ),
                    "{output}"
                );
            }
        }

        #[tokio::test(start_paused = true)]
        async fn filtered_finish_reasons_are_content_filtered_and_not_retried() {
            for reason in ["sensitive", "content_filter"] {
                let after_text = events(&[TEXT.into(), finish(reason)]).await;
                assert!(
                    matches!(
                        after_text.as_slice(),
                        [
                            ProviderEvent::MessageStart,
                            ProviderEvent::TextDelta { .. },
                            ProviderEvent::ProviderError { failure },
                        ] if failure.kind == FailureKind::ContentFiltered
                    ),
                    "{reason}: {after_text:?}"
                );
                let (outcome, requests) = open(&[&[finish(reason)]]).await;
                assert_eq!(requests, 1, "{reason}");
                assert!(
                    matches!(
                        outcome,
                        Err(RetryStop::Failed(ref error))
                            if error.kind() == Some(FailureKind::ContentFiltered)
                    ),
                    "{reason}"
                );
            }
        }

        /// The turn compacts once when the opening fails with
        /// `is_context_limit`; a context-window finish before any output
        /// now fails the opening.
        #[tokio::test(start_paused = true)]
        async fn context_window_finish_before_output_goes_to_compaction() {
            let (outcome, requests) = open(&[&[finish("model_context_window_exceeded")]]).await;
            assert_eq!(requests, 1);
            let Err(RetryStop::Failed(error)) = outcome else {
                panic!("expected a failed opening, got {outcome:?}");
            };
            assert!(error.is_context_limit());
        }

        /// A stream with no output is read to its end before it is handed
        /// over; the caller must still be able to poll it.
        #[tokio::test]
        async fn a_stream_without_output_is_replayed_whole() {
            let (outcome, requests) = open(&[&[finish("stop"), DONE.into()]]).await;
            assert_eq!(requests, 1);
            assert!(matches!(
                outcome.unwrap().as_slice(),
                [
                    ProviderEvent::MessageStart,
                    ProviderEvent::StopReason { .. },
                    ProviderEvent::MessageComplete,
                ]
            ));
        }
    }
}
