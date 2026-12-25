//! Network access requests.
//!
//! In Allowlist mode an agent that needs a host its lists do not cover calls
//! `net_request_access`. The tool builds a [`NetworkAccessRequest`],
//! registers it in [`PendingNetworkRequests`], emits
//! [`NETWORK_ACCESS_REQUEST_EVENT`] and waits. The card answers through
//! [`submit_network_access_decision`](crate::commands::network_access::submit_network_access_decision):
//!
//! - *Allow this run*: the tool adds the host to the run's lists.
//! - *Always* (the host, or `*.` and its parent domain): the entry is added
//!   to the agent's allow list *before* the tool is released, so a crash in
//!   between still leaves it on disk. A teammate's list is its shared
//!   definition, the Main's is in its workspace, as for ask-first rules. A
//!   save that fails puts the request back on the queue and the card shows
//!   the error.
//! - *Deny*: the optional reason reaches the agent in the tool error and is
//!   not saved.
//!
//! A port on this computer (`localhost:<port>`) is asked as host
//! `localhost` with the port, and the card shows what listens there. The
//! request carries a [`LocalSnapshot`] of that listener beside the card's
//! view, and every answer binds to it, never to what listens when the user
//! answers: *Allow this run* adds the program, another user CLAI cannot see
//! into, or else the sockets, to the run; *Always* saves the program or the
//! other user as a local port grant, and is refused when only this run can
//! be allowed.
//!
//! The flow and the registry mirror the path-grant request
//! ([`super::path_grants`]); the registries are kept apart.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use super::permissions::shared_allowance_reach;
#[cfg(target_os = "linux")]
use crate::assistant::network::local_listener::{Listener, RunOnly};
#[cfg(target_os = "linux")]
use crate::assistant::network::matcher::LOCALHOST;
use crate::assistant::network::matcher::{is_local_name, parent_wildcard};
use crate::assistant::network::run_state::HostLogEntry;
#[cfg(target_os = "linux")]
use crate::assistant::network::run_state::LocalBinding;
#[cfg(target_os = "linux")]
use crate::assistant::network::spawn_roots::StartedBy;
use crate::assistant::workspace_agents::workspace_agent_display_names;
use crate::config::types::LocalPortGrant;
use crate::AppState;

pub const NETWORK_ACCESS_REQUEST_EVENT: &str = "network-access://request";
pub const NETWORK_ACCESS_ATTENTION_EVENT: &str = "network-access://attention";
/// Emitted whenever a pending request leaves the queue: a decision, a
/// cancelled or ended run, or a re-asked request superseding it.
pub const NETWORK_ACCESS_RESOLVED_EVENT: &str = "network-access://resolved";

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NetworkAccessRequest {
    pub request_id: String,
    pub workspace_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    /// As the matcher compares it: lower case, punycode, an IPv6 address
    /// without brackets.
    pub host: String,
    pub port: Option<u16>,
    pub reason: String,
    /// The hosts the run tried so far, for the card's “This run” line.
    pub run_hosts: Vec<HostLogEntry>,
    /// `*.` and the host's parent domain, when the card may offer it.
    pub suggested_wildcard: Option<String>,
    /// True when “Always” edits a shared agent definition rather than this
    /// workspace's Main (see `PermissionRequest`).
    pub persists_to_shared_agent: bool,
    /// The other workspaces that “Always” reaches today.
    pub also_affects_workspaces: Vec<String>,
    /// For a port on this computer (`host` is then `localhost`), what
    /// listens there: the card shows its view, and every answer binds to
    /// its snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<LocalListenerView>")]
    pub local_listener: Option<LocalListenerCard>,
}

impl NetworkAccessRequest {
    /// The request an agent waits on, with where “Always” would be saved.
    pub fn for_agent(
        state: &AppState,
        workspace_id: Option<String>,
        agent_id: Option<String>,
        host: String,
        port: Option<u16>,
        reason: String,
        run_hosts: Vec<HostLogEntry>,
    ) -> Self {
        let (agent_name, reach) = match (workspace_id.as_deref(), agent_id.as_deref()) {
            (Some(workspace), Some(agent)) => (
                workspace_agent_display_names(state, workspace).remove(agent),
                shared_allowance_reach(state, workspace, agent),
            ),
            _ => (None, None),
        };
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id,
            agent_id,
            agent_name,
            suggested_wildcard: parent_wildcard(&host),
            host,
            port,
            reason,
            run_hosts,
            persists_to_shared_agent: reach.is_some(),
            also_affects_workspaces: reach.unwrap_or_default(),
            local_listener: None,
        }
    }

    /// The request an agent waits on for `port` on this computer, with what
    /// listens there.
    #[cfg(target_os = "linux")]
    pub fn for_local_port(
        state: &AppState,
        workspace_id: Option<String>,
        agent_id: Option<String>,
        port: u16,
        reason: String,
        run_hosts: Vec<HostLogEntry>,
        listener: LocalListenerCard,
    ) -> Self {
        Self {
            local_listener: Some(listener),
            ..Self::for_agent(
                state,
                workspace_id,
                agent_id,
                LOCALHOST.to_string(),
                Some(port),
                reason,
                run_hosts,
            )
        }
    }
}

/// What listened on a port of this computer when the card was made: the
/// view the card shows and the snapshot every answer binds to, made
/// together so that neither reaches the registry without the other.
/// Serialised as the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalListenerCard {
    view: LocalListenerView,
    snapshot: LocalSnapshot,
}

impl Serialize for LocalListenerCard {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.view.serialize(serializer)
    }
}

impl LocalListenerCard {
    /// The card for `listener`, or `None` when nothing or CLAI listens: no
    /// card is shown for those.
    #[cfg(target_os = "linux")]
    pub fn of(listener: &Listener) -> Option<Self> {
        let (snapshot, view) = match listener {
            Listener::Nothing | Listener::Clai => return None,
            Listener::Program(program) => (
                LocalSnapshot::Program {
                    exe: program.exe.clone(),
                },
                LocalListenerView::Program {
                    pid: program.pid,
                    exe: program.exe.clone(),
                    command_line: program.cmdline.clone(),
                    interpreter: program.interpreter,
                    started_by: program.started_by.clone().map(Into::into),
                },
            ),
            Listener::OtherUser { uid, name, sockets } => (
                LocalSnapshot::OtherUser {
                    uid: *uid,
                    name: name.clone(),
                    sockets: sockets.clone(),
                },
                LocalListenerView::OtherUser {
                    uid: *uid,
                    user_name: name.clone(),
                },
            ),
            Listener::RunOnly {
                reason,
                sockets,
                holders,
                started_by,
            } => (
                LocalSnapshot::RunOnly {
                    sockets: sockets.clone(),
                },
                LocalListenerView::RunOnly {
                    reason: (*reason).into(),
                    holders: holders
                        .iter()
                        .map(|holder| LocalHolderView {
                            pid: holder.pid,
                            exe: holder.exe.clone(),
                            command_line: holder.cmdline.clone(),
                        })
                        .collect(),
                    started_by: started_by.clone().map(Into::into),
                },
            ),
        };
        Some(Self { view, snapshot })
    }

    pub fn snapshot(&self) -> &LocalSnapshot {
        &self.snapshot
    }
}

/// What listened on a port of this computer when the card was made, as the
/// card shows it. Never sent to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "bindings.ts")]
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only Linux finds what listens on a port")
)]
pub enum LocalListenerView {
    /// One program: “Always” saves its path.
    Program {
        pid: u32,
        exe: String,
        command_line: String,
        /// It runs whatever script, or relays wherever, it is told, so its
        /// path says little about the listener.
        interpreter: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        started_by: Option<LocalStartedBy>,
    },
    /// A service of another user, whose processes CLAI cannot see:
    /// “Always” saves the user.
    OtherUser { uid: u32, user_name: String },
    /// Nothing a saved grant can name: “Allow this run” only.
    RunOnly {
        reason: LocalRunOnlyReason,
        holders: Vec<LocalHolderView>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        started_by: Option<LocalStartedBy>,
    },
}

/// Who started a listener, when CLAI did: shown on the card, never part of
/// what an answer binds to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only Linux finds what listens on a port")
)]
pub enum LocalStartedBy {
    /// A shell in the CLAI terminal.
    Terminal,
    /// An app opened from CLAI, by program name.
    App { name: String },
    /// An agent's shell command.
    Agent {
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        name: Option<String>,
    },
    /// An MCP server CLAI runs, by its configured name.
    McpServer { name: String },
}

/// Why a listener can be allowed for one run only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only Linux finds what listens on a port")
)]
pub enum LocalRunOnlyReason {
    /// CLAI cannot see the processes behind the sockets (they are its own
    /// user's, or CLAI runs in a Flatpak or container).
    Unseen,
    /// A holder runs in a container or another sandbox.
    OtherNamespace,
    /// Different programs hold sockets on the port.
    SeveralPrograms,
    /// The program's file was replaced or deleted since it started.
    Replaced,
    /// The program path is not UTF-8.
    PathNotUtf8,
}

/// A process holding a socket of a run-only listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct LocalHolderView {
    pub pid: u32,
    pub exe: String,
    pub command_line: String,
}

/// What every answer to a request for a port on this computer binds to:
/// what listened when the card was made, never what listens when the user
/// answers. Kept in the request's [`LocalListenerCard`] and never
/// serialised; it holds no command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalSnapshot {
    Program {
        exe: String,
    },
    OtherUser {
        uid: u32,
        name: String,
        sockets: Vec<u64>,
    },
    RunOnly {
        sockets: Vec<u64>,
    },
}

impl LocalSnapshot {
    /// What “Allow this run” lets the run reach: the program, the other
    /// user as “Always” would save it, or else each socket CLAI could not
    /// tie to an owner it may name.
    #[cfg(target_os = "linux")]
    pub fn run_bindings(&self) -> Vec<LocalBinding> {
        match self {
            Self::Program { exe } => vec![LocalBinding::Program(exe.clone())],
            Self::OtherUser { uid, .. } if !is_clai_user(*uid) => vec![LocalBinding::User(*uid)],
            Self::OtherUser { sockets, .. } | Self::RunOnly { sockets } => sockets
                .iter()
                .map(|inode| LocalBinding::Socket(*inode))
                .collect(),
        }
    }

    /// The grant “Always” saves for `port`: the program, or the other user.
    /// Refused when only this run can be allowed, including for a listener
    /// of the user CLAI runs as, which a user grant must never name.
    pub fn always_grant(&self, port: u16) -> Result<LocalPortGrant, String> {
        match self {
            Self::Program { exe } => Ok(LocalPortGrant::Program {
                port,
                program: exe.clone(),
            }),
            Self::OtherUser { uid, name, .. } if !is_clai_user(*uid) => Ok(LocalPortGrant::User {
                port,
                uid: *uid,
                user: Some(name.clone()),
            }),
            _ => Err(format!(
                "Port {port} on this computer can be allowed for this run only: CLAI \
                 cannot name the program listening there."
            )),
        }
    }
}

#[cfg(target_os = "linux")]
impl From<StartedBy> for LocalStartedBy {
    fn from(by: StartedBy) -> Self {
        match by {
            StartedBy::Terminal => Self::Terminal,
            StartedBy::App(name) => Self::App { name },
            StartedBy::Agent(name) => Self::Agent { name },
            StartedBy::McpServer(name) => Self::McpServer { name },
        }
    }
}

#[cfg(target_os = "linux")]
impl From<RunOnly> for LocalRunOnlyReason {
    fn from(reason: RunOnly) -> Self {
        match reason {
            RunOnly::Unseen => Self::Unseen,
            RunOnly::OtherNamespace => Self::OtherNamespace,
            RunOnly::SeveralPrograms => Self::SeveralPrograms,
            RunOnly::Replaced => Self::Replaced,
            RunOnly::PathNotUtf8 => Self::PathNotUtf8,
        }
    }
}

#[cfg(unix)]
fn is_clai_user(uid: u32) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    uid == unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn is_clai_user(_uid: u32) -> bool {
    true
}

/// The user's answer to a [`NetworkAccessRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub enum NetworkAccessDecision {
    /// Allow the host for the rest of this run.
    AllowRun,
    /// Add `entry` to the agent's allow list, and allow it in this run:
    /// the host itself, or `*.` and a parent domain of it that is not a
    /// public suffix (`approved_entry` in the network matcher).
    AllowAlways { entry: String },
    /// The reason goes back to the agent in the tool error.
    Deny {
        #[serde(default)]
        #[ts(optional)]
        reason: Option<String>,
    },
}

#[derive(Debug)]
pub enum PendingNetworkOutcome {
    Decision(NetworkAccessDecision),
    Superseded,
}

pub struct PendingNetworkEntry {
    pub sender: oneshot::Sender<PendingNetworkOutcome>,
    pub workspace_id: Option<String>,
    /// The run waiting on the decision, so a re-asked request supersedes it.
    pub run_id: String,
    pub request: NetworkAccessRequest,
}

pub struct SupersededNetworkRequest {
    pub request_id: String,
    pub workspace_id: Option<String>,
    pub remaining: u32,
}

/// In-flight network access requests, each with the sender its tool waits
/// on, and the pending count per workspace.
#[derive(Default)]
pub struct PendingNetworkRequests {
    inner: AsyncMutex<PendingInner>,
}

#[derive(Default)]
struct PendingInner {
    entries: HashMap<String, PendingNetworkEntry>,
    counts: HashMap<Option<String>, u32>,
}

impl PendingInner {
    /// Removes the entry and returns it with its workspace's new count.
    fn remove(&mut self, request_id: &str) -> Option<(PendingNetworkEntry, u32)> {
        let entry = self.entries.remove(request_id)?;
        let count = match self.counts.get_mut(&entry.workspace_id) {
            Some(count) if *count > 0 => {
                *count -= 1;
                let remaining = *count;
                if remaining == 0 {
                    self.counts.remove(&entry.workspace_id);
                }
                remaining
            }
            _ => 0,
        };
        Some((entry, count))
    }

    fn insert(&mut self, entry: PendingNetworkEntry) -> u32 {
        let count = self.counts.entry(entry.workspace_id.clone()).or_insert(0);
        *count += 1;
        let count = *count;
        self.entries.insert(entry.request.request_id.clone(), entry);
        count
    }
}

impl PendingNetworkRequests {
    /// Returns the receiver the tool waits on and the workspace's pending
    /// count.
    pub async fn register(
        &self,
        request: NetworkAccessRequest,
        run_id: String,
    ) -> (oneshot::Receiver<PendingNetworkOutcome>, u32) {
        let (sender, receiver) = oneshot::channel();
        let count = self.inner.lock().await.insert(PendingNetworkEntry {
            sender,
            workspace_id: request.workspace_id.clone(),
            run_id,
            request,
        });
        (receiver, count)
    }

    pub async fn list_for_workspace(&self, workspace_id: &str) -> Vec<NetworkAccessRequest> {
        let inner = self.inner.lock().await;
        inner
            .entries
            .values()
            .filter(|entry| entry.workspace_id.as_deref() == Some(workspace_id))
            .map(|entry| entry.request.clone())
            .collect()
    }

    /// The pending count per workspace id; requests without a workspace are
    /// left out.
    pub async fn counts_snapshot(&self) -> HashMap<String, u32> {
        let inner = self.inner.lock().await;
        inner
            .counts
            .iter()
            .filter_map(|(workspace, count)| workspace.as_ref().map(|id| (id.clone(), *count)))
            .collect()
    }

    /// Cancels the runs waiting on the workspace's requests, then drops the
    /// requests, and returns the cancelled run ids (see
    /// [`super::permissions::PendingApprovals::purge_workspace_canceling_runs`]).
    pub async fn purge_workspace_canceling_runs<F>(
        &self,
        workspace_id: &str,
        mut cancel_run: F,
    ) -> Vec<String>
    where
        F: FnMut(&str),
    {
        let mut inner = self.inner.lock().await;
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.workspace_id.as_deref() == Some(workspace_id))
            .map(|(id, _)| id.clone())
            .collect();
        let mut run_ids: Vec<String> = ids
            .iter()
            .filter_map(|id| inner.entries.get(id).map(|entry| entry.run_id.clone()))
            .collect();
        run_ids.sort();
        run_ids.dedup();
        for run_id in &run_ids {
            cancel_run(run_id);
        }
        for id in ids {
            inner.entries.remove(&id);
        }
        inner.counts.remove(&Some(workspace_id.to_string()));
        run_ids
    }

    pub async fn request(&self, request_id: &str) -> Option<NetworkAccessRequest> {
        let inner = self.inner.lock().await;
        inner
            .entries
            .get(request_id)
            .map(|entry| entry.request.clone())
    }

    /// Removes the request; returns it with its workspace's new count.
    pub async fn take(&self, request_id: &str) -> Option<(PendingNetworkEntry, u32)> {
        self.inner.lock().await.remove(request_id)
    }

    /// Puts back a request [`take`](Self::take) removed, unless its tool
    /// stopped waiting meanwhile. Returns the workspace's pending count once
    /// it is pending again.
    pub async fn restore(&self, entry: PendingNetworkEntry) -> Option<u32> {
        let mut inner = self.inner.lock().await;
        if entry.sender.is_closed() {
            return None;
        }
        Some(inner.insert(entry))
    }

    /// Removes every request of the same run for the same host, and for a
    /// name of this computer the same port, waking each waiter with
    /// [`PendingNetworkOutcome::Superseded`]: the agent asked again after a
    /// CLI transport drop orphaned the first request.
    pub async fn take_superseded(
        &self,
        run_id: &str,
        host: &str,
        port: Option<u16>,
    ) -> Vec<SupersededNetworkRequest> {
        let per_port = is_local_name(host);
        let mut inner = self.inner.lock().await;
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.run_id == run_id
                    && entry.request.host == host
                    && (!per_port || entry.request.port == port)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut taken = Vec::with_capacity(ids.len());
        for id in ids {
            let Some((entry, remaining)) = inner.remove(&id) else {
                continue;
            };
            let _ = entry.sender.send(PendingNetworkOutcome::Superseded);
            taken.push(SupersededNetworkRequest {
                request_id: id,
                workspace_id: entry.workspace_id,
                remaining,
            });
        }
        taken
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn request(
        workspace_id: Option<&str>,
        agent_id: Option<&str>,
        host: &str,
    ) -> NetworkAccessRequest {
        NetworkAccessRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: workspace_id.map(str::to_string),
            agent_id: agent_id.map(str::to_string),
            agent_name: None,
            host: host.to_string(),
            port: Some(443),
            reason: "fixtures".to_string(),
            run_hosts: Vec::new(),
            suggested_wildcard: parent_wildcard(host),
            persists_to_shared_agent: false,
            also_affects_workspaces: Vec::new(),
            local_listener: None,
        }
    }

    #[tokio::test]
    async fn register_take_and_counts() {
        let pending = PendingNetworkRequests::default();
        let first = request(Some("ws"), None, "a.example.org");
        let second = request(Some("ws"), None, "b.example.org");
        let other = request(Some("other"), None, "c.example.org");
        let anonymous = request(None, None, "d.example.org");
        assert_eq!(pending.register(first.clone(), "run".into()).await.1, 1);
        assert_eq!(pending.register(second, "run".into()).await.1, 2);
        let _ = pending.register(other, "run".into()).await;
        let _ = pending.register(anonymous, "run".into()).await;

        let counts = pending.counts_snapshot().await;
        assert_eq!(counts.len(), 2, "requests without a workspace are left out");
        assert_eq!(counts.get("ws"), Some(&2));
        assert_eq!(pending.list_for_workspace("ws").await.len(), 2);

        let (_, remaining) = pending.take(&first.request_id).await.expect("taken");
        assert_eq!(remaining, 1);
        assert!(pending.take(&first.request_id).await.is_none());
        assert_eq!(pending.counts_snapshot().await.get("ws"), Some(&1));
    }

    #[tokio::test]
    async fn take_superseded_matches_the_run_and_the_host_only() {
        let pending = PendingNetworkRequests::default();
        let stale = request(Some("ws"), None, "a.example.org");
        let other_host = request(Some("ws"), None, "b.example.org");
        let (stale_rx, _) = pending.register(stale.clone(), "run-1".into()).await;
        let _other_host = pending.register(other_host.clone(), "run-1".into()).await;
        let _other_run = pending
            .register(request(Some("ws"), None, "a.example.org"), "run-2".into())
            .await;

        // The port of a host does not matter.
        let taken = pending
            .take_superseded("run-1", "a.example.org", Some(80))
            .await;
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].request_id, stale.request_id);
        assert_eq!(taken[0].remaining, 2, "the other requests stay counted");
        assert!(matches!(
            stale_rx.await,
            Ok(PendingNetworkOutcome::Superseded)
        ));
        assert!(pending.take(&other_host.request_id).await.is_some());
        assert_eq!(pending.list_for_workspace("ws").await.len(), 1);
    }

    #[tokio::test]
    async fn take_superseded_keeps_other_ports_of_this_computer() {
        let pending = PendingNetworkRequests::default();
        let on_port = |port| NetworkAccessRequest {
            port: Some(port),
            ..request(Some("ws"), None, "localhost")
        };
        let stale = on_port(5432);
        let other_port = on_port(6379);
        let _ = pending.register(stale.clone(), "run-1".into()).await;
        let _ = pending.register(other_port.clone(), "run-1".into()).await;

        let taken = pending
            .take_superseded("run-1", "localhost", Some(5432))
            .await;
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].request_id, stale.request_id);
        assert!(pending.take(&other_port.request_id).await.is_some());
    }

    #[tokio::test]
    async fn purge_cancels_the_run_before_dropping_the_request() {
        let pending = PendingNetworkRequests::default();
        let (mut rx, _) = pending
            .register(request(Some("ws-1"), None, "a.example.org"), "run-1".into())
            .await;
        let mut cancelled = Vec::new();

        let run_ids = pending
            .purge_workspace_canceling_runs("ws-1", |run_id| {
                assert!(matches!(
                    rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                cancelled.push(run_id.to_string());
            })
            .await;

        assert_eq!(cancelled, ["run-1"], "the run is cancelled");
        assert_eq!(run_ids, ["run-1".to_string()]);
        assert!(rx.await.is_err(), "the sender is dropped after the cancel");
        assert!(pending.counts_snapshot().await.is_empty());
    }
}
