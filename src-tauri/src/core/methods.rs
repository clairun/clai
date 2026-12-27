//! The core's methods, by the name a client calls them.

use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Serialize;
use serde_json::Value;

use crate::assistant::host::EngineHost;
use crate::commands::permissions;
use crate::AppState;

/// What a method works with. Clones share the same resources.
#[derive(Clone)]
pub struct Core {
    pub state: AppState,
    pub host: Arc<dyn EngineHost>,
}

/// A method's result or error, as JSON.
pub type Reply = BoxFuture<'static, Result<Value, Value>>;

/// Calls `method`, or returns `None` when the core has no method of that
/// name. Nothing runs until the reply is awaited.
pub fn call(core: &Core, method: &str, params: &Value) -> Option<Reply> {
    let core = core.clone();
    Some(match method {
        "list_pending_permission_requests" => {
            answer(params, |params| permissions::list_pending(core, params))
        }
        "list_pending_permission_counts" => {
            answer(params, |_: IgnoredAny| permissions::pending_counts(core))
        }
        "submit_permission_decision" => {
            answer(params, |params| permissions::submit_decision(core, params))
        }
        _ => return None,
    })
}

fn answer<P, T, F>(params: &Value, method: impl FnOnce(P) -> F) -> Reply
where
    P: DeserializeOwned,
    T: Serialize,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let result = P::deserialize(params).map(method);
    Box::pin(async move {
        let result = match result {
            Ok(result) => result.await,
            Err(error) => Err(format!("Invalid parameters: {error}")),
        };
        result
            .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()))
            .map_err(Value::String)
    })
}
