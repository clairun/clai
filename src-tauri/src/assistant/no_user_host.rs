//! The host of a run nobody attends: every request that needs a person is
//! refused at once and events go nowhere.
#![cfg_attr(
    not(any(test, target_os = "linux")),
    expect(dead_code, reason = "only `clai exec` runs unattended, on Linux")
)]

use crate::assistant::host::{ApprovalRequest, EngineEvent, EngineHost, RequestRoute, UserRequest};

/// Refuses every request with the text the agent reads as the tool error.
/// It holds nothing, so it cannot reach the registries of waiting requests:
/// no approval or answer ever comes from it.
pub struct NoUserHost;

const NO_USER: &str = "No user is present in this run, so this request was refused without asking.";

/// The tool error for `request`. Agents are measured on how they recover
/// from these words, so changing them changes results.
fn refusal(request: UserRequest<'_>) -> String {
    let advice = match request {
        UserRequest::Approval(ApprovalRequest::Permission(_)) => {
            "The command was not run. Continue without it, or end your turn and say what is blocked."
        }
        UserRequest::Approval(ApprovalRequest::PathGrant(_)) => {
            "Access to this path was not granted. Work inside the paths you already have, \
             or end your turn and say what is blocked."
        }
        UserRequest::Approval(ApprovalRequest::NetworkAccess(_)) => {
            "Access to this host was not granted. Use the hosts you can already reach, \
             or end your turn and say what is blocked."
        }
        UserRequest::Question(_) => {
            "Nobody can answer. Decide with what you know and state the assumption in your \
             final message, or end your turn and say what is blocked."
        }
    };
    format!("{NO_USER} {advice}")
}

impl EngineHost for NoUserHost {
    fn publish(&self, _event: EngineEvent<'_>) -> Result<(), String> {
        Ok(())
    }

    fn route_request(&self, request: UserRequest<'_>) -> RequestRoute {
        RequestRoute::Refuse(refusal(request))
    }

    /// `clai exec` waits for its own workspace only, then exits.
    fn serves_connected_workspaces(&self) -> bool {
        false
    }
}
