//! Typed provider HTTP failures.
//!
//! Every non-success HTTP response from a provider becomes a
//! [`ProviderFailure`] whose [`FailureKind`] names the one thing the user, or
//! CLAI, can do about it. A brand that reuses one status for several meanings
//! (Z.ai sends 429 for throttling, overload and an exhausted plan) is told
//! apart by its `error.code`, listed in [`error_codes`]. An error reported
//! inside a stream that opened with HTTP 200 goes through the same rules.

use std::fmt;
use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use super::catalog::GEMINI_ID;
use super::types::is_context_limit_error;

/// What a failed provider request asks for: one kind per action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum FailureKind {
    /// Fix the API key.
    Auth,
    /// Wait: the limit resets on its own.
    UsageLimit,
    /// Top up or renew the account.
    Billing,
    /// Pick another model.
    ModelUnavailable,
    /// Try again: throttling, overload, server or network trouble.
    Transient,
    /// Shorten the conversation; CLAI compacts once on its own.
    ContextTooLong,
    /// Rephrase the prompt.
    ContentFiltered,
    /// Nothing specific: read the provider's message.
    Other,
}

impl FailureKind {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 8] = [
        Self::Auth,
        Self::UsageLimit,
        Self::Billing,
        Self::ModelUnavailable,
        Self::Transient,
        Self::ContextTooLong,
        Self::ContentFiltered,
        Self::Other,
    ];

    /// The sentence shown before the provider's own message.
    fn lead(self) -> Option<&'static str> {
        match self {
            Self::Auth => Some("The provider rejected the API key."),
            Self::UsageLimit => Some("Usage limit reached."),
            Self::Billing => Some("The provider account needs a top-up or a plan renewal."),
            Self::ModelUnavailable => Some("The model is not available."),
            Self::Transient => {
                Some("The provider is busy or temporarily unavailable; try again shortly.")
            }
            Self::ContextTooLong => Some("The request is too long for the model's context window."),
            Self::ContentFiltered => Some("The provider's content filter stopped the response."),
            Self::Other => None,
        }
    }
}

/// A provider's non-success HTTP response, or an error it reported inside
/// a stream, classified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFailure {
    pub kind: FailureKind,
    /// `None` for an error reported inside a stream that names no status.
    pub status: Option<u16>,
    /// The brand's own `error.code`, such as Z.ai's `"1310"`.
    pub provider_code: Option<String>,
    /// The provider's own message, or the whole body when it has none.
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl ProviderFailure {
    /// An error the provider reported inside a stream, classified as `kind`.
    pub fn in_stream(kind: FailureKind, message: String) -> Self {
        Self {
            kind,
            status: None,
            provider_code: None,
            message,
            retry_after: None,
        }
    }
}

impl fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = &self.message;
        let text = match (self.kind.lead(), message.is_empty()) {
            (Some(lead), false) => format!("{lead} {message}"),
            (Some(lead), true) => lead.to_string(),
            (None, _) => message.clone(),
        };
        match (self.status, text.is_empty()) {
            (Some(status), true) => write!(f, "HTTP {status}"),
            (Some(status), false) => write!(f, "HTTP {status}: {text}"),
            (None, _) => f.write_str(&text),
        }
    }
}

/// Reads a non-success `response` into a failure, classified with `brand`'s
/// error codes (`catalog::error_code_brand`).
///
/// The log names the brand, status and category only: the provider's
/// message, the body and the URL can echo the prompt or a credential.
pub async fn read_failure(brand: &str, response: reqwest::Response) -> ProviderFailure {
    let status = response.status().as_u16();
    let retry_after = retry_after(response.headers());
    let body = response.text().await.unwrap_or_default();
    let failure = classify_http(brand, status, retry_after, &body);
    tracing::warn!(brand, status, kind = ?failure.kind, "Provider returned an error");
    failure
}

/// `Retry-After` in seconds; the HTTP-date form is not read.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds))
}

pub fn classify_http(
    brand: &str,
    status: u16,
    retry_after: Option<Duration>,
    body: &str,
) -> ProviderFailure {
    let (provider_code, message) = parse_error_body(body);
    let kind = classify(
        brand,
        Some(status),
        retry_after.is_some(),
        provider_code.as_deref(),
        &message,
    );
    ProviderFailure {
        kind,
        status: Some(status),
        provider_code,
        message,
        retry_after,
    }
}

/// An error event inside a stream: `envelope` holds `error` as an HTTP error
/// body would (OpenRouter's chunk, Anthropic's `error` event). The stream
/// opened with HTTP 200, so a status the error names only helps classify it.
/// Logged as [`read_failure`] is, without the envelope.
pub fn classify_stream_error(brand: &str, envelope: &Value) -> ProviderFailure {
    let (provider_code, message) = error_fields(envelope);
    let message = message
        .filter(|message| !message.is_empty())
        .unwrap_or("The provider ended the response with an error.")
        .to_string();
    let status = stream_error_status(&envelope["error"]);
    let kind = classify(brand, status, false, provider_code.as_deref(), &message);
    tracing::warn!(
        brand,
        ?status,
        ?kind,
        "Provider reported an error inside the stream"
    );
    ProviderFailure {
        provider_code,
        ..ProviderFailure::in_stream(kind, message)
    }
}

/// The failure an OpenAI-protocol stream `chunk` reports, if any: a
/// top-level `error`, or a `finish_reason` that names a failure. A normal
/// finish such as `stop`, `length` or `tool_calls` is `None`.
pub fn classify_stream_finish(
    brand: &str,
    finish_reason: Option<&str>,
    chunk: &Value,
) -> Option<ProviderFailure> {
    // OpenRouter ends a failed stream with `error` next to
    // `finish_reason:"error"` (openrouter.ai/docs/api-reference/streaming).
    if !chunk["error"].is_null() || finish_reason == Some("error") {
        return Some(classify_stream_error(brand, chunk));
    }
    let reason = finish_reason?;
    // `sensitive`, `network_error` and `model_context_window_exceeded` are
    // Z.ai's (docs.z.ai/api-reference/llm/chat-completion); `content_filter`
    // is OpenAI's (github.com/openai/openai-openapi, `finish_reason`).
    let kind = match reason {
        "sensitive" | "content_filter" => FailureKind::ContentFiltered,
        "network_error" => FailureKind::Transient,
        "model_context_window_exceeded" => FailureKind::ContextTooLong,
        _ => return None,
    };
    Some(ProviderFailure::in_stream(
        kind,
        format!("Finish reason: {reason}."),
    ))
}

/// Anthropic's `stop_reason:"refusal"`: its streaming classifiers stopped the
/// response, and `delta.stop_details.explanation` may say why
/// (platform.claude.com/docs/en/test-and-evaluate/strengthen-guardrails/handle-streaming-refusals).
pub fn anthropic_refusal(delta: &Value) -> ProviderFailure {
    let explanation = delta["stop_details"]["explanation"]
        .as_str()
        .filter(|explanation| !explanation.is_empty());
    ProviderFailure::in_stream(
        FailureKind::ContentFiltered,
        explanation.unwrap_or("Stop reason: refusal.").to_string(),
    )
}

/// OpenRouter's numeric `code` mirrors the HTTP status; Anthropic names only
/// the `type`.
fn stream_error_status(error: &Value) -> Option<u16> {
    let status = error["code"]
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
        .filter(|code| (100..600).contains(code));
    status.or_else(|| error["type"].as_str().and_then(error_type_status))
}

/// The status of each error `type` Anthropic documents
/// (https://platform.claude.com/docs/en/api/errors). Not gated on brand, so
/// another brand's Anthropic-protocol endpoint is read the same way.
fn error_type_status(error_type: &str) -> Option<u16> {
    let status = match error_type {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "billing_error" => 402,
        "permission_error" => 403,
        "not_found_error" => 404,
        "conflict_error" => 409,
        "request_too_large" => 413,
        "rate_limit_error" => 429,
        "api_error" => 500,
        "timeout_error" => 504,
        "overloaded_error" => 529,
        _ => return None,
    };
    Some(status)
}

// Matched as substrings, so each phrase must not occur inside an unrelated
// word or setting: "balance" matches "load balancer", "budget" matches
// "thinking.budget_tokens", a bare "monthly" matches "monthly plan".
const BILLING_PHRASES: &[&str] = &["insufficient balance", "credit", "billing", "payment"];

const QUOTA_PHRASES: &[&str] = &[
    "quota",
    "usage limit",
    "spend limit",
    "spending limit",
    "weekly limit",
    "monthly limit",
];

/// First match wins. `status` is `None` for a stream error that names none.
fn classify(
    brand: &str,
    status: Option<u16>,
    has_retry_after: bool,
    code: Option<&str>,
    message: &str,
) -> FailureKind {
    // 1. A 429 that says when to come back is throttling, whatever its text.
    if status == Some(429) && has_retry_after {
        return FailureKind::Transient;
    }
    // 2. The brand's own code or status, then an unknown model in any
    //    protocol's words.
    if let Some(kind) = code.and_then(|code| code_kind(brand, code)) {
        return kind;
    }
    if let Some(kind) = gemini_kind(brand, status, message) {
        return kind;
    }
    if is_unknown_model(status, code, message) {
        return FailureKind::ModelUnavailable;
    }
    // 3. Statuses with a single meaning. 529 is Anthropic's overload.
    match status {
        Some(401) => return FailureKind::Auth,
        Some(402) => return FailureKind::Billing,
        Some(408 | 500..=599) => return FailureKind::Transient,
        Some(413) => return FailureKind::ContextTooLong,
        _ => {}
    }
    // MiniMax appends 2056 to a plan limit message that also mentions credits.
    if brand == "minimax" && status == Some(429) && message.trim_end().ends_with(" (2056)") {
        return FailureKind::UsageLimit;
    }
    // 4. Brands also report spend and plan limits as 400, 403 or 429, so the
    //    text decides. Neither list holds "rate limit": that is throttling.
    if status.is_none_or(|status| (400..500).contains(&status)) {
        let lower = message.to_ascii_lowercase();
        let mentions = |phrases: &[&str]| phrases.iter().any(|phrase| lower.contains(phrase));
        if mentions(BILLING_PHRASES) {
            return FailureKind::Billing;
        }
        if mentions(QUOTA_PHRASES) {
            return FailureKind::UsageLimit;
        }
    }
    // 5. What is left.
    match status {
        Some(429) => FailureKind::Transient,
        Some(403) => FailureKind::Auth,
        _ if is_context_limit_error(message) => FailureKind::ContextTooLong,
        _ => FailureKind::Other,
    }
}

/// A model id the provider does not serve, in each protocol's words:
/// OpenAI's `model_not_found` code, or a 404 whose message names the model,
/// as Anthropic (`model: <id>`), Ollama (`model '<id>' not found`, or
/// `model "<id>"` when scheduling) and vLLM ("The model `<id>` does not exist") send.
/// Any other 404 is about the URL, not the model.
fn is_unknown_model(status: Option<u16>, code: Option<&str>, message: &str) -> bool {
    const PREFIXES: &[&str] = &["model:", "model '", "model \"", "The model `"];
    code == Some("model_not_found")
        || (status == Some(404) && PREFIXES.iter().any(|prefix| message.starts_with(prefix)))
}

/// Gemini sends every rate, token, daily and spend limit as `429
/// RESOURCE_EXHAUSTED`, which reads as a quota or billing limit in words, and
/// an invalid API key as `400 INVALID_ARGUMENT` "API key not valid"
/// (https://aistudio.google.com/docs/api-errors?generate-content=true).
fn gemini_kind(brand: &str, status: Option<u16>, message: &str) -> Option<FailureKind> {
    if brand != GEMINI_ID {
        return None;
    }
    match status {
        Some(429) => Some(FailureKind::Transient),
        Some(400) if message.contains("API key not valid") => Some(FailureKind::Auth),
        _ => None,
    }
}

fn code_kind(brand: &str, code: &str) -> Option<FailureKind> {
    error_codes(brand)
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, kind)| *kind)
}

/// Codes whose meaning the status gets wrong, per brand.
fn error_codes(brand: &str) -> &'static [(&'static str, FailureKind)] {
    match brand {
        "zai" => ZAI_ERROR_CODES,
        _ => &[],
    }
}

/// From https://docs.z.ai/api-reference/api-code. All but the 400s are sent
/// as HTTP 429.
const ZAI_ERROR_CODES: &[(&str, FailureKind)] = &[
    ("1113", FailureKind::Billing),          // insufficient balance
    ("1211", FailureKind::ModelUnavailable), // unknown model (400)
    ("1261", FailureKind::ContextTooLong),   // prompt too long (400)
    ("1301", FailureKind::ContentFiltered),  // sensitive content (400)
    ("1302", FailureKind::Transient),        // rate limit
    ("1305", FailureKind::Transient),        // overloaded
    ("1308", FailureKind::UsageLimit),       // usage limit, resets at a stated time
    ("1309", FailureKind::Billing),          // coding plan expired
    ("1310", FailureKind::UsageLimit),       // weekly or monthly limit
    ("1311", FailureKind::ModelUnavailable), // plan does not include the model
    ("1313", FailureKind::Other),            // fair-use restriction: ask support
    ("1314", FailureKind::Billing),          // enterprise package expired
    ("1315", FailureKind::Auth),             // key is for another product type
    ("1316", FailureKind::UsageLimit),       // 5-hour limit, no balance for extra usage
    ("1317", FailureKind::UsageLimit),       // 7-day limit, no balance for extra usage
    ("1318", FailureKind::UsageLimit),       // 5-hour limit, monthly spend limit
    ("1319", FailureKind::UsageLimit),       // 7-day limit, monthly spend limit
    ("1320", FailureKind::UsageLimit),       // 5-hour limit, monthly spend limit
    ("1321", FailureKind::UsageLimit),       // 7-day limit, monthly spend limit
];

/// `error.code` and `error.message` from the OpenAI and Anthropic envelopes.
/// A string `error` or a top-level `message` also serves as the message; any
/// other body is its own message.
fn parse_error_body(body: &str) -> (Option<String>, String) {
    let body = body.trim();
    let Ok(json) = serde_json::from_str::<Value>(body) else {
        return (None, body.to_string());
    };
    let (code, message) = error_fields(&json);
    (code, message.unwrap_or(body).to_string())
}

fn error_fields(json: &Value) -> (Option<String>, Option<&str>) {
    let error = &json["error"];
    let code = match &error["code"] {
        Value::String(code) => Some(code.clone()),
        Value::Number(code) => Some(code.to_string()),
        _ => None,
    };
    let message = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .or_else(|| json["message"].as_str());
    (code, message)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use FailureKind::*;

    fn zai(code: &str, message: &str) -> String {
        serde_json::json!({ "error": { "code": code, "message": message } }).to_string()
    }

    fn anthropic(error_type: &str, message: &str) -> String {
        serde_json::json!({
            "type": "error",
            "error": { "type": error_type, "message": message },
        })
        .to_string()
    }

    fn openai(code: Value, message: &str) -> String {
        serde_json::json!({ "error": { "code": code, "message": message } }).to_string()
    }

    /// The documented envelope (aistudio.google.com/docs/api-errors).
    fn gemini(code: u16, status: &str, message: &str) -> String {
        serde_json::json!({ "error": { "code": code, "message": message, "status": status } })
            .to_string()
    }

    #[test]
    fn classify_http_cases() {
        let wait = Some(Duration::from_secs(7));
        #[rustfmt::skip]
        let cases = vec![
            ("zai", 429, None, zai("1302", "Rate limit reached for requests"), Transient, Some("1302")),
            ("zai", 429, None, zai("1305", "The service may be temporarily overloaded"), Transient, Some("1305")),
            ("zai", 429, None, zai("1308", "Usage limit reached for 5 hours. Your limit will reset at 2026-11-17 14:00"), UsageLimit, Some("1308")),
            ("zai", 429, None, zai("1310", "Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-11-20"), UsageLimit, Some("1310")),
            ("zai", 429, None, zai("1113", "Insufficient balance or no resource package. Please recharge."), Billing, Some("1113")),
            ("zai", 429, None, zai("1309", "Your GLM Coding Plan package has expired"), Billing, Some("1309")),
            ("zai", 400, None, zai("1211", "Unknown Model, please check the model code."), ModelUnavailable, Some("1211")),
            ("zai", 429, None, zai("1311", "Your current subscription plan does not yet include access to glm-5"), ModelUnavailable, Some("1311")),
            ("zai", 400, None, zai("1261", "Prompt exceeds max length"), ContextTooLong, Some("1261")),
            ("zai", 400, None, zai("1301", "System detected potentially unsafe or sensitive content"), ContentFiltered, Some("1301")),
            ("zai", 502, None, "error code: 502".into(), Transient, None),
            ("anthropic", 529, None, anthropic("overloaded_error", "Overloaded"), Transient, None),
            ("anthropic", 429, wait, anthropic("rate_limit_error", "Number of request tokens has exceeded your per-minute rate limit"), Transient, None),
            ("anthropic", 429, None, anthropic("rate_limit_error", "You have reached your specified workspace spend limit"), UsageLimit, None),
            ("anthropic", 400, None, anthropic("invalid_request_error", "You have reached your specified API usage limits. You will regain access on 2026-12-01"), UsageLimit, None),
            ("anthropic", 400, None, anthropic("invalid_request_error", "prompt is too long: 210000 tokens > 200000 maximum"), ContextTooLong, None),
            ("anthropic", 402, None, anthropic("billing_error", "Your account has a billing issue"), Billing, None),
            ("anthropic", 400, None, anthropic("invalid_request_error", "Your credit balance is too low to access the Anthropic API"), Billing, None),
            ("anthropic", 401, None, anthropic("authentication_error", "invalid x-api-key"), Auth, None),
            ("openrouter", 402, None, openai(402.into(), "Insufficient credits"), Billing, Some("402")),
            ("openrouter", 429, wait, openai(429.into(), "Rate limit exceeded"), Transient, Some("429")),
            ("custom-openai", 429, wait, openai(Value::Null, "Per-minute token quota exceeded"), Transient, None),
            ("custom-openai", 403, None, openai(Value::Null, "Key limit exceeded (monthly limit)"), UsageLimit, None),
            ("openai", 429, None, openai("insufficient_quota".into(), "You exceeded your current quota, please check your plan and billing details."), Billing, Some("insufficient_quota")),
            ("custom-openai", 408, None, "Request Timeout".into(), Transient, None),
            ("custom-openai", 413, None, "Request Entity Too Large".into(), ContextTooLong, None),
            ("custom-openai", 403, None, openai(Value::Null, "Forbidden"), Auth, None),
            // Phrases that only look like a billing or quota limit.
            ("anthropic", 400, None, anthropic("invalid_request_error", "`max_tokens` must be greater than `thinking.budget_tokens`"), Other, None),
            ("custom-openai", 421, None, "Misdirected request at the load balancer".into(), Other, None),
            ("custom-openai", 400, None, openai(Value::Null, "Your monthly plan does not support this parameter"), Other, None),
            ("deepseek", 402, None, openai(Value::Null, "Insufficient Balance"), Billing, None),
            ("deepseek", 503, None, openai(Value::Null, "Server overloaded"), Transient, None),
            ("custom-openai", 500, None, "upstream exploded".into(), Transient, None),
            ("custom-openai", 429, None, openai(Value::Null, "Rate limit exceeded"), Transient, None),
            ("custom-openai", 429, None, openai("rate_limit".into(), "weekly quota reached"), UsageLimit, Some("rate_limit")),
            ("custom-openai", 400, None, openai("context_length_exceeded".into(), "This model's maximum context length is 8192 tokens"), ContextTooLong, Some("context_length_exceeded")),
            // An unknown model, as each protocol reports it.
            ("openai", 404, None, openai("model_not_found".into(), "The model `o4-mini` does not exist or you do not have access to it."), ModelUnavailable, Some("model_not_found")),
            ("anthropic", 404, None, anthropic("not_found_error", "model: claude-3-5-haiku-latest"), ModelUnavailable, None),
            // Ollama: a model never pulled (`ChatHandler`, all chat endpoints), and the
            // scheduler's wording as `openai.NewError` wraps it.
            ("ollama", 404, None, r#"{"error":"model 'llama9' not found"}"#.into(), ModelUnavailable, None),
            ("ollama", 404, None, serde_json::json!({ "error": { "type": "not_found_error", "message": "model \"llama9\" not found, try pulling it first", "code": null } }).to_string(), ModelUnavailable, None),
            // vLLM's `_check_model`.
            ("custom-openai", 404, None, serde_json::json!({ "error": { "message": "The model `llama9` does not exist. Valid aliases: qwen3.", "type": "NotFoundError", "param": "model", "code": 404 } }).to_string(), ModelUnavailable, Some("404")),
            // OpenAI's code, relayed by a compatible server on another status.
            ("custom-openai", 400, None, openai("model_not_found".into(), "The model `llama9` does not exist"), ModelUnavailable, Some("model_not_found")),
            // A 404 about the URL, or a message naming the model on another status, is not.
            ("anthropic", 404, None, anthropic("not_found_error", "The requested resource could not be found."), Other, None),
            ("custom-openai", 404, None, openai(Value::Null, "Invalid URL (POST /v1/chat/completion)"), Other, None),
            ("ollama", 404, None, "404 page not found".into(), Other, None),
            ("custom-openai", 404, None, openai(Value::Null, "The page does not exist"), Other, None),
            ("anthropic", 400, None, anthropic("invalid_request_error", "model: Field required"), Other, None),
            // Gemini: the documented invalid-key body, and a 429 whose words
            // would otherwise read as a billing limit.
            ("gemini", 400, None, gemini(400, "INVALID_ARGUMENT", "API key not valid. Please pass a valid API key."), Auth, Some("400")),
            ("gemini", 429, None, gemini(429, "RESOURCE_EXHAUSTED", "You exceeded your current quota, please check your plan and billing details."), Transient, Some("429")),
            ("gemini", 402, None, gemini(402, "RESOURCE_EXHAUSTED", "Your Prepay credit balance is depleted."), Billing, Some("402")),
            ("gemini", 403, None, gemini(403, "PERMISSION_DENIED", "Your API key was reported as leaked."), Auth, Some("403")),
            ("gemini", 400, None, gemini(400, "INVALID_ARGUMENT", "Invalid JSON payload received."), Other, Some("400")),
            ("custom-openai", 400, None, gemini(400, "INVALID_ARGUMENT", "API key not valid. Please pass a valid API key."), Other, Some("400")),
            // Z.ai's codes apply to the Z.ai brand only.
            ("custom-openai", 429, None, zai("1305", "The service may be temporarily overloaded"), Transient, Some("1305")),
            ("custom-openai", 429, None, zai("1309", "Your GLM Coding Plan package has expired"), Transient, Some("1309")),
        ];
        for (brand, status, retry_after, body, kind, code) in cases {
            let failure = classify_http(brand, status, retry_after, &body);
            let row = format!("{brand} {status} {body}");
            assert_eq!(failure.kind, kind, "{row}");
            assert_eq!(failure.provider_code.as_deref(), code, "{row}");
            assert_eq!(failure.retry_after, retry_after, "{row}");
            assert_eq!(failure.status, Some(status), "{row}");
        }
    }

    #[test]
    fn minimax_2056_is_a_usage_limit_despite_credits_in_the_message() {
        // Recorded MiniMax HTTP 429 envelope; only request_id is redacted.
        let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Token Plan usage limit reached: Upgrade your Token Plan or purchase Credits for more usage. (2056)"},"request_id":"redacted"}"#;
        let message = "Token Plan usage limit reached: Upgrade your Token Plan or purchase Credits for more usage. (2056)";
        let failure = classify_http("minimax", 429, None, body);
        assert_eq!(failure.kind, UsageLimit);
        assert_eq!(failure.message, message);
        assert_eq!(failure.provider_code, None);
        assert_eq!(
            failure.to_string(),
            format!("HTTP 429: Usage limit reached. {message}")
        );

        let wait = Some(Duration::from_secs(7));
        assert_eq!(classify_http("minimax", 429, wait, body).kind, Transient);
        assert_eq!(classify_http("anthropic", 429, None, body).kind, Billing);
        assert_eq!(classify_http("minimax", 400, None, body).kind, Billing);
        let other_code = body.replace("(2056)", "(2057)");
        assert_eq!(
            classify_http("minimax", 429, None, &other_code).kind,
            Billing
        );
    }

    #[test]
    fn classify_stream_finish_cases() {
        let openrouter = |code: Value, message: &str| {
            serde_json::json!({
                "error": { "code": code, "message": message },
                "choices": [{ "index": 0, "delta": { "content": "" }, "finish_reason": "error" }],
            })
        };
        let finish = |reason: &str| serde_json::json!({ "choices": [{ "delta": {}, "finish_reason": reason }] });
        #[rustfmt::skip]
        let cases = vec![
            // A top-level error: OpenRouter's numeric code is the HTTP status.
            ("openrouter", openrouter(502.into(), "Provider disconnected unexpectedly"), Some(Transient)),
            ("openrouter", openrouter(429.into(), "Rate limit exceeded"), Some(Transient)),
            ("openrouter", openrouter(402.into(), "Insufficient credits"), Some(Billing)),
            ("openrouter", openrouter(403.into(), "Key limit exceeded (monthly limit)"), Some(UsageLimit)),
            // No status: the brand's code, then the text decides.
            ("zai", openrouter("1305".into(), "The service may be temporarily overloaded"), Some(Transient)),
            ("custom-openai", openrouter("server_error".into(), "weekly quota reached"), Some(UsageLimit)),
            ("custom-openai", openrouter("server_error".into(), "Provider disconnected unexpectedly"), Some(Other)),
            ("custom-openai", finish("error"), Some(Other)),
            ("custom-openai", openrouter("model_not_found".into(), "The model `llama9` does not exist"), Some(ModelUnavailable)),
            // A finish_reason that names a failure.
            ("zai", finish("sensitive"), Some(ContentFiltered)),
            ("openai", finish("content_filter"), Some(ContentFiltered)),
            ("zai", finish("network_error"), Some(Transient)),
            ("zai", finish("model_context_window_exceeded"), Some(ContextTooLong)),
            // A normal finish, including an explicit `"error": null`.
            ("openai", finish("stop"), None),
            ("openai", finish("length"), None),
            ("openai", finish("tool_calls"), None),
            ("openai", serde_json::json!({ "error": null, "choices": [{ "finish_reason": "stop" }] }), None),
            ("openai", serde_json::json!({ "choices": [{ "delta": { "content": "hi" } }] }), None),
        ];
        for (brand, chunk, kind) in cases {
            let reason = chunk["choices"][0]["finish_reason"].as_str();
            let failure = classify_stream_finish(brand, reason, &chunk);
            assert_eq!(failure.map(|f| f.kind), kind, "{brand} {chunk}");
        }
    }

    #[test]
    fn anthropic_stream_errors_are_classified_by_their_documented_type() {
        #[rustfmt::skip]
        let cases = [
            ("overloaded_error", "Overloaded", Transient),
            ("api_error", "Internal server error", Transient),
            ("rate_limit_error", "Number of request tokens has exceeded your per-minute rate limit", Transient),
            ("invalid_request_error", "prompt is too long: 210000 tokens > 200000 maximum", ContextTooLong),
            ("not_found_error", "model: claude-3-5-haiku-latest", ModelUnavailable),
            ("not_found_error", "The requested resource could not be found.", Other),
            ("future_error", "Something new", Other),
        ];
        for (error_type, message, kind) in cases {
            let event: Value = serde_json::from_str(&anthropic(error_type, message)).unwrap();
            let failure = classify_stream_error("anthropic", &event);
            assert_eq!(failure.kind, kind, "{error_type}");
            assert_eq!(failure.message, message);
        }
    }

    /// The stream opened with HTTP 200, so the banner names no status, and an
    /// error without a message reads as a sentence rather than raw JSON.
    #[test]
    fn a_stream_failure_names_no_http_status() {
        let chunk =
            serde_json::json!({ "error": { "code": 502, "message": "Provider disconnected" } });
        assert_eq!(
            classify_stream_error("openrouter", &chunk).to_string(),
            "The provider is busy or temporarily unavailable; try again shortly. Provider disconnected"
        );
        let bare = serde_json::json!({ "choices": [{ "delta": {}, "finish_reason": "error" }] });
        assert_eq!(
            classify_stream_finish("openai", Some("error"), &bare)
                .unwrap()
                .to_string(),
            "The provider ended the response with an error."
        );
    }

    #[test]
    fn anthropic_refusal_keeps_the_explanation_when_there_is_one() {
        let explained = serde_json::json!({
            "stop_reason": "refusal",
            "stop_details": { "type": "refusal", "category": "cyber", "explanation": "Declined: cyber harm." },
        });
        let unexplained = serde_json::json!({
            "stop_reason": "refusal",
            "stop_details": { "type": "refusal", "category": null, "explanation": null },
        });
        assert_eq!(
            anthropic_refusal(&explained).to_string(),
            "The provider's content filter stopped the response. Declined: cyber harm."
        );
        assert_eq!(
            anthropic_refusal(&unexplained).to_string(),
            "The provider's content filter stopped the response. Stop reason: refusal."
        );
    }

    #[test]
    fn the_provider_message_is_kept_after_the_lead() {
        let failure = classify_http(
            "zai",
            429,
            None,
            &zai("1113", "Insufficient balance, top up at https://z.ai"),
        );
        assert_eq!(
            failure.to_string(),
            "HTTP 429: The provider account needs a top-up or a plan renewal. \
             Insufficient balance, top up at https://z.ai"
        );
        let unparsed = classify_http("custom-openai", 418, None, "  I'm a teapot\n");
        assert_eq!(unparsed.to_string(), "HTTP 418: I'm a teapot");
        let empty = classify_http("custom-openai", 418, None, "");
        assert_eq!(empty.to_string(), "HTTP 418");
    }

    #[test]
    fn plain_string_and_top_level_messages_are_read() {
        let (_, message) = parse_error_body(r#"{"error":"model 'x' not found"}"#);
        assert_eq!(message, "model 'x' not found");
        let (_, message) = parse_error_body(r#"{"message":"Forbidden"}"#);
        assert_eq!(message, "Forbidden");
    }

    #[test]
    fn retry_after_reads_seconds_only() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, " 12 ".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(12)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn error_codes_have_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for (code, _) in ZAI_ERROR_CODES {
            assert!(seen.insert(code), "Z.ai lists {code} twice");
        }
    }

    /// Everything logged on this thread while the guard lives.
    #[derive(Clone, Default)]
    pub(crate) struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLogs {
        pub(crate) fn capture(&self) -> tracing::subscriber::DefaultGuard {
            let logs = self.clone();
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::TRACE)
                    .with_ansi(false)
                    .with_writer(move || logs.clone())
                    .finish(),
            )
        }

        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// A provider can echo the prompt or a credential in its error text, the
    /// request URL or a stream's error envelope. Logs name the category and
    /// status only; the failure itself still carries the text for the
    /// callers that show or classify it.
    #[tokio::test]
    async fn provider_failures_are_logged_without_provider_text() {
        const SENTINEL: &str = "SECRET-SENTINEL-4c1e";
        let logs = CapturedLogs::default();
        let _guard = logs.capture();

        let response = reqwest::ResponseBuilderExt::url(
            http::Response::builder().status(400),
            reqwest::Url::parse(&format!("https://api.example.test/v1?key={SENTINEL}")).unwrap(),
        )
        .body(zai(
            "1261",
            &format!("Prompt exceeds max length {SENTINEL}"),
        ))
        .unwrap();
        let http_failure = read_failure("zai", reqwest::Response::from(response)).await;
        let stream_failure = classify_stream_error(
            "anthropic",
            &serde_json::from_str(&anthropic(
                "invalid_request_error",
                &format!("prompt is too long {SENTINEL}"),
            ))
            .unwrap(),
        );

        assert!(http_failure.message.contains(SENTINEL));
        assert!(stream_failure.message.contains(SENTINEL));
        let text = logs.text();
        assert!(text.contains("Provider returned an error"), "{text}");
        assert!(text.contains("400"), "{text}");
        assert!(
            text.contains("Provider reported an error inside the stream"),
            "{text}"
        );
        assert!(!text.contains(SENTINEL), "{text}");
    }
}
