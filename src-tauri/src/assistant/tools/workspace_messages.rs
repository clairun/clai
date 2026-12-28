//! Work between connected workspaces. A message to one becomes a task for its
//! main agent, in its database; when a cycle of that task ends, the result is
//! written to the conversation that asked, in the asker's database. Each side
//! checks its own connection list, and the asker keeps no row of the task.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use crate::assistant::dispatcher;
use crate::assistant::engine::AssistantDeps;
use crate::assistant::host::EngineHost;
use crate::assistant::repository;
use crate::assistant::signals::{self, NewEvent, SignalKind};
use crate::assistant::tools::workspace_tasks::{
    announce_event, deliver_to_task, not_found, reply_address, resolve_first_connection,
    result_event, task_session_context, validated_message, write_assignment,
};
use crate::assistant::tools::ToolExecutionContext;
use crate::assistant::types::{AssistantMessage, MessageOrigin, ProviderConnection};
use crate::assistant::workspace_agents::{
    concise_agent_description, load_workspace_agent_rows, WorkspaceAgentRow,
};
use crate::assistant::workspace_tasks_repo::{
    self, AskedBy, FailureReason, NewTask, TaskLineage, TaskStatus, WorkspaceTaskRow,
};
use crate::db::retry::{retry_busy, TxError};
use crate::workspace_index::WorkspaceLocator;
use crate::AppState;

/// Also the answer for a workspace that does not exist: a refusal does not
/// say which.
const NOT_CONNECTED: &str = "not_allowed: that workspace is not connected to this one. The user connects workspaces in Settings → General.";
const NO_MODEL: &str = "unavailable: the main agent of the receiving workspace is disabled or has no working model; nothing was stored. Its user can fix this in its settings.";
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
pub struct SendWorkspaceMessageParams {
    /// The connected workspace's id, exactly as shown in your instructions.
    pub workspace_id: String,
    pub message: String,
    /// Only for a follow-up: the id of the task you gave that workspace.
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

/// The sender's half of `workspace_sendMessage`.
pub(super) async fn send(
    deps: &AssistantDeps,
    context: &ToolExecutionContext,
    roster: &[WorkspaceAgentRow],
    caller: &str,
    params: SendWorkspaceMessageParams,
) -> Result<serde_json::Value, String> {
    if !roster
        .iter()
        .any(|row| row.id == caller && row.role == "manager")
    {
        return Err("not_allowed: only the main agent can message other workspaces.".to_string());
    }
    let own = locator(&deps.state, &deps.workspace_id)?
        .filter(|own| own.lists(&params.workspace_id))
        .ok_or(NOT_CONNECTED)?;
    let reply_address = reply_address(&deps.pool, roster, &context.session_id)
        .await?
        .ok_or("not_allowed: this is not the workspace's main conversation, so the answer could not return here.")?;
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
/// such work, a new task is stored as already rejected, with no message, and
/// only a task still at work takes a follow-up. Decides from the receiving
/// workspace's configuration and database only, and keeps its internal
/// errors, which may name its paths and agents, from the sender. Returns the
/// task as the sender is told of it.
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
    let origin = MessageOrigin::Workspace {
        workspace_id: message.from_workspace_id.to_string(),
        title: message.from_title.to_string(),
    };

    if let Some(task_id) = message.task_id {
        let sent = deliver_to_task(&deps, task_id, message.text, origin).await?;
        announce_event(&deps, sent).await;
        return Ok(serde_json::json!({ "id": task_id }));
    }

    let text = validated_message(message.text)?;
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
    let failed = |e: sqlx::Error| format!("Failed to store the message: {e}");
    let mut tx = deps
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(failed)?;
    // Read again: the user may have changed both while this waited to write.
    let receiver = receiver()?;
    let rejection = receiver.refuses_workspace_work.then(|| format!(
        "Rejected: workspace \"{}\" is not accepting work from other workspaces right now. Do not retry. Its user can still start this request by writing in the task; the result will then arrive.",
        receiver.title
    ));
    let started = rejection.as_deref().map_or(Ok(&*connection.id), Err);
    let session_id = write_assignment(&mut tx, &task, started, origin).await?;
    if rejection.is_some() {
        // For whoever writes in the task to start it.
        let context = task_session_context(&main.id);
        repository::create_session_and_link_task(&mut tx, context, &task_id).await?;
    }
    tx.commit().await.map_err(failed)?;
    if let Some(session_id) = session_id {
        dispatcher::kick_logged(&deps, &session_id).await;
    }
    Ok(match rejection {
        None => serde_json::json!({ "id": task_id }),
        Some(error) => serde_json::json!({
            "id": task_id, "status": TaskStatus::Failed,
            "failureReason": FailureReason::Rejected, "error": error,
        }),
    })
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

/// What a message from `origin` to a task needs first, in the transaction
/// that writes it. Refuses another workspace's message unless it is still
/// connected, asked for the task, and its work is accepted or already under
/// way; and any message to a task whose result this program will not deliver.
/// A rejected task nobody started has no message yet: its request goes in,
/// once, and is returned.
pub(super) async fn before_message(
    deps: &AssistantDeps,
    conn: &mut SqliteConnection,
    task_id: &str,
    origin: &MessageOrigin,
) -> Result<Option<AssistantMessage>, String> {
    let task = workspace_tasks_repo::load_task(&mut *conn, task_id)
        .await?
        .ok_or_else(|| not_found(task_id))?;
    let asked_by = task.asked_by.as_ref();
    if asked_by.is_some() && !deps.host.serves_connected_workspaces() {
        return Err("not_allowed: another workspace asked for this task, and this run cannot send it the answer; nothing was stored.".to_string());
    }
    if let MessageOrigin::Workspace { workspace_id, .. } = origin {
        if asked_by.is_none_or(|asked_by| &asked_by.workspace_id != workspace_id) {
            return Err(not_found(task_id));
        }
        let own = locator(&deps.state, &deps.workspace_id)?
            .filter(|own| own.lists(workspace_id))
            .ok_or(NOT_CONNECTED)?;
        let at_work = matches!(task.status, TaskStatus::Queued | TaskStatus::Running);
        if own.refuses_workspace_work && !at_work {
            return Err(format!(
                "not_accepting: workspace \"{}\" is not accepting work from other workspaces right now; nothing was stored. Do not retry; tell your user.",
                own.title
            ));
        }
    }
    let (Some(FailureReason::Rejected), Some(asked_by), Some(session_id)) =
        (task.failure_reason, asked_by, &task.session_id)
    else {
        return Ok(None);
    };
    let title = asker_title(deps, &asked_by.workspace_id);
    let (_, connection) = main_and_connection(deps)?;
    let request = NewEvent {
        session_id,
        kind: SignalKind::AgentMessage,
        text: request_text(&title, task_id, &task.instructions),
        origin: MessageOrigin::Workspace {
            workspace_id: asked_by.workspace_id.clone(),
            title,
        },
        delivery_key: Some(format!("request:{task_id}")),
        connection_id: Some(&connection.id),
    };
    signals::insert_event(conn, request).await
}

/// The title of a workspace that asked for a task; its id once it is gone.
pub(super) fn asker_title(deps: &AssistantDeps, workspace_id: &str) -> String {
    let asker = locator(&deps.state, workspace_id).ok().flatten();
    asker.map_or_else(|| workspace_id.to_string(), |asker| asker.title)
}

/// The first message of a task another workspace asked for.
pub(super) fn request_text(from_title: &str, task_id: &str, text: &str) -> String {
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
/// is gone, is dropped.
pub(crate) async fn deliver_result(deps: &AssistantDeps, task: &WorkspaceTaskRow) -> bool {
    let Some(asked_by) = task.asked_by.as_ref().filter(|_| task.status.is_terminal()) else {
        return true;
    };
    let written = match write_result(deps, task, asked_by).await {
        Ok(written) => written,
        Err(error) => {
            tracing::error!(
                task_id = task.id,
                asked_by = asked_by.workspace_id,
                error,
                "Failed to deliver a task result to another workspace; the task's next input or the next start tries again"
            );
            return false;
        }
    };
    if let Err(error) =
        workspace_tasks_repo::mark_delivered(&deps.pool, &task.id, task.cycle_no).await
    {
        tracing::error!(task_id = task.id, error, "The next start delivers it again");
    }
    if let Some((asker, message)) = written {
        announce_event(&asker, message).await;
    }
    true
}

/// Lets input that waits behind the task's undelivered result start: tries
/// the delivery once more, then drops the result. Whether there was such a
/// result.
pub(crate) async fn make_way(deps: &AssistantDeps, session_id: &str) -> Result<bool, String> {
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

/// Restart: delivers every result the previous process still owed another
/// workspace, those of the tasks the restart stopped included.
pub(crate) async fn deliver_undelivered(deps: &AssistantDeps) {
    match workspace_tasks_repo::undelivered_tasks(&deps.pool, None).await {
        Ok(tasks) => {
            for task in tasks {
                deliver_result(deps, &task).await;
            }
        }
        Err(error) => tracing::error!(workspace_id = deps.workspace_id, error),
    }
}

/// Writes the result into the asker's database, at most once per cycle.
/// `None` when nothing was written and nothing will be: the asker is gone or
/// disconnected, or it already has this result.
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
    let Some(asker) = locator(&deps.state, &asked_by.workspace_id)? else {
        let index = deps.state.workspace_index.read();
        if index.is_ok_and(|index| index.may_be_unreadable(&asked_by.workspace_id)) {
            return Err("the workspace that asked could not be read".to_string());
        }
        dropped("the workspace that asked is gone");
        return Ok(None);
    };
    let origin = MessageOrigin::WorkspaceTask {
        workspace_id: deps.workspace_id.clone(),
        workspace_title: locator(&deps.state, &deps.workspace_id)?
            .map(|own| own.title)
            .unwrap_or_default(),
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
        let session_id = if asked_by.reply_address == "workspace" {
            repository::find_manager_session_on_connection(&mut tx, main_id)
                .await?
                .map(|session| session.id)
        } else {
            workspace_tasks_repo::load_task(&mut *tx, &asked_by.reply_address)
                .await?
                .and_then(|task| task.session_id)
        };
        let Some(session_id) = session_id else {
            dropped("the conversation that asked is gone");
            return Ok(None);
        };
        let event = NewEvent {
            origin: origin.clone(),
            ..result_event(task, &session_id, &[])?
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

/// Whether each of the two workspaces lists the other.
fn connected(state: &AppState, one: &str, other: &str) -> Result<bool, String> {
    let index = state
        .workspace_index
        .read()
        .map_err(|e| format!("Workspace index lock error: {e}"))?;
    Ok(index.connected(one).iter().any(|peer| peer.id == other))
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
