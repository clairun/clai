//! Core methods behind the path-grant card. The flow and the registry are in
//! [`crate::assistant::approvals::path_grants`].

#![allow(dead_code)]

use std::collections::HashMap;

use serde::Deserialize;

use crate::assistant::approvals::path_grants::{
    PathGrantDecision, PathGrantRequest, PendingPathGrantOutcome,
};
use crate::assistant::approvals::publish_resolved;
use crate::assistant::host::ApprovalKind;
use crate::config::{FilesystemPathAccess, FilesystemPathGrant, GrantOrigin};
use crate::core::methods::Core;
use crate::AppState;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPending {
    workspace_id: String,
}

pub async fn list_pending(
    core: Core,
    params: ListPending,
) -> Result<Vec<PathGrantRequest>, String> {
    Ok(core
        .state
        .pending_path_grants
        .list_for_workspace(&params.workspace_id)
        .await)
}

/// Returns the current pending path-grant count per
/// workspace. Symmetric to `permissions::pending_counts`; used by
/// global attention listeners to seed badges that mounted after the
/// originating event fired.
pub async fn pending_counts(core: Core) -> Result<HashMap<String, u32>, String> {
    Ok(core.state.pending_path_grants.counts_snapshot().await)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitDecision {
    request_id: String,
    decision: PathGrantDecision,
}

/// Called by the path-grant card when the user resolves a
/// path-grant request. Validates the narrowing rules, persists `AllowAlways`
/// decisions to the agent's stored execution config in the DB, then
/// delivers the decision through the oneshot the awaiting tool is `.await`ing.
pub async fn submit_decision(core: Core, params: SubmitDecision) -> Result<(), String> {
    let SubmitDecision {
        request_id,
        decision,
    } = params;
    let state = &core.state;
    // Validate before `take` so a rejected decision leaves the request
    // pending for the user to answer again.
    let Some(request) = state.pending_path_grants.request(&request_id).await else {
        return Err(no_pending_path_grant(&request_id));
    };
    let validated = validate_decision_against_request(&request, decision)?;
    let Some((entry, remaining)) = state.pending_path_grants.take(&request_id).await else {
        return Err(no_pending_path_grant(&request_id));
    };
    // The request has left the queue, so say so even if persisting fails.
    publish_resolved(
        core.host.as_ref(),
        ApprovalKind::PathGrant,
        &request_id,
        entry.workspace_id.as_deref(),
        remaining,
    );

    // Persist *before* delivering. If the process dies between persist and
    // deliver, the next session reads the grant from extra_paths and the
    // agent's retry of fs_request_grant short-circuits because the path is
    // already granted.
    if let PathGrantDecision::AllowAlways {
        path,
        access,
        scope: _,
    } = &validated
    {
        let Some(agent_id) = entry.agent_id.as_deref() else {
            return Err("Cannot persist path grant: pending entry has no agent_id".to_string());
        };
        let Some(workspace_id) = entry.workspace_id.as_deref() else {
            return Err("Cannot persist path grant: pending entry has no workspace_id".to_string());
        };
        persist_grant_to_agent(
            state,
            workspace_id,
            agent_id,
            path,
            *access,
            &entry.request.reason,
        )?;
    }

    let _ = entry
        .sender
        .send(PendingPathGrantOutcome::Decision(validated));
    Ok(())
}

fn no_pending_path_grant(request_id: &str) -> String {
    format!(
        "No pending path-grant with request_id `{}` (already resolved or cleared)",
        request_id
    )
}

fn validate_decision_against_request(
    request: &PathGrantRequest,
    decision: PathGrantDecision,
) -> Result<PathGrantDecision, String> {
    let (path, access) = match &decision {
        PathGrantDecision::Deny => return Ok(decision),
        PathGrantDecision::AllowOnce { path, access }
        | PathGrantDecision::AllowAlways { path, access, .. } => (path.as_str(), *access),
    };

    let requested = std::path::Path::new(&request.requested_path);
    let approved = std::path::Path::new(path);

    if approved != requested && !approved.starts_with(requested) {
        return Err(format!(
            "Approval path `{}` is not the requested path `{}` or a descendant of it; the modal may only narrow, not widen",
            path, request.requested_path
        ));
    }

    if matches!(request.requested_access, FilesystemPathAccess::ReadOnly)
        && matches!(access, FilesystemPathAccess::ReadWrite)
    {
        return Err(
            "Approval may not upgrade access from read_only to read_write; the modal may only downgrade"
                .to_string(),
        );
    }

    Ok(decision)
}

/// Persists an approved path grant on the agent that asked for it, in the
/// workspace where it asked.
///
/// Both kinds of agent persist locally, and deliberately so. A teammate's
/// shared definition travels to every workspace that assigned it, so writing an
/// in-run approval there would silently widen access in projects the user was
/// not looking at; the assignment is the local record that keeps the grant
/// where it was granted. The Main has no shared definition at all.
///
/// Idempotent: re-approving the same path at the same access rewrites identical
/// content, and a read-only approval never narrows an existing write grant.
fn persist_grant_to_agent(
    state: &AppState,
    workspace_id: &str,
    agent_id: &str,
    path: &str,
    access: FilesystemPathAccess,
    reason: &str,
) -> Result<(), String> {
    // Atomic RMW (see `AppState::update_workspace_config`): grant approvals
    // can land while the runner persists a run completion to the same file.
    state.update_workspace_config(workspace_id, |config| {
        let now = chrono::Utc::now().timestamp_millis();
        let origin = GrantOrigin::Approval {
            reason: reason.to_string(),
            granted_at_unix_ms: now,
        };

        if let Some(assignment) = config
            .assignments
            .iter_mut()
            .find(|assignment| assignment.id == agent_id)
        {
            upsert_grant(&mut assignment.filesystem_grants, path, access, origin);
            assignment.updated_at = now;
            config.updated_at = now;
            return Ok(());
        }

        let Some(agent) = config
            .main_agent
            .as_mut()
            .filter(|agent| agent.id == agent_id)
        else {
            return Err(format!(
                "Cannot persist path grant: workspace agent not found for id `{}`",
                agent_id
            ));
        };

        upsert_grant(
            &mut agent.execution.filesystem.extra_paths,
            path,
            access,
            origin,
        );
        agent.touch(now);
        config.updated_at = now;
        Ok(())
    })?;
    Ok(())
}

/// Add a grant, or raise an existing one for the same path to read-write.
/// Never lowers access: an approval is additive, and a later read-only request
/// for a path the agent may already write is not a revocation.
fn upsert_grant(
    grants: &mut Vec<FilesystemPathGrant>,
    path: &str,
    access: FilesystemPathAccess,
    origin: GrantOrigin,
) {
    if let Some(existing) = grants.iter_mut().find(|grant| grant.path == path) {
        if matches!(existing.access, FilesystemPathAccess::ReadOnly) {
            existing.access = access;
            existing.origin = Some(origin);
        }
        return;
    }
    grants.push(FilesystemPathGrant {
        path: path.to_string(),
        access,
        origin: Some(origin),
    });
}

/// Helper for tools that need to enrich the request id on outbound logs.
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(path: &str, access: FilesystemPathAccess) -> PathGrantRequest {
        PathGrantRequest {
            request_id: "rq".to_string(),
            workspace_id: None,
            agent_id: None,
            agent_name: None,
            requested_path: path.to_string(),
            requested_access: access,
            reason: "test".to_string(),
        }
    }

    #[test]
    fn validation_allows_exact_match() {
        let request = req("/a/b", FilesystemPathAccess::ReadOnly);
        let decision = PathGrantDecision::AllowOnce {
            path: "/a/b".to_string(),
            access: FilesystemPathAccess::ReadOnly,
        };
        assert!(validate_decision_against_request(&request, decision).is_ok());
    }

    #[test]
    fn validation_allows_narrowing_to_descendant() {
        let request = req("/a", FilesystemPathAccess::ReadOnly);
        let decision = PathGrantDecision::AllowOnce {
            path: "/a/b".to_string(),
            access: FilesystemPathAccess::ReadOnly,
        };
        assert!(validate_decision_against_request(&request, decision).is_ok());
    }

    #[test]
    fn validation_rejects_widening_to_ancestor() {
        let request = req("/a/b", FilesystemPathAccess::ReadOnly);
        let decision = PathGrantDecision::AllowOnce {
            path: "/a".to_string(),
            access: FilesystemPathAccess::ReadOnly,
        };
        assert!(validate_decision_against_request(&request, decision).is_err());
    }

    #[test]
    fn validation_rejects_unrelated_path() {
        let request = req("/a", FilesystemPathAccess::ReadOnly);
        let decision = PathGrantDecision::AllowOnce {
            path: "/b".to_string(),
            access: FilesystemPathAccess::ReadOnly,
        };
        assert!(validate_decision_against_request(&request, decision).is_err());
    }

    #[test]
    fn validation_allows_downgrade_rw_to_ro() {
        let request = req("/a", FilesystemPathAccess::ReadWrite);
        let decision = PathGrantDecision::AllowOnce {
            path: "/a".to_string(),
            access: FilesystemPathAccess::ReadOnly,
        };
        assert!(validate_decision_against_request(&request, decision).is_ok());
    }

    #[test]
    fn validation_rejects_upgrade_ro_to_rw() {
        let request = req("/a", FilesystemPathAccess::ReadOnly);
        let decision = PathGrantDecision::AllowOnce {
            path: "/a".to_string(),
            access: FilesystemPathAccess::ReadWrite,
        };
        assert!(validate_decision_against_request(&request, decision).is_err());
    }

    #[test]
    fn validation_passes_deny_through() {
        let request = req("/a", FilesystemPathAccess::ReadOnly);
        assert!(matches!(
            validate_decision_against_request(&request, PathGrantDecision::Deny).unwrap(),
            PathGrantDecision::Deny
        ));
    }
}

#[cfg(test)]
pub(crate) mod approval_destination_tests {
    //! Where an approval is saved decides who inherits it later, so the
    //! destination is asserted per agent kind rather than assumed.

    use crate::config::global_agents::AgentDefinition;
    use crate::config::workspace_config::{self, WorkspaceAssignment};
    use crate::config::WorkspaceConfig;
    use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};

    pub(crate) const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
    pub(crate) const OTHER_WORKSPACE_ID: &str = "44444444-4444-4444-8444-444444444444";
    pub(crate) const MAIN_ID: &str = "22222222-2222-4222-8222-222222222222";
    pub(crate) const ASSIGNMENT_ID: &str = "33333333-3333-4333-8333-333333333333";
    pub(crate) const DEFINITION_ID: &str = "def-1";

    pub(crate) struct Fixture {
        pub(crate) _temp: tempfile::TempDir,
        pub(crate) state: AppState,
        pub(crate) root: std::path::PathBuf,
        pub(crate) other_root: std::path::PathBuf,
    }

    impl Fixture {
        /// Two workspaces assign the same shared reviewer, so a change meant to
        /// stay local can be caught leaking into the other one.
        pub(crate) fn new() -> Self {
            let temp = tempfile::tempdir().expect("temp dir");
            let parent = temp.path().join("workspaces");
            let mut index = WorkspaceIndex::default();

            let mut roots = Vec::new();
            for (workspace_id, assignment_id) in [
                (WORKSPACE_ID, ASSIGNMENT_ID),
                (OTHER_WORKSPACE_ID, "55555555-5555-4555-8555-555555555555"),
            ] {
                let root = parent.join(workspace_id);
                let mut config = WorkspaceConfig::new(
                    workspace_id.to_string(),
                    "W".to_string(),
                    1_000,
                    MAIN_ID.to_string(),
                );
                config.assignments.push(WorkspaceAssignment {
                    id: assignment_id.to_string(),
                    agent_definition_id: DEFINITION_ID.to_string(),
                    enabled: true,
                    context: String::new(),
                    filesystem_grants: Vec::new(),
                    created_at: 1_000,
                    updated_at: 1_000,
                });
                workspace_config::save(&root, &config).expect("seed workspace");
                index.insert_config(root.clone(), &config);
                roots.push(root);
            }

            let mut behavior =
                crate::config::WorkspaceAgent::new_manager(DEFINITION_ID.to_string(), 1_000);
            behavior.name = "Reviewer".to_string();
            let app_config = AppConfig {
                workspace_dirs: vec![parent],
                agent_definitions: vec![AgentDefinition {
                    id: DEFINITION_ID.to_string(),
                    revision: 1,
                    archived: false,
                    behavior,
                }],
                ..AppConfig::default()
            };
            let config_manager =
                ConfigManager::new_for_tests(app_config, temp.path().join("config.json"));
            let state = AppState::new_for_tests(config_manager, index).expect("app state");

            Self {
                _temp: temp,
                state,
                root: roots[0].clone(),
                other_root: roots[1].clone(),
            }
        }

        pub(crate) fn config(&self) -> WorkspaceConfig {
            workspace_config::load(&self.root).expect("load workspace config")
        }

        pub(crate) fn other_config(&self) -> WorkspaceConfig {
            workspace_config::load(&self.other_root).expect("load other workspace config")
        }

        pub(crate) fn definition(&self) -> AgentDefinition {
            self.state
                .config_manager
                .lock()
                .expect("config lock")
                .get()
                .agent_definitions
                .into_iter()
                .find(|definition| definition.id == DEFINITION_ID)
                .expect("definition")
        }
    }
}

#[cfg(test)]
mod grant_persistence_tests {
    use super::approval_destination_tests::*;
    use super::*;

    #[test]
    fn a_teammates_approved_path_stays_in_the_workspace_that_approved_it() {
        let fixture = Fixture::new();

        persist_grant_to_agent(
            &fixture.state,
            WORKSPACE_ID,
            ASSIGNMENT_ID,
            "/srv/data",
            FilesystemPathAccess::ReadWrite,
            "needs the dataset",
        )
        .expect("persist");

        let assignment = &fixture.config().assignments[0];
        assert_eq!(assignment.filesystem_grants.len(), 1);
        assert_eq!(assignment.filesystem_grants[0].path, "/srv/data");
        assert!(matches!(
            assignment.filesystem_grants[0].origin,
            Some(GrantOrigin::Approval { .. })
        ));
        assert!(
            fixture
                .definition()
                .behavior
                .execution
                .filesystem
                .extra_paths
                .iter()
                .all(|grant| grant.path != "/srv/data"),
            "a path approved here must not follow the teammate into other projects"
        );
        assert!(
            fixture.other_config().assignments[0]
                .filesystem_grants
                .is_empty(),
            "the same teammate elsewhere gains nothing"
        );
    }

    #[test]
    fn the_mains_approved_path_lands_on_the_main() {
        let fixture = Fixture::new();

        persist_grant_to_agent(
            &fixture.state,
            WORKSPACE_ID,
            MAIN_ID,
            "/srv/data",
            FilesystemPathAccess::ReadOnly,
            "read the dataset",
        )
        .expect("persist");

        let config = fixture.config();
        let main = config.main_agent.expect("main agent");
        assert!(main
            .execution
            .filesystem
            .extra_paths
            .iter()
            .any(|grant| grant.path == "/srv/data"));
        assert!(config.assignments[0].filesystem_grants.is_empty());
    }

    #[test]
    fn a_later_read_only_approval_never_takes_write_access_away() {
        let fixture = Fixture::new();
        let write_then_read = [
            FilesystemPathAccess::ReadWrite,
            FilesystemPathAccess::ReadOnly,
        ];

        for access in write_then_read {
            persist_grant_to_agent(
                &fixture.state,
                WORKSPACE_ID,
                ASSIGNMENT_ID,
                "/srv/data",
                access,
                "dataset",
            )
            .expect("persist");
        }

        let grants = fixture.config().assignments[0].filesystem_grants.clone();
        assert_eq!(grants.len(), 1, "re-approval updates rather than appends");
        assert_eq!(grants[0].access, FilesystemPathAccess::ReadWrite);
    }

    #[test]
    fn an_unknown_agent_id_is_an_error_rather_than_a_silent_no_op() {
        let fixture = Fixture::new();

        let error = persist_grant_to_agent(
            &fixture.state,
            WORKSPACE_ID,
            "nobody",
            "/srv/data",
            FilesystemPathAccess::ReadOnly,
            "dataset",
        )
        .expect_err("unknown agent");
        assert!(error.contains("not found"), "{error}");
    }
}

#[cfg(test)]
mod method_tests {
    use serde_json::{json, Value};

    use super::approval_destination_tests::*;
    use super::*;
    use crate::assistant::host_tests::{Published, TestHost};
    use crate::core::methods::tests::call;

    fn request_by(agent_id: &str) -> PathGrantRequest {
        PathGrantRequest {
            request_id: "grant-1".to_string(),
            workspace_id: Some(WORKSPACE_ID.to_string()),
            agent_id: Some(agent_id.to_string()),
            agent_name: None,
            requested_path: "/srv/data".to_string(),
            requested_access: FilesystemPathAccess::ReadOnly,
            reason: "dataset".to_string(),
        }
    }

    /// Answers `grant-1` with "Always allow" for `path`.
    async fn always_allow(core: &Core, path: &str) -> Result<Value, Value> {
        let decision = json!({
            "kind": "allowAlways",
            "path": path,
            "access": "read_only",
            "scope": "agent",
        });
        call(
            core,
            "submit_path_grant_decision",
            json!({ "requestId": "grant-1", "decision": decision }),
        )
        .await
    }

    #[tokio::test]
    async fn the_window_lists_and_answers_a_path_grant_by_method_name() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            state: fixture.state.clone(),
            host: host.clone(),
        };
        let request = request_by(ASSIGNMENT_ID);
        let pending = &fixture.state.pending_path_grants;
        let (rx, _) = pending.register(request.clone(), "run-1".to_string()).await;
        let list = || {
            call(
                &core,
                "list_pending_path_grant_requests",
                json!({ "workspaceId": WORKSPACE_ID }),
            )
        };

        assert_eq!(list().await, Ok(json!([request])));
        assert_eq!(
            call(&core, "list_pending_path_grant_counts", json!({})).await,
            Ok(json!({ WORKSPACE_ID: 1 }))
        );

        let refused = always_allow(&core, "/srv")
            .await
            .expect_err("wider than the request");
        assert!(refused.as_str().unwrap().contains("not widen"), "{refused}");
        assert_eq!(list().await, Ok(json!([request])), "still answerable");
        assert!(host.published().is_empty());

        assert_eq!(always_allow(&core, "/srv/data/raw").await, Ok(Value::Null));
        assert_eq!(
            fixture.config().assignments[0].filesystem_grants[0].path,
            "/srv/data/raw"
        );
        assert!(matches!(
            rx.await,
            Ok(PendingPathGrantOutcome::Decision(
                PathGrantDecision::AllowAlways { path, .. }
            )) if path == "/srv/data/raw"
        ));
        let resolved = [Published::Resolved(
            ApprovalKind::PathGrant,
            "grant-1".to_string(),
            Some(WORKSPACE_ID.to_string()),
            0,
        )];
        assert_eq!(host.published(), resolved);

        assert_eq!(
            always_allow(&core, "/srv/data/raw").await,
            Err(json!(
                "No pending path-grant with request_id `grant-1` (already resolved or cleared)"
            ))
        );
        assert_eq!(host.published(), resolved, "nothing left the queue twice");
    }

    #[tokio::test]
    async fn an_always_allow_that_cannot_be_saved_closes_the_request_undecided() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            state: fixture.state.clone(),
            host: host.clone(),
        };
        // No agent by this id: the save fails.
        let pending = &fixture.state.pending_path_grants;
        let (mut rx, _) = pending
            .register(request_by("nobody"), "run-1".to_string())
            .await;

        assert_eq!(
            always_allow(&core, "/srv/data").await,
            Err(json!(
                "Cannot persist path grant: workspace agent not found for id `nobody`"
            ))
        );
        assert_eq!(
            host.published(),
            [Published::Resolved(
                ApprovalKind::PathGrant,
                "grant-1".to_string(),
                Some(WORKSPACE_ID.to_string()),
                0,
            )]
        );
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ),
            "the waiting tool gets no decision"
        );
    }
}
