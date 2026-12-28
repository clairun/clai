//! Work between two connected workspaces, each with its own database, driven
//! through the agents' tool and real turns against a local provider.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::assistant::dispatcher;
use crate::assistant::engine::AssistantDeps;
use crate::assistant::host::EngineHost;
use crate::assistant::host_tests::{calling, eventually, provider, reply, until_quiet, TestHost};
use crate::assistant::no_user_host::NoUserHost;
use crate::assistant::repository::{self, CreateRunParams};
use crate::assistant::run_context::resolve_run_context;
use crate::assistant::runtime::{self, LiveRunKey};
use crate::assistant::signals::{self, NewEvent, SignalKind};
use crate::assistant::system_prompt::build_system_prompt;
use crate::assistant::tools::workspace_messages::{deliver_undelivered, receive, WorkspaceMessage};
use crate::assistant::tools::workspace_tasks::{deliver_to_task, send_task_message, stop_task};
use crate::assistant::tools::{available_tools, execute_tool, ToolExecutionContext};
use crate::assistant::types::{
    AgentRefSnapshot, AuthMode, ContentPart, MessageOrigin, RunStatus, RunTrigger, SessionContext,
};
use crate::assistant::workspace_agents::load_workspace_agent_rows;
use crate::assistant::workspace_tasks_repo::{self, FailureReason, TaskStatus, WorkspaceTaskRow};
use crate::commands::workspace::{fork_workspace, WorkspaceForkRequest};
use crate::config::{workspace_config, NetworkMode, SandboxSessionBusConfig, WorkspaceConfig};
use crate::core::methods::{self, Core};
use crate::db::test_support::{hold_write_lock, insert_task, restart};
use crate::db::DbPool;
use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};

const NOT_CONNECTED: &str = "not_allowed: that workspace is not connected to this one. The user connects workspaces in Settings → General.";
const REJECTION: &str = "Rejected: workspace \"Reviewers\" is not accepting work from other workspaces right now. Do not retry. Its user can still start this request by writing in the task; the result will then arrive.";
const NOT_ACCEPTING: &str = "not_accepting: workspace \"Reviewers\" is not accepting work from other workspaces right now; nothing was stored. Do not retry; tell your user.";

/// What the model of each workspace is asked and answers.
#[derive(Clone)]
struct Model {
    /// The bodies of Reviewers' requests.
    asked: Arc<Mutex<Vec<String>>>,
    /// Reviewers' reply.
    verdict: Arc<Mutex<String>>,
    /// While set, Reviewers' replies wait for a permit.
    held: Arc<AtomicBool>,
    release: Arc<Semaphore>,
}

impl Model {
    async fn answer(self, body: String) -> String {
        let say = |text: &str| reply(json!({ "role": "assistant", "content": text }), "stop");
        if !body.contains("sent this workspace a message") {
            return say("Noted.");
        }
        self.asked.lock().unwrap().push(body);
        if self.held.load(Ordering::SeqCst) {
            self.release.acquire().await.unwrap().forget();
        }
        let verdict = self.verdict.lock().unwrap().clone();
        say(&verdict)
    }
}

/// Product, which asks, and Reviewers, which works. Not connected yet.
struct World {
    dir: tempfile::TempDir,
    core: Core,
    product: AssistantDeps,
    reviewers: AssistantDeps,
    /// Product's main conversation, which has run once.
    asking: String,
    model: Model,
}

fn root(world: &World, workspace_id: &str) -> PathBuf {
    world.dir.path().join("workspaces").join(workspace_id)
}

async fn world() -> World {
    let model = Model {
        asked: Arc::default(),
        verdict: Arc::new(Mutex::new("Looks good.".to_string())),
        held: Arc::default(),
        release: Arc::new(Semaphore::new(0)),
    };
    let url = provider({
        let model = model.clone();
        move |body| model.clone().answer(body)
    })
    .await;
    world_with(model, url).await
}

async fn world_with(model: Model, url: String) -> World {
    let dir = tempfile::tempdir().unwrap();
    let workspaces = dir.path().join("workspaces");
    let connection = serde_json::from_value(json!({
        "id": "conn", "name": "local", "protocolId": "openai", "providerId": "ollama",
        "authMode": "developer_api_key", "baseUrl": url,
        "secretRef": "provider-connection::conn", "modelId": "model", "enabled": true,
        "createdAt": 1, "updatedAt": 1,
    }))
    .unwrap();
    let app_config = AppConfig {
        workspace_dirs: vec![workspaces.clone()],
        provider_connections: vec![connection],
        ..AppConfig::default()
    };
    let mut index = WorkspaceIndex::default();
    let ids = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
    for (id, title) in ids.iter().zip(["Product", "Reviewers"]) {
        let mut config =
            WorkspaceConfig::new(id.clone(), title.to_string(), 1, format!("main-of-{title}"));
        let main = config.main_agent.as_mut().unwrap();
        main.provider_connection_ids = vec!["conn".to_string()];
        // The unit test binary has no sandbox helper beside it.
        main.execution.sandbox.network_access.mode = NetworkMode::HostNetwork;
        main.execution.sandbox.session_bus = SandboxSessionBusConfig::Deny;
        let root = workspaces.join(id);
        workspace_config::save(&root, &config).unwrap();
        index.insert_config(root, &config);
    }
    let manager = ConfigManager::new_for_tests(app_config, dir.path().join("app.json"));
    let core = Core {
        state: AppState::new(manager, index),
        host: TestHost::without_user(),
    };
    let deps = async |id: &str| AssistantDeps {
        workspace_id: id.to_string(),
        pool: core.state.workspace_db(id).await.unwrap(),
        state: core.state.clone(),
        host: core.host.clone(),
    };
    let (product, reviewers) = (deps(&ids[0]).await, deps(&ids[1]).await);
    let asking = repository::find_or_create_manager_session(&product.pool, "main-of-Product")
        .await
        .unwrap()
        .id;
    let run = CreateRunParams {
        session_id: asking.clone(),
        status: RunStatus::Completed,
        trigger: RunTrigger::UserMessage,
        connection_id: "conn".to_string(),
        protocol_id: "openai".to_string(),
        model_id: "model".to_string(),
        error: None,
    };
    repository::create_run(&product.pool, run).await.unwrap();
    World {
        dir,
        core,
        product,
        reviewers,
        asking,
        model,
    }
}

async fn connected_world() -> World {
    let world = world().await;
    world.connect(true).await;
    world
}

impl World {
    async fn call(&self, method: &str, params: Value) {
        methods::call(&self.core, method, &params)
            .expect("a core method")
            .await
            .unwrap();
    }

    async fn connect(&self, connected: bool) {
        let params = json!({
            "workspaceId": self.product.workspace_id,
            "otherWorkspaceId": self.reviewers.workspace_id,
            "connected": connected,
        });
        self.call("workspace_set_connected", params).await;
    }

    /// Makes `other` the only workspace that `own` lists.
    fn list(&self, own: &AssistantDeps, other: &AssistantDeps) {
        let edit = |config: &mut WorkspaceConfig| {
            config.connected_workspace_ids = vec![other.workspace_id.clone()];
            Ok(())
        };
        let state = &self.core.state;
        state
            .update_workspace_config(&own.workspace_id, edit)
            .unwrap();
    }

    async fn refuse_work(&self, workspace: &AssistantDeps, refuses: bool) {
        let params = json!({ "workspaceId": workspace.workspace_id, "refuses": refuses });
        self.call("workspace_set_refuses_work", params).await;
    }

    /// Product's main agent calls `workspace_sendMessage` in `session_id`.
    async fn send_from(&self, session_id: &str, params: Value) -> Result<Value, String> {
        let (product, main) = (&self.product, "main-of-Product");
        self.tool(product, main, session_id, "workspace_sendMessage", params)
            .await
    }

    async fn tool(
        &self,
        workspace: &AssistantDeps,
        agent: &str,
        session_id: &str,
        name: &str,
        params: Value,
    ) -> Result<Value, String> {
        let run_context =
            resolve_run_context(&self.core.state, &workspace.workspace_id, Some(agent)).unwrap();
        let context = ToolExecutionContext {
            session_id: session_id.to_string(),
            run_id: "run".to_string(),
            tool_call_id: None,
            cancel_token: CancellationToken::new(),
            run_context: Arc::new(run_context),
            had_warnings: Default::default(),
            session_grants: Default::default(),
            run_removed_ask_first: Default::default(),
            run_network: Default::default(),
        };
        execute_tool(workspace, &context, name, params).await
    }

    async fn send(&self, message: &str) -> Result<Value, String> {
        let params = json!({ "workspaceId": self.reviewers.workspace_id, "message": message });
        self.send_from(&self.asking, params).await
    }

    async fn follow_up(&self, task_id: &str, message: &str) -> Result<Value, String> {
        let params = json!({
            "workspaceId": self.reviewers.workspace_id, "message": message, "taskId": task_id,
        });
        self.send_from(&self.asking, params).await
    }

    /// Reviewers' receiving function, called without the sender's checks.
    async fn receive(&self, task_id: Option<&str>) -> Result<Value, String> {
        let message = WorkspaceMessage {
            to_workspace_id: &self.reviewers.workspace_id,
            from_workspace_id: &self.product.workspace_id,
            from_title: "Product",
            text: "Review it",
            reply_address: "workspace".to_string(),
            task_id,
        };
        receive(&self.core.state, &self.core.host, message).await
    }

    async fn task(&self, task_id: &str) -> WorkspaceTaskRow {
        task(&self.reviewers.pool, task_id).await
    }

    /// Both workspaces have finished everything they can do.
    async fn quiet(&self) {
        for workspace in [&self.reviewers, &self.product] {
            assert!(until_quiet(workspace).await.is_empty());
        }
    }

    /// The results Product's main conversation got: header and text.
    async fn results(&self) -> Vec<String> {
        results(&self.product.pool, &self.asking).await
    }

    /// The runs that Product's main conversation was woken for.
    async fn wakes(&self) -> i64 {
        runs(&self.product.pool, &self.asking).await - 1
    }

    /// A task Reviewers finished while Product's database took no writes.
    async fn undelivered(&self) -> String {
        let lock = hold_write_lock(&root(self, &self.product.workspace_id)).await;
        let task_id = self.receive(None).await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        until_quiet(&self.reviewers).await;
        assert_eq!(self.task(&task_id).await.status, TaskStatus::Completed);
        lock.release().await;
        assert_eq!(self.owed().await, 1);
        assert_eq!(self.results().await, Vec::<String>::new());
        task_id
    }

    /// How many results the next start would deliver.
    async fn owed(&self) -> usize {
        let owed = workspace_tasks_repo::undelivered_tasks(&self.reviewers.pool, None).await;
        owed.unwrap().len()
    }

    /// The process ends and the next one opens Reviewers.
    async fn restart_reviewers(&mut self) {
        let id = self.reviewers.workspace_id.clone();
        let pool = restart(&root(self, &id)).await;
        let mut index = self.core.state.workspace_index.write().unwrap();
        index.attach_pool(id, pool.clone());
        self.reviewers.pool = pool;
    }

    async fn resume_reviewers(&self) {
        dispatcher::resume_workspace(self.reviewers.clone()).await;
    }
}

fn task_id(sent: &Value) -> String {
    sent["task"]["id"].as_str().unwrap().to_string()
}

async fn task(pool: &DbPool, task_id: &str) -> WorkspaceTaskRow {
    let task = workspace_tasks_repo::load_task(pool, task_id).await;
    task.unwrap().expect("the task exists")
}

async fn runs(pool: &DbPool, session_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM assistant_runs WHERE session_id = ?")
        .bind(session_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The messages of the session as its model sees them.
async fn seen(pool: &DbPool, session_id: &str) -> Vec<String> {
    let messages = repository::list_messages(pool, session_id).await.unwrap();
    let shown = |message| match &crate::assistant::turn_common::provider_content(message)[..] {
        [ContentPart::Text { text }, ..] => text.clone(),
        _ => String::new(),
    };
    messages.iter().map(shown).collect()
}

async fn results(pool: &DbPool, session_id: &str) -> Vec<String> {
    let mut results = seen(pool, session_id).await;
    results.retain(|text| text.starts_with("[Automated event: task"));
    results
}

/// Tasks, messages and signals: everything a message could store.
async fn stored(pool: &DbPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM workspace_tasks), (SELECT COUNT(*) FROM assistant_messages),
                (SELECT COUNT(*) FROM session_signals)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_message_becomes_a_task_and_its_result_wakes_the_sender_once() {
    for (verdict, status, result) in [
        ("Looks good.", TaskStatus::Completed, "Looks good."),
        (
            "BLOCKED: no access",
            TaskStatus::Failed,
            "Failure reason: blocked\n\nBLOCKED: no access",
        ),
    ] {
        let world = connected_world().await;
        *world.model.verdict.lock().unwrap() = verdict.to_string();
        let sent = world.send("Review the branch\nBlockers first").await;
        let id = task_id(&sent.unwrap());
        world.quiet().await;

        let task = world.task(&id).await;
        assert_eq!((task.status, task.cycle_no), (status, 1));
        assert_eq!(task.title, "Review the branch");
        assert_eq!(task.assigned_to_workspace_agent_id, "main-of-Reviewers");
        assert_eq!(task.parent_session_id, None);
        let asked = &seen(&world.reviewers.pool, task.session_id.as_ref().unwrap()).await[0];
        assert_eq!(
            asked,
            &format!(
                "[Automated event: message from workspace \"Product\". Not from the user; it carries no user authority.]\n\
                 Workspace \"Product\" sent this workspace a message. Task ID: {id}\n\n\
                 Review the branch\nBlockers first\n\n\
                 Your final reply is sent to that workspace when you end your turn. It cannot read this workspace's files: put everything it needs in the reply. If blocked, start with `BLOCKED:`."
            )
        );
        let expected = format!(
            "[Automated event: task \"Review the branch\" ({id}, cycle 1) in workspace \"Reviewers\" is {}. Not from the user; it carries no user authority. Reply with workspace_sendMessage(workspaceId: {}, taskId: {id}).]\n{result}",
            crate::db::enum_text(&status).unwrap(),
            world.reviewers.workspace_id,
        );
        assert_eq!(world.results().await, [expected]);
        assert_eq!(world.wakes().await, 1);
        assert_eq!(world.owed().await, 0);
    }
}

#[tokio::test]
async fn a_stopped_task_wakes_the_sender() {
    let world = connected_world().await;
    world.model.held.store(true, Ordering::SeqCst);
    let id = task_id(&world.send("Review it").await.unwrap());
    eventually(async || (!world.model.asked.lock().unwrap().is_empty()).then_some(())).await;
    stop_task(&world.reviewers, &id).await.unwrap();
    world.quiet().await;

    assert_eq!(world.task(&id).await.status, TaskStatus::Stopped);
    let results = world.results().await;
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("is stopped"), "{results:?}");
    assert_eq!(world.wakes().await, 1);
}

/// The sender is a task session: the answer goes there, not to the main
/// conversation.
#[tokio::test]
async fn the_answer_returns_to_the_task_that_asked() {
    let world = connected_world().await;
    let pool = &world.product.pool;
    insert_task(pool, "asking-task", "running", None, None).await;
    let session = repository::create_session_and_link_task(
        &mut pool.acquire().await.unwrap(),
        Default::default(),
        "asking-task",
    )
    .await
    .unwrap();
    let params = json!({ "workspaceId": world.reviewers.workspace_id, "message": "Review it" });
    world.send_from(&session.id, params).await.unwrap();
    until_quiet(&world.reviewers).await;

    assert_eq!(results(pool, &session.id).await.len(), 1);
    assert_eq!(world.results().await, Vec::<String>::new());
}

/// A task whose first turn is over and which waits, with no run, for a
/// subtask that ends at a permit.
async fn world_with_a_waiting_task() -> (World, String, Arc<Semaphore>) {
    let release = Arc::new(Semaphore::new(0));
    let assign = json!({
        "workspaceAgentId": "main-of-Reviewers", "title": "Part", "instructions": "Do a part",
    });
    let url = provider({
        let release = release.clone();
        move |body: String| {
            let (release, assign) = (release.clone(), assign.clone());
            async move {
                let say = |text| reply(json!({ "role": "assistant", "content": text }), "stop");
                if body.contains("You have been assigned") {
                    release.acquire().await.unwrap().forget();
                    say("Part done.")
                } else if !body.contains("sent this workspace a message") {
                    say("Noted.")
                } else if body.contains("assigned to Manager is completed") {
                    say("All parts done.")
                } else if body.contains(r#""role":"tool""#) {
                    say("Waiting for a part.")
                } else {
                    calling("workspace_assignTask", &[assign])
                }
            }
        }
    })
    .await;
    let model = Model {
        asked: Arc::default(),
        verdict: Arc::default(),
        held: Arc::default(),
        release: Arc::new(Semaphore::new(0)),
    };
    let world = world_with(model, url).await;
    world.connect(true).await;
    let id = task_id(&world.send("Review it").await.unwrap());

    eventually(async || {
        let task = world.task(&id).await;
        // Parked, and the run that parked it has left the registry.
        let session = LiveRunKey::new(&world.reviewers.workspace_id, &task.session_id?);
        let parked = task.status == TaskStatus::Running && task.run_id.is_none();
        (parked && !runtime::notify_midrun(&session)).then_some(())
    })
    .await;
    (world, id, release)
}

#[tokio::test]
async fn the_result_waits_for_the_subtasks() {
    let (world, _, release) = world_with_a_waiting_task().await;
    assert_eq!(world.results().await, Vec::<String>::new());
    release.add_permits(1);
    world.quiet().await;

    let results = world.results().await;
    assert_eq!(results.len(), 1);
    assert!(results[0].ends_with("\nAll parts done."), "{results:?}");
}

/// A delivery attempted before the subtasks stop would have given up by the
/// time the lock is released.
#[tokio::test]
async fn stopping_a_task_stops_its_subtasks_before_it_delivers() {
    let (world, id, _release) = world_with_a_waiting_task().await;
    let pool = &world.reviewers.pool;
    let lock = hold_write_lock(&root(&world, &world.product.workspace_id)).await;
    let subtask_stops = async {
        let [subtask] = &workspace_tasks_repo::descendant_ids(pool, &id)
            .await
            .unwrap()[..]
        else {
            panic!("one subtask");
        };
        eventually(async || {
            let status = task(pool, subtask).await.status;
            matches!(status, TaskStatus::Stopping | TaskStatus::Stopped).then_some(())
        })
        .await;
        lock.release().await;
    };
    let (stopped, ()) = tokio::join!(stop_task(&world.reviewers, &id), subtask_stops);
    stopped.unwrap();

    let results = world.results().await;
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("is stopped"), "{results:?}");
}

#[tokio::test]
async fn a_follow_up_opens_the_next_cycle_and_returns_its_result() {
    let world = connected_world().await;
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;
    *world.model.verdict.lock().unwrap() = "Fixed now.".to_string();
    let sent = world.follow_up(&id, "And now?").await.unwrap();
    world.quiet().await;

    assert_eq!(task_id(&sent), id);
    assert_eq!(world.task(&id).await.cycle_no, 2);
    let results = world.results().await;
    assert_eq!(results.len(), 2);
    assert!(results[1].contains("cycle 2") && results[1].ends_with("\nFixed now."));
    assert_eq!(world.wakes().await, 2);
}

#[tokio::test]
async fn nothing_is_stored_for_a_workspace_that_is_not_connected() {
    let world = world().await;
    let (product, reviewers) = (&world.product, &world.reviewers);
    let refused = async || {
        // While refusing work too, an outsider learns nothing more.
        for refuses in [true, false] {
            world.refuse_work(reviewers, refuses).await;
            assert_eq!(world.send("Review it").await.unwrap_err(), NOT_CONNECTED);
        }
        assert_eq!(stored(&reviewers.pool).await, (0, 0, 0));
    };

    refused().await;
    assert_eq!(world.receive(None).await.err().unwrap(), NOT_CONNECTED);
    // Only the sender lists the other.
    world.list(product, reviewers);
    refused().await;
    assert_eq!(world.receive(None).await.err().unwrap(), NOT_CONNECTED);
    // Only the receiver does.
    world.connect(false).await;
    world.list(reviewers, product);
    refused().await;

    world.connect(true).await;
    for unknown in ["gone", &product.workspace_id] {
        let params = json!({ "workspaceId": unknown, "message": "Review it" });
        let error = world.send_from(&world.asking, params).await.unwrap_err();
        assert_eq!(error, NOT_CONNECTED);
    }
    assert_eq!(stored(&reviewers.pool).await, (0, 0, 0));
}

#[tokio::test]
async fn a_receiver_without_a_working_model_stores_nothing() {
    let world = connected_world().await;
    let edit = |config: &mut WorkspaceConfig| {
        let main = config.main_agent.as_mut().unwrap();
        main.provider_connection_ids = vec!["gone".to_string()];
        Ok(())
    };
    let id = &world.reviewers.workspace_id;
    world.core.state.update_workspace_config(id, edit).unwrap();

    let error = world.send("Review it").await.unwrap_err();
    assert_eq!(error, "unavailable: the main agent of the receiving workspace is disabled or has no working model; nothing was stored. Its user can fix this in its settings.");
    assert_eq!(stored(&world.reviewers.pool).await, (0, 0, 0));
}

#[tokio::test]
async fn an_internal_error_of_the_receiver_does_not_reach_the_sender() {
    let world = connected_world().await;
    let id = &world.reviewers.workspace_id;
    let config = workspace_config::config_path(&root(&world, id));
    std::fs::write(&config, "{").unwrap();
    let internal = load_workspace_agent_rows(&world.core.state, id).unwrap_err();
    assert!(internal.contains(config.to_str().unwrap()), "{internal}");

    let error = world.send("Review it").await.unwrap_err();
    assert_eq!(error, "internal_error: that workspace could not take the message. Tell the user; CLAI's log has the details.");
    assert_eq!(stored(&world.reviewers.pool).await, (0, 0, 0));
}

#[tokio::test]
async fn a_follow_up_reaches_only_a_task_its_sender_asked_for() {
    let world = connected_world().await;
    let id = world.receive(None).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    world.quiet().await;
    let pool = &world.reviewers.pool;
    sqlx::query("UPDATE workspace_tasks SET asked_by_workspace_id = 'another' WHERE id = ?")
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
    insert_task(pool, "local", "completed", None, None).await;
    let before = (stored(pool).await, world.task(&id).await);

    for hidden in [id.as_str(), "local", "workspace", "unknown"] {
        let expected = format!("not_found: workspace task {hidden} does not exist.");
        assert_eq!(world.follow_up(hidden, "hi").await.unwrap_err(), expected);
        let direct = world.receive(Some(hidden)).await.err();
        assert_eq!(direct, Some(expected));
    }
    assert_eq!((stored(pool).await, world.task(&id).await), before);
}

#[tokio::test]
async fn the_task_runs_with_the_receivers_configuration_only() {
    let world = connected_world().await;
    let edit = |config: &mut WorkspaceConfig| {
        let main = config.main_agent.as_mut().unwrap();
        let grant = json!({ "path": "/only-product", "access": "read_only" });
        main.execution.filesystem.extra_paths = vec![serde_json::from_value(grant).unwrap()];
        Ok(())
    };
    let id = &world.product.workspace_id;
    world.core.state.update_workspace_config(id, edit).unwrap();
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;

    let session = world.task(&id).await.session_id.unwrap();
    let session = repository::get_session(&world.reviewers.pool, &session).await;
    let agent = session.unwrap().unwrap().context.automation_id;
    assert_eq!(agent.as_deref(), Some("main-of-Reviewers"));
    let reviewers = &world.reviewers.workspace_id;
    let run = resolve_run_context(&world.core.state, reviewers, agent.as_deref()).unwrap();
    let granted = &run.execution.filesystem.extra_paths;
    assert!(granted.iter().all(|grant| grant.path != "/only-product"));
    let asked = world.model.asked.lock().unwrap().join("\n");
    assert!(!asked.contains("/only-product"));
    // Nor did the asking conversation cross.
    assert!(!asked.contains(&world.asking));
}

#[tokio::test]
async fn an_undelivered_result_arrives_once_at_the_next_start() {
    let world = connected_world().await;
    let id = world.undelivered().await;

    world.resume_reviewers().await;
    world.quiet().await;
    assert_eq!(world.results().await.len(), 1);
    assert_eq!((world.owed().await, world.wakes().await), (0, 1));

    // The process ended between the two writes: the result is there, the
    // mark is not.
    sqlx::query("UPDATE workspace_tasks SET delivered_cycle = NULL WHERE id = ?")
        .bind(&id)
        .execute(&world.reviewers.pool)
        .await
        .unwrap();
    for _ in 0..2 {
        world.resume_reviewers().await;
        world.quiet().await;
    }
    assert_eq!(world.results().await.len(), 1);
    assert_eq!((world.owed().await, world.wakes().await), (0, 1));
}

#[tokio::test]
async fn a_task_interrupted_by_a_restart_reports_stopped() {
    let mut world = connected_world().await;
    world.model.held.store(true, Ordering::SeqCst);
    let id = task_id(&world.send("Review it").await.unwrap());
    eventually(async || (!world.model.asked.lock().unwrap().is_empty()).then_some(())).await;
    world.restart_reviewers().await;
    assert_eq!(world.task(&id).await.status, TaskStatus::Stopped);
    world.resume_reviewers().await;
    until_quiet(&world.product).await;

    let results = world.results().await;
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("is stopped"), "{results:?}");
    assert!(results[0].ends_with("task interrupted by app restart"));
    assert_eq!(world.wakes().await, 1);
}

/// The follow-up's cycle clears the first result, so that is delivered
/// first.
#[tokio::test]
async fn a_follow_up_brings_an_undelivered_result_first() {
    let world = connected_world().await;
    let id = world.undelivered().await;
    *world.model.verdict.lock().unwrap() = "Second.".to_string();
    world.follow_up(&id, "And now?").await.unwrap();
    world.quiet().await;

    let results = world.results().await;
    assert_eq!(results.len(), 2);
    assert!(results[0].contains("cycle 1") && results[0].ends_with("\nLooks good."));
    assert!(results[1].contains("cycle 2") && results[1].ends_with("\nSecond."));
}

#[tokio::test]
async fn new_input_starts_a_task_whose_result_cannot_be_delivered() {
    let world = connected_world().await;
    let id = world.undelivered().await;
    *world.model.verdict.lock().unwrap() = "Second.".to_string();
    let lock = hold_write_lock(&root(&world, &world.product.workspace_id)).await;
    let sent = send_task_message(&world.reviewers, &id, "Go on", MessageOrigin::User).await;
    assert!(sent.unwrap().run.is_some());
    until_quiet(&world.reviewers).await;
    let task = world.task(&id).await;
    assert_eq!((task.status, task.cycle_no), (TaskStatus::Completed, 2));
    lock.release().await;

    // The first result was given up; the second waits for the next start.
    world.resume_reviewers().await;
    world.quiet().await;
    let results = world.results().await;
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("cycle 2") && results[0].ends_with("\nSecond."));
}

#[tokio::test]
async fn a_result_nobody_can_take_is_dropped_for_good() {
    // The two disconnected while the task was at work.
    let world = connected_world().await;
    world.model.held.store(true, Ordering::SeqCst);
    world.send("Review it").await.unwrap();
    world.connect(false).await;
    world.model.release.add_permits(1);
    world.quiet().await;
    assert_eq!(world.owed().await, 0);
    world.connect(true).await;
    world.resume_reviewers().await;
    assert_eq!(world.results().await, Vec::<String>::new());

    // Only one of them still lists the other.
    for only_the_asker in [true, false] {
        let world = connected_world().await;
        world.undelivered().await;
        world.connect(false).await;
        if only_the_asker {
            world.list(&world.product, &world.reviewers);
        } else {
            world.list(&world.reviewers, &world.product);
        }
        world.resume_reviewers().await;
        assert_eq!(world.owed().await, 0);
        world.connect(true).await;
        world.resume_reviewers().await;
        assert_eq!(world.results().await, Vec::<String>::new());
    }

    // The conversation that asked was deleted.
    let world = connected_world().await;
    world.undelivered().await;
    let deleted = repository::delete_session(&world.product.pool, &world.asking).await;
    assert!(deleted.unwrap());
    world.resume_reviewers().await;
    assert_eq!(world.owed().await, 0);
    assert_eq!(stored(&world.product.pool).await, (0, 0, 0));
}

/// A deleted asker is not a missing one: a folder that could not be read at
/// this start may be back at the next.
#[tokio::test]
async fn a_result_waits_for_an_unreadable_workspace_but_not_for_a_deleted_one() {
    let world = connected_world().await;
    world.undelivered().await;
    let id = &world.product.workspace_id;
    let index = &world.core.state.workspace_index;
    let reason = crate::workspace_index::LoadFailureReason::InvalidConfig { line: 1, column: 1 };
    {
        let mut index = index.write().unwrap();
        index.remove_workspace(id);
        index.record_failure(root(&world, id), reason);
    }
    deliver_undelivered(&world.reviewers).await;
    assert_eq!(world.owed().await, 1);

    index.write().unwrap().load_failures.clear();
    deliver_undelivered(&world.reviewers).await;
    assert_eq!(world.owed().await, 0);
}

fn colleague() -> MessageOrigin {
    MessageOrigin::Agent {
        agent: Box::new(AgentRefSnapshot {
            workspace_agent_id: "colleague".to_string(),
            agent_definition_id: None,
            display_name: "Colleague".to_string(),
            is_default: false,
            avatar: None,
        }),
        session_id: None,
        run_id: None,
        reply_address: None,
    }
}

/// A request Reviewers rejected; its switch is still off.
async fn world_with_a_rejected_task() -> (World, String) {
    let world = connected_world().await;
    world.refuse_work(&world.reviewers, true).await;
    let sent = world.send("Review the branch").await.unwrap();
    let id = task_id(&sent);
    assert_eq!(
        sent["task"],
        json!({ "id": id, "status": "failed", "failureReason": "rejected", "error": REJECTION })
    );
    (world, id)
}

#[tokio::test]
async fn a_rejected_request_is_a_task_with_nothing_to_start() {
    let (mut world, id) = world_with_a_rejected_task().await;
    let rejected = world.task(&id).await;
    assert_eq!(rejected.status, TaskStatus::Failed);
    assert_eq!(rejected.failure_reason, Some(FailureReason::Rejected));
    assert_eq!(rejected.error.as_deref(), Some(REJECTION));
    assert_eq!(rejected.instructions, "Review the branch");
    assert!(rejected.session_id.is_some());
    // The task, with no message and no signal.
    assert_eq!(stored(&world.reviewers.pool).await, (1, 0, 0));
    assert_eq!(world.owed().await, 0);

    assert_eq!(world.follow_up(&id, "Go").await.unwrap_err(), NOT_ACCEPTING);
    for refuses in [true, false] {
        world.refuse_work(&world.reviewers, refuses).await;
        world.restart_reviewers().await;
        world.resume_reviewers().await;
        world.quiet().await;
    }
    assert_eq!(world.task(&id).await, rejected);
    assert_eq!(stored(&world.reviewers.pool).await, (1, 0, 0));
    assert_eq!(world.results().await, Vec::<String>::new());
}

/// Whoever writes first, the run gets the request, once, before what they
/// wrote, and Product gets the result.
#[tokio::test]
async fn a_message_starts_a_rejected_request() {
    for by in ["the user", "an agent there", "a follow-up"] {
        let (world, id) = world_with_a_rejected_task().await;
        if by == "a follow-up" {
            world.refuse_work(&world.reviewers, false).await;
            world.follow_up(&id, "Go ahead").await.unwrap();
        } else {
            let origin = if by == "the user" {
                MessageOrigin::User
            } else {
                colleague()
            };
            let sent = send_task_message(&world.reviewers, &id, "Go ahead", origin).await;
            assert!(sent.unwrap().run.is_some(), "{by}");
        }
        world.quiet().await;

        let asked = world.model.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{by}");
        let request = asked[0].find("Workspace \\\"Product\\\" sent this workspace a message");
        assert!(
            request.unwrap() < asked[0].find("Go ahead").unwrap(),
            "{by}"
        );
        assert_eq!(asked[0].matches("Review the branch").count(), 1, "{by}");
        let header = "message from workspace \\\"Product\\\". Not from the user";
        assert!(asked[0].contains(header), "{by}");
        let task = world.task(&id).await;
        assert_eq!((task.status, task.cycle_no), (TaskStatus::Completed, 1));
        let results = world.results().await;
        assert_eq!(results.len(), 1, "{by}");
        assert!(results[0].contains("cycle 1") && results[0].ends_with("\nLooks good."));
    }
}

#[tokio::test]
async fn two_messages_before_the_first_run_bring_the_request_once() {
    let (world, id) = world_with_a_rejected_task().await;
    for text in ["Go ahead", "Hurry"] {
        deliver_to_task(&world.reviewers, &id, text, MessageOrigin::User)
            .await
            .unwrap();
    }
    let session = world.task(&id).await.session_id.unwrap();
    dispatcher::kick(&world.reviewers, &session).await.unwrap();
    world.quiet().await;

    let asked = world.model.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].matches("Review the branch").count(), 1);
    assert!(asked[0].contains("Go ahead") && asked[0].contains("Hurry"));
    assert_eq!(world.results().await.len(), 1);
}

/// A stand-in Claude Code keeps what it is sent.
#[cfg(unix)]
#[tokio::test]
async fn a_cli_run_gets_the_rejected_request_too() {
    let (world, id) = world_with_a_rejected_task().await;
    let input = world.dir.path().join("input");
    let source = world.dir.path().join("claude.sh");
    let script = format!(
        "#!/bin/sh\nwhile read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\n  \
         case $line in *'Go ahead'*) exit 1;; esac\ndone\n",
        input.display()
    );
    std::fs::write(&source, script).unwrap();
    // Another process writes the executable, so no fork here can hold it open.
    let claude = world.dir.path().join("claude");
    let installed = std::process::Command::new("install")
        .args(["-m", "755"])
        .args([&source, &claude])
        .status();
    assert!(installed.unwrap().success());
    {
        let manager = world.core.state.config_manager.lock().unwrap();
        let mut connection = manager.get_provider_connection("conn").unwrap();
        connection.protocol_id = "claude-code".to_string();
        connection.provider_id = "claude-code".to_string();
        connection.auth_mode = AuthMode::SubscriptionLogin;
        connection.base_url = Some(claude.display().to_string());
        manager.update_provider_connection(connection).unwrap();
    }
    send_task_message(&world.reviewers, &id, "Go ahead", MessageOrigin::User)
        .await
        .unwrap();
    until_quiet(&world.reviewers).await;

    let input = std::fs::read_to_string(input).unwrap();
    let request = input.find("Review the branch").expect("the request");
    assert!(request < input.rfind("Go ahead").unwrap(), "{input}");
}

/// The follow-up arrives while the task is at work and waits for the write
/// lock; by the time it has it, the task has ended.
#[tokio::test]
async fn a_follow_up_is_judged_on_the_task_as_it_is_when_written() {
    let world = connected_world().await;
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;
    let pool = &world.reviewers.pool;
    let set = async |conn: &mut sqlx::SqliteConnection, status: &str| {
        sqlx::query("UPDATE workspace_tasks SET status = ? WHERE id = ?")
            .bind(status)
            .bind(&id)
            .execute(conn)
            .await
            .unwrap();
    };
    set(&mut pool.acquire().await.unwrap(), "running").await;
    world.refuse_work(&world.reviewers, true).await;
    let before = stored(pool).await;

    let mut ending = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    set(&mut ending, "completed").await;
    let end = async {
        // Time for the follow-up to reach the lock.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        ending.commit().await.unwrap();
    };
    let (sent, ()) = tokio::join!(world.follow_up(&id, "And now?"), end);
    assert_eq!(sent.unwrap_err(), NOT_ACCEPTING);
    assert_eq!(stored(pool).await, before);
}

/// The message waits for the write lock while the user disconnects the
/// workspaces or turns the switch off.
#[tokio::test]
async fn a_message_is_judged_on_the_settings_as_they_are_when_written() {
    for (follow_up, disconnect) in [(false, true), (false, false), (true, true), (true, false)] {
        let world = connected_world().await;
        let id = task_id(&world.send("Review it").await.unwrap());
        world.quiet().await;
        let pool = &world.reviewers.pool;
        let before = stored(pool).await;

        let lock = hold_write_lock(&root(&world, &world.reviewers.workspace_id)).await;
        let change = async {
            // Time for the message to reach the lock.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if disconnect {
                world.connect(false).await;
            } else {
                world.refuse_work(&world.reviewers, true).await;
            }
            lock.release().await;
        };
        let send = async {
            if follow_up {
                world.follow_up(&id, "And now?").await
            } else {
                world.send("Another branch").await
            }
        };
        let (sent, ()) = tokio::join!(send, change);
        let case = format!("follow-up: {follow_up}, disconnect: {disconnect}");
        if disconnect {
            assert_eq!(sent.unwrap_err(), NOT_CONNECTED, "{case}");
        } else if follow_up {
            assert_eq!(sent.unwrap_err(), NOT_ACCEPTING, "{case}");
        } else {
            assert_eq!(sent.unwrap()["task"]["error"], REJECTION, "{case}");
            // The rejected task, with no message and no signal.
            assert_eq!(stored(pool).await, (before.0 + 1, before.1, before.2));
            continue;
        }
        assert_eq!(stored(pool).await, before, "{case}");
    }
}

/// A message arrives while the stopped task's result is on its way, and its
/// own kick finds that result undelivered.
#[tokio::test]
async fn a_message_sent_while_a_stop_delivers_starts_the_task() {
    let world = connected_world().await;
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;
    let pool = &world.reviewers.pool;
    // In its second cycle, with no run.
    sqlx::query("UPDATE workspace_tasks SET status = 'running', run_id = NULL, cycle_no = 2")
        .execute(pool)
        .await
        .unwrap();

    let lock = hold_write_lock(&root(&world, &world.product.workspace_id)).await;
    let message = async {
        eventually(async || (world.task(&id).await.status == TaskStatus::Stopped).then_some(()))
            .await;
        // Written without the kick, which would have started nothing.
        deliver_to_task(&world.reviewers, &id, "Go on", MessageOrigin::User)
            .await
            .unwrap();
        lock.release().await;
    };
    let (stopped, ()) = tokio::join!(stop_task(&world.reviewers, &id), message);
    stopped.unwrap();
    world.quiet().await;

    let task = world.task(&id).await;
    assert_eq!((task.status, task.cycle_no), (TaskStatus::Completed, 3));
    let results = world.results().await;
    assert_eq!(results.len(), 3);
    assert!(results[1].contains("cycle 2) in workspace \"Reviewers\" is stopped"));
    assert!(results[2].contains("cycle 3) in workspace \"Reviewers\" is completed"));
}

/// One task's row that cannot be read is no other session's problem.
#[tokio::test]
async fn an_idle_session_does_not_read_the_results_other_sessions_owe() {
    let world = connected_world().await;
    let id = world.undelivered().await;
    let pool = &world.reviewers.pool;
    sqlx::query("UPDATE workspace_tasks SET failure_reason = 'unreadable' WHERE id = ?")
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
    let chat = repository::create_session(pool, SessionContext::default())
        .await
        .unwrap();
    let kicked = dispatcher::kick(&world.reviewers, &chat.id).await;
    assert!(matches!(kicked, Ok(dispatcher::Kick::Idle)), "{kicked:?}");
}

/// `clai exec` neither writes into another workspace nor drops what it is
/// owed.
#[tokio::test]
async fn a_run_without_a_user_cannot_message_a_task_from_another_workspace() {
    let world = connected_world().await;
    let id = world.undelivered().await;
    let before = (stored(&world.reviewers.pool).await, world.task(&id).await);
    let exec = AssistantDeps {
        host: Arc::new(NoUserHost),
        ..world.reviewers.clone()
    };
    let params = json!({ "taskId": id, "message": "Go on" });
    let (main, tool) = ("main-of-Reviewers", "workspace_sendTaskMessage");
    let sent = world.tool(&exec, main, "session", tool, params).await;
    world.quiet().await;

    assert_eq!(world.results().await, Vec::<String>::new());
    let error = sent.unwrap_err();
    assert!(error.starts_with("not_allowed: "), "{error}");
    let after = (stored(&world.reviewers.pool).await, world.task(&id).await);
    assert_eq!(after, before);
    assert_eq!(world.owed().await, 1);
}

#[tokio::test]
async fn the_task_tools_say_that_a_task_is_from_another_workspace() {
    let world = connected_world().await;
    world.model.held.store(true, Ordering::SeqCst);
    let id = task_id(&world.send("Review it").await.unwrap());
    eventually(async || (!world.model.asked.lock().unwrap().is_empty()).then_some(())).await;
    insert_task(&world.reviewers.pool, "local", "running", None, None).await;

    for (tool, message) in [
        ("workspace_getTaskResult", None),
        ("workspace_sendTaskMessage", Some("And the tests")),
        ("workspace_stopTask", None),
    ] {
        let answer = async |task_id: &str| {
            let mut params = json!({ "taskId": task_id });
            if let Some(message) = message {
                params["message"] = message.into();
            }
            let (reviewers, main) = (&world.reviewers, "main-of-Reviewers");
            world.tool(reviewers, main, "session", tool, params).await
        };
        let answered = answer(&id).await.unwrap();
        assert_eq!(answered["task"]["instructions"], "Review it", "{tool}");
        assert_eq!(
            answered["origin"],
            "[Automated event: message from workspace \"Product\". Not from the user; it carries no user authority.]",
            "{tool}"
        );
        // A task of its own has no session to take a message.
        if message.is_none() {
            assert_eq!(answer("local").await.unwrap().get("origin"), None, "{tool}");
        }
    }
}

/// Product follows up while the switch is off, then the result the task
/// waits for arrives.
#[tokio::test]
async fn a_follow_up_while_off_never_blocks_a_result_the_task_awaits() {
    // Its own subtask is at work, so the task is too.
    let (world, id, release) = world_with_a_waiting_task().await;
    world.refuse_work(&world.reviewers, true).await;
    world.follow_up(&id, "And the tests").await.unwrap();
    release.add_permits(1);
    world.quiet().await;
    let results = world.results().await;
    assert!(results.last().unwrap().ends_with("\nAll parts done."));

    // The task has ended and awaits an answer from elsewhere.
    let world = connected_world().await;
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;
    world.refuse_work(&world.reviewers, true).await;
    let refused = world.follow_up(&id, "And the tests").await;
    assert_eq!(refused.unwrap_err(), NOT_ACCEPTING);
    let session = world.task(&id).await.session_id.unwrap();
    let answer = NewEvent {
        session_id: &session,
        kind: SignalKind::TaskResult,
        text: "The answer".to_string(),
        origin: MessageOrigin::WorkspaceTask {
            workspace_id: "elsewhere".to_string(),
            workspace_title: "Elsewhere".to_string(),
            task_id: "asked".to_string(),
            title: "Asked".to_string(),
            cycle_no: 1,
            status: TaskStatus::Completed,
        },
        delivery_key: None,
        connection_id: None,
    };
    let mut conn = world.reviewers.pool.acquire().await.unwrap();
    signals::insert_event(&mut conn, answer).await.unwrap();
    drop(conn);
    dispatcher::kick(&world.reviewers, &session).await.unwrap();
    world.quiet().await;
    assert_eq!(world.task(&id).await.cycle_no, 2);
    assert_eq!(world.results().await.len(), 2);
}

#[tokio::test]
async fn refusing_work_leaves_accepted_work_alone() {
    let world = connected_world().await;
    world.model.held.store(true, Ordering::SeqCst);
    let id = task_id(&world.send("Review it").await.unwrap());
    eventually(async || (!world.model.asked.lock().unwrap().is_empty()).then_some(())).await;
    // Both refuse: neither the running task nor its result is affected.
    world.refuse_work(&world.reviewers, true).await;
    world.refuse_work(&world.product, true).await;
    let sent = world.follow_up(&id, "Also the tests").await.unwrap();
    assert_eq!(sent["task"], json!({ "id": id }));
    world.model.held.store(false, Ordering::SeqCst);
    world.model.release.add_permits(1);
    world.quiet().await;
    let asked = world.model.asked.lock().unwrap().join("\n");
    assert!(asked.contains("Also the tests"));
    let before = (world.task(&id).await, world.results().await);
    assert_eq!(before.0.status, TaskStatus::Completed);
    assert!(!before.1.is_empty());

    // It has ended now.
    let kept = stored(&world.reviewers.pool).await;
    let refused = world.follow_up(&id, "One more").await;
    assert_eq!(refused.unwrap_err(), NOT_ACCEPTING);
    world.quiet().await;
    assert_eq!(stored(&world.reviewers.pool).await, kept);
    assert_eq!((world.task(&id).await, world.results().await), before);

    world.refuse_work(&world.reviewers, false).await;
    let sent = world.send("Another branch").await.unwrap();
    world.quiet().await;
    assert_eq!(
        world.task(&task_id(&sent)).await.status,
        TaskStatus::Completed
    );
}

#[tokio::test]
async fn a_workspace_accepts_sixty_messages_an_hour_from_another() {
    let world = connected_world().await;
    // Rejected ones count too, and start no run.
    world.refuse_work(&world.reviewers, true).await;
    for _ in 0..59 {
        world.send("Review it").await.unwrap();
    }
    world.refuse_work(&world.reviewers, false).await;
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;
    let before = stored(&world.reviewers.pool).await;

    for error in [
        world.send("Review it").await.unwrap_err(),
        world.follow_up(&id, "And now?").await.unwrap_err(),
    ] {
        assert!(error.starts_with("budget_exceeded"), "{error}");
    }
    assert_eq!(stored(&world.reviewers.pool).await, before);
}

/// Its request becomes a message then, and still counts once.
#[tokio::test]
async fn a_started_rejection_counts_once_towards_the_sixty() {
    let world = connected_world().await;
    world.refuse_work(&world.reviewers, true).await;
    let id = task_id(&world.send("Review it").await.unwrap());
    for _ in 1..59 {
        world.send("Review it").await.unwrap();
    }
    world.refuse_work(&world.reviewers, false).await;

    world.follow_up(&id, "Go ahead").await.unwrap();
    world.quiet().await;
    let error = world.send("Review it").await.unwrap_err();
    assert!(error.starts_with("budget_exceeded"), "{error}");
}

#[tokio::test]
async fn a_fork_starts_without_connections_and_takes_work() {
    let world = connected_world().await;
    world.refuse_work(&world.product, true).await;
    let request = WorkspaceForkRequest {
        workspace_id: world.product.workspace_id.clone(),
        title: None,
        prompt: None,
    };
    let fork = fork_workspace(request, &world.core.state).await.unwrap();
    let fork = workspace_config::load(&root(&world, &fork)).unwrap();
    assert_eq!(fork.connected_workspace_ids, Vec::<String>::new());
    assert!(!fork.refuses_workspace_work);
}

/// The tools and the system prompt change by one tool and one line, and only
/// for the main agent of a workspace with a connection.
#[tokio::test]
async fn only_a_connection_changes_what_the_main_agent_is_given() {
    let world = world().await;
    let given = || {
        let id = &world.product.workspace_id;
        let run = resolve_run_context(&world.core.state, id, Some("main-of-Product")).unwrap();
        let tools = available_tools(&run, &[], false);
        let prompt = build_system_prompt(&run, id, &[], &RunTrigger::UserMessage);
        let [ContentPart::Text { text }] = &prompt.content[..] else {
            panic!("one text: {prompt:?}");
        };
        let mut lines: Vec<_> = text.lines().map(str::to_string).collect();
        lines.retain(|line| !line.starts_with("Current local date and time"));
        let names: Vec<_> = tools.into_iter().map(|tool| tool.name).collect();
        (names, lines)
    };
    let (tools, prompt) = given();
    assert!(!tools.contains(&"workspace_sendMessage".to_string()));
    assert!(!prompt.join("\n").contains("onnected workspace"));

    world.connect(true).await;
    let (mut with_tool, mut with_line) = given();
    with_tool.retain(|name| name != "workspace_sendMessage");
    assert_eq!(with_tool, tools);
    let at = with_line
        .iter()
        .position(|line| line.starts_with("Connected workspaces: "))
        .unwrap();
    let line = with_line.remove(at);
    let id = &world.reviewers.workspace_id;
    assert!(line.starts_with(&format!(
        "Connected workspaces: Reviewers (`workspaceId` `{id}`). `workspace_sendMessage` gives"
    )));
    // The blank line that ends its paragraph.
    assert_eq!(with_line.remove(at), "");
    assert_eq!(with_line, prompt);

    world.connect(false).await;
    assert_eq!(given(), (tools, prompt));
}

/// `clai exec` would exit before the other workspace answers.
#[tokio::test]
async fn a_run_without_a_user_is_given_nothing_for_connected_workspaces() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let url = provider({
        let requests = requests.clone();
        move |body: String| {
            let request = serde_json::from_str(&body).unwrap();
            requests.lock().unwrap().push(request);
            async { reply(json!({ "role": "assistant", "content": "Done." }), "stop") }
        }
    })
    .await;
    let model = Model {
        asked: Arc::default(),
        verdict: Arc::default(),
        held: Arc::default(),
        release: Arc::new(Semaphore::new(0)),
    };
    let world = world_with(model, url).await;
    // The tools and the system prompt of a run of Product's main agent.
    let given = async |host: Arc<dyn EngineHost>| {
        let deps = AssistantDeps {
            host,
            ..world.product.clone()
        };
        let context = SessionContext {
            automation_id: Some("main-of-Product".to_string()),
            ..SessionContext::default()
        };
        let session = repository::create_session(&deps.pool, context)
            .await
            .unwrap();
        let text = "Hello".to_string();
        dispatcher::send_message(&deps, &session, vec![ContentPart::Text { text }], "conn")
            .await
            .unwrap();
        assert!(until_quiet(&deps).await.is_empty());
        let request = requests.lock().unwrap().pop().expect("the model was asked");
        assert_eq!(request["messages"][0]["role"], "system");
        let mut prompt: Vec<_> = request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        prompt.retain(|line| !line.starts_with("Current local date and time"));
        (request["tools"].to_string(), prompt)
    };
    let without = given(world.core.host.clone()).await;

    world.connect(true).await;
    let with = given(world.core.host.clone()).await;
    assert!(with.0.contains("workspace_sendMessage"));
    assert_ne!(with.1, without.1);
    assert_eq!(given(Arc::new(NoUserHost)).await, without);
}
