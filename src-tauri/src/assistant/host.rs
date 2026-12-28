//! What the engine needs from the program it runs in: somewhere to publish
//! events, and a way to reach the user. The desktop implements it on the
//! Tauri handle ([`crate::desktop_host`]).

use crate::assistant::approvals::network_access::NetworkAccessRequest;
use crate::assistant::approvals::path_grants::PathGrantRequest;
use crate::assistant::approvals::permissions::PermissionRequest;
use crate::assistant::events::AssistantEventEnvelope;
use crate::assistant::tools::ask_user::PendingAsk;

pub trait EngineHost: Send + Sync {
    fn publish(&self, event: EngineEvent<'_>) -> Result<(), String>;

    /// Whether a user can answer `request`. Called before the request is
    /// registered as waiting, because nothing times a waiting request out.
    /// A host can refuse a request but not approve it: approvals come only
    /// from the user or from the agent's saved settings.
    fn route_request(&self, request: UserRequest<'_>) -> RequestRoute;

    /// Whether runs here may exchange work with connected workspaces: the
    /// program must stay open for the work and its answer.
    fn serves_connected_workspaces(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestRoute {
    /// Register the request, publish it and wait for the answer.
    AskUser,
    /// Nobody can answer. The reason is the tool error the agent reads.
    Refuse(String),
}

/// A request that needs a human.
#[derive(Debug, Clone, Copy)]
pub enum UserRequest<'a> {
    Approval(ApprovalRequest<'a>),
    Question(
        #[cfg_attr(
            not(test),
            expect(dead_code, reason = "no host reads the question yet")
        )]
        &'a PendingAsk,
    ),
}

#[derive(Debug, Clone, Copy)]
pub enum ApprovalRequest<'a> {
    Permission(&'a PermissionRequest),
    PathGrant(&'a PathGrantRequest),
    NetworkAccess(&'a NetworkAccessRequest),
}

impl ApprovalRequest<'_> {
    pub fn kind(&self) -> ApprovalKind {
        match self {
            Self::Permission(_) => ApprovalKind::Permission,
            Self::PathGrant(_) => ApprovalKind::PathGrant,
            Self::NetworkAccess(_) => ApprovalKind::NetworkAccess,
        }
    }

    pub fn workspace_id(&self) -> Option<&str> {
        match self {
            Self::Permission(request) => request.workspace_id.as_deref(),
            Self::PathGrant(request) => request.workspace_id.as_deref(),
            Self::NetworkAccess(request) => request.workspace_id.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKind {
    Permission,
    PathGrant,
    NetworkAccess,
}

/// In the approval events, `pending` is how many requests of that kind now
/// wait in the workspace.
#[derive(Debug)]
pub enum EngineEvent<'a> {
    /// Everything that happens in a conversation, `ask_user` questions
    /// included.
    Conversation(&'a AssistantEventEnvelope),
    /// The request is registered and waits for an answer.
    ApprovalRequested {
        request: ApprovalRequest<'a>,
        pending: u32,
    },
    /// The request left the queue, answered or not.
    ApprovalResolved {
        kind: ApprovalKind,
        request_id: &'a str,
        workspace_id: Option<&'a str>,
        pending: u32,
    },
}
