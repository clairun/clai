//! Work between connected workspaces. A message to one becomes a task for its
//! main agent, in its database; when a cycle of that task ends, the result is
//! written to the conversation that asked, in the asker's database. Each side
//! checks its own connection list, and the asker keeps no row of the task.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::assistant::dispatcher;
use crate::assistant::engine::AssistantDeps;
use crate::assistant::host::EngineHost;
use crate::assistant::repository;
use crate::assistant::signals::{self, NewEvent, SignalKind};
use crate::assistant::tools::workspace_tasks::{
    announce_event, emit_created, not_found, reply_address, resolve_first_connection, result_event,
    task_session_context, validated_message,
};
use crate::assistant::tools::ToolExecutionContext;
use crate::assistant::types::{AssistantMessage, MessageOrigin, ProviderConnection};
use crate::assistant::workspace_agents::{
    concise_agent_description, load_workspace_agent_rows, WorkspaceAgentRow,
};
use crate::assistant::workspace_tasks_repo::{
    self, AskedBy, NewTask, TaskLineage, TaskStatus, WorkspaceTaskRow,
};
use crate::db::retry::{retry_busy, TxError};
use crate::workspace_index::WorkspaceLocator;
use crate::AppState;

/// Also the answer for a workspace that does not exist: a refusal does not
/// say which.
const NOT_CONNECTED: &str = "not_allowed: that workspace is not connected to this one. The user connects workspaces in Settings → General.";
const NO_PART: &str = "not_allowed: this run cannot message other workspaces.";
const NO_MODEL: &str = "unavailable: the main agent of the receiving workspace is disabled or has no working model; nothing was stored. Its user can fix this in its settings.";
/// Keeps a result owed: a workspace missing from the index may be back at the
/// next start, because its folder could not be read at this one or its deletion
/// fails.
const MISSING: &str = "a workspace of the two is not in the list of workspaces";
/// All that an error inside the receiving workspace tells the sender.
const INTERNAL: &str =
    "internal_error: that workspace could not take the message. Tell the user; CLAI's log has the details.";
/// The errors written for the sender; [`receive`] hides any other.
const REFUSALS: [&str; 6] = [
    "not_allowed:",
    "not_accepting:",
    "not_found:",
    "budget_exceeded:",
    "invalid_input:",
    "unavailable:",
];

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendWorkspaceRequestParams {
    /// The team's `workspaceId`, exactly as `workspace_listTeams` shows it.
    pub workspace_id: String,
    pub message: String,
    /// Only for a follow-up: the id of the task you gave that team.
    #[serde(default)]
    pub task_id: Option<String>,
}

/// A message on its way to another workspace: everything that crosses.
pub(crate) struct WorkspaceMessage<'a> {
    pub(crate) to_workspace_id: &'a str,
    pub(crate) from_workspace_id: &'a str,
    pub(crate) from_title: &'a str,
    pub(crate) text: &'a str,
    /// Where the sender wants the answer: a task id of its own, or
    /// `workspace` for its main conversation.
    pub(crate) reply_address: String,
    /// The task a follow-up is for.
    pub(crate) task_id: Option<&'a str>,
}

/// The workspaces connected to the caller's, which agents know as teams. Read
/// from the index at each call, so a change of the user shows within a run.
pub(super) fn list_teams(deps: &AssistantDeps) -> Result<serde_json::Value, String> {
    if !deps.host.serves_connected_workspaces() {
        return Err(NO_PART.to_string());
    }
    let index = deps
        .state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {e}"))?;
    let connected = index.connected(&deps.workspace_id).into_iter();
    let teams: Vec<_> = connected
        .map(|other| {
            let mut team = serde_json::json!({ "workspaceId": other.id, "name": other.title });
            if !other.service_description.is_empty() {
                team["description"] = other.service_description.as_str().into();
            }
            team
        })
        .collect();
    Ok(serde_json::json!({ "ok": true, "teams": teams }))
}

/// The sender's half of `workspace_sendRequest`.
pub(super) async fn send(
    deps: &AssistantDeps,
    context: &ToolExecutionContext,
    roster: &[WorkspaceAgentRow],
    params: SendWorkspaceRequestParams,
) -> Result<serde_json::Value, String> {
    if !deps.host.serves_connected_workspaces() {
        return Err(NO_PART.to_string());
    }
    let own = locator(&deps.state, &deps.workspace_id)?
        .filter(|own| own.lists(&params.workspace_id))
        .ok_or(NOT_CONNECTED)?;
    let reply_address = reply_address(&deps.pool, roster, &context.session_id)
        .await?
        .ok_or("not_allowed: the answer could not return to this conversation.")?;
    let task = receive(
        &deps.state,
        &deps.host,
        WorkspaceMessage {
            to_workspace_id: &params.workspace_id,
            from_workspace_id: &deps.workspace_id,
            from_title: &own.title,
            text: &params.message,
            reply_address,
            task_id: params.task_id.as_deref(),
        },
    )
    .await?;
    Ok(serde_json::json!({ "ok": true, "workspaceId": params.workspace_id, "task": task }))
}

/// Takes a message from another workspace, as a new task for the main agent
/// or as input for the task it follows up on. While the workspace takes no
/// such work, only a task still at work takes a message. Decides from the
/// receiving workspace's configuration and database only, and keeps its
/// internal errors, which may name its paths and agents, from the sender.
/// Returns the task as the sender is told of it.
pub(crate) async fn receive(
    state: &AppState,
    host: &Arc<dyn EngineHost>,
    message: WorkspaceMessage<'_>,
) -> Result<serde_json::Value, String> {
    let workspace_id = message.to_workspace_id;
    store(state, host, message).await.map_err(|error| {
        if REFUSALS.iter().any(|refusal| error.starts_with(refusal)) {
            return error;
        }
        tracing::error!(
            workspace_id,
            error,
            "Failed to take a message from another workspace"
        );
        INTERNAL.to_string()
    })
}

async fn store(
    state: &AppState,
    host: &Arc<dyn EngineHost>,
    message: WorkspaceMessage<'_>,
) -> Result<serde_json::Value, String> {
    let receiver = || {
        locator(state, message.to_workspace_id)?
            .filter(|receiver| receiver.lists(message.from_workspace_id))
            .ok_or_else(|| NOT_CONNECTED.to_string())
    };
    let deps = workspace_deps(state, host, receiver()?.id).await?;
    let text = validated_message(message.text)?;
    let failed = |e: sqlx::Error| format!("Failed to store the message: {e}");
    let mut tx = deps
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(failed)?;
    // Read this workspace's own list and switch again: the user may have
    // changed them while this waited to write.
    let receiver = receiver()?;
    let task = match message.task_id {
        Some(task_id) => Some(
            workspace_tasks_repo::load_task(&mut *tx, task_id)
                .await?
                .filter(|task| {
                    let asked_by = task.asked_by.as_ref();
                    asked_by.is_some_and(|by| by.workspace_id == message.from_workspace_id)
                })
                .ok_or_else(|| not_found(task_id))?,
        ),
        None => None,
    };
    let at_work = task
        .as_ref()
        .is_some_and(|task| matches!(task.status, TaskStatus::Queued | TaskStatus::Running));
    if receiver.refuses_workspace_work && !at_work {
        return Err(format!(
            "not_accepting: workspace \"{}\" is not accepting work from other workspaces right now; nothing was stored. Do not retry; tell your user.",
            receiver.title
        ));
    }
    signals::ensure_sender_budget(&mut tx, message.from_workspace_id, "your workspace").await?;
    let (task_id, session_id, connection, text) = match task {
        Some(task) => {
            let session_id = task.session_id.ok_or_else(|| not_found(&task.id))?;
            (task.id, session_id, None, text.to_string())
        }
        None => {
            let (main, connection) = main_and_connection(&deps)?;
            let task_id = uuid::Uuid::new_v4().to_string();
            let task = NewTask {
                id: &task_id,
                created_by_workspace_agent_id: None,
                assigned_to_workspace_agent_id: &main.id,
                assigned_agent_definition_id: &main.agent_definition_id,
                title: &concise_agent_description(Some(text.to_string())).unwrap_or_default(),
                instructions: text,
                lineage: TaskLineage {
                    asked_by: Some(AskedBy {
                        workspace_id: message.from_workspace_id.to_string(),
                        reply_address: message.reply_address,
                    }),
                    ..TaskLineage::default()
                },
            };
            workspace_tasks_repo::create_task_row(&mut tx, &task, None).await?;
            let context = task_session_context(&main.id);
            let session =
                repository::create_session_and_link_task(&mut tx, context, &task_id).await?;
            let text = request_text(message.from_title, &task_id, text);
            (task_id, session.id, Some(connection), text)
        }
    };
    let event = NewEvent {
        session_id: &session_id,
        kind: SignalKind::AgentMessage,
        text,
        origin: MessageOrigin::Workspace {
            workspace_id: message.from_workspace_id.to_string(),
            title: message.from_title.to_string(),
        },
        delivery_key: None,
        connection_id: connection.as_ref().map(|connection| connection.id.as_str()),
    };
    let written = signals::insert_event(&mut tx, event)
        .await?
        .ok_or_else(|| not_found(&task_id))?;
    tx.commit().await.map_err(failed)?;
    announce_event(&deps, written).await;
    Ok(serde_json::json!({ "id": task_id }))
}

/// The agent that takes work from other workspaces, and what it runs on.
fn main_and_connection(
    deps: &AssistantDeps,
) -> Result<(WorkspaceAgentRow, ProviderConnection), String> {
    let main = load_workspace_agent_rows(&deps.state, &deps.workspace_id)?
        .into_iter()
        .find(|row| row.role == "manager" && row.enabled)
        .ok_or(NO_MODEL)?;
    let connection = resolve_first_connection(deps, &main).map_err(|error| {
        tracing::warn!(workspace_id = deps.workspace_id, error);
        NO_MODEL
    })?;
    Ok((main, connection))
}

/// The title of a workspace that asked for a task; its id once it is gone or
/// not connected any more.
pub(super) fn asker_title(deps: &AssistantDeps, workspace_id: &str) -> String {
    let title = deps.state.workspace_index.read().ok().and_then(|index| {
        let mut connected = index.connected(&deps.workspace_id).into_iter();
        let asker = connected.find(|other| other.id == workspace_id);
        asker.map(|asker| asker.title.clone())
    });
    title.unwrap_or_else(|| workspace_id.to_string())
}

/// The first message of a task another workspace asked for.
fn request_text(from_title: &str, task_id: &str, text: &str) -> String {
    format!(
        "Workspace \"{from_title}\" sent this workspace a message. Task ID: {task_id}\n\n\
         {text}\n\n\
         Your final reply is sent to that workspace when you end your turn. It cannot read this workspace's files: put everything it needs in the reply. If blocked, start with `BLOCKED:`."
    )
}

/// Gives the workspace that asked for `task` the result of the cycle that
/// just ended, `task` being the row as the cycle left it, and wakes the
/// conversation that asked. A result that could not be written stays
/// undelivered for [`make_way`] or [`deliver_undelivered`], and is the only
/// one this returns `false` for; one that was refused, or whose conversation
/// is gone, is dropped. A host that takes no part leaves the result owed.
pub(crate) async fn deliver_result(deps: &AssistantDeps, task: &WorkspaceTaskRow) -> bool {
    let Ok(asker) = deliver_without_waking(deps, task).await else {
        return false;
    };
    if let Some((asker, session_id)) = asker {
        dispatcher::kick_logged(&asker, &session_id).await;
    }
    true
}

/// [`deliver_result`] up to the wake: the conversation to wake, if a result
/// was written, or `Err` when the result stays undelivered.
async fn deliver_without_waking(
    deps: &AssistantDeps,
    task: &WorkspaceTaskRow,
) -> Result<Option<(AssistantDeps, String)>, ()> {
    let Some(asked_by) = task.asked_by.as_ref().filter(|_| task.status.is_terminal()) else {
        return Ok(None);
    };
    if !deps.host.serves_connected_workspaces() {
        return Err(());
    }
    let written = match write_result(deps, task, asked_by).await {
        Ok(written) => written,
        Err(error) => {
            tracing::warn!(
                task_id = task.id,
                asked_by = asked_by.workspace_id,
                error,
                "Failed to deliver a task result to another workspace; the task's next input or the next start tries again"
            );
            return Err(());
        }
    };
    if let Err(error) =
        workspace_tasks_repo::mark_delivered(&deps.pool, &task.id, task.cycle_no).await
    {
        tracing::error!(task_id = task.id, error, "The next start delivers it again");
    }
    let Some((asker, message)) = written else {
        return Ok(None);
    };
    emit_created(&asker, &message).await;
    Ok(Some((asker, message.session_id)))
}

/// Lets input that waits behind the task's undelivered result start: tries
/// the delivery once more, then drops the result. Whether there was such a
/// result. A host that takes no part drops nothing: the input waits.
pub(crate) async fn make_way(deps: &AssistantDeps, session_id: &str) -> Result<bool, String> {
    if !deps.host.serves_connected_workspaces() {
        return Ok(false);
    }
    let (pool, session) = (&deps.pool, Some(session_id));
    let undelivered = workspace_tasks_repo::undelivered_tasks(pool, session).await?;
    let Some(task) = undelivered.first() else {
        return Ok(false);
    };
    let startable = workspace_tasks_repo::sessions_with_startable_input(pool, session).await?;
    if startable.is_empty() {
        return Ok(false);
    }
    if !deliver_result(deps, task).await {
        tracing::warn!(
            task_id = task.id,
            cycle_no = task.cycle_no,
            "Dropped a task result for another workspace: new input starts the task again"
        );
        workspace_tasks_repo::mark_delivered(pool, &task.id, task.cycle_no).await?;
    }
    Ok(true)
}

/// Restart: tries to deliver every result the previous process still owed
/// another workspace, those of the tasks the restart stopped included.
/// Returns the conversations that got one, for the caller to wake.
pub(crate) async fn deliver_undelivered(deps: &AssistantDeps) -> Vec<(AssistantDeps, String)> {
    let mut askers = Vec::new();
    match workspace_tasks_repo::undelivered_tasks(&deps.pool, None).await {
        Ok(tasks) => {
            for task in tasks {
                // Read again: new input may have dropped this result while
                // the pass waited to write an earlier one.
                let session_id = task.session_id.as_deref();
                match workspace_tasks_repo::undelivered_tasks(&deps.pool, session_id).await {
                    Ok(owed) if owed.contains(&task) => {
                        askers.extend(deliver_without_waking(deps, &task).await.ok().flatten());
                    }
                    Ok(_) => {}
                    Err(error) => tracing::error!(task_id = task.id, error),
                }
            }
        }
        Err(error) => tracing::error!(workspace_id = deps.workspace_id, error),
    }
    askers
}

/// Writes the result into the asker's database, at most once per cycle.
/// `None` when nothing was written and nothing will be: the conversation that
/// asked is gone, the two are disconnected, or it already has this result.
async fn write_result(
    deps: &AssistantDeps,
    task: &WorkspaceTaskRow,
    asked_by: &AskedBy,
) -> Result<Option<(AssistantDeps, AssistantMessage)>, String> {
    let dropped = |reason: &str| {
        tracing::warn!(
            task_id = task.id,
            asked_by = asked_by.workspace_id,
            reason,
            "Dropped a task result for another workspace"
        );
    };
    let asker = locator(&deps.state, &asked_by.workspace_id)?.ok_or(MISSING)?;
    let origin = MessageOrigin::WorkspaceTask {
        workspace_id: deps.workspace_id.clone(),
        workspace_title: locator(&deps.state, &deps.workspace_id)?
            .ok_or(MISSING)?
            .title,
        task_id: task.id.clone(),
        title: task.title.clone(),
        cycle_no: task.cycle_no,
        status: task.status,
    };
    let main_id = asker.default_agent_id;
    let asker = workspace_deps(&deps.state, &deps.host, asker.id).await?;

    let (pool, main_id, origin) = (&asker.pool, main_id.as_str(), &origin);
    let dropped = &dropped;
    let message = retry_busy(move || async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        if !connected(&deps.state, &deps.workspace_id, &asked_by.workspace_id)? {
            dropped("the two workspaces are not connected any more");
            return Ok(None);
        }
        let session = if asked_by.reply_address == "workspace" {
            repository::find_manager_session_on_connection(&mut tx, main_id).await?
        } else {
            let task = workspace_tasks_repo::load_task(&mut *tx, &asked_by.reply_address).await?;
            let session_id = task.and_then(|task| task.session_id).unwrap_or_default();
            repository::get_session_on(&mut *tx, &session_id).await?
        };
        let Some(session) = session else {
            dropped("the conversation that asked is gone");
            return Ok(None);
        };
        let event = NewEvent {
            origin: origin.clone(),
            ..result_event(task, &session.id, &[])?
        };
        let message = signals::insert_event(&mut tx, event).await?;
        tx.commit().await?;
        Ok::<_, TxError>(message)
    })
    .await
    .map_err(|e| format!("Failed to write the result: {e}"))?;
    Ok(message.map(|message| (asker, message)))
}

fn locator(state: &AppState, workspace_id: &str) -> Result<Option<WorkspaceLocator>, String> {
    let index = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {e}"))?;
    Ok(index.locator(workspace_id))
}

/// Whether each of the two workspaces lists the other; an error when one is
/// missing.
fn connected(state: &AppState, one: &str, other: &str) -> Result<bool, String> {
    let index = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {e}"))?;
    let one = index.by_id.get(one).ok_or(MISSING)?;
    let other = index.by_id.get(other).ok_or(MISSING)?;
    Ok(one.lists(&other.id) && other.lists(&one.id))
}

/// What another workspace's sessions run with.
async fn workspace_deps(
    state: &AppState,
    host: &Arc<dyn EngineHost>,
    workspace_id: String,
) -> Result<AssistantDeps, String> {
    Ok(AssistantDeps {
        pool: state.workspace_db(&workspace_id).await?,
        workspace_id,
        state: state.clone(),
        host: host.clone(),
    })
}
