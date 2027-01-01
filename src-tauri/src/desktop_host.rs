//! The desktop as the engine's host: events go to the webviews, and every
//! request that needs a human goes to the user. The webviews' commands go to
//! the core first.

use serde::Serialize;
use tauri::ipc::{Invoke, InvokeBody, InvokeError, InvokeResponseBody};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::assistant::approvals::network_access::{
    NETWORK_ACCESS_ATTENTION_EVENT, NETWORK_ACCESS_REQUEST_EVENT, NETWORK_ACCESS_RESOLVED_EVENT,
};
use crate::assistant::approvals::path_grants::{
    PathGrantAttentionUpdate, PATH_GRANT_ATTENTION_EVENT, PATH_GRANT_REQUEST_EVENT,
    PATH_GRANT_RESOLVED_EVENT,
};
use crate::assistant::approvals::permissions::{
    AttentionUpdate, PERMISSION_ATTENTION_EVENT, PERMISSION_REQUEST_EVENT,
    PERMISSION_RESOLVED_EVENT,
};
use crate::assistant::events::{AssistantUiEvent, ASSISTANT_EVENT_NAME};
use crate::assistant::host::{
    ApprovalKind, ApprovalRequest, EngineEvent, EngineHost, RequestRoute, UserRequest,
};
use crate::attention_notifications::AttentionNotifications;
use crate::core::methods::{self, Core};

/// Handles a command with the core's method of that name, or with
/// `window_commands` when the core has none.
pub fn core_first<R: Runtime>(
    window_commands: impl Fn(Invoke<R>) -> bool + Send + Sync + 'static,
) -> impl Fn(Invoke<R>) -> bool + Send + Sync + 'static {
    move |invoke| {
        let message = &invoke.message;
        let reply = match message.payload() {
            InvokeBody::Json(params) => {
                let core = message.webview_ref().state::<Core>();
                methods::call(&core, message.command(), params)
            }
            InvokeBody::Raw(_) => None,
        };
        let Some(reply) = reply else {
            return window_commands(invoke);
        };
        invoke.resolver.respond_async(async move {
            reply
                .await
                .map(InvokeResponseBody::Json)
                .map_err(InvokeError)
        });
        true
    }
}

impl EngineHost for AppHandle {
    fn publish(&self, event: EngineEvent<'_>) -> Result<(), String> {
        match event {
            EngineEvent::Conversation(envelope) => {
                if matches!(
                    envelope.event,
                    AssistantUiEvent::AskUserRequested { .. }
                        | AssistantUiEvent::AskUserResolved { .. }
                ) {
                    AttentionNotifications::schedule_refresh(self, &envelope.workspace_id);
                }
                emit(self, ASSISTANT_EVENT_NAME, envelope)
            }
            EngineEvent::ApprovalRequested { request, pending } => {
                let kind = request.kind();
                let name = event_names(kind).requested;
                let shown = match request {
                    ApprovalRequest::Permission(request) => emit(self, name, request),
                    ApprovalRequest::PathGrant(request) => emit(self, name, request),
                    ApprovalRequest::NetworkAccess(request) => emit(self, name, request),
                };
                shown.and(emit_attention(self, kind, request.workspace_id(), pending))
            }
            EngineEvent::ApprovalResolved {
                kind,
                request_id,
                workspace_id,
                pending,
            } => emit(
                self,
                event_names(kind).resolved,
                serde_json::json!({ "requestId": request_id }),
            )
            .and(emit_attention(self, kind, workspace_id, pending)),
        }
    }

    fn route_request(&self, _request: UserRequest<'_>) -> RequestRoute {
        RequestRoute::AskUser
    }
}

/// The names the frontend listens to for one kind of approval.
pub(crate) struct EventNames {
    pub(crate) requested: &'static str,
    pub(crate) resolved: &'static str,
    pub(crate) attention: &'static str,
}

pub(crate) fn event_names(kind: ApprovalKind) -> EventNames {
    match kind {
        ApprovalKind::Permission => EventNames {
            requested: PERMISSION_REQUEST_EVENT,
            resolved: PERMISSION_RESOLVED_EVENT,
            attention: PERMISSION_ATTENTION_EVENT,
        },
        ApprovalKind::PathGrant => EventNames {
            requested: PATH_GRANT_REQUEST_EVENT,
            resolved: PATH_GRANT_RESOLVED_EVENT,
            attention: PATH_GRANT_ATTENTION_EVENT,
        },
        ApprovalKind::NetworkAccess => EventNames {
            requested: NETWORK_ACCESS_REQUEST_EVENT,
            resolved: NETWORK_ACCESS_RESOLVED_EVENT,
            attention: NETWORK_ACCESS_ATTENTION_EVENT,
        },
    }
}

/// Emits to every webview. The error names the event, for the log.
fn emit(app: &AppHandle, name: &str, payload: impl Serialize + Clone) -> Result<(), String> {
    app.emit(name, payload)
        .map_err(|e| format!("Failed to emit {name}: {e}"))
}

/// Updates the workspace's pending count: its OS notification and the badge
/// on its Fleet card.
fn emit_attention(
    app: &AppHandle,
    kind: ApprovalKind,
    workspace_id: Option<&str>,
    pending_count: u32,
) -> Result<(), String> {
    if let Some(id) = workspace_id {
        AttentionNotifications::schedule_refresh(app, id);
    }
    let name = event_names(kind).attention;
    let workspace_id = workspace_id.map(str::to_string);
    match kind {
        ApprovalKind::PathGrant => emit(
            app,
            name,
            PathGrantAttentionUpdate {
                workspace_id,
                pending_count,
            },
        ),
        ApprovalKind::Permission | ApprovalKind::NetworkAccess => emit(
            app,
            name,
            AttentionUpdate {
                workspace_id,
                pending_count,
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_approval_has_the_events_the_frontend_listens_to() {
        for (kind, prefix) in [
            (ApprovalKind::Permission, "permissions"),
            (ApprovalKind::PathGrant, "path-grants"),
            (ApprovalKind::NetworkAccess, "network-access"),
        ] {
            let names = event_names(kind);
            assert_eq!(names.requested, format!("{prefix}://request"));
            assert_eq!(names.resolved, format!("{prefix}://resolved"));
            assert_eq!(names.attention, format!("{prefix}://attention"));
        }
    }
}

// Linux only: the routing is the same on every system, and the mock app has
// been run on Linux alone. On Windows, tauri-apps/tauri#13419 reports that such
// a test binary does not start; not reproduced here.
#[cfg(all(test, target_os = "linux"))]
mod core_first_tests {
    use serde_json::{json, Value};
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
    use tauri::webview::InvokeRequest;

    use super::*;
    use crate::assistant::host_tests::TestHost;
    use crate::commands::global_agents::WorkspaceTeamPolicy;
    use crate::commands::path_grants::approval_destination_tests::{Fixture, WORKSPACE_ID};

    #[tauri::command]
    fn window_command(some_text: String) -> String {
        format!("window: {some_text}")
    }

    #[test]
    fn a_command_goes_to_the_core_or_else_to_the_window() {
        let fixture = Fixture::new();
        let app = mock_builder()
            .manage(Core {
                state: fixture.state.clone(),
                host: TestHost::without_user(),
            })
            .invoke_handler(core_first(tauri::generate_handler![window_command]))
            .build(mock_context(noop_assets()))
            .unwrap();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        // What the webview receives: the result's JSON text, or the error.
        let invoke = |command: &str, args: Value| {
            let request = InvokeRequest {
                cmd: command.to_string(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "tauri://localhost".parse().unwrap(),
                body: args.into(),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            };
            get_ipc_response(&webview, request).map(|body| match body {
                InvokeResponseBody::Json(text) => text,
                InvokeResponseBody::Raw(_) => panic!("{command} answered with bytes"),
            })
        };

        assert_eq!(
            invoke("list_pending_permission_counts", json!({})),
            Ok("{}".to_string())
        );
        assert_eq!(
            invoke(
                "workspace_save_team_policy",
                json!({
                    "workspaceId": WORKSPACE_ID,
                    "context": "House rules",
                    "filesystemGrants": [{ "path": "/srv/data", "access": "read_only" }],
                    "expectedContext": "",
                    "expectedFilesystemGrants": [],
                })
            ),
            Ok("null".to_string())
        );
        // The text Tauri makes of a command's result: fields in the order the
        // type declares them, which settings pages compare.
        let config = fixture.config();
        let policy = WorkspaceTeamPolicy {
            context: config.context,
            filesystem_grants: config.filesystem_grants,
            assignments: config.assignments,
        };
        assert_eq!(
            invoke(
                "workspace_team_policy",
                json!({ "workspaceId": WORKSPACE_ID })
            ),
            Ok(serde_json::to_string(&policy).unwrap())
        );
        assert_eq!(
            invoke(
                "submit_permission_decision",
                json!({ "requestId": "gone", "decision": { "kind": "allowOnce" } })
            ),
            Err(json!(
                "No pending approval with request_id `gone` (already resolved or cleared)"
            ))
        );
        assert_eq!(
            invoke("window_command", json!({ "someText": "hi" })),
            Ok(r#""window: hi""#.to_string())
        );
        assert_eq!(
            invoke("no_such_command", json!({})),
            Err(json!("Command no_such_command not found"))
        );
    }
}
