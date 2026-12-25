//! Interactive filesystem-grant approval flow.
//!
//! Parallel to [`super::permissions`] but for *path access* rather
//! than *command prefixes*. When the agent calls `fs_request_grant`, the
//! backend:
//!
//! 1. Builds a [`PathGrantRequest`] (a single path + access level + the
//!    agent's reason for needing it).
//! 2. Registers a [`oneshot::Sender`] in [`PendingPathGrants`] keyed by a
//!    fresh request id, alongside server-resolved metadata (workspace id,
//!    agent id) so the frontend can't redirect persistence.
//! 3. Emits [`PATH_GRANT_REQUEST_EVENT`] to the frontend and
//!    [`PATH_GRANT_ATTENTION_EVENT`] with the new per-workspace count.
//! 4. `.await`s the oneshot until the user decides or the run is cancelled.
//! 5. When the frontend invokes
//!    [`submit_path_grant_decision`](crate::commands::path_grants::submit_path_grant_decision),
//!    the decision is persisted *first* (if `AllowAlways`) by updating the
//!    agent's `execution.filesystem.extra_paths` in the DB, *then*
//!    delivered through the oneshot. The agent resumes; its
//!    `filesystem_grants()` will pick up the persisted grant on the next
//!    `bash_exec` call, and the current run can also see it through the
//!    session-scoped grant container the tool maintains.
//!
//! Sequencing rationale: persist before deliver so a crash between user
//! click and tool resume still leaves the grant on disk. The next session
//! reads it from extra_paths. If the in-flight wait is abandoned before a
//! user decision, the pending request is cleared and the run is stopped so
//! the agent does not continue around a missing human grant.

#![allow(dead_code)]

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use super::permissions::PermissionScope;
use crate::config::FilesystemPathAccess;

pub const PATH_GRANT_REQUEST_EVENT: &str = "path-grants://request";
pub const PATH_GRANT_ATTENTION_EVENT: &str = "path-grants://attention";
/// Emitted whenever a pending path-grant request leaves the queue: a user
/// decision, a cancelled or ended run (reaping a wait orphaned by a CLI
/// transport drop), or a re-asked grant superseding the stale request.
/// Every view showing the request drops it on this.
pub const PATH_GRANT_RESOLVED_EVENT: &str = "path-grants://resolved";

#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PathGrantRequest {
    pub request_id: String,
    pub workspace_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    pub requested_path: String,
    pub requested_access: FilesystemPathAccess,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PathGrantAttentionUpdate {
    pub workspace_id: Option<String>,
    pub pending_count: u32,
}

/// User's response to a `PathGrantRequest`.
///
/// The frontend may narrow `path` (e.g. agent asked for `~/.config`, user
/// approves only `~/.config/gh`) and downgrade `access` (RW → RO). It must
/// never widen — the backend rejects approvals whose path is not equal to
/// or a descendant of the requested path, and whose access is not equal to
/// or weaker than the requested access. This keeps the trust model clear:
/// the modal can ratify or shrink what the agent asked for, never extend.
#[derive(Debug, Clone, Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub enum PathGrantDecision {
    Deny,
    AllowOnce {
        /// May narrow (descendant of requested_path) but not widen.
        path: String,
        /// May downgrade (RW→RO) but not upgrade (RO→RW).
        access: FilesystemPathAccess,
    },
    AllowAlways {
        path: String,
        access: FilesystemPathAccess,
        scope: PermissionScope,
    },
}

impl PathGrantDecision {
    pub fn is_allow(&self) -> bool {
        matches!(
            self,
            PathGrantDecision::AllowOnce { .. } | PathGrantDecision::AllowAlways { .. }
        )
    }
}

pub struct PendingPathGrants {
    inner: AsyncMutex<PendingInner>,
}

struct PendingInner {
    entries: HashMap<String, PendingEntry>,
    counts: HashMap<Option<String>, u32>,
}

#[derive(Debug)]
pub enum PendingPathGrantOutcome {
    Decision(PathGrantDecision),
    Superseded,
}

pub struct PendingEntry {
    pub sender: oneshot::Sender<PendingPathGrantOutcome>,
    pub workspace_id: Option<String>,
    pub agent_id: Option<String>,
    /// The run awaiting this decision. Used by
    /// [`PendingPathGrants::take_superseded`] so a re-asked grant (after a
    /// CLI transport drop orphaned the original request) replaces the
    /// stale entry instead of stacking a duplicate card.
    pub run_id: String,
    pub request: PathGrantRequest,
}

pub struct SupersededPathGrant {
    pub request_id: String,
    pub workspace_id: Option<String>,
    pub remaining: u32,
}

impl PendingPathGrants {
    pub fn new() -> Self {
        Self {
            inner: AsyncMutex::new(PendingInner {
                entries: HashMap::new(),
                counts: HashMap::new(),
            }),
        }
    }

    pub async fn register(
        &self,
        request: PathGrantRequest,
        run_id: String,
    ) -> (oneshot::Receiver<PendingPathGrantOutcome>, u32) {
        let (tx, rx) = oneshot::channel();
        let mut inner = self.inner.lock().await;
        let request_id = request.request_id.clone();
        let workspace_id = request.workspace_id.clone();
        let agent_id = request.agent_id.clone();
        inner.entries.insert(
            request_id,
            PendingEntry {
                sender: tx,
                workspace_id: workspace_id.clone(),
                agent_id,
                run_id,
                request,
            },
        );
        let entry = inner.counts.entry(workspace_id).or_insert(0);
        *entry += 1;
        let count = *entry;
        (rx, count)
    }

    pub async fn list_for_workspace(&self, workspace_id: &str) -> Vec<PathGrantRequest> {
        let inner = self.inner.lock().await;
        inner
            .entries
            .values()
            .filter(|entry| entry.workspace_id.as_deref() == Some(workspace_id))
            .map(|entry| entry.request.clone())
            .collect()
    }

    /// See [`super::permissions::PendingApprovals::counts_snapshot`].
    /// Returns the pending-count per workspace id, dropping the
    /// workspace-less bucket since the consumer keys by id.
    pub async fn counts_snapshot(&self) -> HashMap<String, u32> {
        let inner = self.inner.lock().await;
        inner
            .counts
            .iter()
            .filter_map(|(workspace, count)| workspace.as_ref().map(|id| (id.clone(), *count)))
            .collect()
    }

    /// See [`super::permissions::PendingApprovals::purge_workspace_canceling_runs`].
    /// Same semantics — cancels runs before dropping every pending
    /// path-grant request for the given workspace, clears its count, and
    /// returns the cancelled run ids. Used by `workspace_delete`.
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

    pub async fn request(&self, request_id: &str) -> Option<PathGrantRequest> {
        let inner = self.inner.lock().await;
        inner
            .entries
            .get(request_id)
            .map(|entry| entry.request.clone())
    }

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

    /// See [`super::permissions::PendingApprovals::take_superseded`].
    /// Same semantics for path grants, keyed on run + requested path +
    /// requested access: a fresh registration for the same grant replaces
    /// any stale orphaned entry (and its UI card) instead of stacking a
    /// duplicate. Supersede is explicit; channel closure remains
    /// cancellation/teardown.
    pub async fn take_superseded(
        &self,
        run_id: &str,
        requested_path: &str,
        requested_access: crate::config::FilesystemPathAccess,
    ) -> Vec<SupersededPathGrant> {
        let mut inner = self.inner.lock().await;
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.run_id == run_id
                    && entry.request.requested_path == requested_path
                    && entry.request.requested_access == requested_access
            })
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
            let _ = entry.sender.send(PendingPathGrantOutcome::Superseded);
            taken.push(SupersededPathGrant {
                request_id,
                workspace_id,
                remaining: count,
            });
        }
        taken
    }
}

impl Default for PendingPathGrants {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_register_and_take_round_trip() {
        let pending = PendingPathGrants::new();
        let request = PathGrantRequest {
            request_id: "id-1".to_string(),
            workspace_id: Some("ws".to_string()),
            agent_id: Some("a".to_string()),
            agent_name: None,
            requested_path: "/p".to_string(),
            requested_access: FilesystemPathAccess::ReadOnly,
            reason: "r".to_string(),
        };
        let (_rx, count) = pending.register(request, "run-1".to_string()).await;
        assert_eq!(count, 1);
        let taken = pending.take("id-1").await;
        assert!(taken.is_some());
        let (_, remaining) = taken.unwrap();
        assert_eq!(remaining, 0);
        assert!(pending.take("id-1").await.is_none());
    }

    #[tokio::test]
    async fn pending_list_for_workspace_filters_by_id() {
        let pending = PendingPathGrants::new();
        let mut a = PathGrantRequest {
            request_id: "id-a".to_string(),
            workspace_id: Some("ws-A".to_string()),
            agent_id: None,
            agent_name: None,
            requested_path: "/p".to_string(),
            requested_access: FilesystemPathAccess::ReadOnly,
            reason: "r".to_string(),
        };
        let b = PathGrantRequest {
            request_id: "id-b".to_string(),
            workspace_id: Some("ws-B".to_string()),
            ..a.clone()
        };
        a.request_id = "id-a".to_string();
        let _ = pending.register(a, "run-1".to_string()).await;
        let _ = pending.register(b, "run-1".to_string()).await;
        let list = pending.list_for_workspace("ws-A").await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].request_id, "id-a");
    }

    #[tokio::test]
    async fn take_superseded_matches_run_path_and_access() {
        let pending = PendingPathGrants::new();
        let base = PathGrantRequest {
            request_id: "id-stale".to_string(),
            workspace_id: Some("ws".to_string()),
            agent_id: None,
            agent_name: None,
            requested_path: "/p".to_string(),
            requested_access: FilesystemPathAccess::ReadOnly,
            reason: "r".to_string(),
        };
        let other_access = PathGrantRequest {
            request_id: "id-access".to_string(),
            requested_access: FilesystemPathAccess::ReadWrite,
            ..base.clone()
        };
        let other_path = PathGrantRequest {
            request_id: "id-path".to_string(),
            requested_path: "/q".to_string(),
            ..base.clone()
        };
        let (stale_rx, _) = pending.register(base, "run-1".to_string()).await;
        let _rx2 = pending.register(other_access, "run-1".to_string()).await;
        let _rx3 = pending.register(other_path, "run-1".to_string()).await;

        let taken = pending
            .take_superseded("run-1", "/p", FilesystemPathAccess::ReadOnly)
            .await;
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].request_id, "id-stale");
        assert_eq!(
            taken[0].remaining, 2,
            "unrelated entries must remain counted"
        );

        assert!(matches!(
            stale_rx.await,
            Ok(PendingPathGrantOutcome::Superseded)
        ));
        assert!(pending.take("id-access").await.is_some());
        assert!(pending.take("id-path").await.is_some());

        // A different run never supersedes.
        assert!(pending
            .take_superseded("run-2", "/q", FilesystemPathAccess::ReadOnly)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn purge_workspace_cancels_run_before_dropping_sender() {
        let pending = PendingPathGrants::new();
        let request = PathGrantRequest {
            request_id: "id-1".to_string(),
            workspace_id: Some("ws-1".to_string()),
            agent_id: None,
            agent_name: None,
            requested_path: "/p".to_string(),
            requested_access: FilesystemPathAccess::ReadOnly,
            reason: "r".to_string(),
        };
        let mut rx = pending.register(request, "run-1".to_string()).await.0;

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
