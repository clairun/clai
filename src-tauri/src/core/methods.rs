//! The core's methods, by the name a client calls them.

use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::assistant::host::EngineHost;
use crate::assistant::{providers, runtime, sandbox};
use crate::commands::{
    agent_craft, app_info, assistant, credential_storage, fleet, global_agents, mcp_servers,
    network_access, path_grants, permissions, provider_connections, skills, workspace,
    workspace_agents, workspace_connections,
};
use crate::config::workspace_config;
use crate::mcp::oauth;
use crate::AppState;

/// What a method works with. Clones share the same resources.
#[derive(Clone)]
pub struct Core {
    pub state: AppState,
    pub host: Arc<dyn EngineHost>,
}

/// The parameters of a method that takes them all in one `request`.
#[derive(Deserialize)]
struct Request<T> {
    request: T,
}

/// A method's result as JSON text, or its error. The result is never a `Value`,
/// which would sort its fields and print an `f32` with extra digits.
pub type Reply = BoxFuture<'static, Result<String, Value>>;

/// Calls `method`, or returns `None` when the core has no method of that
/// name. Nothing runs until the reply is awaited.
#[expect(
    clippy::too_many_lines,
    reason = "a flat table, one arm per method: splitting it would hide a name, not simplify it"
)]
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
        "provider_connection_list_available" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(providers::supported_providers())
        }),
        "provider_catalog_list" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(providers::catalog::catalog_entries())
        }),
        "provider_catalog_probe_models" => answer(method, params, |Request { request }| {
            provider_connections::probe_catalog_models(core, request)
        }),
        "provider_connection_create" => answer(method, params, |Request { request }| async move {
            provider_connections::create(core, request)
        }),
        "provider_connection_update" => answer(method, params, |Request { request }| async move {
            provider_connections::update_connection(&core.state.config_manager, request)
        }),
        "provider_connection_delete" => answer(method, params, |params| async move {
            provider_connections::delete(core, params)
        }),
        "provider_connection_list" => answer(method, params, |_: IgnoredAny| async move {
            provider_connections::list(core)
        }),
        "provider_connection_secret_hint" => answer(method, params, |params| async move {
            provider_connections::key_hint(core, params)
        }),
        "provider_descriptor_models" => answer(method, params, |params| async move {
            provider_connections::descriptor_models(params)
        }),
        "provider_connection_test" => answer(method, params, |params| {
            provider_connections::test(core, params)
        }),
        "credential_storage_status" => answer(method, params, |_: IgnoredAny| {
            credential_storage::storage_status(core)
        }),
        "credential_storage_set_mode" => answer(method, params, |params| {
            credential_storage::set_mode(core, params)
        }),
        "credential_storage_move" => answer(method, params, |_: IgnoredAny| {
            credential_storage::move_credentials(core)
        }),
        "agent_definitions_list" => answer(method, params, |_: IgnoredAny| async move {
            global_agents::list_definitions(core)
        }),
        "agent_definition_save" => answer(method, params, |Request { request }| async move {
            global_agents::save_definition(core, request)
        }),
        "workspace_assign_agent" => answer(method, params, |params| async move {
            global_agents::assign_agent(core, params)
        }),
        "workspace_configure_assignment" => answer(method, params, |params| async move {
            global_agents::configure_assignment(core, params)
        }),
        "workspace_team_policy" => answer(method, params, |params| async move {
            global_agents::team_policy(core, params)
        }),
        "workspace_save_team_policy" => answer(method, params, |params| async move {
            global_agents::save_team_policy(core, params)
        }),
        "workspace_agent_default_execution" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(workspace_config::default_agent_execution())
        }),
        "workspace_get_agent" => answer(method, params, |params| async move {
            workspace_agents::get(core, params)
        }),
        "workspace_create_agent" => answer(method, params, |Request { request }| async move {
            workspace_agents::create_main_agent(&core.state, request)
        }),
        "workspace_update_agent" => answer(method, params, |Request { request }| async move {
            workspace_agents::update_main_agent(&core.state, request)
        }),
        "workspace_delete_agent" => answer(method, params, |params| async move {
            workspace_agents::delete(core, params)
        }),
        "workspace_set_agent_enabled" => answer(method, params, |Request { request }| async move {
            workspace_agents::set_enabled(core, request)
        }),
        "workspace_set_connected" => answer(method, params, |params| async move {
            workspace_connections::set_connected(core, params)
        }),
        "workspace_set_refuses_work" => answer(method, params, |params| async move {
            workspace_connections::set_refuses_work(core, params)
        }),
        "workspace_set_service_description" => answer(method, params, |params| async move {
            workspace_connections::set_service_description(core, params)
        }),
        "assistant_get_session" => answer(method, params, |params| {
            assistant::get_session(core, params)
        }),
        "assistant_delete_session" => answer(method, params, |params| {
            assistant::delete_session(core, params)
        }),
        "assistant_count_session_messages" => answer(method, params, |params| {
            assistant::count_session_messages(core, params)
        }),
        "assistant_load_session_messages_page" => answer(method, params, |Request { request }| {
            assistant::load_session_messages_page(core, request)
        }),
        "assistant_get_message" => answer(method, params, |params| {
            assistant::get_message(core, params)
        }),
        "assistant_list_runs" => {
            answer(method, params, |params| assistant::list_runs(core, params))
        }
        "assistant_get_tool_call_input" => answer(method, params, |params| {
            assistant::tool_call_input(core, params)
        }),
        "assistant_get_tool_call_result" => answer(method, params, |params| {
            assistant::tool_call_result(core, params)
        }),
        "assistant_connection_supports_images" => answer(method, params, |params| async move {
            assistant::connection_supports_images(core, params)
        }),
        "assistant_send_message" => answer(method, params, |params| {
            assistant::send_message(core, params)
        }),
        "assistant_cancel_run" => {
            answer(method, params, |params| assistant::cancel_run(core, params))
        }
        "assistant_delete_queued_message" => answer(method, params, |params| {
            assistant::delete_queued_message(core, params)
        }),
        "assistant_edit_queued_message" => answer(method, params, |params| {
            assistant::edit_queued_message(core, params)
        }),
        "assistant_compact_session" => answer(method, params, |params| {
            assistant::compact_session(core, params)
        }),
        "assistant_compaction_pause" => answer(method, params, |params| {
            assistant::compaction_pause(core, params)
        }),
        "assistant_submit_user_input" => answer(method, params, |Request { request }| async move {
            assistant::submit_user_input(request)
        }),
        "assistant_list_pending_asks" => answer(method, params, |params| async move {
            Ok::<_, String>(assistant::list_pending_asks(params))
        }),
        "workspace_get_details" => {
            answer(method, params, |params| workspace::details(core, params))
        }
        "workspace_get_or_create_session" => answer(method, params, |params| {
            workspace::get_or_create_session(core, params)
        }),
        "workspace_list_dir" => answer(method, params, |Request { request }| async move {
            workspace::list_dir(core, request)
        }),
        "workspace_search_artifacts" => answer(method, params, |Request { request }| async move {
            workspace::search_artifacts(core, request)
        }),
        "workspace_read_file" => answer(method, params, |Request { request }| async move {
            workspace::read_file(core, request)
        }),
        "workspace_read_file_base64" => answer(method, params, |Request { request }| async move {
            workspace::read_file_base64(core, request)
        }),
        "workspace_download_file" => answer(method, params, |Request { request }| async move {
            workspace::download_file(core, request)
        }),
        "workspace_delete_path" => answer(method, params, |Request { request }| async move {
            workspace::delete_path(core, request)
        }),
        "workspace_copy_path" => answer(method, params, |Request { request }| {
            workspace::copy_path(core, request)
        }),
        "workspace_move_path" => answer(method, params, |Request { request }| {
            workspace::move_path(core, request)
        }),
        "workspace_store_image" => answer(method, params, |Request { request }| async move {
            workspace::store_image(core, request)
        }),
        "workspace_list_agents" => answer(method, params, |params| async move {
            workspace::list_agents(core, params)
        }),
        "workspace_task_by_id" => answer(method, params, |Request { request }| {
            workspace::task_by_id(core, request)
        }),
        "workspace_tasks_before" => answer(method, params, |Request { request }| {
            workspace::tasks_before(core, request)
        }),
        "workspace_stop_task" => answer(method, params, |Request { request }| {
            workspace::stop_task(core, request)
        }),
        "workspace_send_task_message" => answer(method, params, |Request { request }| {
            workspace::send_task_message(core, request)
        }),
        "workspace_preview_schedule" => answer(method, params, |params| async move {
            workspace::preview_schedule(params)
        }),
        "workspace_create" => answer(
            method,
            params,
            |params: workspace::CreateWorkspace| async move {
                workspace::create_workspace(params.title, &core.state).await
            },
        ),
        "workspace_fork" => answer(method, params, |Request { request }| async move {
            workspace::fork_workspace(request, &core.state).await
        }),
        "workspace_list" => answer(method, params, |_: IgnoredAny| async move {
            workspace::list_workspaces(&core.state).await
        }),
        "workspace_set_provider" => answer(method, params, |params| async move {
            workspace::set_provider(core, params)
        }),
        "workspace_update_session_mcp" => {
            answer(method, params, |Request { request }| async move {
                workspace::update_session_mcp(core, request)
            })
        }
        "workspace_run_now" => answer(method, params, |params| workspace::run_now(core, params)),
        "workspace_set_schedule" => answer(method, params, |params| {
            workspace::set_schedule(core, params)
        }),
        "workspace_set_schedule_paused" => answer(method, params, |params| {
            workspace::set_schedule_paused(core, params)
        }),
        "workspace_mark_opened" => answer(method, params, |params| async move {
            workspace::mark_opened(core, params)
        }),
        "workspace_is_unread" => answer(method, params, |params| async move {
            workspace::is_unread(core, params)
        }),
        "workspace_set_starred" => answer(method, params, |params| async move {
            workspace::set_starred(core, params)
        }),
        "skill_source_add" => answer(method, params, |Request { request }| {
            skills::add_source(core, request)
        }),
        "skill_source_refresh" => answer(method, params, |params| {
            skills::refresh_source(core, params)
        }),
        "skill_source_delete" => answer(method, params, |params| async move {
            skills::delete_source(core, params)
        }),
        "get_mcp_server_catalog" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(oauth::catalog_entries())
        }),
        "get_mcp_server_icon" => answer(method, params, |params| {
            mcp_servers::server_icon(core, params)
        }),
        "create_mcp_server" => answer(method, params, |Request { request }| {
            mcp_servers::create(core, request)
        }),
        "update_mcp_server" => answer(method, params, |Request { request }| {
            mcp_servers::update(core, request)
        }),
        "delete_mcp_server" => answer(method, params, |params| mcp_servers::delete(core, params)),
        "start_mcp_oauth_login" => answer(method, params, |Request { request }| {
            mcp_servers::start_oauth_login(core, request)
        }),
        "finish_mcp_oauth_login" => answer(method, params, |params| {
            mcp_servers::finish_oauth_login(core, params)
        }),
        "cancel_mcp_oauth_login" => answer(method, params, |params| {
            mcp_servers::cancel_oauth_login(core, params)
        }),
        "disconnect_mcp_oauth" => answer(method, params, |params| {
            mcp_servers::disconnect_oauth(core, params)
        }),
        "app_version_detail" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(app_info::version_detail())
        }),
        "get_sandbox_status" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(sandbox::status())
        }),
        "app_live_run_count" => answer(method, params, |_: IgnoredAny| async {
            Ok::<_, String>(runtime::live_run_count())
        }),
        _ => return None,
    })
}

/// Runs a method on its parameters, which are taken by name only: `params` has
/// to be an object, because serde would also fill a struct from an array.
fn answer<P, T, E, F>(method: &str, params: &Value, run: impl FnOnce(P) -> F) -> Reply
where
    P: DeserializeOwned,
    T: Serialize,
    E: Serialize,
    F: Future<Output = Result<T, E>> + Send + 'static,
{
    let parsed = if params.is_object() {
        P::deserialize(params).map_err(|error| error.to_string())
    } else {
        Err("expected an object".to_string())
    };
    let result = parsed
        .map(run)
        .map_err(|error| json!(format!("Invalid parameters for `{method}`: {error}")));
    Box::pin(async move {
        match result?.await {
            Ok(value) => serde_json::to_string(&value).map_err(|error| json!(error.to_string())),
            Err(error) => {
                Err(serde_json::to_value(error).unwrap_or_else(|error| json!(error.to_string())))
            }
        }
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
            .map(|text| serde_json::from_str(&text).expect("JSON"))
    }
}
