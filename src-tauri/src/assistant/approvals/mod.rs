//! Requests a run makes that wait for the user: what is asked, how it can be
//! answered, and the in-memory registries of requests still waiting.
//!
//! `ask_user` questions keep their own registry in
//! [`tools::ask_user`](super::tools::ask_user).

pub mod network_access;
pub mod path_grants;
pub mod permissions;

use crate::assistant::host::{ApprovalKind, ApprovalRequest, EngineEvent, EngineHost};

/// Shows `request`, which is registered and waiting. `pending` is the
/// workspace's new count of waiting requests of its kind.
pub fn publish_requested(host: &dyn EngineHost, request: ApprovalRequest<'_>, pending: u32) {
    publish(host, EngineEvent::ApprovalRequested { request, pending });
}

/// Tells every view showing the request to drop it.
pub fn publish_resolved(
    host: &dyn EngineHost,
    kind: ApprovalKind,
    request_id: &str,
    workspace_id: Option<&str>,
    pending: u32,
) {
    publish(
        host,
        EngineEvent::ApprovalResolved {
            kind,
            request_id,
            workspace_id,
            pending,
        },
    );
}

/// The registry is what decides; a view that missed the event can list it.
fn publish(host: &dyn EngineHost, event: EngineEvent<'_>) {
    if let Err(error) = host.publish(event) {
        tracing::warn!(%error, "Failed to publish an approval event");
    }
}
