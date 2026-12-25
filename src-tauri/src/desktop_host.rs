//! The desktop as the engine's host: events go to the webviews, and every
//! request that needs a human goes to the user.

use serde::Serialize;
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
struct EventNames {
    requested: &'static str,
    resolved: &'static str,
    attention: &'static str,
}

fn event_names(kind: ApprovalKind) -> EventNames {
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
