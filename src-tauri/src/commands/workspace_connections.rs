//! Core methods for the settings UI to connect workspaces, whose agents may
//! then give work to each other's main agent.

use serde::Deserialize;

use crate::core::methods::Core;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetConnected {
    workspace_id: String,
    other_workspace_id: String,
    connected: bool,
}

/// Connects or disconnects two workspaces, in both lists. If the second
/// write fails they are not connected, because each has to list the other.
pub fn set_connected(core: Core, params: SetConnected) -> Result<(), String> {
    let (one, other) = (&params.workspace_id, &params.other_workspace_id);
    if one == other {
        return Err("A workspace cannot be connected to itself.".to_string());
    }
    for id in [one, other] {
        if core.state.workspace_root(id).is_none() {
            return Err(format!("Workspace not found: {id}"));
        }
    }
    for (own, listed) in [(one, other), (other, one)] {
        core.state.update_workspace_config(own, |config| {
            config.connected_workspace_ids.retain(|id| id != listed);
            if params.connected {
                config.connected_workspace_ids.push(listed.clone());
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRefusesWork {
    workspace_id: String,
    refuses: bool,
}

/// Pauses or resumes work from connected workspaces. Work already accepted
/// goes on.
pub fn set_refuses_work(core: Core, params: SetRefusesWork) -> Result<(), String> {
    core.state
        .update_workspace_config(&params.workspace_id, |config| {
            config.refuses_workspace_work = params.refuses;
            Ok(())
        })?;
    Ok(())
}
