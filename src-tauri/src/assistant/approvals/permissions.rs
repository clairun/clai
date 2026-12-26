//! Ask-first approval flow.
//!
//! When a Restricted agent runs a command that matches a rule on its
//! ask-first list, the bash tool, instead of running it:
//!
//! 1. Builds a [`PermissionRequest`] listing each row of the command that
//!    matched, with the rule it matched.
//! 2. Registers a [`oneshot::Sender`] in [`PendingApprovals`] keyed by a
//!    fresh request id.
//! 3. Emits [`PERMISSION_REQUEST_EVENT`] to the frontend and emits
//!    [`PERMISSION_ATTENTION_EVENT`] with the new per-workspace count so
//!    the fleet card can render a badge.
//! 4. `.await`s the oneshot until the user decides or the run is cancelled.
//! 5. When the frontend invokes
//!    [`submit_permission_decision`](crate::commands::permissions::submit_permission_decision),
//!    the backend looks up the sender and, for "Always allow", removes the
//!    matched rules from the agent's ask-first list *before* delivering the
//!    decision through the oneshot. The bash tool resumes and either runs
//!    the command or returns an error carrying the user's reason. If that
//!    save fails, the request stays pending and the card shows the error.
//!
//! Sequencing: persistence happens *before* the oneshot delivery so that a
//! crash between user click and command execution still leaves the removal
//! on disk.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use crate::config::workspace_config;
use crate::AppState;

pub const PERMISSION_REQUEST_EVENT: &str = "permissions://request";
pub const PERMISSION_ATTENTION_EVENT: &str = "permissions://attention";
/// Emitted whenever a pending request leaves the queue: a user decision,
/// a cancelled or ended run (reaping a wait orphaned by a CLI transport
/// drop), or a re-asked command superseding the stale request. Every view
/// showing the request drops it on this.
pub const PERMISSION_RESOLVED_EVENT: &str = "permissions://resolved";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub enum PermissionScope {
    /// Persist on the agent. Where that lands depends on which agent: the
    /// workspace's Main keeps it in its own config, while a shared teammate
    /// keeps it on its library definition, so the allowance travels with the
    /// agent to every workspace that assigned it. `PermissionRequest`
    /// carries the destination so the prompt can say which one is happening.
    Agent,
    // Workspace,  // deferred: requires workspace_id plumbing through
    //             // AgentConfig / SessionContext (runner.rs currently
    //             // populates workspace_id with the agent's own id).
}

/// A row of a command that matched an ask-first rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AskFirstRow {
    pub text: String,
    /// The rule on the agent's ask-first list that the row matched.
    pub rule: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PermissionRequest {
    pub request_id: String,
    pub workspace_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    pub command: String,
    pub rows: Vec<AskFirstRow>,
    /// True when "Always allow" edits a shared agent definition rather than
    /// this workspace's Main.
    ///
    /// Removing a rule stops it asking wherever the list lives, so where that
    /// is has to be visible while the user is deciding: for a shared teammate
    /// it is the definition, in force wherever that agent works, including
    /// workspaces that assign it later.
    #[serde(default)]
    pub persists_to_shared_agent: bool,
    /// The other workspaces that decision reaches today. Empty when the agent
    /// is this workspace's Main, or when nobody else has the teammate on their
    /// team yet.
    #[serde(default)]
    pub also_affects_workspaces: Vec<String>,
}

impl PermissionRequest {
    /// Build the request an agent waits on, resolving where "Always allow"
    /// would be saved.
    ///
    /// The destination is derived here rather than passed in, so no call site
    /// can ask for consent without stating its scope.
    pub fn for_agent(
        state: &AppState,
        workspace_id: Option<String>,
        agent_id: Option<String>,
        command: String,
        rows: Vec<AskFirstRow>,
    ) -> Self {
        let reach = match (workspace_id.as_deref(), agent_id.as_deref()) {
            (Some(workspace), Some(agent)) => shared_allowance_reach(state, workspace, agent),
            _ => None,
        };
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id,
            agent_id,
            // Agent display name isn't on the runtime context; the frontend
            // resolves it from agent_id via existing workspace queries.
            agent_name: None,
            command,
            rows,
            persists_to_shared_agent: reach.is_some(),
            also_affects_workspaces: reach.unwrap_or_default(),
        }
    }

    /// The distinct rules the request's rows matched, in order.
    pub fn rules(&self) -> Vec<String> {
        let mut rules: Vec<String> = Vec::new();
        for row in &self.rows {
            if !rules.contains(&row.rule) {
                rules.push(row.rule.clone());
            }
        }
        rules
    }
}

/// Where an "always" decision for this agent is saved, and what else it reaches.
///
/// `None` means the workspace's own Main: its decisions stay local. `Some(list)`
/// means a shared definition, with the list naming the *other* workspaces that
/// have the same teammate on their team right now — possibly empty, which is
/// still a shared save.
pub fn shared_allowance_reach(
    state: &AppState,
    workspace_id: &str,
    agent_id: &str,
) -> Option<Vec<String>> {
    let root = state.workspace_root(workspace_id)?;
    let workspace = workspace_config::load(&root).ok()?;
    let definition_id = workspace.assignment(agent_id)?.agent_definition_id.clone();
    // Copy the locators out before touching the disk: holding the index lock
    // across a read of every workspace config blocks unrelated work for as long
    // as that takes.
    let locators = match state.workspace_index.read() {
        Ok(index) => index.locators_sorted(),
        Err(_) => return Some(Vec::new()),
    };
    Some(
        locators
            .iter()
            .filter(|locator| locator.id != workspace_id)
            .filter_map(|locator| workspace_config::load(&locator.root_path).ok())
            .filter(|other| {
                other
                    .assignments
                    .iter()
                    .any(|assignment| assignment.agent_definition_id == definition_id)
            })
            .map(|other| other.title)
            .collect(),
    )
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AttentionUpdate {
    pub workspace_id: Option<String>,
    pub pending_count: u32,
}

/// The user's answer to an ask-first request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub enum AskFirstDecision {
    /// Run this command only.
    AllowOnce,
    /// Remove the matched rules from the agent's ask-first list, then run it.
    AlwaysAllow,
    /// Do not run it; the reason goes back to the agent in the tool error.
    Deny {
        #[serde(default)]
        #[ts(optional)]
        reason: Option<String>,
    },
}

/// In-memory registry of in-flight approval requests. Each entry holds a
/// oneshot sender used to deliver the user's decisions to the awaiting
/// bash tool.
pub struct PendingApprovals {
    inner: AsyncMutex<PendingInner>,
}

struct PendingInner {
    entries: HashMap<String, PendingEntry>,
    counts: HashMap<Option<String>, u32>,
}

#[derive(Debug)]
pub enum PendingApprovalOutcome {
    Decision(AskFirstDecision),
    Superseded,
}

pub struct PendingEntry {
    pub sender: oneshot::Sender<PendingApprovalOutcome>,
    pub workspace_id: Option<String>,
    /// The run that is awaiting this decision. Used by
    /// [`PendingApprovals::take_superseded`] so a re-asked command (after
    /// a CLI transport drop orphaned the original request) replaces the
    /// stale entry instead of stacking a duplicate card.
    pub run_id: String,
    /// The original request payload as emitted to the frontend. Stored
    /// so that components that mount after the event fired can still
    /// discover the request via [`list_pending_permission_requests`](crate::commands::permissions::list_pending_permission_requests).
    pub request: PermissionRequest,
}

pub struct SupersededApproval {
    pub request_id: String,
    pub workspace_id: Option<String>,
    pub remaining: u32,
}

impl PendingApprovals {
    pub fn new() -> Self {
        Self {
            inner: AsyncMutex::new(PendingInner {
                entries: HashMap::new(),
                counts: HashMap::new(),
            }),
        }
    }

    /// Registers a new pending approval. The caller supplies the full
    /// [`PermissionRequest`] payload (including a freshly-generated
    /// `request_id` and the matched rows), which is also stored so that
    /// late-mounting frontend components can re-discover it via
    /// [`list_pending_permission_requests`](crate::commands::permissions::list_pending_permission_requests). Returns a receiver for
    /// the bash handler to `.await` and the new pending-count for the
    /// workspace (for the attention badge).
    pub async fn register(
        &self,
        request: PermissionRequest,
        run_id: String,
    ) -> (oneshot::Receiver<PendingApprovalOutcome>, u32) {
        let (tx, rx) = oneshot::channel();
        let mut inner = self.inner.lock().await;
        let request_id = request.request_id.clone();
        let workspace_id = request.workspace_id.clone();
        inner.entries.insert(
            request_id,
            PendingEntry {
                sender: tx,
                workspace_id: workspace_id.clone(),
                run_id,
                request,
            },
        );
        let entry = inner.counts.entry(workspace_id).or_insert(0);
        *entry += 1;
        let count = *entry;
        (rx, count)
    }

    /// Returns clones of all currently-pending requests for a given
    /// workspace. Used to seed the inline approval card when a
    /// conversation view mounts after the original event fired.
    pub async fn list_for_workspace(&self, workspace_id: &str) -> Vec<PermissionRequest> {
        let inner = self.inner.lock().await;
        inner
            .entries
            .values()
            .filter(|entry| entry.workspace_id.as_deref() == Some(workspace_id))
            .map(|entry| entry.request.clone())
            .collect()
    }

    /// Returns the pending-count per workspace id. Workspace-less requests
    /// (the `None` bucket) are dropped since the consumer keys by id.
    pub async fn counts_snapshot(&self) -> HashMap<String, u32> {
        let inner = self.inner.lock().await;
        inner
            .counts
            .iter()
            .filter_map(|(workspace, count)| workspace.as_ref().map(|id| (id.clone(), *count)))
            .collect()
    }

    /// Drops every pending entry belonging to `workspace_id` and clears
    /// its count. Used by `workspace_delete` so requests scoped to a
    /// just-deleted workspace don't linger in memory until restart.
    /// Cancels the runs awaiting those entries before dropping their
    /// senders, then returns the cancelled run ids. Channel closure is
    /// reserved for cancellation/teardown; supersede is delivered as an
    /// explicit [`PendingApprovalOutcome::Superseded`].
    pub async fn purge_workspace_canceling_runs<F>(
        &self,
        workspace_id: &str,
        mut cancel_run: F,
    ) -> Vec<String>
    where
        F: FnMut(&str),
    {
        let mut inner = self.inner.lock().await;
        let to_remove: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.workspace_id.as_deref() == Some(workspace_id))
            .map(|(id, _)| id.clone())
            .collect();
        let mut run_ids = Vec::with_capacity(to_remove.len());
        for id in &to_remove {
            if let Some(entry) = inner.entries.get(id) {
                run_ids.push(entry.run_id.clone());
            }
        }
        run_ids.sort();
        run_ids.dedup();
        for run_id in &run_ids {
            cancel_run(run_id);
        }
        for id in to_remove {
            inner.entries.remove(&id);
        }
        inner.counts.remove(&Some(workspace_id.to_string()));
        run_ids
    }

    /// Removes the pending entry and decrements its workspace count.
    /// Returns the entry and the post-decrement workspace count (for
    /// emitting attention).
    pub async fn take(&self, request_id: &str) -> Option<(PendingEntry, u32)> {
        let mut inner = self.inner.lock().await;
        let entry = inner.entries.remove(request_id)?;
        let count = match inner.counts.get_mut(&entry.workspace_id) {
            Some(n) if *n > 0 => {
                *n -= 1;
                let v = *n;
                if v == 0 {
                    inner.counts.remove(&entry.workspace_id);
                }
                v
            }
            _ => 0,
        };
        Some((entry, count))
    }

    /// Puts back an entry [`take`](Self::take) removed, unless the tool
    /// stopped waiting on it meanwhile. Returns the workspace pending count
    /// once the entry is pending again, or none when it is not.
    pub async fn restore(&self, entry: PendingEntry) -> Option<u32> {
        let mut inner = self.inner.lock().await;
        // Checked under the lock: a waiter dropped later reaps the entry
        // through `take` once this returns.
        if entry.sender.is_closed() {
            return None;
        }
        let count = inner.counts.entry(entry.workspace_id.clone()).or_insert(0);
        *count += 1;
        let count = *count;
        inner
            .entries
            .insert(entry.request.request_id.clone(), entry);
        Some(count)
    }

    /// Removes every pending entry for the same run + command and returns
    /// each with the post-removal workspace count. Called by the bash
    /// approval flow right before registering a fresh request: when a CLI
    /// transport drop orphans an in-flight approval and the model re-asks
    /// the same command, the stale entry (and its UI card) is replaced by
    /// the fresh one instead of lingering next to it. The stale waiter is
    /// woken with an explicit supersede outcome, not by dropping its
    /// channel, so unrelated teardown cannot masquerade as supersede.
    pub async fn take_superseded(&self, run_id: &str, command: &str) -> Vec<SupersededApproval> {
        let mut inner = self.inner.lock().await;
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.run_id == run_id && entry.request.command == command)
            .map(|(id, _)| id.clone())
            .collect();
        let mut taken = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(entry) = inner.entries.remove(&id) else {
                continue;
            };
            let request_id = entry.request.request_id.clone();
            let workspace_id = entry.workspace_id.clone();
            let count = match inner.counts.get_mut(&entry.workspace_id) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    let v = *n;
                    if v == 0 {
                        inner.counts.remove(&entry.workspace_id);
                    }
                    v
                }
                _ => 0,
            };
            let _ = entry.sender.send(PendingApprovalOutcome::Superseded);
            taken.push(SupersededApproval {
                request_id,
                workspace_id,
                remaining: count,
            });
        }
        taken
    }
}

impl Default for PendingApprovals {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_parse_from_the_wire() {
        let parse = |json: &str| serde_json::from_str::<AskFirstDecision>(json).unwrap();
        assert_eq!(
            parse(r#"{"kind":"allowOnce"}"#),
            AskFirstDecision::AllowOnce
        );
        assert_eq!(
            parse(r#"{"kind":"alwaysAllow"}"#),
            AskFirstDecision::AlwaysAllow
        );
        assert_eq!(
            parse(r#"{"kind":"deny"}"#),
            AskFirstDecision::Deny { reason: None }
        );
        assert_eq!(
            parse(r#"{"kind":"deny","reason":"not now"}"#),
            AskFirstDecision::Deny {
                reason: Some("not now".into())
            }
        );
    }

    #[test]
    fn request_rules_are_the_distinct_matched_rules() {
        let mut request = fake_request(Some("ws-1"));
        request.rows = vec![
            AskFirstRow {
                text: "git push origin a".into(),
                rule: "git push".into(),
            },
            AskFirstRow {
                text: "rm -f x".into(),
                rule: "rm".into(),
            },
            AskFirstRow {
                text: "git push origin b".into(),
                rule: "git push".into(),
            },
        ];
        assert_eq!(request.rules(), ["git push", "rm"]);
    }

    fn fake_request(workspace_id: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            persists_to_shared_agent: false,
            also_affects_workspaces: Vec::new(),
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: workspace_id.map(str::to_string),
            agent_id: None,
            agent_name: None,
            command: "cmd".to_string(),
            rows: vec![],
        }
    }

    #[tokio::test]
    async fn pending_approvals_register_and_take() {
        let pending = PendingApprovals::new();
        let req = fake_request(Some("ws-1"));
        let id = req.request_id.clone();
        let (_rx, count) = pending.register(req, "run-1".to_string()).await;
        assert_eq!(count, 1);
        let taken = pending.take(&id).await;
        assert!(taken.is_some());
        // Second take is a miss (entry removed).
        assert!(pending.take(&id).await.is_none());
    }

    #[tokio::test]
    async fn pending_approvals_count_increments_and_decrements_via_take() {
        let pending = PendingApprovals::new();
        let req1 = fake_request(Some("ws-1"));
        let req2 = fake_request(Some("ws-1"));
        let id1 = req1.request_id.clone();
        let id2 = req2.request_id.clone();
        let (_rx1, c1) = pending.register(req1, "run-1".to_string()).await;
        let (_rx2, c2) = pending.register(req2, "run-1".to_string()).await;
        assert_eq!(c1, 1);
        assert_eq!(c2, 2);
        let (_, remaining) = pending.take(&id1).await.unwrap();
        assert_eq!(remaining, 1);
        let (_, remaining) = pending.take(&id2).await.unwrap();
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn pending_approvals_list_for_workspace_returns_matching_requests() {
        let pending = PendingApprovals::new();
        let req_a = fake_request(Some("ws-A"));
        let req_b = fake_request(Some("ws-B"));
        let _ = pending.register(req_a.clone(), "run-1".to_string()).await;
        let _ = pending.register(req_b, "run-1".to_string()).await;
        let list = pending.list_for_workspace("ws-A").await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].request_id, req_a.request_id);
    }

    #[tokio::test]
    async fn counts_snapshot_aggregates_by_workspace_and_drops_anon() {
        let pending = PendingApprovals::new();
        let _ = pending
            .register(fake_request(Some("ws-A")), "run-1".to_string())
            .await;
        let _ = pending
            .register(fake_request(Some("ws-A")), "run-1".to_string())
            .await;
        let _ = pending
            .register(fake_request(Some("ws-B")), "run-1".to_string())
            .await;
        let _ = pending
            .register(fake_request(None), "run-1".to_string())
            .await;

        let snapshot = pending.counts_snapshot().await;
        assert_eq!(snapshot.get("ws-A"), Some(&2));
        assert_eq!(snapshot.get("ws-B"), Some(&1));
        assert_eq!(snapshot.len(), 2);
    }

    #[tokio::test]
    async fn take_superseded_removes_only_same_run_and_command() {
        let pending = PendingApprovals::new();
        let stale = fake_request(Some("ws-1")); // command "cmd"
        let stale_id = stale.request_id.clone();
        let mut other_cmd = fake_request(Some("ws-1"));
        other_cmd.command = "different".to_string();
        let other_cmd_id = other_cmd.request_id.clone();
        let other_run = fake_request(Some("ws-1")); // command "cmd", run-2
        let other_run_id = other_run.request_id.clone();
        let (stale_rx, _) = pending.register(stale, "run-1".to_string()).await;
        let _rx2 = pending.register(other_cmd, "run-1".to_string()).await;
        let _rx3 = pending.register(other_run, "run-2".to_string()).await;

        let taken = pending.take_superseded("run-1", "cmd").await;
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].request_id, stale_id);
        assert_eq!(
            taken[0].remaining, 2,
            "two unrelated entries must remain counted"
        );

        // Supersede is explicit; closed channels remain cancellation/teardown.
        assert!(matches!(
            stale_rx.await,
            Ok(PendingApprovalOutcome::Superseded)
        ));

        // Unrelated entries are untouched.
        assert!(pending.take(&other_cmd_id).await.is_some());
        assert!(pending.take(&other_run_id).await.is_some());
    }

    #[tokio::test]
    async fn take_superseded_returns_empty_when_nothing_matches() {
        let pending = PendingApprovals::new();
        let req = fake_request(Some("ws-1"));
        let id = req.request_id.clone();
        let _rx = pending.register(req, "run-1".to_string()).await;

        assert!(pending.take_superseded("run-9", "cmd").await.is_empty());
        assert!(pending.take_superseded("run-1", "other").await.is_empty());
        assert!(pending.take(&id).await.is_some(), "entry must survive");
    }

    #[tokio::test]
    async fn purge_workspace_cancels_run_before_dropping_sender() {
        let pending = PendingApprovals::new();
        let mut rx = pending
            .register(fake_request(Some("ws-1")), "run-1".to_string())
            .await
            .0;

        let run_ids = pending
            .purge_workspace_canceling_runs("ws-1", |run_id| {
                assert_eq!(run_id, "run-1");
                assert!(matches!(
                    rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
            })
            .await;

        assert_eq!(run_ids, vec!["run-1".to_string()]);
        assert!(
            rx.await.is_err(),
            "purge drops the sender after cancellation"
        );
    }
}
