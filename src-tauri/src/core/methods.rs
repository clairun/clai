//! The core's methods, by the name a client calls them.

use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Serialize;
use serde_json::Value;

use crate::assistant::host::EngineHost;
use crate::commands::{
    agent_craft, fleet, network_access, path_grants, permissions, workspace_connections,
};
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
        "list_pending_permission_requests" => answer(method, params, |params| {
            permissions::list_pending(core, params)
        }),
        "list_pending_permission_counts" => answer(method, params, |_: IgnoredAny| {
            permissions::pending_counts(core)
        }),
        "submit_permission_decision" => answer(method, params, |params| {
            permissions::submit_decision(core, params)
        }),
        "list_pending_path_grant_requests" => answer(method, params, |params| {
            path_grants::list_pending(core, params)
        }),
        "list_pending_path_grant_counts" => answer(method, params, |_: IgnoredAny| {
            path_grants::pending_counts(core)
        }),
        "submit_path_grant_decision" => answer(method, params, |params| {
            path_grants::submit_decision(core, params)
        }),
        "list_pending_network_access_requests" => answer(method, params, |params| {
            network_access::list_pending(core, params)
        }),
        "list_pending_network_access_counts" => answer(method, params, |_: IgnoredAny| {
            network_access::pending_counts(core)
        }),
        "submit_network_access_decision" => answer(method, params, |params| {
            network_access::submit_decision(core, params)
        }),
        "fleet_snapshot" => answer(method, params, |params| {
            fleet::startup_snapshot(core, params)
        }),
        "agent_craft_list" => answer(method, params, |params| async move {
            agent_craft::list(core, params)
        }),
        "agent_craft_read" => answer(method, params, |params| async move {
            agent_craft::read(core, params)
        }),
        "agent_craft_write" => answer(method, params, |params| async move {
            agent_craft::write(core, params)
        }),
        "agent_craft_delete" => answer(method, params, |params| async move {
            agent_craft::delete(core, params)
        }),
        "workspace_set_connected" => answer(method, params, |params| async move {
            workspace_connections::set_connected(core, params)
        }),
        "workspace_set_refuses_work" => answer(method, params, |params| async move {
            workspace_connections::set_refuses_work(core, params)
        }),
        _ => return None,
    })
}

/// Runs a method on its parameters, which are taken by name only: `params` has
/// to be an object, because serde would also fill a struct from an array.
fn answer<P, T, F>(method: &str, params: &Value, run: impl FnOnce(P) -> F) -> Reply
where
    P: DeserializeOwned,
    T: Serialize,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let parsed = if params.is_object() {
        P::deserialize(params).map_err(|error| error.to_string())
    } else {
        Err("expected an object".to_string())
    };
    let result = parsed
        .map(run)
        .map_err(|error| format!("Invalid parameters for `{method}`: {error}"));
    Box::pin(async move {
        let result = match result {
            Ok(result) => result.await,
            Err(error) => Err(error),
        };
        result
            .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()))
            .map_err(Value::String)
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The core's answer to a method it has.
    pub(crate) async fn call(core: &Core, method: &str, params: Value) -> Result<Value, Value> {
        super::call(core, method, &params)
            .expect("a core method")
            .await
    }
}
