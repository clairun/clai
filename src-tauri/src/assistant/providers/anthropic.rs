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
use super::failure::{anthropic_refusal, classify_stream_error, read_failure};
use super::sse::{sse_events, SseEvent};
use super::types::{
    handle_malformed_frames, read_off_worker, MalformedFrames, ProviderAdapter, ProviderError,
    ProviderStream, SessionlessSend,
};
use super::ModelsSource;

pub const ANTHROPIC_PROVIDER_ID: &str = "anthropic";

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// `max_tokens` when neither the request nor the brand sets one: the
/// largest value every current Claude model accepts (Claude Sonnet 4.5,
/// Opus 4.5 and Haiku 4.5 cap output at 64000).
const DEFAULT_MAX_TOKENS: u32 = 64_000;

pub fn provider_descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        id: ANTHROPIC_PROVIDER_ID.to_string(),
        display_name: "Anthropic-Compatible".to_string(),
        protocol_family: ProtocolFamily::Anthropic,
        supported_auth_modes: vec![AuthMode::DeveloperApiKey],
        configurable_base_url: true,
        is_cli_backed: false,
    }
}

pub struct AnthropicAdapter;

#[async_trait]
impl ProviderAdapter for AnthropicAdapter {
    fn provider_id(&self) -> &'static str {
        ANTHROPIC_PROVIDER_ID
    }

    fn protocol_family(&self) -> ProtocolFamily {
        ProtocolFamily::Anthropic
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
        let api_key = || match typed_key {
            Some(key) => Ok(key.to_string()),
            None => get_api_key(connection),
        };
        let url = match super::models_source(connection, endpoint_url) {
            ModelsSource::Curated(models) => return Ok(models),
            ModelsSource::OpenAiCompatible { url, capabilities } => {
                let api_key = api_key()?;
                return super::fetch_models_openai_compatible(
                    &catalog::error_code_brand(connection),
                    &url,
                    Some(api_key.as_str()),
                    capabilities.as_ref(),
                )
                .await;
            }
            ModelsSource::Endpoint(url) => url,
        };
        let api_key = api_key()?;

        tracing::info!(
            url = %url,
            protocol_id = %connection.protocol_id,
            "Fetching models from Anthropic-compatible provider"
        );

        let client = Client::new();
        let resp = client
            .get(&url)
            .header("x-api-key", &api_key)
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .send()
            .await
            .map_err(|e| {
                tracing::error!(url = %url, error = %e, "HTTP request failed");
                ProviderError::RequestFailed(e.to_string())
            })?;

        if !resp.status().is_success() {
            let brand = catalog::error_code_brand(connection);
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
                let id = m["id"].as_str()?.to_string();
                let display_name = m["display_name"].as_str().unwrap_or(&id).to_string();
                Some(ModelInfo {
                    id,
                    display_name,
                    supports_tools: true,
                    // Anthropic API models in current rotation are all
                    // multimodal (Claude 3+ accept image blocks).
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
        stream_messages(connection, api_key, request, MalformedFrames::Skip).await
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
            stream_messages(&connection, api_key, request, MalformedFrames::Fail).await
        }))
    }
}

pub(super) async fn stream_messages(
    connection: &ProviderConnection,
    api_key: String,
    request: CompletionRequest,
    malformed: MalformedFrames,
) -> Result<ProviderStream, ProviderError> {
    let url = endpoint_url(connection, "messages");
    let body = build_request_body(connection, &request);

    let client = Client::new();
    let builder = client
        .post(&url)
        .header("x-api-key", &api_key)
        .header("anthropic-version", ANTHROPIC_API_VERSION)
        .header("Content-Type", "application/json")
        .json(&body);
    let outbound = builder
        .build()
        .map_err(|e| ProviderError::RequestFailed(e.to_string()))?;
    let mut attempt = super::api_attempt(&outbound, &request.model_id);
    let resp = client
        .execute(outbound)
        .await
        .inspect_err(|_| crate::assistant::usage::finish(&mut attempt, "error"))
        .map_err(|e| ProviderError::RequestFailed(e.to_string()))?;

    let brand = catalog::error_code_brand(connection);
    if !resp.status().is_success() {
        crate::assistant::usage::finish(&mut attempt, "error");
        return Err(ProviderError::Failed(read_failure(&brand, resp).await));
    }

    let byte_stream = resp.bytes_stream();
    let event_stream = sse_to_provider_events_with(byte_stream, brand, malformed, attempt);

    Ok(Box::pin(event_stream))
}

fn get_api_key(connection: &ProviderConnection) -> Result<String, ProviderError> {
    ProviderSecretStorage::get_secret(&connection.secret_ref)
        .map_err(|e| ProviderError::RequestFailed(format!("Failed to read API key: {}", e)))?
        .ok_or(ProviderError::NotConfigured)
}

/// Anthropic-compatible bases omit the version, as the Anthropic SDKs'
/// `base_url` does (e.g. `https://api.minimax.io/anthropic`). A connection
/// without a base uses its brand's catalog base, so a brand's key never goes
/// to Anthropic by default.
pub(super) fn endpoint_url(connection: &ProviderConnection, endpoint: &str) -> String {
    let catalog_base = catalog::get_entry(&connection.provider_id).and_then(|e| e.default_base_url);
    let base = connection
        .base_url
        .as_deref()
        .or(catalog_base.as_deref())
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/');
    format!("{base}/v1/{endpoint}")
}

// =============================================================================
// Request Building
// =============================================================================

pub(in crate::assistant) fn build_request_body(
    connection: &ProviderConnection,
    request: &CompletionRequest,
) -> serde_json::Value {
    // Anthropic separates system from messages
    let mut system_parts: Vec<serde_json::Value> = Vec::new();
    let mut messages: Vec<serde_json::Value> = Vec::new();

    for msg in &request.messages {
        match msg.role {
            MessageRole::System => {
                let text = msg
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !text.is_empty() {
                    system_parts.push(json!({ "type": "text", "text": text }));
                }
            }
            MessageRole::User | MessageRole::Assistant | MessageRole::Tool => {
                if let Some(m) = build_message(msg, &request.images) {
                    push_turn(&mut messages, m);
                }
            }
        }
    }

    let mut body = json!({
        "model": request.model_id,
        "messages": messages,
        "stream": true,
        "max_tokens": request
            .max_output_tokens
            .or_else(|| catalog::default_max_output_tokens(connection))
            .unwrap_or(DEFAULT_MAX_TOKENS),
    });

    if !system_parts.is_empty() {
        body["system"] = json!(system_parts);
    }

    if !request.tools.is_empty() {
        let tools: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect();
        body["tools"] = json!(tools);
    }

    if let Some(temp) = request.temperature {
        body["temperature"] = json!(temp);
    }

    if let Some(level) = connection.thinking_level {
        body["output_config"] = json!({ "effort": level });
    }

    body
}

/// Appends `turn`, folding it into the previous message when both are user
/// turns. The API combines consecutive user turns anyway, but Anthropic's
/// parallel tool use guide warns that a separate user message per tool result
/// teaches Claude to stop calling tools in parallel.
fn push_turn(messages: &mut Vec<serde_json::Value>, mut turn: serde_json::Value) {
    if let Some(last) = messages
        .last_mut()
        .filter(|last| last["role"] == "user" && turn["role"] == "user")
    {
        if let (Some(blocks), Some(more)) = (
            last.get_mut("content")
                .and_then(serde_json::Value::as_array_mut),
            turn.get_mut("content")
                .and_then(serde_json::Value::as_array_mut),
        ) {
            blocks.append(more);
            return;
        }
    }
    messages.push(turn);
}

/// Build a single Anthropic message. Tool results become role: "user" with tool_result content.
fn build_message(
    msg: &crate::assistant::types::ProviderInputMessage,
    images: &HashMap<String, ResolvedImage>,
) -> Option<serde_json::Value> {
    match msg.role {
        MessageRole::System => None, // handled separately
        MessageRole::User => {
            let content = user_content_parts(&msg.content, images);
            if content.is_empty() {
                return None;
            }
            Some(json!({ "role": "user", "content": content }))
        }
        MessageRole::Assistant => {
            let mut content: Vec<serde_json::Value> = Vec::new();

            for part in &msg.content {
                match part {
                    // Replay the signed thinking block verbatim. The engine
                    // places Thinking first in content, so it lands first here —
                    // which Anthropic requires for tool-use continuation. Do NOT
                    // reformat the text; the signature signs it byte-for-byte.
                    ContentPart::Thinking {
                        text,
                        signature: Some(signature),
                    } if !text.is_empty() => {
                        content.push(json!({
                            "type": "thinking",
                            "thinking": text,
                            "signature": signature,
                        }));
                    }
                    // Unsigned thinking (OpenAI reasoning_content, CLI agents, or
                    // pre-feature history) can't be re-signed; Anthropic rejects
                    // thinking blocks without a valid signature, so drop it.
                    ContentPart::Thinking { .. } => {}
                    ContentPart::Text { text } if !text.is_empty() => {
                        content.push(json!({ "type": "text", "text": text }));
                    }
                    ContentPart::Text { .. } => {}
                    ContentPart::ToolUse {
                        tool_call_id,
                        provider_call_id,
                        tool_name,
                        arguments,
                        ..
                    } => {
                        content.push(json!({
                            "type": "tool_use",
                            "id": wire_call_id(tool_call_id, provider_call_id.as_deref()),
                            "name": tool_name,
                            "input": arguments,
                        }));
                    }
                    _ => {}
                }
            }

            if content.is_empty() {
                return None;
            }
            Some(json!({ "role": "assistant", "content": content }))
        }
        MessageRole::Tool => {
            // Anthropic: tool results are sent as role: "user" with tool_result content blocks
            let mut content: Vec<serde_json::Value> = Vec::new();

            for part in &msg.content {
                if let ContentPart::ToolResult {
                    tool_call_id,
                    provider_call_id,
                    payload,
                    ..
                } = part
                {
                    // The picture of a `view_image` call, or the line that
                    // replaced it, goes inside the result it belongs to.
                    let attached = user_content_parts(&msg.content, images);
                    let result = if attached.is_empty() {
                        json!(payload.to_string())
                    } else {
                        let text = json!({ "type": "text", "text": payload.to_string() });
                        json!([vec![text], attached].concat())
                    };
                    content.push(json!({
                        "type": "tool_result",
                        "tool_use_id": wire_call_id(tool_call_id, provider_call_id.as_deref()),
                        "content": result,
                    }));
                }
            }

            if content.is_empty() {
                return None;
            }
            Some(json!({ "role": "user", "content": content }))
        }
    }
}

/// User-message and tool-result content blocks: text plus any resolved image blocks. An image
/// whose bytes were not resolved (missing file) is silently skipped — the
/// surrounding text is still sent.
fn user_content_parts(
    content: &[ContentPart],
    images: &HashMap<String, ResolvedImage>,
) -> Vec<serde_json::Value> {
    content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } if !text.is_empty() => {
                Some(json!({ "type": "text", "text": text }))
            }
            ContentPart::Image { id, .. } => images.get(id).map(|img| {
                json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": img.media_type,
                        "data": img.data_base64,
                    }
                })
            }),
            _ => None,
        })
        .collect()
}

// =============================================================================
// SSE Stream Parsing (Anthropic format)
// =============================================================================

/// Anthropic SSE events use typed event fields:
///   event: message_start
///   event: content_block_start
///   event: content_block_delta
///   event: content_block_stop
///   event: message_delta
///   event: message_stop
///   event: ping
struct SseState {
    attempt: Option<crate::assistant::usage::Attempt>,
    events: Pin<Box<dyn Stream<Item = Result<SseEvent, ProviderError>> + Send>>,
    emitted_start: bool,
    tool_calls: ToolBatch,
    /// Classifies errors reported inside the stream (`error_code_brand`).
    brand: String,
    malformed: MalformedFrames,
}

#[derive(Default)]
struct ToolBatch {
    calls: HashMap<usize, PartialToolCall>,
    reached_limit: bool,
}

#[derive(Default, Clone)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
    closed: bool,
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
        emitted_start: false,
        tool_calls: ToolBatch::default(),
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
                        &mut state.emitted_start,
                        &mut state.tool_calls,
                    ),
                    state.malformed,
                    &state.brand,
                ),
                Some(Err(error)) => vec![Err(error)],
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

#[allow(
    clippy::cognitive_complexity,
    reason = "lint debt: cognitive complexity 42 against a budget of 25"
)]
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 147 lines against a 100-line budget; split it, do not raise the budget"
)]
fn parse_observed_frame(
    event: &SseEvent,
    attempt: &mut Option<crate::assistant::usage::Attempt>,
    brand: &str,
    emitted_start: &mut bool,
    tool_calls: &mut ToolBatch,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    let mut events = Vec::new();
    let mut event_type = "";
    let mut observed_type = "";
    for line in event.lines() {
        if let Some(ev) = line.strip_prefix("event:") {
            // SSE allows no space. Keep the existing content dispatch unchanged.
            observed_type = ev.trim();
            if ev.starts_with(' ') {
                event_type = observed_type;
            }
        }
    }
    // Each field's value is trimmed, as this parser did before the framer
    // was shared.
    let data: Vec<_> = event.data_fields().map(str::trim).collect();
    let data = data.join("\n");
    let data = data.trim();

    if data.is_empty() && observed_type.is_empty() {
        return events;
    }

    let json: serde_json::Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => {
            if let Some(a) = attempt {
                a.frame(observed_type, &serde_json::Value::Null);
            }
            if event_type != "ping" && !data.is_empty() {
                events.push(Err(ProviderError::malformed_frame()));
            }
            return events;
        }
    };

    if let Some(a) = attempt {
        a.frame(observed_type, &json);
    }
    match event_type {
        "message_start" => {
            if !*emitted_start {
                *emitted_start = true;
                events.push(Ok(ProviderEvent::MessageStart));
            }
        }
        "content_block_start" => {
            if !*emitted_start {
                *emitted_start = true;
                events.push(Ok(ProviderEvent::MessageStart));
            }
            if let Some(cb) = json.get("content_block") {
                match cb.get("type").and_then(|t| t.as_str()) {
                    Some("tool_use") => {
                        let index =
                            json.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                        let call = tool_calls.calls.entry(index).or_default();
                        if let Some(id) = cb.get("id").and_then(|i| i.as_str()) {
                            call.id = id.to_string();
                        }
                        if let Some(name) = cb.get("name").and_then(|n| n.as_str()) {
                            call.name = name.to_string();
                        }
                        // Anthropic itself opens tool_use blocks with
                        // `"input": {}` and streams the real input via
                        // input_json_delta. Some Anthropic-compatible
                        // providers ship the complete input object here
                        // instead, with no deltas — capture it, or the
                        // call dispatches with empty params.
                        if let Some(input) = cb
                            .get("input")
                            .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
                        {
                            call.arguments = input.to_string();
                        }
                    }
                    // A thinking block opens empty; its text/signature arrive as
                    // content_block_delta. Nothing to capture at start.
                    Some("thinking") => {}
                    // Encrypted reasoning we can't read or re-sign. We don't
                    // round-trip it, which can break tool-use continuation
                    // against strict Anthropic; MiniMax does not emit these.
                    Some("redacted_thinking") => {
                        tracing::warn!(
                            "anthropic: redacted_thinking block dropped (not round-tripped)"
                        );
                    }
                    _ => {}
                }
            }
        }
        "content_block_delta" => {
            if let Some(delta) = json.get("delta") {
                let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match delta_type {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(|t| t.as_str()) {
                            if !text.is_empty() {
                                events.push(Ok(ProviderEvent::TextDelta {
                                    text: text.to_string(),
                                }));
                            }
                        }
                    }
                    "input_json_delta" => {
                        let index =
                            json.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                        if let Some(partial) = delta.get("partial_json").and_then(|p| p.as_str()) {
                            if let Some(call) = tool_calls.calls.get_mut(&index) {
                                call.arguments.push_str(partial);
                            }
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(|t| t.as_str()) {
                            if !text.is_empty() {
                                events.push(Ok(ProviderEvent::ThinkingDelta {
                                    text: text.to_string(),
                                }));
                            }
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig) = delta.get("signature").and_then(|s| s.as_str()) {
                            if !sig.is_empty() {
                                events.push(Ok(ProviderEvent::ThinkingSignature {
                                    signature: sig.to_string(),
                                }));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "content_block_stop" => {
            // When a tool_use content block stops, emit it as ready. A
            // repeated stop for the block must not run the call again, and a
            // stop without a valid index closes no block.
            let Some(index) = json
                .get("index")
                .and_then(|i| i.as_u64())
                .and_then(|i| usize::try_from(i).ok())
            else {
                return events;
            };
            if let Some(tc) = tool_calls.calls.get_mut(&index).filter(|tc| !tc.closed) {
                tc.closed = true;
                if tc.id.is_empty() {
                    return events;
                }
                let params = super::parse_tool_arguments(&tc.name, &tc.arguments);
                events.push(Ok(ProviderEvent::ToolCallReady {
                    tool_call: ToolInvocationDraft::new(
                        tc.id.clone(),
                        tc.name.clone(),
                        params,
                        None,
                    ),
                }));
            }
        }
        "message_delta" => {
            // The terminal frame carries the stop reason (`max_tokens` =
            // output budget exhausted). Capture it, or truncated output is
            // indistinguishable from complete output downstream.
            // A refusal fails the turn as OpenAI's `content_filter` does.
            let delta = &json["delta"];
            if let Some(reason) = delta["stop_reason"].as_str() {
                tool_calls.reached_limit |= reason == "max_tokens";
                events.push(Ok(match reason {
                    "refusal" => ProviderEvent::ProviderError {
                        failure: anthropic_refusal(delta),
                    },
                    _ => ProviderEvent::StopReason {
                        reason: reason.to_string(),
                    },
                }));
            }
        }
        "message_stop" => {
            if tool_calls.reached_limit
                && tool_calls.calls.values().any(|call| {
                    !call.closed
                        || call.id.is_empty()
                        || call.name.is_empty()
                        || (!call.arguments.is_empty()
                            && !super::complete_tool_arguments(&call.arguments))
                })
            {
                return vec![Err(super::truncated_tool_batch())];
            }
            events.push(Ok(ProviderEvent::MessageComplete));
        }
        "error" => {
            events.push(Ok(ProviderEvent::ProviderError {
                failure: classify_stream_error(brand, &json),
            }));
        }
        _ => {
            // Unknown event type, ignore
        }
    }

    events
}

#[cfg(test)]
fn parse_sse_frame(
    event: &SseEvent,
    brand: &str,
    emitted_start: &mut bool,
    tool_calls: &mut ToolBatch,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    parse_observed_frame(event, &mut None, brand, emitted_start, tool_calls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::providers::failure::FailureKind;
    use crate::assistant::providers::retry::until_first_output;
    use crate::assistant::types::{ContentPart, MessageRole, ProviderInputMessage, ThinkingLevel};
    use futures::StreamExt;

    #[test]
    fn build_message_system_extracted_to_top_level() {
        let request = CompletionRequest {
            run_id: "run_1".into(),
            session_id: "sess_1".into(),
            model_id: "claude-sonnet-4-20250514".into(),
            messages: vec![
                ProviderInputMessage {
                    role: MessageRole::System,
                    content: vec![ContentPart::Text {
                        text: "You are a helpful assistant.".into(),
                    }],
                },
                ProviderInputMessage {
                    role: MessageRole::User,
                    content: vec![ContentPart::Text {
                        text: "Hello".into(),
                    }],
                },
            ],
            tools: vec![],
            temperature: None,
            max_output_tokens: Some(4096),
            images: Default::default(),
        };

        let body = build_request_body(&connection_at("anthropic", None), &request);

        // System should be at top level, not in messages
        assert!(body.get("system").is_some());
        let system = body["system"].as_array().unwrap();
        assert_eq!(system[0]["text"], "You are a helpful assistant.");

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
    }

    #[test]
    fn build_message_tool_use_in_assistant() {
        let msg = ProviderInputMessage {
            role: MessageRole::Assistant,
            content: vec![
                ContentPart::Text {
                    text: "Let me check.".into(),
                },
                ContentPart::ToolUse {
                    tool_call_id: "toolu_123".into(),
                    provider_call_id: None,
                    tool_name: "get_weather".into(),
                    arguments: json!({"city": "London"}),
                    thought_signature: None,
                },
            ],
        };

        let built = build_message(&msg, &HashMap::new()).unwrap();
        assert_eq!(built["role"], "assistant");
        let content = built["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "tool_use");
        assert_eq!(content[1]["id"], "toolu_123");
        assert_eq!(content[1]["name"], "get_weather");
    }

    #[test]
    fn build_message_user_includes_resolved_image_block() {
        let msg = ProviderInputMessage {
            role: MessageRole::User,
            content: vec![
                ContentPart::Text {
                    text: "what is this?".into(),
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

        let built = build_message(&msg, &images).unwrap();
        assert_eq!(built["role"], "user");
        let content = built["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "QUJD");
    }

    #[test]
    fn build_message_user_skips_unresolved_image() {
        let msg = ProviderInputMessage {
            role: MessageRole::User,
            content: vec![
                ContentPart::Text { text: "hi".into() },
                ContentPart::Image {
                    id: "missing".into(),
                    path: ".clai/images/missing.png".into(),
                    media_type: "image/png".into(),
                    filename: None,
                    width: None,
                    height: None,
                },
            ],
        };
        // No entry for "missing" -> only the text block survives.
        let built = build_message(&msg, &HashMap::new()).unwrap();
        let content = built["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
    }

    #[test]
    fn build_message_tool_result_becomes_user_role() {
        let msg = ProviderInputMessage {
            role: MessageRole::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: "toolu_123".into(),
                provider_call_id: None,
                payload: json!({"temperature": 15}),
                started_at: Some(1_700_000_000_000),
                completed_at: Some(1_700_000_000_250),
            }],
        };

        let built = build_message(&msg, &HashMap::new()).unwrap();
        assert_eq!(built["role"], "user");
        let content = built["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "tool_result");
        assert_eq!(content[0]["tool_use_id"], "toolu_123");
    }

    #[test]
    fn build_request_body_includes_tools() {
        use crate::assistant::types::ToolDefinition;

        let request = CompletionRequest {
            run_id: "run_1".into(),
            session_id: "sess_1".into(),
            model_id: "claude-sonnet-4-20250514".into(),
            messages: vec![ProviderInputMessage {
                role: MessageRole::User,
                content: vec![ContentPart::Text {
                    text: "Hello".into(),
                }],
            }],
            tools: vec![ToolDefinition {
                name: "get_weather".into(),
                description: "Get weather for a city".into(),
                input_schema: json!({"type": "object", "properties": {"city": {"type": "string"}}}),
            }],
            temperature: Some(0.7),
            max_output_tokens: Some(2048),
            images: Default::default(),
        };

        let body = build_request_body(&connection_at("anthropic", None), &request);
        let temp = body["temperature"].as_f64().unwrap();
        assert!((temp - 0.7).abs() < 0.001);
        assert_eq!(body["max_tokens"], 2048);
        assert!(body["stream"].as_bool().unwrap());

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "get_weather");
        assert!(tools[0].get("input_schema").is_some());
    }

    fn connection_at(provider_id: &str, base_url: Option<&str>) -> ProviderConnection {
        ProviderConnection {
            id: "conn".into(),
            name: "conn".into(),
            protocol_id: ANTHROPIC_PROVIDER_ID.into(),
            provider_id: provider_id.into(),
            auth_mode: AuthMode::DeveloperApiKey,
            base_url: base_url.map(Into::into),
            secret_ref: "provider-connection::conn".into(),
            model_id: "m".into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        }
    }

    // Reduced from anthropics/anthropic-sdk-python at
    // bf66a99f6773d0df1946f966f28df46e65737af8, tests/lib/streaming/fixtures/
    // message_delta_{fields,omitted_usage}_response.txt.
    fn usage_body(usage: serde_json::Value) -> String {
        let events = [
            json!({"type":"message_start","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":25,"cache_creation_input_tokens":10,"cache_read_input_tokens":5,"output_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":10}}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello there!"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":usage}),
            json!({"type":"message_stop"}),
        ];
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    async fn usage_stream(pool: &crate::db::DbPool, body: String, summary: bool) -> ProviderStream {
        use crate::assistant::usage;
        let connection = connection_at("anthropic", None);
        let (policy, run, purpose) = if summary {
            (MalformedFrames::Fail, None, "manual")
        } else {
            (MalformedFrames::Skip, Some("r"), "chat")
        };
        let scope = usage::DISPATCH_TASK
            .scope(
                Some("task".into()),
                usage::context(pool, "s", run, purpose, &connection),
            )
            .await;
        let attempt = scope
            .run(async { usage::Attempt::arm("api", Some("requested"), true) })
            .await;
        Box::pin(sse_to_provider_events_with(
            futures::stream::iter([Ok(Bytes::from(body))]),
            "anthropic".into(),
            policy,
            attempt,
        ))
    }
    async fn usage_pool() -> (tempfile::TempDir, crate::db::DbPool) {
        let (tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)").execute(&pool).await.unwrap();
        crate::db::test_support::insert_task(&pool, "task", "running", Some("s"), None).await;
        (tmp, pool)
    }
    #[tokio::test]
    async fn usage_native_chat_and_summary_replace_only_reported_counters() {
        let (_tmp, pool) = usage_pool().await;
        for (fields, expected) in [
            (
                json!({"input_tokens":40,"cache_creation_input_tokens":12,"cache_read_input_tokens":7,"output_tokens":8,"output_tokens_details":{"thinking_tokens":3}}),
                (59, 12, 7),
            ),
            (json!({"output_tokens":8}), (40, 10, 5)),
            (
                json!({"output_tokens":8,"input_tokens":null,"cache_read_input_tokens":null}),
                (40, 10, 5),
            ),
            (
                json!({"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":8}),
                (60, 20, 30),
            ),
        ] {
            let body = usage_body(fields);
            let chat = until_first_output(usage_stream(&pool, body.clone(), false).await)
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            assert!(matches!(
                chat.last(),
                Some(Ok(ProviderEvent::MessageComplete))
            ));
            let summary = crate::assistant::compaction::collect_summary(
                usage_stream(&pool, body, true).await,
            )
            .await
            .unwrap();
            assert_eq!(summary.0, "Hello there!");
            crate::assistant::usage::drain(&pool).await;
            let rows = sqlx::query_as::<_, (String, Option<String>, i64, i64, i64)>(
                "SELECT purpose, run_id, input, cache_write, cache_read FROM assistant_usage
                 WHERE output=8 AND reasoning IS NULL AND task_id='task'
                   AND reported_model='claude-sonnet-4-5' ORDER BY purpose",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            let (i, w, r) = expected;
            assert_eq!(
                rows,
                vec![
                    ("chat".into(), Some("r".into()), i, w, r),
                    ("manual".into(), None, i, w, r)
                ]
            );
            assert_eq!(
                sqlx::query("DELETE FROM assistant_usage")
                    .execute(&pool)
                    .await
                    .unwrap()
                    .rows_affected(),
                2
            );
        }
    }
    /// Outside dispatch the owner is looked up, with 100 ms to answer. On a
    /// paused clock they pass only when tokio advances it, and a blocking
    /// task in flight stops that while SQLite works on its own thread.
    #[tokio::test]
    async fn usage_context_outside_dispatch_looks_up_the_owning_task() {
        use crate::assistant::usage;
        let (_tmp, pool) = usage_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('unowned','{}',0,0)").execute(&pool).await.unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv());
        tokio::time::pause();
        let connection = connection_at("anthropic", None);
        for session in ["s", "unowned"] {
            let scope = usage::context(&pool, session, None, "manual", &connection).await;
            scope.cli().unwrap().finish("ok");
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT session_id, task_id FROM assistant_usage ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        drop(release);
        assert_eq!(
            rows,
            [
                ("s".to_owned(), Some("task".to_owned())),
                ("unowned".to_owned(), None)
            ]
        );
    }

    #[tokio::test]
    async fn usage_chat_keeps_dispatched_task_while_pool_is_saturated() {
        use futures::FutureExt;
        let (_tmp, pool) = usage_pool().await;
        let mut held = Vec::new();
        for _ in 0..pool.options().get_max_connections() {
            held.push(pool.acquire().await.unwrap());
        }
        let chat = usage_stream(&pool, usage_body(json!({"output_tokens":8})), false)
            .now_or_never()
            .expect("chat accounting must not wait for a connection");
        let events = chat.collect::<Vec<_>>().await;
        assert!(matches!(
            events.last(),
            Some(Ok(ProviderEvent::MessageComplete))
        ));
        drop(held);
        crate::assistant::usage::drain(&pool).await;
        let rows =
            sqlx::query_as::<_, (String, i64)>("SELECT task_id, output FROM assistant_usage")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows, [("task".to_owned(), 8)]);
    }

    /// MiniMax's documented stream, trimmed: platform.minimax.io/docs/
    /// api-reference/text/api/openapi-chat-anthropic.json, read 2026-12-22.
    /// Sent through the real request path to a local server.
    #[tokio::test]
    async fn usage_minimax_stream_replaces_its_start_counts() {
        use crate::assistant::{api_turn, compaction, usage};
        const BODY: &str = r#"event: message_start
data: {"type":"message_start","message":{"type":"message","role":"assistant","content":[],"model":"MiniMax-M4","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":1366}}}

event: ping
data: {"type":"ping"}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"The user"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"The image shows a close-up portrait of a young girl"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1252,"output_tokens":213,"cache_creation_input_tokens":0,"cache_read_input_tokens":114}}

event: message_stop
data: {"type":"message_stop"}

"#;
        const TEXT: &str = "The image shows a close-up portrait of a young girl";
        let (_tmp, pool) = usage_pool().await;
        let router = axum::Router::new().route(
            "/anthropic/v1/messages",
            axum::routing::post(|| async { BODY }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/anthropic", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let connection = connection_at("minimax", Some(&base));
        let request = CompletionRequest {
            run_id: "r".into(),
            session_id: "s".into(),
            model_id: "MiniMax-M4".into(),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            images: HashMap::new(),
        };
        for (purpose, policy) in [
            ("chat", MalformedFrames::Skip),
            ("manual", MalformedFrames::Fail),
        ] {
            let scope = usage::dispatched(&pool, "s", None, purpose, &connection).await;
            let stream = scope
                .run(stream_messages(
                    &connection,
                    "key".into(),
                    request.clone(),
                    policy,
                ))
                .await
                .unwrap();
            if purpose == "chat" {
                let parts = api_turn::consume_chat_for_test(stream).await;
                assert!(
                    matches!(parts.last(), Some(ContentPart::Text { text }) if text == TEXT),
                    "{parts:?}"
                );
            } else {
                let (text, reason) = compaction::collect_summary(stream).await.unwrap();
                assert_eq!((text.as_str(), reason.as_deref()), (TEXT, Some("end_turn")));
            }
        }
        usage::drain(&pool).await;
        let rows = sqlx::query_as::<_, (String, Option<String>, i64, i64, i64, i64)>(
            "SELECT purpose, gap, input, output, cache_read, cache_write FROM assistant_usage
             ORDER BY purpose",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                ("chat".into(), None, 1366, 213, 114, 0),
                ("manual".into(), None, 1366, 213, 114, 0)
            ]
        );
    }

    #[tokio::test]
    async fn usage_unnamed_or_ping_delta_cannot_confirm_earlier_output() {
        let (_tmp, pool) = usage_pool().await;
        let prior = concat!(
            "event: message_delta\ndata: ",
            r#"{"type":"message_delta","usage":{"output_tokens":2}}"#,
            "\n\n"
        );
        for event in ["", "event: ping\n"] {
            let body = usage_body(json!({"output_tokens":8}))
                .replace("event: message_delta\n", &format!("{prior}{event}"));
            consume_both(&pool, body).await;
            let rows = sqlx::query_scalar::<_, String>(
                "SELECT purpose FROM assistant_usage WHERE gap='ambiguous'
                 AND output IS NULL AND partial_output IS NULL ORDER BY purpose",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(rows, ["chat", "manual"]);
            sqlx::query("DELETE FROM assistant_usage")
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn usage_mixed_spacing_replaces_output_in_chat_and_summary() {
        let (_tmp, pool) = usage_pool().await;
        let body = usage_body(json!({"output_tokens":8})).replace(
            "event: message_delta",
            concat!(
                "event: message_delta\ndata: ",
                r#"{"type":"message_delta","usage":{"output_tokens":2}}"#,
                "\n\nevent:message_delta"
            ),
        );
        consume_both(&pool, body).await;
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT purpose, output FROM assistant_usage ORDER BY purpose",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows, [("chat".into(), 8), ("manual".into(), 8)]);
    }

    #[tokio::test]
    async fn usage_malformed_snapshot_invalidates_prior_delta_without_losing_text() {
        let (_tmp, pool) = usage_pool().await;
        let malformed = [
            json!("invalid"),
            json!({}),
            json!({"input_tokens":42}),
            json!({"output_tokens":null}),
        ]
        .map(|usage| {
            let data = json!({"type":"message_delta","usage":usage});
            format!("event: message_delta\ndata: {data}")
        });
        let empty = ["event:message_delta", "event: message_delta"];
        for frame in malformed.iter().map(String::as_str).chain(empty) {
            let body = usage_body(json!({"output_tokens":2})).replace(
                "event: message_stop",
                &format!("{frame}\n\nevent: message_stop"),
            );
            consume_both(&pool, body).await;
            let purposes = sqlx::query_scalar::<_, String>(
                "SELECT purpose FROM assistant_usage WHERE gap='invalid'
             AND input IS NULL AND output IS NULL ORDER BY purpose",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(purposes, ["chat", "manual"]);
            sqlx::query("DELETE FROM assistant_usage")
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    async fn consume_both(pool: &crate::db::DbPool, body: String) {
        let chat = until_first_output(usage_stream(pool, body.clone(), false).await)
            .await
            .unwrap();
        let parts = crate::assistant::api_turn::consume_chat_for_test(chat).await;
        assert!(matches!(parts.as_slice(), [ContentPart::Text { text }] if text == "Hello there!"));
        let (text, _) =
            crate::assistant::compaction::collect_summary(usage_stream(pool, body, true).await)
                .await
                .unwrap();
        assert_eq!(text, "Hello there!");
        crate::assistant::usage::drain(pool).await;
    }

    #[tokio::test]
    async fn usage_pending_summary_distinguishes_deadline_from_stop() {
        use crate::assistant::{
            providers::retry::{retry_transient, RetryHooks, RetryStop},
            usage,
        };
        use tokio::time::{Duration, Instant};
        use tokio_util::sync::CancellationToken;
        let (_tmp, pool) = usage_pool().await;
        let connection = connection_at("anthropic", None);
        let scope = usage::dispatched(&pool, "s", None, "manual", &connection).await;
        for stop in [true, false] {
            let token = CancellationToken::new();
            let hooks = RetryHooks::silent(&token);
            let request = retry_transient(&hooks, || async {
                let _guard = usage::Attempt::arm("api", Some("m"), true);
                if stop {
                    token.cancel();
                }
                std::future::pending::<Result<(), ProviderError>>().await
            });
            let timeout = if stop {
                Duration::from_secs(30)
            } else {
                Duration::from_millis(100)
            };
            let result = scope
                .run(usage::summary_call(Instant::now() + timeout, request))
                .await;
            if stop {
                assert!(matches!(result, Some(Err(RetryStop::Cancelled))));
            } else {
                assert!(result.is_none());
            }
        }
        usage::drain(&pool).await;
        let outcomes = sqlx::query_scalar::<_, String>(
            "SELECT outcome FROM assistant_usage WHERE gap='interrupted' ORDER BY outcome",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(outcomes, ["cancelled", "error"]);
    }

    #[tokio::test]
    async fn usage_cumulative_deltas_count_once_only_with_a_stop_event() {
        let (_tmp, pool) = usage_pool().await;
        let replay = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":30}}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":8}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":8}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        for summary in [false, true] {
            let events = usage_stream(&pool, replay.into(), summary)
                .await
                .collect::<Vec<_>>()
                .await;
            assert!(matches!(
                events.as_slice(),
                [
                    Ok(ProviderEvent::MessageStart),
                    Ok(ProviderEvent::MessageComplete)
                ]
            ));
            let without_names = replay.replace("event: ", ": ");
            let events = usage_stream(&pool, without_names, summary)
                .await
                .collect::<Vec<_>>()
                .await;
            assert!(!events
                .iter()
                .any(|e| matches!(e, Ok(ProviderEvent::MessageComplete))));
        }
        crate::assistant::usage::drain(&pool).await;
        let result = sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT count(*), count(input),sum(input+output) FROM assistant_usage",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(result, (4, 2, 136));
    }

    #[tokio::test]
    async fn usage_drops_and_truncation_never_publish_provisional_counts() {
        let (_tmp, pool) = usage_pool().await;
        let body = usage_body(json!({"output_tokens":8}));
        drop(usage_stream(&pool, body.clone(), false).await);
        let mut partial = until_first_output(usage_stream(&pool, body.clone(), false).await)
            .await
            .unwrap();
        assert!(partial.next().await.is_some());
        drop(partial);
        let truncated = body.split("event: message_stop").next().unwrap().to_owned();
        for input in [
            truncated,
            body.replace("\"input_tokens\":25,", ""),
            body.replace(",\"usage\":{\"output_tokens\":8}", ""),
            body.replace("\"output_tokens\":1", "\"output_tokens\":-1"),
            body.replace("\"output_tokens\":1", "\"output_tokens\":1.5"),
            usage_body(json!({"output_tokens":-3})),
            body.replace("\"cache_read_input_tokens\":5,", ""),
        ] {
            let _ = usage_stream(&pool, input, true)
                .await
                .collect::<Vec<_>>()
                .await;
        }
        crate::assistant::usage::drain(&pool).await;
        let gaps:Vec<(String,Option<i64>)>=sqlx::query_as("SELECT gap,partial_output FROM assistant_usage WHERE input IS NULL AND output IS NULL ORDER BY gap").fetch_all(&pool).await.unwrap();
        assert_eq!(
            gaps,
            vec![
                ("interrupted".into(), None),
                ("interrupted".into(), None),
                ("interrupted".into(), None),
                ("invalid".into(), None),
                ("invalid".into(), None),
                ("invalid".into(), None),
                ("invalid".into(), None),
                ("invalid".into(), None),
                ("partial".into(), Some(8))
            ]
        );
    }

    #[test]
    fn endpoint_url_falls_back_to_the_brand_base_then_anthropic() {
        #[rustfmt::skip]
        let cases = [
            (connection_at("minimax", None), "https://api.minimax.io/anthropic/v1/messages"),
            (connection_at("anthropic", None), "https://api.anthropic.com/v1/messages"),
            (connection_at("custom-anthropic", None), "https://api.anthropic.com/v1/messages"),
            (
                connection_at("minimax", Some("https://proxy.example.com/")),
                "https://proxy.example.com/v1/messages",
            ),
        ];
        for (connection, expected) in cases {
            assert_eq!(
                endpoint_url(&connection, "messages"),
                expected,
                "{} at {:?}",
                connection.provider_id,
                connection.base_url
            );
        }
    }

    #[test]
    fn thinking_level_is_the_effort_and_absent_by_default() {
        let request = CompletionRequest {
            run_id: "run_1".into(),
            session_id: "sess_1".into(),
            model_id: "m".into(),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            images: Default::default(),
        };
        let mut connection = connection_at("minimax", None);
        let body = build_request_body(&connection, &request);
        assert!(body.get("output_config").is_none(), "{body}");

        connection.thinking_level = Some(ThinkingLevel::XHigh);
        let body = build_request_body(&connection, &request);
        assert_eq!(body["output_config"], json!({ "effort": "xhigh" }));
    }

    #[test]
    fn max_tokens_defaults_per_brand_and_yields_to_the_request() {
        let minimax = connection_at("minimax", None);
        let minimax_by_origin =
            connection_at("custom-anthropic", Some("https://api.minimax.io/anthropic"));
        let anthropic = connection_at("anthropic", None);
        let legacy_anthropic_at_minimax =
            connection_at("anthropic", Some("https://api.minimax.io/anthropic"));
        let custom = connection_at("custom-anthropic", Some("https://llm.example.com"));
        #[rustfmt::skip]
        let cases = [
            (&minimax, None, 131_072),
            (&minimax_by_origin, None, 131_072),
            (&legacy_anthropic_at_minimax, None, 131_072),
            (&anthropic, None, 64_000),
            (&custom, None, 64_000),
            (&minimax, Some(1024), 1024),
            (&anthropic, Some(1024), 1024),
        ];
        for (connection, requested, expected) in cases {
            let request = CompletionRequest {
                run_id: "run_1".into(),
                session_id: "sess_1".into(),
                model_id: "m".into(),
                messages: vec![],
                tools: vec![],
                temperature: None,
                max_output_tokens: requested,
                images: Default::default(),
            };
            assert_eq!(
                build_request_body(connection, &request)["max_tokens"],
                expected,
                "{} at {:?}, requested {requested:?}",
                connection.provider_id,
                connection.base_url
            );
        }
    }

    #[tokio::test]
    async fn sse_stream_handles_split_utf8_across_transport_chunks() {
        let frame = "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"€\"}}\n\n";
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

        let events = sse_to_provider_events(stream, "anthropic".into())
            .collect::<Vec<_>>()
            .await;

        assert!(events.iter().any(|event| matches!(
            event,
            Ok(ProviderEvent::TextDelta { text }) if text == "€"
        )));
    }

    /// A chat stream skips an unreadable frame and still completes; a
    /// summary stream ends at it with a fixed error.
    #[tokio::test]
    async fn malformed_frames_are_skipped_in_chat_and_fail_summaries() {
        let body = "event: message_start\ndata: {\"message\":{}}\n\n\
                    event: content_block_delta\ndata: {not json SECRET\n\n\
                    event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
                    event: message_stop\ndata: {}\n\n";
        let run = |malformed| {
            sse_to_provider_events_with(
                futures::stream::iter([Ok(Bytes::from(body))]),
                "anthropic".into(),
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

    /// A tool call whose message ends without `message_stop`.
    const TOOL_READY: &str = "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"test\",\"input\":{}}}\n\nevent: content_block_stop\ndata: {\"index\":0}\n\nevent: message_delta\ndata: {\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";

    #[tokio::test(start_paused = true)]
    async fn interrupted_anthropic_tool_block_retries_until_message_stop_or_exhaustion() {
        use crate::assistant::providers::retry::{retry_transient, RetryHooks, RetryStop};
        let overloaded = "event: error\ndata: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        for (recover, interrupted_end) in [
            (true, ""),
            (false, ""),
            (true, overloaded),
            (false, overloaded),
        ] {
            let mut attempts = 0;
            let cancel = tokio_util::sync::CancellationToken::new();
            let notices = std::sync::Mutex::new(Vec::new());
            let hooks = RetryHooks {
                cancel: &cancel,
                on_retry: Box::new(|notice| notices.lock().unwrap().push(notice.attempt)),
            };
            let outcome = retry_transient(&hooks, || {
                attempts += 1;
                let mut body = TOOL_READY.to_owned();
                if recover && attempts == 2 {
                    body.push_str("event: message_stop\ndata: {}\n\n");
                } else {
                    body.push_str(interrupted_end);
                }
                let stream = sse_to_provider_events(
                    futures::stream::iter([Ok(Bytes::from(body))]),
                    "anthropic".into(),
                );
                until_first_output(Box::pin(stream))
            })
            .await;
            assert_eq!(*notices.lock().unwrap(), (2..=attempts).collect::<Vec<_>>());
            if recover {
                let events: Vec<_> = outcome.unwrap().collect().await;
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| matches!(e, Ok(ProviderEvent::ToolCallReady { .. })))
                        .count(),
                    1
                );
                assert!(matches!(
                    events.last(),
                    Some(Ok(ProviderEvent::MessageComplete))
                ));
                assert_eq!(attempts, 2);
            } else {
                assert!(
                    matches!(outcome, Err(RetryStop::Failed(error)) if error.kind() == Some(FailureKind::Transient))
                );
                assert_eq!(attempts, 3);
            }
        }
    }

    #[tokio::test]
    async fn max_tokens_validates_tool_blocks_only_at_message_stop() {
        let start = "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"test\",\"input\":{}}}\n\n";
        let close = "event: content_block_stop\ndata: {\"index\":0}\n\n";
        let limit = "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n";
        let stop = "event: message_stop\ndata: {}\n\n";
        let overloaded = "event: error\ndata: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let open = |block_end: &str, trailer: &str| {
            let bytes = Bytes::from(format!("{start}{block_end}{limit}{trailer}"));
            until_first_output(Box::pin(sse_to_provider_events(
                futures::stream::iter([Ok(bytes)]),
                "anthropic".into(),
            )))
        };
        assert!(
            matches!(open("", "").await, Err(error) if error.kind() == Some(FailureKind::Transient))
        );
        assert!(
            matches!(open("", overloaded).await, Err(ProviderError::Failed(failure)) if failure.kind == FailureKind::Transient && failure.message == "Overloaded")
        );
        assert!(
            matches!(open("", stop).await, Err(ProviderError::RequestFailed(message)) if message.contains("output limit"))
        );
        let completed: Vec<_> = open(close, stop).await.unwrap().collect().await;
        assert!(
            matches!(completed.as_slice(), [Ok(ProviderEvent::MessageStart), Ok(ProviderEvent::ToolCallReady { .. }), Ok(ProviderEvent::StopReason { reason }), Ok(ProviderEvent::MessageComplete)] if reason == "max_tokens")
        );
    }

    const HELLO: &str = "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n";
    const MESSAGE_STOP: &str = "event: message_stop\ndata: {}\n\n";

    async fn read(chunks: &[&str]) -> Vec<Result<ProviderEvent, ProviderError>> {
        let chunks: Vec<_> = chunks
            .iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk.as_bytes())))
            .collect();
        sse_to_provider_events(futures::stream::iter(chunks), "anthropic".into())
            .collect()
            .await
    }

    /// A blank line ends an event whatever its line endings, so a CRLF ping
    /// does not swallow the LF `message_stop` in the same chunk.
    #[tokio::test]
    async fn mixed_line_endings_complete_as_separate_chunks_do() {
        let ping = "event: ping\r\ndata: {}\r\n\r\n";
        let together = read(&[HELLO, format!("{ping}{MESSAGE_STOP}").as_str()]).await;
        let apart = read(&[HELLO, ping, MESSAGE_STOP]).await;
        assert!(
            matches!(together.as_slice(), [Ok(ProviderEvent::TextDelta { text }), Ok(ProviderEvent::MessageComplete)] if text == "Hello"),
            "{together:?}"
        );
        assert_eq!(format!("{together:?}"), format!("{apart:?}"));
    }

    /// The final event at EOF is read without surrounding whitespace, so an
    /// indented `message_stop` without its blank line still completes.
    #[tokio::test]
    async fn indented_message_stop_at_eof_completes() {
        for stop in [
            " event: message_stop\ndata: {}",
            " data: {}\nevent: message_stop",
        ] {
            let events = read(&[HELLO, stop]).await;
            assert!(
                matches!(events.as_slice(), [Ok(ProviderEvent::TextDelta { text }), Ok(ProviderEvent::MessageComplete)] if text == "Hello"),
                "{stop:?}: {events:?}"
            );
        }
    }

    /// The final event is trimmed as a whole, not line by line: an indented
    /// field inside it is not a field, so this `message_stop` is not read
    /// and the stream ends incomplete.
    #[tokio::test]
    async fn indented_field_inside_the_final_event_is_not_read() {
        for stop in [
            "event: message_stop\n data: {}",
            " data: {}\n event: message_stop",
        ] {
            let events = read(&[HELLO, stop]).await;
            assert!(
                matches!(events.as_slice(), [Ok(ProviderEvent::TextDelta { text }), Err(error)]
                    if text == "Hello" && error.kind() == Some(FailureKind::Transient)),
                "{stop:?}: {events:?}"
            );
        }
    }

    /// An event's `data:` lines join with newlines: a payload split between
    /// JSON tokens decodes; one split inside a string does not, and is
    /// skipped like any undecodable event.
    #[tokio::test]
    async fn data_lines_join_with_newlines() {
        let between_tokens = "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\ndata: \"text\":\"hello\"}}\n\n";
        assert!(matches!(
            read(&[between_tokens, MESSAGE_STOP]).await.as_slice(),
            [Ok(ProviderEvent::TextDelta { text }), Ok(ProviderEvent::MessageComplete)] if text == "hello"
        ));
        let inside_string = "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"hel\ndata: lo\"}}\n\n";
        assert!(matches!(
            read(&[inside_string, MESSAGE_STOP]).await.as_slice(),
            [Ok(ProviderEvent::MessageComplete)]
        ));
    }

    /// The final event's fields are trimmed at both ends too: U+00A0 is
    /// whitespace to `str::trim` but not to JSON, so one left at the end of
    /// the first field or the start of the second would drop this error and
    /// the stream would end incomplete instead.
    #[tokio::test]
    async fn final_event_fields_are_trimmed_at_both_ends() {
        let error = "event: error\ndata: {\"type\":\"error\",\u{00A0}\ndata:\u{00A0}\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}";
        let body = Bytes::from(format!("{TOOL_READY}{error}"));
        let stream = sse_to_provider_events(futures::stream::iter([Ok(body)]), "anthropic".into());
        assert!(matches!(
            until_first_output(Box::pin(stream)).await,
            Err(ProviderError::Failed(failure))
                if failure.kind == FailureKind::Transient && failure.message == "Overloaded"
        ));
    }

    /// The documented example of an error inside the stream
    /// (platform.claude.com/docs/en/build-with-claude/streaming#error-events).
    #[test]
    fn overloaded_error_event_is_transient() {
        let frame = "event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"overloaded_error\", \"message\": \"Overloaded\"}}";
        let multiline = "event: error\ndata: {\"type\": \"error\",\ndata:\"error\": {\"type\": \"overloaded_error\", \"message\": \"Overloaded\"}}";
        for frame in [frame, multiline] {
            let mut emitted_start = true;
            let mut tool_calls = ToolBatch::default();
            let events = parse_sse_frame(
                &SseEvent::new(frame, false),
                "anthropic",
                &mut emitted_start,
                &mut tool_calls,
            );
            assert!(matches!(
                events.as_slice(),
                [Ok(ProviderEvent::ProviderError { failure })]
                    if failure.kind == FailureKind::Transient && failure.message == "Overloaded"
            ));
        }
    }

    /// A refusal fails the turn as OpenAI's `content_filter` does: after
    /// output the event reaches the turn, before it the request fails.
    #[tokio::test]
    async fn refusal_stop_reason_is_content_filtered() {
        let refusal = |explanation: &str| {
            let frame = format!("event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"refusal\",\"stop_details\":{{\"type\":\"refusal\",\"category\":null,\"explanation\":{explanation}}}}}}}\n\n");
            Ok(Bytes::from(frame))
        };
        let text = "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello..\"}}\n\n";
        let stream = futures::stream::iter([Ok(Bytes::from(text)), refusal("\"Declined.\"")]);
        let events = sse_to_provider_events(stream, "anthropic".into())
            .collect::<Vec<_>>()
            .await;
        assert!(matches!(
            events.as_slice(),
            [.., Ok(ProviderEvent::TextDelta { .. }), Ok(ProviderEvent::ProviderError { failure })]
                if failure.kind == FailureKind::ContentFiltered && failure.message == "Declined."
        ));

        let stream = futures::stream::iter([refusal("null")]);
        let opened =
            until_first_output(Box::pin(sse_to_provider_events(stream, "anthropic".into())));
        assert!(matches!(
            opened.await,
            Err(ProviderError::Failed(failure)) if failure.kind == FailureKind::ContentFiltered
        ));
    }

    #[test]
    fn parse_thinking_delta_emits_thinking() {
        let frame = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"pondering\"}}";
        let mut emitted_start = true;
        let mut tool_calls = ToolBatch::default();
        let events = parse_sse_frame(
            &SseEvent::new(frame, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ThinkingDelta { text }) if text == "pondering"
        )));
    }

    #[test]
    fn parse_signature_delta_emits_thinking_signature() {
        let frame = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"abc123\"}}";
        let mut emitted_start = true;
        let mut tool_calls = ToolBatch::default();
        let events = parse_sse_frame(
            &SseEvent::new(frame, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ThinkingSignature { signature }) if signature == "abc123"
        )));
    }

    /// Anthropic-compatible providers may ship the complete tool input in
    /// `content_block_start` (real Anthropic sends `"input": {}` there and
    /// streams the input via input_json_delta). It must not be dropped.
    #[test]
    fn captures_full_tool_input_from_content_block_start() {
        let mut emitted_start = true;
        let mut tool_calls = ToolBatch::default();
        let start = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash_exec\",\"input\":{\"command\":\"ls\"}}}";
        parse_sse_frame(
            &SseEvent::new(start, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        let stop = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}";
        let events = parse_sse_frame(
            &SseEvent::new(stop, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ToolCallReady { tool_call })
                if tool_call.params == json!({"command": "ls"})
        )));
    }

    /// Real Anthropic opens tool_use blocks with `"input": {}` — that empty
    /// object must not clobber the input streamed via input_json_delta.
    #[test]
    fn streamed_input_deltas_still_accumulate_after_empty_start_input() {
        let mut emitted_start = true;
        let mut tool_calls = ToolBatch::default();
        let start = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash_exec\",\"input\":{}}}";
        parse_sse_frame(
            &SseEvent::new(start, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        let delta = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"ls\\\"}\"}}";
        parse_sse_frame(
            &SseEvent::new(delta, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        let stop = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}";
        let events = parse_sse_frame(
            &SseEvent::new(stop, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ToolCallReady { tool_call })
                if tool_call.params == json!({"command": "ls"})
        )));
    }

    /// Malformed streamed input must surface as-is (wrapped under
    /// `invalid_json`), not silently degrade to `{}` — the user needs to
    /// see what the model actually sent.
    #[test]
    fn malformed_tool_input_is_preserved_in_params() {
        let mut emitted_start = true;
        let mut tool_calls = ToolBatch::default();
        let start = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash_exec\",\"input\":{}}}";
        parse_sse_frame(
            &SseEvent::new(start, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        let delta = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\": oops\"}}";
        parse_sse_frame(
            &SseEvent::new(delta, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        let stop = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}";
        let events = parse_sse_frame(
            &SseEvent::new(stop, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ToolCallReady { tool_call })
                if tool_call.params == json!({"invalid_json": "{\"command\": oops"})
        )));
    }

    #[test]
    fn build_message_round_trips_signed_thinking_first() {
        let msg = ProviderInputMessage {
            role: MessageRole::Assistant,
            content: vec![
                ContentPart::Thinking {
                    text: "reasoning".into(),
                    signature: Some("sig-xyz".into()),
                },
                ContentPart::Text {
                    text: "answer".into(),
                },
                ContentPart::ToolUse {
                    tool_call_id: "toolu_1".into(),
                    provider_call_id: None,
                    tool_name: "bash".into(),
                    arguments: json!({}),
                    thought_signature: None,
                },
            ],
        };

        let built = build_message(&msg, &HashMap::new()).unwrap();
        let content = built["content"].as_array().unwrap();
        // Thinking must come first (Anthropic requires it for tool-use turns).
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "reasoning");
        assert_eq!(content[0]["signature"], "sig-xyz");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[2]["type"], "tool_use");
    }

    #[test]
    fn build_message_drops_unsigned_thinking() {
        let msg = ProviderInputMessage {
            role: MessageRole::Assistant,
            content: vec![
                ContentPart::Thinking {
                    text: "reasoning".into(),
                    signature: None,
                },
                ContentPart::Text {
                    text: "answer".into(),
                },
            ],
        };

        let built = build_message(&msg, &HashMap::new()).unwrap();
        let content = built["content"].as_array().unwrap();
        // Unsigned thinking can't be re-signed → dropped; only text remains.
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
    }

    #[test]
    fn message_delta_stop_reason_is_surfaced() {
        let mut emitted_start = true;
        let mut tool_calls = ToolBatch::default();
        let frame = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":4096}}\n\n";
        let events = parse_sse_frame(
            &SseEvent::new(frame, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls,
        );
        assert!(matches!(
            events.as_slice(),
            [Ok(ProviderEvent::StopReason { reason })] if reason == "max_tokens"
        ));

        // A null stop_reason (Anthropic sends one in early message_delta
        // frames) must not emit a bogus empty event.
        let frame = "event: message_delta\ndata: {\"delta\":{\"stop_reason\":null}}\n\n";
        assert!(parse_sse_frame(
            &SseEvent::new(frame, false),
            "anthropic",
            &mut emitted_start,
            &mut tool_calls
        )
        .is_empty());
    }

    fn input(role: MessageRole, content: Vec<ContentPart>) -> ProviderInputMessage {
        ProviderInputMessage { role, content }
    }

    fn user_text(text: &str) -> ProviderInputMessage {
        input(
            MessageRole::User,
            vec![ContentPart::Text { text: text.into() }],
        )
    }

    fn reply_calling(ids: &[&str]) -> ProviderInputMessage {
        let calls = ids
            .iter()
            .map(|id| ContentPart::ToolUse {
                tool_call_id: (*id).into(),
                provider_call_id: None,
                tool_name: "bash_exec".into(),
                arguments: json!({}),
                thought_signature: None,
            })
            .collect();
        input(MessageRole::Assistant, calls)
    }

    fn result_of(id: &str) -> ProviderInputMessage {
        input(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                tool_call_id: id.into(),
                provider_call_id: None,
                payload: json!({ "ok": id }),
                started_at: None,
                completed_at: None,
            }],
        )
    }

    fn request_messages(messages: Vec<ProviderInputMessage>) -> Vec<serde_json::Value> {
        let request = CompletionRequest {
            run_id: "run_1".into(),
            session_id: "sess_1".into(),
            model_id: "m".into(),
            messages,
            tools: vec![],
            temperature: None,
            max_output_tokens: Some(1024),
            images: Default::default(),
        };
        let body = build_request_body(&connection_at("anthropic", None), &request);
        body["messages"].as_array().unwrap().clone()
    }

    /// `(role, [block type or tool_use_id])` per message, to assert shape.
    fn shape(messages: &[serde_json::Value]) -> Vec<(String, Vec<String>)> {
        messages
            .iter()
            .map(|m| {
                let blocks = m["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|b| match b["type"].as_str().unwrap() {
                        "tool_result" => b["tool_use_id"].as_str().unwrap().to_string(),
                        other => other.to_string(),
                    })
                    .collect();
                (m["role"].as_str().unwrap().to_string(), blocks)
            })
            .collect()
    }

    fn turn(role: &str, blocks: &[&str]) -> (String, Vec<String>) {
        (
            role.to_string(),
            blocks.iter().map(|b| (*b).to_string()).collect(),
        )
    }

    #[test]
    fn results_of_one_reply_share_one_user_message() {
        let messages = request_messages(vec![
            user_text("do three things"),
            reply_calling(&["a", "b", "c"]),
            result_of("a"),
            result_of("b"),
            result_of("c"),
        ]);

        assert_eq!(
            shape(&messages),
            vec![
                turn("user", &["text"]),
                turn("assistant", &["tool_use", "tool_use", "tool_use"]),
                turn("user", &["a", "b", "c"]),
            ]
        );
        assert_eq!(messages[2]["content"][1]["content"], r#"{"ok":"b"}"#);
    }

    /// A user message typed while the tools ran is persisted between the
    /// results; history normalization moves it after the result group, and
    /// the request carries it as text after every tool_result block.
    #[test]
    fn user_text_between_results_lands_after_all_results() {
        use crate::assistant::api_turn::normalize_history_for_provider;
        use crate::assistant::types::AssistantMessage;

        let history: Vec<AssistantMessage> = [
            user_text("go"),
            reply_calling(&["a", "b"]),
            result_of("a"),
            user_text("also check the logs"),
            result_of("b"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, m)| AssistantMessage {
            id: format!("msg-{i}"),
            session_id: "sess_1".into(),
            role: m.role,
            content: m.content,
            created_at: 0,
            order_key: 0,
            provider_metadata: None,
            origin: Default::default(),
        })
        .collect();

        let messages = request_messages(normalize_history_for_provider(&history));

        assert_eq!(
            shape(&messages),
            vec![
                turn("user", &["text"]),
                turn("assistant", &["tool_use", "tool_use"]),
                turn("user", &["a", "b", "text"]),
            ]
        );
        assert_eq!(messages[2]["content"][2]["text"], "also check the logs");
    }

    #[test]
    fn each_reply_keeps_its_own_result_message() {
        let messages = request_messages(vec![
            user_text("go"),
            reply_calling(&["a", "b"]),
            result_of("a"),
            result_of("b"),
            reply_calling(&["c", "d"]),
            result_of("c"),
            result_of("d"),
        ]);

        assert_eq!(
            shape(&messages),
            vec![
                turn("user", &["text"]),
                turn("assistant", &["tool_use", "tool_use"]),
                turn("user", &["a", "b"]),
                turn("assistant", &["tool_use", "tool_use"]),
                turn("user", &["c", "d"]),
            ]
        );
    }

    #[test]
    fn single_call_request_is_unchanged() {
        let messages =
            request_messages(vec![user_text("go"), reply_calling(&["a"]), result_of("a")]);

        assert_eq!(
            json!(messages),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "go" }] },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "a", "name": "bash_exec", "input": {} }
                ] },
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "a", "content": r#"{"ok":"a"}"# }
                ] },
            ])
        );
    }
}
