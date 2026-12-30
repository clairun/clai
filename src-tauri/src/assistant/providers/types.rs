#![allow(dead_code)]

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use thiserror::Error;

use super::failure::{FailureKind, ProviderFailure};
use crate::assistant::types::{
    CompletionRequest, ModelInfo, ProtocolFamily, ProviderConnection, ProviderEvent,
};

pub type ProviderStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>;

/// A sessionless request whose setup is done but which has sent nothing:
/// it is dispatched only once awaited.
pub type SessionlessSend =
    Pin<Box<dyn Future<Output = Result<ProviderStream, ProviderError>> + Send>>;

/// Apply `malformed` to the frame errors in `events`: dropped (with a log
/// line naming no content) when skipping, kept when failing.
pub(super) fn handle_malformed_frames(
    mut events: Vec<Result<ProviderEvent, ProviderError>>,
    malformed: MalformedFrames,
    brand: &str,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    if malformed == MalformedFrames::Skip {
        let before = events.len();
        events.retain(|event| !matches!(event, Err(error) if error.is_malformed_frame()));
        if events.len() < before {
            tracing::warn!(brand, "Skipped a provider stream event that is not JSON");
        }
    }
    events
}

/// Runs `read`, which can block on the vault, on the blocking pool. Summary
/// setup reads credentials this way, so a Stop or deadline that arrives
/// while the vault blocks is seen before anything is sent.
pub(super) async fn read_off_worker<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, ProviderError> + Send + 'static,
) -> Result<T, ProviderError> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|error| ProviderError::RequestFailed(error.to_string()))?
}

/// SSE adapters emit one terminal outcome, including when the body ends between frames.
pub(super) fn terminated_stream(
    stream: impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send {
    futures::stream::unfold(Some(Box::pin(stream)), |state| async move {
        let mut stream = state?;
        let item = stream
            .next()
            .await
            .unwrap_or_else(|| Err(ProviderError::incomplete_stream()));
        let terminal = matches!(
            item,
            Err(_) | Ok(ProviderEvent::MessageComplete | ProviderEvent::ProviderError { .. })
        );
        Some((item, (!terminal).then_some(stream)))
    })
}

pub fn is_context_limit_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "context length",
        "context window",
        "maximum context",
        "max context",
        "too many tokens",
        "token limit",
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "input exceeds the maximum length",
        "input_too_large",
        "input tokens",
        "exceeds the model",
        "exceeds context",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

const INCOMPLETE_STREAM_MESSAGE: &str =
    "The provider stream ended before the response was complete.";

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider is not configured")]
    NotConfigured,
    #[error("provider transport is not implemented yet")]
    NotImplemented,
    /// Failed before or without an HTTP status: transport, decoding, CLI.
    #[error("provider request failed: {0}")]
    RequestFailed(String),
    /// A redirect to another origin, which was not followed.
    #[error("provider request failed: {0}")]
    RedirectRefused(String),
    /// The provider answered with a non-success HTTP status.
    #[error("provider request failed: {0}")]
    Failed(ProviderFailure),
}

/// What an SSE parser does with a frame whose data is not JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::assistant) enum MalformedFrames {
    /// Skip it, as chat turns do: a later frame still completes the reply.
    Skip,
    /// End the stream with [`ProviderError::malformed_frame`]: a summary
    /// is stored only when every frame the provider sent was read.
    Fail,
}

const MALFORMED_FRAME_MESSAGE: &str = "The provider sent a stream event that could not be read.";

impl ProviderError {
    /// A stream frame whose data is not JSON. Fixed text: the frame itself
    /// may carry anything and is never logged or shown.
    pub(in crate::assistant) fn malformed_frame() -> Self {
        Self::RequestFailed(MALFORMED_FRAME_MESSAGE.into())
    }

    pub(in crate::assistant) fn is_malformed_frame(&self) -> bool {
        matches!(self, Self::RequestFailed(message) if message == MALFORMED_FRAME_MESSAGE)
    }

    pub fn incomplete_stream() -> Self {
        Self::stream_interrupted(INCOMPLETE_STREAM_MESSAGE.into())
    }

    /// Whether this is [`Self::incomplete_stream`]: the stream ended without
    /// the provider confirming completion.
    pub fn is_incomplete_stream(&self) -> bool {
        matches!(self, Self::Failed(failure)
            if failure.status.is_none() && failure.message == INCOMPLETE_STREAM_MESSAGE)
    }

    pub(super) fn stream_interrupted(message: String) -> Self {
        Self::Failed(ProviderFailure::in_stream(FailureKind::Transient, message))
    }

    pub fn kind(&self) -> Option<FailureKind> {
        match self {
            Self::Failed(failure) => Some(failure.kind),
            _ => None,
        }
    }

    /// Whether compacting the conversation may let the request through. A
    /// classified failure says so by its kind; anything else by its text.
    pub fn is_context_limit(&self) -> bool {
        match self {
            Self::Failed(failure) => failure.kind == FailureKind::ContextTooLong,
            // Its text names a host that the redirect chose.
            Self::RedirectRefused(_) => false,
            other => is_context_limit_error(&other.to_string()),
        }
    }
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn provider_id(&self) -> &'static str;
    fn protocol_family(&self) -> ProtocolFamily;

    async fn validate_connection(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn list_models(
        &self,
        _connection: &ProviderConnection,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Err(ProviderError::NotImplemented)
    }

    /// Lists models with `typed_key` when given, instead of the stored
    /// secret: a key typed into a form is passed to this one request and
    /// never stored.
    async fn list_models_with_key(
        &self,
        connection: &ProviderConnection,
        _typed_key: Option<&str>,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.list_models(connection).await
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

    /// Do the setup of one request without tools or a session (credential
    /// reads, version probes), sending nothing: the returned future sends
    /// it. The caller can still drop the request between the two.
    async fn prepare_sessionless_completion(
        &self,
        _connection: &ProviderConnection,
        _request: CompletionRequest,
        _working_dir: Option<&Path>,
    ) -> Result<SessionlessSend, ProviderError> {
        Err(ProviderError::NotImplemented)
    }

    async fn cancel(&self, _provider_run_id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::NotImplemented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::providers::failure::classify_http;

    #[test]
    fn context_limit_classifier_matches_codex_turn_start_input_too_large() {
        assert!(is_context_limit_error(
            "Error: turn/start: Input exceeds the maximum length of 1048576 characters (input_too_large, actual_chars=1072355)"
        ));
    }

    #[test]
    fn a_classified_failure_is_a_context_limit_by_kind_only() {
        let throttled = classify_http(
            "anthropic",
            429,
            None,
            "rate limit of 30,000 input tokens per minute",
        );
        assert!(!ProviderError::Failed(throttled).is_context_limit());
        let too_long = classify_http(
            "zai",
            400,
            None,
            r#"{"error":{"code":"1261","message":"Prompt exceeds max length"}}"#,
        );
        assert!(ProviderError::Failed(too_long).is_context_limit());
        assert!(ProviderError::RequestFailed("prompt is too long".into()).is_context_limit());
    }
}
