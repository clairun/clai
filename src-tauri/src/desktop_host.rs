//! The desktop as the engine's host: events go to the webviews, and every
//! request that needs a human goes to the user.

use tauri::{AppHandle, Emitter};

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
                self.emit(ASSISTANT_EVENT_NAME, envelope)
            }
            EngineEvent::ApprovalRequested { request, pending } => {
                let shown = match request {
                    ApprovalRequest::Permission(request) => {
                        self.emit(PERMISSION_REQUEST_EVENT, request)
                    }
                    ApprovalRequest::PathGrant(request) => {
                        self.emit(PATH_GRANT_REQUEST_EVENT, request)
                    }
                    ApprovalRequest::NetworkAccess(request) => {
                        self.emit(NETWORK_ACCESS_REQUEST_EVENT, request)
                    }
                };
                shown.and(emit_attention(
                    self,
                    request.kind(),
                    request.workspace_id(),
                    pending,
                ))
            }
            EngineEvent::ApprovalResolved {
                kind,
                request_id,
                workspace_id,
                pending,
            } => {
                let name = match kind {
                    ApprovalKind::Permission => PERMISSION_RESOLVED_EVENT,
                    ApprovalKind::PathGrant => PATH_GRANT_RESOLVED_EVENT,
                    ApprovalKind::NetworkAccess => NETWORK_ACCESS_RESOLVED_EVENT,
                };
                self.emit(name, serde_json::json!({ "requestId": request_id }))
                    .and(emit_attention(self, kind, workspace_id, pending))
            }
        }
        .map_err(|e| format!("Failed to emit event: {e}"))
    }

    fn route_request(&self, _request: UserRequest<'_>) -> RequestRoute {
        RequestRoute::AskUser
    }
}

/// Updates the workspace's pending count: its OS notification and the badge
/// on its Fleet card.
fn emit_attention(
    app: &AppHandle,
    kind: ApprovalKind,
    workspace_id: Option<&str>,
    pending_count: u32,
) -> tauri::Result<()> {
    if let Some(id) = workspace_id {
        AttentionNotifications::schedule_refresh(app, id);
    }
    let workspace_id = workspace_id.map(str::to_string);
    let name = match kind {
        ApprovalKind::Permission => PERMISSION_ATTENTION_EVENT,
        ApprovalKind::NetworkAccess => NETWORK_ACCESS_ATTENTION_EVENT,
        ApprovalKind::PathGrant => {
            return app.emit(
                PATH_GRANT_ATTENTION_EVENT,
                PathGrantAttentionUpdate {
                    workspace_id,
                    pending_count,
                },
            )
        }
    };
    app.emit(
        name,
        AttentionUpdate {
            workspace_id,
            pending_count,
        },
    )
}
