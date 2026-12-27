//! Core methods behind the ask-first approval card. The flow and the registry
//! are in [`crate::assistant::approvals::permissions`].

use std::collections::HashMap;

use serde::Deserialize;

use crate::assistant::approvals::permissions::{
    AskFirstDecision, PendingApprovalOutcome, PermissionRequest,
};
use crate::assistant::approvals::{publish_requested, publish_resolved};
use crate::assistant::host::{ApprovalKind, ApprovalRequest};
use crate::config::workspace_config;
use crate::core::methods::Core;
use crate::AppState;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPending {
    workspace_id: String,
}

/// Returns the list of pending permission requests for
/// a workspace. The inline approval card calls this on mount so it can
/// surface requests that were registered before it subscribed to the
/// event stream (e.g., the user navigated to the workspace after the
/// request fired).
pub async fn list_pending(
    core: Core,
    params: ListPending,
) -> Result<Vec<PermissionRequest>, String> {
    Ok(core
        .state
        .pending_approvals
        .list_for_workspace(&params.workspace_id)
        .await)
}

/// Returns the current pending-approval count per
/// workspace. Fleet and any global attention listener call this on mount
/// so badges reflect requests that fired before the subscription was
/// established (e.g., the user was on another page when the agent
/// requested approval).
pub async fn pending_counts(core: Core) -> Result<HashMap<String, u32>, String> {
    Ok(core.state.pending_approvals.counts_snapshot().await)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitDecision {
    request_id: String,
    decision: AskFirstDecision,
}

/// Called by the approval card when the user decides.
/// "Always allow" removes the matched rules from the agent's ask-first list
/// *before* the decision is delivered to the awaiting bash tool, so the
/// removal survives a crash between click and command execution.
pub async fn submit_decision(core: Core, params: SubmitDecision) -> Result<(), String> {
    let SubmitDecision {
        request_id,
        mut decision,
    } = params;
    let host = core.host.as_ref();
    normalize_denial_reason(&mut decision)?;
    resolve_pending_approval(
        &core.state,
        &request_id,
        decision,
        |workspace_id, remaining| {
            publish_resolved(
                host,
                ApprovalKind::Permission,
                &request_id,
                workspace_id.as_deref(),
                remaining,
            );
        },
        |request, pending| {
            publish_requested(host, ApprovalRequest::Permission(request), pending);
        },
    )
    .await
}

/// Delivers `decision` to the tool waiting on request `request_id`, saving
/// an "Always allow" first. `left_queue` gets the request's workspace and
/// that workspace's pending count once the request has left the queue.
///
/// When the save fails, the request goes back on the queue and the error
/// is returned: its card stays open with the error, the command keeps
/// waiting, and the user can answer again. `back_on_queue` then gets the
/// request and its workspace's pending count, so a view that listed the
/// queue during the save can show the request again.
async fn resolve_pending_approval(
    state: &AppState,
    request_id: &str,
    decision: AskFirstDecision,
    left_queue: impl FnOnce(Option<String>, u32),
    back_on_queue: impl FnOnce(&PermissionRequest, u32),
) -> Result<(), String> {
    let Some((entry, remaining)) = state.pending_approvals.take(request_id).await else {
        return Err(format!(
            "No pending approval with request_id `{}` (already resolved or cleared)",
            request_id
        ));
    };
    // Missing identity leaves "Always allow" scoped to this run only.
    if let (AskFirstDecision::AlwaysAllow, Some(workspace_id), Some(agent_id)) = (
        &decision,
        entry.workspace_id.as_deref(),
        entry.request.agent_id.as_deref(),
    ) {
        if let Err(error) =
            persist_always_allow(state, workspace_id, agent_id, &entry.request.rules())
        {
            tracing::warn!(
                "Could not save Always allow for `{}`: {error}",
                entry.request.command
            );
            let request = entry.request.clone();
            match state.pending_approvals.restore(entry).await {
                Some(pending) => back_on_queue(&request, pending),
                None => left_queue(request.workspace_id, remaining),
            }
            return Err(format!("Could not save Always allow: {error}"));
        }
    }
    left_queue(entry.workspace_id.clone(), remaining);
    let _ = entry
        .sender
        .send(PendingApprovalOutcome::Decision(decision));
    Ok(())
}

fn normalize_denial_reason(decision: &mut AskFirstDecision) -> Result<(), String> {
    let AskFirstDecision::Deny {
        reason: Some(value),
    } = decision
    else {
        return Ok(());
    };
    let reason = normalize_reason(value)?;
    *decision = AskFirstDecision::Deny { reason };
    Ok(())
}

/// A denial reason as the agent receives it: trimmed, none when empty, at
/// most 500 characters.
pub(crate) fn normalize_reason(value: &str) -> Result<Option<String>, String> {
    let trimmed = value.trim();
    if trimmed.chars().count() > 500 {
        return Err("Denial reason must be at most 500 characters".to_string());
    }
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

/// Removes `rules` from the agent's ask-first list, where the agent's
/// settings live.
///
/// The read-modify-write runs inside [`AppState::update_workspace_config`]
/// (which serializes writers behind a process-wide lock), so a concurrent
/// config write — starring a workspace, re-anchoring a schedule — cannot be
/// clobbered by this save.
pub fn persist_always_allow(
    state: &AppState,
    workspace_id: &str,
    agent_id: &str,
    rules: &[String],
) -> Result<(), String> {
    if rules.is_empty() {
        return Ok(());
    }

    // A teammate's ask-first list belongs to its shared definition: the user
    // is saying "this reviewer may push", not "…but only in this project".
    // Path grants go the other way (see `path_grants::persist_grant_to_agent`)
    // because a path is about this machine and this project, not about the
    // teammate.
    let root = state
        .workspace_root(workspace_id)
        .ok_or_else(|| format!("Workspace not found: {}", workspace_id))?;
    let workspace = workspace_config::load(&root).map_err(|e| e.to_string())?;
    if let Some(assignment) = workspace.assignment(agent_id) {
        return crate::commands::global_agents::update_definition(
            state,
            &assignment.agent_definition_id,
            |definition| {
                if remove_ask_first_rules(&mut definition.behavior, rules) {
                    definition.revision += 1;
                    definition.behavior.updated_at = chrono::Utc::now().timestamp_millis();
                }
            },
        );
    }

    // The Main has no shared definition, so its list stays in the workspace.
    state.update_workspace_config(workspace_id, |config| {
        let Some(agent) = config
            .main_agent
            .as_mut()
            .filter(|agent| agent.id == agent_id)
        else {
            return Err(format!("Workspace agent not found: {}", agent_id));
        };
        if remove_ask_first_rules(agent, rules) {
            let now = chrono::Utc::now().timestamp_millis();
            agent.touch(now);
            config.updated_at = now;
        }
        Ok(())
    })?;
    Ok(())
}

/// Removes every entry of the agent's ask-first list that is one of `rules`.
/// Returns whether anything changed.
fn remove_ask_first_rules(agent: &mut workspace_config::WorkspaceAgent, rules: &[String]) -> bool {
    let list = &mut agent.execution.shell.ask_first_command_prefixes;
    let before = list.len();
    list.retain(|entry| !rules.iter().any(|rule| rule.trim() == entry.trim()));
    list.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_agent() -> workspace_config::WorkspaceAgent {
        workspace_config::WorkspaceAgent::new_manager("agent-1".to_string(), 1_000)
    }

    fn rules(rules: &[&str]) -> Vec<String> {
        rules.iter().map(|rule| rule.to_string()).collect()
    }

    #[test]
    fn always_allow_removes_every_matched_rule_and_only_those() {
        let mut agent = fake_agent();
        let before = agent.execution.shell.ask_first_command_prefixes.clone();
        assert!(before.contains(&"git push".to_string()));

        assert!(remove_ask_first_rules(
            &mut agent,
            &rules(&["git push", "rm"])
        ));

        let after = &agent.execution.shell.ask_first_command_prefixes;
        let expected: Vec<String> = before
            .iter()
            .filter(|rule| *rule != "git push" && *rule != "rm")
            .cloned()
            .collect();
        assert_eq!(after, &expected);
        // Removing them again changes nothing.
        assert!(!remove_ask_first_rules(&mut agent, &rules(&["git push"])));
    }

    #[test]
    fn always_allow_matches_a_saved_rule_with_surrounding_spaces() {
        let mut agent = fake_agent();
        agent.execution.shell.ask_first_command_prefixes = rules(&[" git push ", "rm"]);

        assert!(remove_ask_first_rules(&mut agent, &rules(&["git push"])));

        assert_eq!(
            agent.execution.shell.ask_first_command_prefixes,
            rules(&["rm"])
        );
    }

    #[test]
    fn denial_reason_is_trimmed_and_bounded() {
        let mut decision = AskFirstDecision::Deny {
            reason: Some("  use offline data  ".into()),
        };
        normalize_denial_reason(&mut decision).unwrap();
        assert_eq!(
            decision,
            AskFirstDecision::Deny {
                reason: Some("use offline data".into())
            }
        );

        let mut blank = AskFirstDecision::Deny {
            reason: Some("  ".into()),
        };
        normalize_denial_reason(&mut blank).unwrap();
        assert_eq!(blank, AskFirstDecision::Deny { reason: None });

        let mut at_limit = AskFirstDecision::Deny {
            reason: Some("é".repeat(500)),
        };
        assert!(normalize_denial_reason(&mut at_limit).is_ok());
        let mut too_long = AskFirstDecision::Deny {
            reason: Some("x".repeat(501)),
        };
        assert!(normalize_denial_reason(&mut too_long).is_err());
    }
}

#[cfg(test)]
mod approval_routing_tests {
    //! A command allowance follows the teammate; a workspace's Main keeps its
    //! own.

    use super::*;
    use serde_json::{json, Value};

    use crate::assistant::approvals::permissions::AskFirstRow;
    use crate::assistant::host_tests::{Published, TestHost};
    use crate::commands::path_grants::approval_destination_tests::*;
    use crate::core::methods;

    fn git_push() -> Vec<String> {
        vec!["git push".to_string()]
    }

    fn asks_first(shell: &crate::config::types::ShellCapabilityConfig) -> bool {
        shell
            .ask_first_command_prefixes
            .contains(&"git push".to_string())
    }

    #[test]
    fn a_teammates_always_allow_edits_the_shared_definition() {
        let fixture = Fixture::new();
        assert!(asks_first(&fixture.definition().behavior.execution.shell));

        persist_always_allow(&fixture.state, WORKSPACE_ID, ASSIGNMENT_ID, &git_push())
            .expect("persist");

        let definition = fixture.definition();
        assert!(!asks_first(&definition.behavior.execution.shell));
        assert_eq!(
            definition.revision, 2,
            "the shared edit is a new revision, so a stale form cannot revert it"
        );
        assert!(
            asks_first(&fixture.config().main_agent.expect("main").execution.shell),
            "the workspace Main keeps its own list"
        );
    }

    #[test]
    fn the_mains_always_allow_stays_in_its_workspace() {
        let fixture = Fixture::new();

        persist_always_allow(&fixture.state, WORKSPACE_ID, MAIN_ID, &git_push()).expect("persist");

        assert!(!asks_first(
            &fixture.config().main_agent.expect("main").execution.shell
        ));
        assert_eq!(
            fixture.definition().revision,
            1,
            "no shared definition was touched"
        );
        assert!(
            asks_first(
                &fixture
                    .other_config()
                    .main_agent
                    .expect("other main")
                    .execution
                    .shell
            ),
            "another workspace's Main is a different agent"
        );
    }

    #[test]
    fn the_prompt_states_where_an_always_decision_is_saved() {
        let fixture = Fixture::new();

        let teammate = PermissionRequest::for_agent(
            &fixture.state,
            Some(WORKSPACE_ID.to_string()),
            Some(ASSIGNMENT_ID.to_string()),
            "cargo test".to_string(),
            Vec::new(),
        );
        assert!(
            teammate.persists_to_shared_agent,
            "a teammate's allowance is saved on the shared definition"
        );
        assert_eq!(
            teammate.also_affects_workspaces.len(),
            1,
            "the second workspace has the same teammate: {:?}",
            teammate.also_affects_workspaces
        );

        let main = PermissionRequest::for_agent(
            &fixture.state,
            Some(WORKSPACE_ID.to_string()),
            Some(MAIN_ID.to_string()),
            "cargo test".to_string(),
            Vec::new(),
        );
        assert!(
            !main.persists_to_shared_agent,
            "a Main's allowance is its own, and the prompt must not claim otherwise"
        );
        assert!(main.also_affects_workspaces.is_empty());

        let unknown = PermissionRequest::for_agent(
            &fixture.state,
            Some(WORKSPACE_ID.to_string()),
            Some("nobody".to_string()),
            "cargo test".to_string(),
            Vec::new(),
        );
        assert!(!unknown.persists_to_shared_agent);
    }

    #[test]
    fn a_teammate_assigned_nowhere_else_still_saves_to_the_shared_agent() {
        let fixture = Fixture::new();
        // With the teammate removed from the second workspace the reach list is
        // empty — but the decision still lands on the definition, and every
        // workspace that assigns it later inherits it.
        fixture
            .state
            .update_workspace_config(OTHER_WORKSPACE_ID, |config| {
                config.assignments.clear();
                Ok(())
            })
            .expect("unassign elsewhere");

        let request = PermissionRequest::for_agent(
            &fixture.state,
            Some(WORKSPACE_ID.to_string()),
            Some(ASSIGNMENT_ID.to_string()),
            "cargo test".to_string(),
            Vec::new(),
        );

        assert!(request.persists_to_shared_agent);
        assert!(request.also_affects_workspaces.is_empty());
    }

    fn request_for(agent_id: &str) -> PermissionRequest {
        PermissionRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: Some(WORKSPACE_ID.to_string()),
            agent_id: Some(agent_id.to_string()),
            agent_name: None,
            command: "git push".to_string(),
            rows: vec![AskFirstRow {
                text: "git push".to_string(),
                rule: "git push".to_string(),
            }],
            persists_to_shared_agent: false,
            also_affects_workspaces: Vec::new(),
        }
    }

    async fn decide(fixture: &Fixture, agent_id: &str, decision: AskFirstDecision) {
        let request = request_for(agent_id);
        let pending = &fixture.state.pending_approvals;
        let (rx, _) = pending.register(request.clone(), "run-1".to_string()).await;
        resolve_pending_approval(
            &fixture.state,
            &request.request_id,
            decision.clone(),
            |_, _| {},
            |_, _| panic!("the request stays off the queue"),
        )
        .await
        .expect("deliver");
        let Ok(PendingApprovalOutcome::Decision(received)) = rx.await else {
            panic!("expected a decision");
        };
        assert_eq!(received, decision);
    }

    #[tokio::test]
    async fn always_allow_is_saved_before_the_command_is_released() {
        let fixture = Fixture::new();

        decide(&fixture, ASSIGNMENT_ID, AskFirstDecision::AlwaysAllow).await;

        assert!(!asks_first(&fixture.definition().behavior.execution.shell));
    }

    #[tokio::test]
    async fn allow_once_and_deny_save_nothing() {
        let fixture = Fixture::new();

        decide(&fixture, ASSIGNMENT_ID, AskFirstDecision::AllowOnce).await;
        decide(&fixture, MAIN_ID, AskFirstDecision::AllowOnce).await;
        decide(
            &fixture,
            ASSIGNMENT_ID,
            AskFirstDecision::Deny {
                reason: Some("no".into()),
            },
        )
        .await;
        decide(&fixture, MAIN_ID, AskFirstDecision::Deny { reason: None }).await;

        assert_eq!(fixture.definition().revision, 1);
        assert!(asks_first(&fixture.definition().behavior.execution.shell));
        assert!(asks_first(
            &fixture.config().main_agent.expect("main").execution.shell
        ));
    }

    #[tokio::test]
    async fn an_always_allow_that_cannot_be_saved_keeps_the_request_open() {
        let fixture = Fixture::new();
        // No agent by this id: the save fails.
        let request = request_for("nobody");
        let pending = &fixture.state.pending_approvals;
        let (mut rx, _) = pending.register(request.clone(), "run-1".to_string()).await;
        let mut left = Vec::new();
        let mut back = Vec::new();

        let error = resolve_pending_approval(
            &fixture.state,
            &request.request_id,
            AskFirstDecision::AlwaysAllow,
            |workspace, remaining| left.push((workspace, remaining)),
            |request, pending| back.push((request.request_id.clone(), pending)),
        )
        .await
        .expect_err("the save fails");

        assert!(error.contains("nobody"), "{error}");
        assert!(left.is_empty(), "the card stays open");
        assert_eq!(
            back,
            [(request.request_id.clone(), 1)],
            "a view that listed the queue during the save is told it is back"
        );
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "the command keeps waiting, and the run goes on"
        );
        assert_eq!(pending.list_for_workspace(WORKSPACE_ID).await.len(), 1);
        assert_eq!(pending.counts_snapshot().await.get(WORKSPACE_ID), Some(&1));

        // The user answers again from the same card.
        resolve_pending_approval(
            &fixture.state,
            &request.request_id,
            AskFirstDecision::AllowOnce,
            |workspace, remaining| left.push((workspace, remaining)),
            |_, _| panic!("the request stays off the queue"),
        )
        .await
        .expect("allow once");
        assert_eq!(left, [(Some(WORKSPACE_ID.to_string()), 0)]);
        assert!(matches!(
            rx.await,
            Ok(PendingApprovalOutcome::Decision(
                AskFirstDecision::AllowOnce
            ))
        ));
    }

    #[tokio::test]
    async fn a_failed_save_closes_the_request_when_nothing_waits_on_it() {
        let fixture = Fixture::new();
        let request = request_for("nobody");
        let pending = &fixture.state.pending_approvals;
        let (rx, _) = pending.register(request.clone(), "run-1".to_string()).await;
        drop(rx);
        let mut left = Vec::new();

        resolve_pending_approval(
            &fixture.state,
            &request.request_id,
            AskFirstDecision::AlwaysAllow,
            |workspace, remaining| left.push((workspace, remaining)),
            |_, _| panic!("nothing waits on the request"),
        )
        .await
        .expect_err("the save fails");

        assert_eq!(left, [(Some(WORKSPACE_ID.to_string()), 0)]);
        assert!(pending.list_for_workspace(WORKSPACE_ID).await.is_empty());
    }

    /// Calls a core method with the arguments the window sends.
    async fn call(core: &Core, method: &str, params: Value) -> Result<Value, Value> {
        methods::call(core, method, &params)
            .expect("a core method")
            .await
    }

    #[tokio::test]
    async fn the_window_lists_and_answers_a_request_by_method_name() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            state: fixture.state.clone(),
            host: host.clone(),
        };
        let request = request_for(MAIN_ID);
        let pending = &fixture.state.pending_approvals;
        let (rx, _) = pending.register(request.clone(), "run-1".to_string()).await;

        assert_eq!(
            call(
                &core,
                "list_pending_permission_requests",
                json!({ "workspaceId": WORKSPACE_ID }),
            )
            .await,
            Ok(json!([request]))
        );
        assert_eq!(
            call(&core, "list_pending_permission_counts", json!({})).await,
            Ok(json!({ WORKSPACE_ID: 1 }))
        );

        let answer = json!({
            "requestId": request.request_id,
            "decision": { "kind": "deny", "reason": " not now " },
        });
        assert_eq!(
            call(&core, "submit_permission_decision", answer.clone()).await,
            Ok(Value::Null)
        );
        let Ok(PendingApprovalOutcome::Decision(decision)) = rx.await else {
            panic!("expected a decision");
        };
        assert_eq!(
            decision,
            AskFirstDecision::Deny {
                reason: Some("not now".to_string())
            }
        );
        let resolved = [Published::Resolved(
            ApprovalKind::Permission,
            request.request_id.clone(),
            0,
        )];
        assert_eq!(host.published(), resolved);

        assert_eq!(
            call(&core, "submit_permission_decision", answer).await,
            Err(json!(format!(
                "No pending approval with request_id `{}` (already resolved or cleared)",
                request.request_id
            )))
        );
        assert_eq!(host.published(), resolved, "nothing left the queue twice");
    }

    #[tokio::test]
    async fn parameters_are_taken_by_name_only() {
        let fixture = Fixture::new();
        let core = Core {
            state: fixture.state.clone(),
            host: TestHost::without_user(),
        };
        let request = request_for(MAIN_ID);
        let id = &request.request_id;
        let pending = &fixture.state.pending_approvals;
        let (_rx, _) = pending.register(request.clone(), "run-1".to_string()).await;

        let method = "submit_permission_decision";
        for (params, problem) in [
            (json!([id, { "kind": "allowOnce" }]), "expected an object"),
            (json!({ "requestId": id }), "missing field `decision`"),
        ] {
            assert_eq!(
                call(&core, method, params).await,
                Err(json!(format!(
                    "Invalid parameters for `{method}`: {problem}"
                )))
            );
            assert_eq!(pending.list_for_workspace(WORKSPACE_ID).await.len(), 1);
        }

        let method = "list_pending_permission_counts";
        assert_eq!(
            call(&core, method, Value::Null).await,
            Err(json!(format!(
                "Invalid parameters for `{method}`: expected an object"
            )))
        );
    }
}

#[cfg(test)]
mod denial_reason_tests {
    //! A denial reason reaches the model through the tool error, and is not
    //! written to agent configuration on the way.

    use super::*;
    use crate::assistant::approvals::permissions::AskFirstRow;
    use crate::commands::path_grants::approval_destination_tests::*;

    #[tokio::test]
    async fn a_submitted_reason_reaches_the_tool_error_and_is_not_persisted() {
        let fixture = Fixture::new();

        let rows = vec![AskFirstRow {
            text: "git push origin main".to_string(),
            rule: "git push".to_string(),
        }];
        let request = PermissionRequest {
            request_id: "req-1".to_string(),
            workspace_id: Some(WORKSPACE_ID.to_string()),
            agent_id: Some(MAIN_ID.to_string()),
            agent_name: None,
            command: "git push origin main".to_string(),
            rows: rows.clone(),
            persists_to_shared_agent: false,
            also_affects_workspaces: Vec::new(),
        };
        let before = fixture.config();
        // The bash tool registers the request and waits on the oneshot.
        let (rx, _count) = fixture
            .state
            .pending_approvals
            .register(request.clone(), "run-1".to_string())
            .await;

        // The user denies and gives a reason.
        let mut decision = AskFirstDecision::Deny {
            reason: Some(" no network upload ".to_string()),
        };
        normalize_denial_reason(&mut decision).expect("normalize reason");

        // The submit command removes the request from the queue and hands the
        // decision to the waiting tool.
        resolve_pending_approval(
            &fixture.state,
            &request.request_id,
            decision,
            |_, _| {},
            |_, _| panic!("the request stays off the queue"),
        )
        .await
        .expect("deliver");

        // The tool turns the decision into the error the model reads.
        let PendingApprovalOutcome::Decision(AskFirstDecision::Deny { reason }) =
            rx.await.expect("decision")
        else {
            panic!("expected a denial");
        };
        let error =
            crate::assistant::tools::local::ask_first_denied_message(&rows, reason.as_deref());
        assert_eq!(
            error,
            "User denied `git push origin main` (ask-first rule `git push`). \
             Reason: no network upload."
        );

        // The agent config is untouched, and the reason is not in it.
        let config = fixture.config();
        assert_eq!(
            serde_json::to_value(&config.main_agent).unwrap(),
            serde_json::to_value(&before.main_agent).unwrap()
        );
        let serialized = serde_json::to_string(&config).expect("serialize config");
        assert!(!serialized.contains("no network upload"), "{serialized}");
    }
}
