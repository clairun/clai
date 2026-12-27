//! Core methods behind the network access card. The flow and the registry are in
//! [`crate::assistant::approvals::network_access`].

use std::collections::HashMap;

use serde::Deserialize;

use crate::assistant::approvals::network_access::{
    LocalListenerCard, NetworkAccessDecision, NetworkAccessRequest, PendingNetworkOutcome,
};
use crate::assistant::approvals::{publish_requested, publish_resolved};
use crate::assistant::host::{ApprovalKind, ApprovalRequest};
use crate::assistant::network::matcher::{
    approved_entry, is_local_name, parse_entry, parse_local_port, LOCALHOST,
};
use crate::commands::permissions::normalize_reason;
use crate::config::types::LocalPortGrant;
use crate::config::{workspace_config, NetworkPolicy};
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
) -> Result<Vec<NetworkAccessRequest>, String> {
    Ok(core
        .state
        .pending_network_requests
        .list_for_workspace(&params.workspace_id)
        .await)
}

pub async fn pending_counts(core: Core) -> Result<HashMap<String, u32>, String> {
    Ok(core.state.pending_network_requests.counts_snapshot().await)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitDecision {
    request_id: String,
    decision: NetworkAccessDecision,
}

pub async fn submit_decision(core: Core, params: SubmitDecision) -> Result<(), String> {
    let SubmitDecision {
        request_id,
        decision,
    } = params;
    let host = core.host.as_ref();
    resolve_network_request(
        &core.state,
        &request_id,
        decision,
        |workspace_id, remaining| {
            publish_resolved(
                host,
                ApprovalKind::NetworkAccess,
                &request_id,
                workspace_id.as_deref(),
                remaining,
            );
        },
        |request, pending| {
            publish_requested(host, ApprovalRequest::NetworkAccess(request), pending);
        },
    )
    .await
}

/// Delivers `decision` to the tool waiting on `request_id`, saving an
/// “Always” first. A decision that does not fit the request is refused and
/// the request stays pending. `left_queue` gets the workspace and its
/// pending count once the request has left the queue; when the save fails,
/// the request goes back on the queue, `back_on_queue` gets it, and the
/// error is returned.
async fn resolve_network_request(
    state: &AppState,
    request_id: &str,
    decision: NetworkAccessDecision,
    left_queue: impl FnOnce(Option<String>, u32),
    back_on_queue: impl FnOnce(&NetworkAccessRequest, u32),
) -> Result<(), String> {
    let pending = &state.pending_network_requests;
    let Some(request) = pending.request(request_id).await else {
        return Err(no_pending_request(request_id));
    };
    let (decision, grant) = validate_decision(&request, decision)?;
    let Some((entry, remaining)) = pending.take(request_id).await else {
        return Err(no_pending_request(request_id));
    };
    if let NetworkAccessDecision::AllowAlways { entry: allowed } = &decision {
        let saved = match (
            entry.workspace_id.as_deref(),
            entry.request.agent_id.as_deref(),
        ) {
            (Some(workspace_id), Some(agent_id)) => match &grant {
                Some(grant) => persist_local_port(state, workspace_id, agent_id, grant),
                None => persist_network_allow(state, workspace_id, agent_id, allowed),
            },
            _ => Err("no agent to save it on; allow it for this run instead".to_string()),
        };
        if let Err(error) = saved {
            tracing::warn!("Could not save `{allowed}` on the agent: {error}");
            let request = entry.request.clone();
            match pending.restore(entry).await {
                Some(count) => back_on_queue(&request, count),
                None => left_queue(request.workspace_id, remaining),
            }
            return Err(format!("Could not save `{allowed}`: {error}"));
        }
    }
    left_queue(entry.workspace_id.clone(), remaining);
    let _ = entry.sender.send(PendingNetworkOutcome::Decision(decision));
    Ok(())
}

fn no_pending_request(request_id: &str) -> String {
    format!("No pending network access request `{request_id}` (already resolved or cleared)")
}

/// An “Always” entry must be one [`approved_entry`] accepts (stored in the
/// matcher's form). For a port on this computer it must name that port,
/// is delivered as `localhost:<port>`, and comes with the grant to save,
/// taken from the listener the card showed. A denial reason is trimmed and
/// bounded.
fn validate_decision(
    request: &NetworkAccessRequest,
    decision: NetworkAccessDecision,
) -> Result<(NetworkAccessDecision, Option<LocalPortGrant>), String> {
    let local = request
        .local_listener
        .as_ref()
        .map(LocalListenerCard::snapshot);
    match decision {
        NetworkAccessDecision::AllowRun => Ok((decision, None)),
        NetworkAccessDecision::AllowAlways { entry } => match local.zip(request.port) {
            Some((local, port)) => {
                if parse_local_port(&entry) != Ok(Some(port)) {
                    return Err(format!(
                        "`{entry}` is not port {port} on this computer, which is what \
                         “Always” saves."
                    ));
                }
                let grant = local.always_grant(port)?;
                let entry = format!("{LOCALHOST}:{port}");
                Ok((NetworkAccessDecision::AllowAlways { entry }, Some(grant)))
            }
            // Only a request made with the listener on the port can save
            // one; a host entry for this computer would be a stored no-op.
            None if is_local_name(&request.host) => Err(format!(
                "`{}` is this computer; “Always” saves one of its ports from a request \
                 that names it.",
                request.host
            )),
            None => {
                let entry = approved_entry(&request.host, &entry)?.normalized();
                Ok((NetworkAccessDecision::AllowAlways { entry }, None))
            }
        },
        NetworkAccessDecision::Deny { reason } => Ok((
            NetworkAccessDecision::Deny {
                reason: match reason {
                    Some(reason) => normalize_reason(&reason)?,
                    None => None,
                },
            },
            None,
        )),
    }
}

/// Adds `entry` to the agent's allow list where its settings live (see
/// [`persist_on_agent`]). Idempotent: an entry already on the list changes
/// nothing.
pub fn persist_network_allow(
    state: &AppState,
    workspace_id: &str,
    agent_id: &str,
    entry: &str,
) -> Result<(), String> {
    let entry = &parse_entry(entry)
        .map_err(|reason| format!("`{entry}` is not a valid host entry: {reason}"))?
        .normalized();
    persist_on_agent(state, workspace_id, agent_id, |policy| {
        add_allow_entry(policy, entry)
    })
}

/// Adds `grant` to the agent's local ports where its settings live (see
/// [`persist_on_agent`]). Idempotent: a grant already listed changes
/// nothing.
fn persist_local_port(
    state: &AppState,
    workspace_id: &str,
    agent_id: &str,
    grant: &LocalPortGrant,
) -> Result<(), String> {
    grant.check()?;
    persist_on_agent(state, workspace_id, agent_id, |policy| {
        add_local_port(policy, grant)
    })
}

/// Applies `add` to the agent's network policy where its settings live: a
/// teammate's shared definition, as its ask-first list (network access is
/// about the agent's job, not this project), or the workspace's Main.
/// When `add` reports a change, the write marks the agent changed (the
/// definition's revision, the Main's `updated_at`), so a settings form
/// opened before it cannot save over it.
fn persist_on_agent(
    state: &AppState,
    workspace_id: &str,
    agent_id: &str,
    add: impl Fn(&mut NetworkPolicy) -> bool,
) -> Result<(), String> {
    let root = state
        .workspace_root(workspace_id)
        .ok_or_else(|| format!("Workspace not found: {workspace_id}"))?;
    let workspace = workspace_config::load(&root).map_err(|e| e.to_string())?;
    if let Some(assignment) = workspace.assignment(agent_id) {
        return crate::commands::global_agents::update_definition(
            state,
            &assignment.agent_definition_id,
            |definition| {
                let behavior = &mut definition.behavior;
                if add(&mut behavior.execution.sandbox.network_access) {
                    definition.revision += 1;
                    behavior.updated_at = chrono::Utc::now().timestamp_millis();
                }
            },
        );
    }

    state.update_workspace_config(workspace_id, |config| {
        let Some(agent) = config
            .main_agent
            .as_mut()
            .filter(|agent| agent.id == agent_id)
        else {
            return Err(format!("Workspace agent not found: {agent_id}"));
        };
        if add(&mut agent.execution.sandbox.network_access) {
            let now = chrono::Utc::now().timestamp_millis();
            agent.touch(now);
            config.updated_at = now;
        }
        Ok(())
    })?;
    Ok(())
}

/// Appends `entry`, in the matcher's form, unless an entry for the same host
/// is already listed (in any form, such as Unicode from an older save).
/// Returns whether the list changed.
fn add_allow_entry(policy: &mut NetworkPolicy, entry: &str) -> bool {
    let listed = policy
        .allow_domains
        .iter()
        .any(|existing| parse_entry(existing).is_ok_and(|existing| existing.normalized() == entry));
    if !listed {
        policy.allow_domains.push(entry.to_string());
    }
    !listed
}

/// Appends `grant` unless the same grant is listed (a user grant under
/// another display name included). Returns whether the list changed.
fn add_local_port(policy: &mut NetworkPolicy, grant: &LocalPortGrant) -> bool {
    let listed = policy
        .local_ports
        .iter()
        .any(|existing| existing.same_grant(grant));
    if !listed {
        policy.local_ports.push(grant.clone());
    }
    !listed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::approvals::network_access::tests::request;
    use crate::assistant::host_tests::{Published, TestHost};
    use crate::commands::path_grants::approval_destination_tests::*;
    use crate::core::methods::tests::call;
    use serde_json::{json, Value};
    use tokio::sync::oneshot;

    fn allow_list(policy: &NetworkPolicy) -> &[String] {
        &policy.allow_domains
    }

    // --- deciding --------------------------------------------------------

    async fn decide(
        fixture: &Fixture,
        request: &NetworkAccessRequest,
        decision: NetworkAccessDecision,
    ) -> Result<NetworkAccessDecision, String> {
        let pending = &fixture.state.pending_network_requests;
        let (rx, _) = pending.register(request.clone(), "run-1".into()).await;
        resolve_network_request(
            &fixture.state,
            &request.request_id,
            decision,
            |_, _| {},
            |_, _| panic!("the request stays off the queue"),
        )
        .await?;
        match rx.await {
            Ok(PendingNetworkOutcome::Decision(decision)) => Ok(decision),
            other => panic!("expected a decision, got {other:?}"),
        }
    }

    fn main_allow_list(fixture: &Fixture) -> Vec<String> {
        let main = fixture.config().main_agent.expect("main");
        allow_list(&main.execution.sandbox.network_access).to_vec()
    }

    fn definition_allow_list(fixture: &Fixture) -> Vec<String> {
        allow_list(
            &fixture
                .definition()
                .behavior
                .execution
                .sandbox
                .network_access,
        )
        .to_vec()
    }

    #[tokio::test]
    async fn a_teammates_always_edits_the_shared_definition() {
        let fixture = Fixture::new();
        let request = request(
            Some(WORKSPACE_ID),
            Some(ASSIGNMENT_ID),
            "mirror.example.org",
        );

        let delivered = decide(
            &fixture,
            &request,
            NetworkAccessDecision::AllowAlways {
                entry: "*.Example.org".to_string(),
            },
        )
        .await
        .expect("deliver");

        assert_eq!(
            delivered,
            NetworkAccessDecision::AllowAlways {
                entry: "*.example.org".to_string()
            },
            "the tool gets the entry in the matcher's form"
        );
        let definition = fixture.definition();
        assert!(definition_allow_list(&fixture).contains(&"*.example.org".to_string()));
        assert_eq!(
            definition.revision, 2,
            "a stale library form cannot revert it"
        );
        assert!(!main_allow_list(&fixture).contains(&"*.example.org".to_string()));
    }

    #[tokio::test]
    async fn the_mains_always_stays_in_its_workspace() {
        let fixture = Fixture::new();
        let request = request(Some(WORKSPACE_ID), Some(MAIN_ID), "mirror.example.org");

        decide(
            &fixture,
            &request,
            NetworkAccessDecision::AllowAlways {
                entry: "mirror.example.org".to_string(),
            },
        )
        .await
        .expect("deliver");

        assert!(main_allow_list(&fixture).contains(&"mirror.example.org".to_string()));
        assert_eq!(
            fixture.definition().revision,
            1,
            "no shared definition touched"
        );
        let other = fixture.other_config().main_agent.expect("other main");
        assert!(!allow_list(&other.execution.sandbox.network_access)
            .contains(&"mirror.example.org".to_string()));
    }

    #[test]
    fn saving_an_entry_already_listed_changes_nothing() {
        let fixture = Fixture::new();
        for _ in 0..2 {
            persist_network_allow(
                &fixture.state,
                WORKSPACE_ID,
                ASSIGNMENT_ID,
                "mirror.example.org",
            )
            .expect("persist");
        }
        persist_network_allow(
            &fixture.state,
            WORKSPACE_ID,
            ASSIGNMENT_ID,
            "MIRROR.example.org.",
        )
        .expect("persist");
        let listed = definition_allow_list(&fixture);
        assert_eq!(
            listed
                .iter()
                .filter(|entry| entry.as_str() == "mirror.example.org")
                .count(),
            1
        );
        assert_eq!(fixture.definition().revision, 2);
    }

    #[test]
    fn always_saves_punycode_and_finds_a_unicode_entry_already_listed() {
        let fixture = Fixture::new();
        persist_network_allow(&fixture.state, WORKSPACE_ID, MAIN_ID, "Bücher.example")
            .expect("persist");
        assert!(main_allow_list(&fixture).contains(&"xn--bcher-kva.example".to_string()));

        fixture
            .state
            .update_workspace_config(WORKSPACE_ID, |config| {
                let main = config.main_agent.as_mut().expect("main");
                main.execution.sandbox.network_access.allow_domains = vec!["über.example".into()];
                Ok(())
            })
            .expect("an older Unicode save");
        persist_network_allow(&fixture.state, WORKSPACE_ID, MAIN_ID, "xn--ber-goa.example")
            .expect("persist");
        assert_eq!(main_allow_list(&fixture), ["über.example"]);
    }

    #[tokio::test]
    async fn allow_run_and_deny_save_nothing() {
        let fixture = Fixture::new();
        let before_main = main_allow_list(&fixture);
        let before_definition = definition_allow_list(&fixture);
        for (agent, decision) in [
            (ASSIGNMENT_ID, NetworkAccessDecision::AllowRun),
            (MAIN_ID, NetworkAccessDecision::AllowRun),
            (MAIN_ID, NetworkAccessDecision::Deny { reason: None }),
        ] {
            let request = request(Some(WORKSPACE_ID), Some(agent), "mirror.example.org");
            decide(&fixture, &request, decision).await.expect("deliver");
        }
        assert_eq!(main_allow_list(&fixture), before_main);
        assert_eq!(definition_allow_list(&fixture), before_definition);
        assert_eq!(fixture.definition().revision, 1);
    }

    #[tokio::test]
    async fn a_wider_entry_is_refused_and_the_request_stays_pending() {
        let fixture = Fixture::new();
        let request = request(Some(WORKSPACE_ID), Some(MAIN_ID), "mirror.example.org");
        let pending = &fixture.state.pending_network_requests;
        let (mut rx, _) = pending.register(request.clone(), "run-1".into()).await;

        for entry in ["*.org", "example.org", "*.other.org"] {
            let error = resolve_network_request(
                &fixture.state,
                &request.request_id,
                NetworkAccessDecision::AllowAlways {
                    entry: entry.to_string(),
                },
                |_, _| panic!("the request stays on the queue"),
                |_, _| panic!("the request never left the queue"),
            )
            .await
            .expect_err("refused");
            assert!(error.contains(entry), "{error}");
        }

        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(pending.list_for_workspace(WORKSPACE_ID).await.len(), 1);
        assert!(!main_allow_list(&fixture).contains(&"*.org".to_string()));
    }

    /// The tool is released only once “Always” is on disk: when the save
    /// fails, the tool keeps waiting and the card can be answered again.
    #[tokio::test]
    async fn an_always_that_cannot_be_saved_does_not_release_the_tool() {
        let fixture = Fixture::new();
        // No agent by this id: the save fails.
        let request = request(Some(WORKSPACE_ID), Some("nobody"), "mirror.example.org");
        let pending = &fixture.state.pending_network_requests;
        let (mut rx, _) = pending.register(request.clone(), "run-1".into()).await;
        let mut left = Vec::new();
        let mut back = Vec::new();

        let error = resolve_network_request(
            &fixture.state,
            &request.request_id,
            NetworkAccessDecision::AllowAlways {
                entry: "mirror.example.org".to_string(),
            },
            |workspace, remaining| left.push((workspace, remaining)),
            |request, count| back.push((request.request_id.clone(), count)),
        )
        .await
        .expect_err("the save fails");

        assert!(error.contains("nobody"), "{error}");
        assert!(left.is_empty());
        assert_eq!(back, [(request.request_id.clone(), 1)]);
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        resolve_network_request(
            &fixture.state,
            &request.request_id,
            NetworkAccessDecision::AllowRun,
            |workspace, remaining| left.push((workspace, remaining)),
            |_, _| panic!("the request stays off the queue"),
        )
        .await
        .expect("allow this run");
        assert_eq!(left, [(Some(WORKSPACE_ID.to_string()), 0)]);
        assert!(matches!(
            rx.await,
            Ok(PendingNetworkOutcome::Decision(
                NetworkAccessDecision::AllowRun
            ))
        ));
    }

    #[tokio::test]
    async fn the_window_lists_and_answers_a_network_request_by_method_name() {
        let fixture = Fixture::new();
        let host = TestHost::without_user();
        let core = Core {
            state: fixture.state.clone(),
            host: host.clone(),
        };
        // No agent by this id: “Always” cannot be saved.
        let request = request(Some(WORKSPACE_ID), Some("nobody"), "mirror.example.org");
        let id = &request.request_id;
        let pending = &fixture.state.pending_network_requests;
        let (rx, _) = pending.register(request.clone(), "run-1".into()).await;
        let submit = |decision: Value| {
            call(
                &core,
                "submit_network_access_decision",
                json!({ "requestId": id, "decision": decision }),
            )
        };

        assert_eq!(
            call(
                &core,
                "list_pending_network_access_requests",
                json!({ "workspaceId": WORKSPACE_ID }),
            )
            .await,
            Ok(json!([request]))
        );
        assert_eq!(
            call(&core, "list_pending_network_access_counts", json!({})).await,
            Ok(json!({ WORKSPACE_ID: 1 }))
        );

        let always = json!({ "kind": "allowAlways", "entry": "mirror.example.org" });
        submit(always).await.expect_err("the save fails");
        let mut published = vec![Published::Requested(
            ApprovalKind::NetworkAccess,
            id.clone(),
            1,
        )];
        assert_eq!(host.published(), published);

        let run = json!({ "kind": "allowRun" });
        assert_eq!(submit(run.clone()).await, Ok(Value::Null));
        assert!(matches!(
            rx.await,
            Ok(PendingNetworkOutcome::Decision(
                NetworkAccessDecision::AllowRun
            ))
        ));
        published.push(Published::Resolved(
            ApprovalKind::NetworkAccess,
            id.clone(),
            Some(WORKSPACE_ID.to_string()),
            0,
        ));
        assert_eq!(host.published(), published);

        assert_eq!(
            submit(run).await,
            Err(json!(format!(
                "No pending network access request `{id}` (already resolved or cleared)"
            )))
        );
        assert_eq!(host.published(), published, "nothing left the queue twice");
    }

    /// Nothing would be saved, so “Always” is refused rather than reported
    /// as saved; the request stays answerable.
    #[tokio::test]
    async fn an_always_without_an_agent_is_refused_and_stays_pending() {
        let fixture = Fixture::new();
        let request = request(Some(WORKSPACE_ID), None, "mirror.example.org");
        let pending = &fixture.state.pending_network_requests;
        let (mut rx, _) = pending.register(request.clone(), "run-1".into()).await;
        let mut back = Vec::new();

        let error = resolve_network_request(
            &fixture.state,
            &request.request_id,
            NetworkAccessDecision::AllowAlways {
                entry: "mirror.example.org".to_string(),
            },
            |_, _| panic!("the request stays on the queue"),
            |request, count| back.push((request.request_id.clone(), count)),
        )
        .await
        .expect_err("nothing to save on");

        assert!(error.contains("no agent"), "{error}");
        assert_eq!(back, [(request.request_id.clone(), 1)]);
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    /// A save that fails after the tool stopped waiting leaves the queue
    /// instead of showing a card nobody waits on.
    #[tokio::test]
    async fn a_failed_save_whose_tool_is_gone_does_not_requeue() {
        let fixture = Fixture::new();
        let request = request(Some(WORKSPACE_ID), Some("nobody"), "mirror.example.org");
        let pending = &fixture.state.pending_network_requests;
        let (rx, _) = pending.register(request.clone(), "run-1".into()).await;
        drop(rx);
        let mut left = Vec::new();

        resolve_network_request(
            &fixture.state,
            &request.request_id,
            NetworkAccessDecision::AllowAlways {
                entry: "mirror.example.org".to_string(),
            },
            |workspace, remaining| left.push((workspace, remaining)),
            |_, _| panic!("no card for a tool that stopped waiting"),
        )
        .await
        .expect_err("the save fails");

        assert_eq!(left, [(Some(WORKSPACE_ID.to_string()), 0)]);
        assert!(pending.list_for_workspace(WORKSPACE_ID).await.is_empty());
    }

    #[tokio::test]
    async fn a_denial_reason_reaches_the_tool_error_and_is_not_saved() {
        let fixture = Fixture::new();
        let request = request(Some(WORKSPACE_ID), Some(MAIN_ID), "mirror.example.org");
        let before = serde_json::to_value(fixture.config().main_agent).unwrap();

        let delivered = decide(
            &fixture,
            &request,
            NetworkAccessDecision::Deny {
                reason: Some("  use the internal mirror ".to_string()),
            },
        )
        .await
        .expect("deliver");
        let NetworkAccessDecision::Deny { reason } = delivered else {
            panic!("expected a denial");
        };

        assert_eq!(
            crate::assistant::tools::local::network_denied_message(
                "mirror.example.org",
                reason.as_deref()
            ),
            "User denied network access to `mirror.example.org`. Reason: use the internal mirror."
        );
        let config = fixture.config();
        assert_eq!(serde_json::to_value(&config.main_agent).unwrap(), before);
        let saved = serde_json::to_string(&config).unwrap();
        assert!(!saved.contains("internal mirror"));
    }

    #[test]
    fn the_request_states_where_always_is_saved_and_what_it_may_widen_to() {
        let fixture = Fixture::new();
        let ask = |agent: &str, host: &str| {
            NetworkAccessRequest::for_agent(
                &fixture.state,
                Some(WORKSPACE_ID.to_string()),
                Some(agent.to_string()),
                host.to_string(),
                Some(443),
                "fixtures".to_string(),
                Vec::new(),
            )
        };
        let teammate = ask(ASSIGNMENT_ID, "mirror.example.org");
        assert_eq!(teammate.agent_name.as_deref(), Some("Reviewer"));
        assert!(teammate.persists_to_shared_agent);
        assert_eq!(teammate.also_affects_workspaces.len(), 1);
        assert_eq!(
            teammate.suggested_wildcard.as_deref(),
            Some("*.example.org")
        );

        let main = ask(MAIN_ID, "example.org");
        assert!(main.agent_name.is_some_and(|name| !name.is_empty()));
        assert!(!main.persists_to_shared_agent);
        assert!(main.also_affects_workspaces.is_empty());
        assert_eq!(main.suggested_wildcard, None);
    }

    // --- ports on this computer ------------------------------------------

    #[cfg(target_os = "linux")]
    mod local_ports {
        use super::*;
        use crate::assistant::approvals::network_access::LocalSnapshot;
        use crate::assistant::network::local_listener::{Holder, Listener, Program, RunOnly};

        /// In every command line: the card shows it, nothing saves it.
        const SECRET: &str = "secret-host";

        fn own_uid() -> u32 {
            // SAFETY: geteuid has no preconditions and cannot fail.
            unsafe { libc::geteuid() }
        }

        fn ssh() -> Listener {
            Listener::Program(Program {
                exe: "/usr/bin/ssh".to_string(),
                pid: 4321,
                cmdline: format!("ssh -N -L 5432:db:5432 {SECRET}"),
                interpreter: false,
                started_by: None,
            })
        }

        fn postgres() -> Listener {
            Listener::OtherUser {
                uid: own_uid().wrapping_add(1),
                name: "postgres".to_string(),
                sockets: vec![11],
            }
        }

        fn run_only(reason: RunOnly) -> Listener {
            Listener::RunOnly {
                reason,
                sockets: vec![11],
                holders: vec![Holder {
                    pid: 77,
                    exe: "/usr/bin/rootlessport".to_string(),
                    cmdline: format!("rootlessport {SECRET}"),
                }],
                started_by: None,
            }
        }

        fn card(listener: &Listener) -> LocalListenerCard {
            LocalListenerCard::of(listener).expect("a card")
        }

        /// The request for port 5432, as `net_request_access` makes it.
        fn local_request(
            fixture: &Fixture,
            agent: &str,
            listener: &Listener,
        ) -> NetworkAccessRequest {
            NetworkAccessRequest::for_local_port(
                &fixture.state,
                Some(WORKSPACE_ID.to_string()),
                Some(agent.to_string()),
                5432,
                "tests".to_string(),
                Vec::new(),
                card(listener),
            )
        }

        fn always(entry: &str) -> NetworkAccessDecision {
            NetworkAccessDecision::AllowAlways {
                entry: entry.to_string(),
            }
        }

        async fn decide_local(
            fixture: &Fixture,
            request: &NetworkAccessRequest,
            decision: NetworkAccessDecision,
        ) -> Result<NetworkAccessDecision, String> {
            let pending = &fixture.state.pending_network_requests;
            let (rx, _) = pending.register(request.clone(), "run-1".into()).await;
            resolve_network_request(
                &fixture.state,
                &request.request_id,
                decision,
                |_, _| {},
                |_, _| panic!("the request stays off the queue"),
            )
            .await?;
            match rx.await {
                Ok(PendingNetworkOutcome::Decision(decision)) => Ok(decision),
                other => panic!("expected a decision, got {other:?}"),
            }
        }

        fn main_policy(fixture: &Fixture) -> NetworkPolicy {
            fixture
                .config()
                .main_agent
                .expect("main")
                .execution
                .sandbox
                .network_access
        }

        fn definition_policy(fixture: &Fixture) -> NetworkPolicy {
            fixture
                .definition()
                .behavior
                .execution
                .sandbox
                .network_access
        }

        #[test]
        fn the_card_shows_the_listener_and_the_snapshot_keeps_no_command_line() {
            assert_eq!(LocalListenerCard::of(&Listener::Nothing), None);
            assert_eq!(LocalListenerCard::of(&Listener::Clai), None);

            let shown = card(&ssh());
            assert_eq!(
                shown.snapshot(),
                &LocalSnapshot::Program {
                    exe: "/usr/bin/ssh".to_string()
                }
            );
            assert_eq!(
                serde_json::to_value(&shown).unwrap(),
                serde_json::json!({
                    "kind": "program",
                    "pid": 4321,
                    "exe": "/usr/bin/ssh",
                    "commandLine": format!("ssh -N -L 5432:db:5432 {SECRET}"),
                    "interpreter": false,
                })
            );
            let shown = card(&run_only(RunOnly::OtherNamespace));
            assert_eq!(
                shown.snapshot(),
                &LocalSnapshot::RunOnly { sockets: vec![11] }
            );
            assert_eq!(
                serde_json::to_value(&shown).unwrap(),
                serde_json::json!({
                    "kind": "runOnly",
                    "reason": "otherNamespace",
                    "holders": [{
                        "pid": 77,
                        "exe": "/usr/bin/rootlessport",
                        "commandLine": format!("rootlessport {SECRET}"),
                    }],
                })
            );
            // The request shows the view only: no snapshot, no sockets.
            let fixture = Fixture::new();
            let asked =
                serde_json::to_value(local_request(&fixture, MAIN_ID, &postgres())).unwrap();
            assert_eq!(asked["host"], "localhost");
            assert_eq!(asked["port"], 5432);
            assert_eq!(
                asked["localListener"],
                serde_json::json!({
                    "kind": "otherUser",
                    "uid": own_uid().wrapping_add(1),
                    "userName": "postgres",
                })
            );
            assert_eq!(asked["suggestedWildcard"], serde_json::Value::Null);
            let host = serde_json::to_value(request(None, None, "example.org")).unwrap();
            assert!(host.get("localListener").is_none(), "{host}");
        }

        #[test]
        fn the_card_says_who_started_the_listener_and_the_snapshot_ignores_it() {
            use crate::assistant::network::spawn_roots::StartedBy;
            let started = |listener: Listener, by: StartedBy| match listener {
                Listener::Program(program) => Listener::Program(Program {
                    started_by: Some(by),
                    ..program
                }),
                Listener::RunOnly {
                    reason,
                    sockets,
                    holders,
                    ..
                } => Listener::RunOnly {
                    reason,
                    sockets,
                    holders,
                    started_by: Some(by),
                },
                other => other,
            };
            for (by, shown) in [
                (
                    StartedBy::Terminal,
                    serde_json::json!({ "kind": "terminal" }),
                ),
                (
                    StartedBy::App("kitty".to_string()),
                    serde_json::json!({ "kind": "app", "name": "kitty" }),
                ),
                (
                    StartedBy::Agent(Some("Ana".to_string())),
                    serde_json::json!({ "kind": "agent", "name": "Ana" }),
                ),
                (
                    StartedBy::Agent(None),
                    serde_json::json!({ "kind": "agent" }),
                ),
                (
                    StartedBy::McpServer("browser".to_string()),
                    serde_json::json!({ "kind": "mcpServer", "name": "browser" }),
                ),
            ] {
                for listener in [ssh(), run_only(RunOnly::OtherNamespace)] {
                    let labelled = card(&started(listener.clone(), by.clone()));
                    assert_eq!(labelled.snapshot(), card(&listener).snapshot(), "{by:?}");
                    let view = serde_json::to_value(&labelled).unwrap();
                    assert_eq!(view["startedBy"], shown, "{view}");
                    let mut unlabelled = view.clone();
                    unlabelled.as_object_mut().unwrap().remove("startedBy");
                    assert_eq!(unlabelled, serde_json::to_value(card(&listener)).unwrap());
                }
            }
        }

        #[tokio::test]
        async fn a_teammates_always_saves_the_program_the_card_showed() {
            let fixture = Fixture::new();
            let before = definition_policy(&fixture).allow_domains;

            let delivered = decide_local(
                &fixture,
                &local_request(&fixture, ASSIGNMENT_ID, &ssh()),
                always("127.0.0.1:5432"),
            )
            .await
            .expect("deliver");

            assert_eq!(delivered, always("localhost:5432"));
            let saved = definition_policy(&fixture);
            assert_eq!(
                saved.local_ports,
                [LocalPortGrant::Program {
                    port: 5432,
                    program: "/usr/bin/ssh".to_string(),
                }]
            );
            assert_eq!(saved.allow_domains, before, "no host entry");
            assert_eq!(fixture.definition().revision, 2);
            let stored = serde_json::to_string(&fixture.definition()).unwrap();
            assert!(!stored.contains(SECRET), "{stored}");
            assert!(main_policy(&fixture).local_ports.is_empty());
        }

        #[tokio::test]
        async fn the_mains_always_saves_another_users_service_once() {
            let fixture = Fixture::new();
            for _ in 0..2 {
                decide_local(
                    &fixture,
                    &local_request(&fixture, MAIN_ID, &postgres()),
                    always("localhost:5432"),
                )
                .await
                .expect("deliver");
            }
            assert_eq!(
                main_policy(&fixture).local_ports,
                [LocalPortGrant::User {
                    port: 5432,
                    uid: own_uid().wrapping_add(1),
                    user: Some("postgres".to_string()),
                }]
            );
            assert_eq!(fixture.definition().revision, 1, "no shared definition");
        }

        /// Only “Allow this run” fits a listener no grant can name, a
        /// service of the user CLAI runs as included.
        #[tokio::test]
        async fn always_for_a_run_only_listener_is_refused_and_stays_pending() {
            let fixture = Fixture::new();
            let pending = &fixture.state.pending_network_requests;
            for listener in [
                run_only(RunOnly::Unseen),
                run_only(RunOnly::OtherNamespace),
                run_only(RunOnly::Replaced),
                Listener::OtherUser {
                    uid: own_uid(),
                    name: "me".to_string(),
                    sockets: vec![11],
                },
            ] {
                let request = local_request(&fixture, MAIN_ID, &listener);
                let (mut rx, _) = pending.register(request.clone(), "run-1".into()).await;
                let error = resolve_network_request(
                    &fixture.state,
                    &request.request_id,
                    always("localhost:5432"),
                    |_, _| panic!("the request stays on the queue"),
                    |_, _| panic!("the request never left the queue"),
                )
                .await
                .expect_err("refused");
                assert!(error.contains("this run only"), "{listener:?}: {error}");
                assert!(matches!(
                    rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                assert!(pending.request(&request.request_id).await.is_some());

                resolve_network_request(
                    &fixture.state,
                    &request.request_id,
                    NetworkAccessDecision::AllowRun,
                    |_, _| {},
                    |_, _| panic!("the request stays off the queue"),
                )
                .await
                .expect("allow this run");
                assert!(matches!(
                    rx.await,
                    Ok(PendingNetworkOutcome::Decision(
                        NetworkAccessDecision::AllowRun
                    ))
                ));
            }
            assert!(main_policy(&fixture).local_ports.is_empty());
        }

        #[tokio::test]
        async fn always_for_a_local_port_saves_only_that_port() {
            let fixture = Fixture::new();
            let pending = &fixture.state.pending_network_requests;
            let asked = local_request(&fixture, MAIN_ID, &ssh());
            let _rx = pending.register(asked.clone(), "run-1".into()).await;
            for entry in [
                "localhost:6379",
                "[::1]:6379",
                "localhost",
                "*.localhost",
                "mirror.example.org",
            ] {
                let error = resolve_network_request(
                    &fixture.state,
                    &asked.request_id,
                    always(entry),
                    |_, _| panic!("the request stays on the queue"),
                    |_, _| panic!("the request never left the queue"),
                )
                .await
                .expect_err("refused");
                assert!(error.contains("port 5432"), "{entry}: {error}");
            }

            // A request for this computer without the listener on the port
            // saves no host entry for it.
            let bare = request(Some(WORKSPACE_ID), Some(MAIN_ID), "localhost");
            let _rx = pending.register(bare.clone(), "run-1".into()).await;
            let error = resolve_network_request(
                &fixture.state,
                &bare.request_id,
                always("localhost"),
                |_, _| panic!("the request stays on the queue"),
                |_, _| panic!("the request never left the queue"),
            )
            .await
            .expect_err("refused");
            assert!(error.contains("this computer"), "{error}");

            let policy = main_policy(&fixture);
            assert!(policy.local_ports.is_empty());
            assert!(!policy
                .allow_domains
                .iter()
                .any(|entry| entry.contains("localhost")));
        }
    }

    #[test]
    fn decisions_parse_from_the_wire() {
        for (wire, decision) in [
            (
                serde_json::json!({ "kind": "allowRun" }),
                NetworkAccessDecision::AllowRun,
            ),
            (
                serde_json::json!({ "kind": "allowAlways", "entry": "*.example.org" }),
                NetworkAccessDecision::AllowAlways {
                    entry: "*.example.org".to_string(),
                },
            ),
            (
                serde_json::json!({ "kind": "deny" }),
                NetworkAccessDecision::Deny { reason: None },
            ),
        ] {
            assert_eq!(
                serde_json::from_value::<NetworkAccessDecision>(wire).unwrap(),
                decision
            );
        }
    }
}
