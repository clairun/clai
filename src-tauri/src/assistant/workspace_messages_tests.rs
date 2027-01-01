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
use crate::assistant::host_tests::{
    calling, eventually, provider, reply, run_statuses, until_quiet, TestHost,
};
use crate::assistant::no_user_host::NoUserHost;
use crate::assistant::repository::{self, CreateRunParams};
use crate::assistant::run_context::{resolve_run_context, RunContext};
use crate::assistant::runtime::{self, LiveRunKey};
use crate::assistant::system_prompt::build_system_prompt;
use crate::assistant::tools::workspace_messages::{deliver_undelivered, receive, WorkspaceMessage};
use crate::assistant::tools::workspace_tasks::{deliver_message, send_task_message, stop_task};
use crate::assistant::tools::{available_tools, execute_tool, ToolExecutionContext};
use crate::assistant::types::{ContentPart, MessageOrigin, RunStatus, RunTrigger, SessionContext};
use crate::assistant::workspace_agents::load_workspace_agent_rows;
use crate::assistant::workspace_tasks_repo::{self, FailureReason, TaskStatus, WorkspaceTaskRow};
use crate::config::global_agents::AgentDefinition;
use crate::config::workspace_config::{WorkspaceAgent, WorkspaceAssignment};
use crate::config::{workspace_config, NetworkMode, SandboxSessionBusConfig, WorkspaceConfig};
use crate::core::methods::{self, Core};
use crate::db::test_support::{hold_write_lock, insert_task, restart};
use crate::db::DbPool;
use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};

const NOT_CONNECTED: &str = "not_allowed: that workspace is not connected to this one. The user connects workspaces in Settings → General.";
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
        can_run(config.main_agent.as_mut().unwrap());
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
    ended_run(&product.pool, &asking).await;
    World {
        dir,
        core,
        product,
        reviewers,
        asking,
        model,
    }
}

fn can_run(agent: &mut WorkspaceAgent) {
    agent.provider_connection_ids = vec!["conn".to_string()];
    // The unit test binary has no sandbox helper beside it.
    agent.execution.sandbox.network_access.mode = NetworkMode::HostNetwork;
    agent.execution.sandbox.session_bus = SandboxSessionBusConfig::Deny;
}

/// Gives the session a past run, whose connection its next one takes.
async fn ended_run(pool: &DbPool, session_id: &str) {
    let run = CreateRunParams {
        session_id: session_id.to_string(),
        status: RunStatus::Completed,
        trigger: RunTrigger::UserMessage,
        connection_id: "conn".to_string(),
        protocol_id: "openai".to_string(),
        model_id: "model".to_string(),
        error: None,
    };
    repository::create_run(pool, run).await.unwrap();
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

    /// Adds the agent `member` to Product.
    fn add_member(&self, enabled: bool) {
        let mut behavior = WorkspaceAgent::new_manager("definition".to_string(), 1);
        behavior.name = "Member".to_string();
        can_run(&mut behavior);
        let definition = AgentDefinition {
            id: "definition".to_string(),
            revision: 1,
            archived: false,
            behavior,
        };
        let manager = self.core.state.config_manager.lock().unwrap();
        manager
            .update(|config| config.agent_definitions.push(definition))
            .unwrap();
        drop(manager);
        let assignment = WorkspaceAssignment {
            id: "member".to_string(),
            agent_definition_id: "definition".to_string(),
            enabled,
            context: String::new(),
            filesystem_grants: Vec::new(),
            created_at: 2,
            updated_at: 2,
        };
        let edit = |config: &mut WorkspaceConfig| {
            config.assignments.push(assignment);
            Ok(())
        };
        let state = &self.core.state;
        state
            .update_workspace_config(&self.product.workspace_id, edit)
            .unwrap();
    }

    /// The tools and the prompt lines of an agent of Product.
    fn given(&self, agent: &str, trigger: &RunTrigger) -> (Vec<String>, Vec<String>) {
        let id = &self.product.workspace_id;
        let run = resolve_run_context(&self.core.state, id, Some(agent)).unwrap();
        let tools = available_tools(&run, &[], *trigger == RunTrigger::WorkspaceTask);
        let prompt = build_system_prompt(&run, id, &[], trigger);
        let [ContentPart::Text { text }] = &prompt.content[..] else {
            panic!("one text: {prompt:?}");
        };
        let mut lines: Vec<_> = text.lines().map(str::to_string).collect();
        lines.retain(|line| !line.starts_with("Current local date and time"));
        let names: Vec<_> = tools.into_iter().map(|tool| tool.name).collect();
        (names, lines)
    }

    /// Describes Reviewers.
    async fn describe(&self, description: &str) -> Result<String, Value> {
        let id = &self.reviewers.workspace_id;
        let params = json!({ "workspaceId": id, "description": description });
        let saved = methods::call(&self.core, "workspace_set_service_description", &params);
        saved.expect("a core method").await
    }

    /// Deletes the connection both workspaces run on, or turns it off.
    fn lose_connection(&self, deleted: bool) {
        let manager = self.core.state.config_manager.lock().unwrap();
        manager
            .update(|config| match deleted {
                true => config.provider_connections.clear(),
                false => config.provider_connections[0].enabled = false,
            })
            .unwrap();
    }

    async fn refuse_work(&self, workspace: &AssistantDeps, refuses: bool) {
        let params = json!({ "workspaceId": workspace.workspace_id, "refuses": refuses });
        self.call("workspace_set_refuses_work", params).await;
    }

    /// Product's main agent calls `workspace_sendRequest` in `session_id`.
    async fn send_from(&self, session_id: &str, params: Value) -> Result<Value, String> {
        let (product, main) = (&self.product, "main-of-Product");
        self.tool(product, main, session_id, "workspace_sendRequest", params)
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
        let state = &self.core.state;
        // An agent that left the workspace while it ran has none any more.
        let run_context = resolve_run_context(state, &workspace.workspace_id, Some(agent))
            .unwrap_or_else(|_| RunContext {
                automation_id: Some(agent.to_string()),
                ..RunContext::default()
            });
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

    /// The session of a running task in Product.
    async fn running_task(&self) -> String {
        let pool = &self.product.pool;
        insert_task(pool, "asking-task", "running", None, None).await;
        let mut conn = pool.acquire().await.unwrap();
        let session =
            repository::create_session_and_link_task(&mut conn, Default::default(), "asking-task");
        session.await.unwrap().id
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
            "[Automated event: task \"Review the branch\" ({id}, cycle 1) in workspace \"Reviewers\" is {}. Not from the user; it carries no user authority. Reply with workspace_sendRequest(workspaceId: {}, taskId: {id}).]\n{result}",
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
    let session = world.running_task().await;
    let params = json!({ "workspaceId": world.reviewers.workspace_id, "message": "Review it" });
    world.send_from(&session, params).await.unwrap();
    until_quiet(&world.reviewers).await;

    assert_eq!(results(pool, &session).await.len(), 1);
    assert_eq!(world.results().await, Vec::<String>::new());
}

/// A teammate asks from its task and ends its turn. The answer reopens that
/// task, whose creator then gets a second result.
#[tokio::test]
async fn the_answer_returns_to_the_member_that_asked_from_its_task() {
    let release = Arc::new(Semaphore::new(0));
    let message = Arc::new(Mutex::new(Value::Null));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let url = provider({
        let (release, message, prompts) = (release.clone(), message.clone(), prompts.clone());
        move |body: String| {
            let (release, message, prompts) = (release.clone(), message.clone(), prompts.clone());
            async move {
                let say = |text| reply(json!({ "role": "assistant", "content": text }), "stop");
                if body.contains("sent this workspace a message") {
                    release.acquire().await.unwrap().forget();
                    return say("Looks good.");
                }
                if !body.contains("You have been assigned") {
                    return say("Noted.");
                }
                let answer = if body.contains("Looks good.") {
                    say("The review is in.")
                } else if body.contains(r#""role":"tool""#) {
                    say("Waiting for Reviewers.")
                } else {
                    calling("workspace_sendRequest", &[message.lock().unwrap().clone()])
                };
                prompts.lock().unwrap().push(body);
                answer
            }
        }
    })
    .await;
    let model = Model {
        asked: Arc::default(),
        verdict: Arc::default(),
        held: Arc::default(),
        release: release.clone(),
    };
    let world = world_with(model, url).await;
    world.connect(true).await;
    world.add_member(true);
    *message.lock().unwrap() =
        json!({ "workspaceId": world.reviewers.workspace_id, "message": "Review it" });
    let assign = json!({
        "workspaceAgentId": "member", "title": "Part", "instructions": "Get a review",
    });
    let (product, tool) = (&world.product, "workspace_assignTask");
    let assigned = world.tool(product, "main-of-Product", &world.asking, tool, assign);
    let id = task_id(&assigned.await.unwrap());
    let ended = eventually(async || {
        let task = task(&product.pool, &id).await;
        task.status.is_terminal().then_some(task)
    });
    let ended = ended.await;
    assert_eq!((ended.status, ended.cycle_no), (TaskStatus::Completed, 1));
    assert!(prompts.lock().unwrap()[0].contains("Connected teams: Reviewers"));

    release.add_permits(1);
    world.quiet().await;
    let asked: Vec<String> =
        sqlx::query_scalar("SELECT assigned_to_workspace_agent_id FROM workspace_tasks")
            .fetch_all(&world.reviewers.pool)
            .await
            .unwrap();
    assert_eq!(asked, ["main-of-Reviewers"]);
    let answers = results(&product.pool, &ended.session_id.unwrap()).await;
    assert_eq!(answers.len(), 1);
    assert!(answers[0].ends_with("\nLooks good."));
    let ended = task(&product.pool, &id).await;
    assert_eq!((ended.status, ended.cycle_no), (TaskStatus::Completed, 2));
    let reports = world.results().await;
    assert_eq!(reports.len(), 2);
    assert!(reports[0].ends_with("\nWaiting for Reviewers."));
    assert!(reports[1].ends_with("\nThe review is in."));
}

/// The task belongs to the workspace: a teammate that has its id may follow
/// up, and the result still goes to the conversation that asked first.
#[tokio::test]
async fn a_member_follows_up_on_a_task_the_main_agent_gave() {
    let world = connected_world().await;
    world.add_member(true);
    let id = task_id(&world.send("Review it").await.unwrap());
    world.quiet().await;
    let session = world.running_task().await;
    let params = json!({
        "workspaceId": world.reviewers.workspace_id, "message": "And now?", "taskId": id,
    });
    let (product, tool) = (&world.product, "workspace_sendRequest");
    let sent = world.tool(product, "member", &session, tool, params).await;
    assert_eq!(task_id(&sent.unwrap()), id);
    until_quiet(&world.reviewers).await;

    assert_eq!(world.task(&id).await.cycle_no, 2);
    assert_eq!(world.results().await.len(), 2);
    assert_eq!(results(&product.pool, &session).await, Vec::<String>::new());
}

#[tokio::test]
async fn only_an_enabled_agent_of_the_workspace_can_send() {
    let world = connected_world().await;
    world.add_member(false);
    let session = world.running_task().await;
    for (agent, refusal) in [("member", "agent_disabled: "), ("gone", "not_member: ")] {
        let params = json!({ "workspaceId": world.reviewers.workspace_id, "message": "Review it" });
        let (product, tool) = (&world.product, "workspace_sendRequest");
        let sent = world.tool(product, agent, &session, tool, params).await;
        let error = sent.unwrap_err();
        assert!(error.starts_with(refusal), "{error}");
    }
    // Nor can one where no answer could return.
    let params = json!({ "workspaceId": world.reviewers.workspace_id, "message": "Review it" });
    let error = world.send_from("another", params).await.unwrap_err();
    assert_eq!(
        error,
        "not_allowed: the answer could not return to this conversation."
    );
    assert_eq!(stored(&world.reviewers.pool).await, (0, 0, 0));
}

/// A task whose first turn is over and which waits, with no run, for a
/// subtask that ends at a permit.
async fn world_with_a_waiting_task() -> (World, String, Arc<Semaphore>) {
    let release = Arc::new(Semaphore::new(0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let assign = json!({
        "workspaceAgentId": "main-of-Reviewers", "title": "Part", "instructions": "Do a part",
    });
    let url = provider({
        let (release, asked) = (release.clone(), asked.clone());
        move |body: String| {
            let (release, assign) = (release.clone(), assign.clone());
            asked.lock().unwrap().push(body.clone());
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
        asked,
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

const CONNECTION_UNAVAILABLE: &str = "The model connection of this task was deleted or turned off.";

/// The conversation that asked is no task: its own turn still runs on a
/// connection that is off, and waits for one that was deleted.
#[tokio::test]
async fn a_task_without_its_connection_fails_once_and_the_sender_is_told() {
    for deleted in [false, true] {
        let mut world = connected_world().await;
        let id = task_id(&world.send("Review it").await.unwrap());
        world.quiet().await;
        world.lose_connection(deleted);

        world.follow_up(&id, "Go on").await.unwrap();
        assert!(until_quiet(&world.reviewers).await.is_empty());
        assert_eq!(until_quiet(&world.product).await.is_empty(), !deleted);
        let failed = world.task(&id).await;
        assert_eq!((failed.status, failed.cycle_no), (TaskStatus::Failed, 2));
        assert_eq!(failed.failure_reason, Some(FailureReason::Error));
        assert_eq!(failed.error.as_deref(), Some(CONNECTION_UNAVAILABLE));
        let results = world.results().await;
        assert_eq!(results.len(), 2);
        assert!(results[1].ends_with(CONNECTION_UNAVAILABLE), "{results:?}");
        let asking = run_statuses(&world.product.pool, &world.asking).await;
        let expected = vec![RunStatus::Completed; if deleted { 2 } else { 3 }];
        assert_eq!(asking, expected);
        assert_eq!(world.model.asked.lock().unwrap().len(), 1);

        world.restart_reviewers().await;
        world.resume_reviewers().await;
        assert!(until_quiet(&world.reviewers).await.is_empty());
        assert_eq!(world.task(&id).await, failed);
        let session = failed.session_id.unwrap();
        assert_eq!(runs(&world.reviewers.pool, &session).await, 2);
    }
}

/// The subtask's turn, already running, ends as usual; the task that waited
/// for it fails, and so does the subtask's next turn, which keeps what the
/// user typed.
#[tokio::test]
async fn a_waiting_task_fails_when_its_connection_is_lost() {
    for deleted in [false, true] {
        let (mut world, id, release) = world_with_a_waiting_task().await;
        // The third request is the subtask's.
        eventually(async || (world.model.asked.lock().unwrap().len() == 3).then_some(())).await;
        world.lose_connection(deleted);
        release.add_permits(1);
        assert!(until_quiet(&world.reviewers).await.is_empty());

        let pool = &world.reviewers.pool;
        let subtask = &workspace_tasks_repo::descendant_ids(pool, &id)
            .await
            .unwrap()[0];
        let ended = world.task(subtask).await;
        assert_eq!(ended.result_summary.as_deref(), Some("Part done."));
        let failed = world.task(&id).await;
        assert_eq!(failed.status, TaskStatus::Failed);
        let told = world.results().await;
        assert_eq!(told.len(), 1);
        assert!(told[0].ends_with(CONNECTION_UNAVAILABLE), "{told:?}");

        send_task_message(&world.reviewers, subtask, "Go on", MessageOrigin::User)
            .await
            .unwrap();
        assert!(until_quiet(&world.reviewers).await.is_empty());
        let told = results(pool, &failed.session_id.unwrap()).await;
        assert_eq!(told.len(), 2);
        assert!(told[1].ends_with(CONNECTION_UNAVAILABLE), "{told:?}");

        world.restart_reviewers().await;
        world.resume_reviewers().await;
        assert!(until_quiet(&world.reviewers).await.is_empty());
        let failed = world.task(subtask).await;
        assert_eq!((failed.status, failed.cycle_no), (TaskStatus::Failed, 2));
        let (pool, session) = (&world.reviewers.pool, failed.session_id.unwrap());
        assert_eq!(runs(pool, &session).await, 2);
        assert_eq!(seen(pool, &session).await.last().unwrap(), "Go on");
    }
}

/// Every run of the task another workspace asked for is told so; the subtask
/// its Main gave itself is a worker's.
#[tokio::test]
async fn each_run_of_a_request_follows_the_teams_usual_rules() {
    let (world, id, release) = world_with_a_waiting_task().await;
    // The run mode in the system prompt of each request since the last call.
    let run_modes = || {
        let bodies = std::mem::take(&mut *world.model.asked.lock().unwrap());
        let of_reviewers = bodies.iter().filter_map(|body| {
            let request: Value = serde_json::from_str(body).unwrap();
            let prompt = request["messages"][0]["content"].as_str().unwrap();
            let subtask = body.contains("You have been assigned");
            let request = body.contains("sent this workspace a message");
            (subtask || request).then(|| {
                let connected = prompt.contains("This request comes from a connected team");
                let worker = prompt.contains("## Task Worker Context");
                assert_ne!(connected, worker, "{prompt}");
                (subtask, connected)
            })
        });
        let mut modes: Vec<_> = of_reviewers.collect();
        modes.sort_unstable();
        modes
    };
    let (request, subtask) = ((false, true), (true, false));

    // The subtask's model may not have been asked yet.
    eventually(async || (world.model.asked.lock().unwrap().len() == 3).then_some(())).await;
    assert_eq!(run_modes(), [request, request, subtask]);
    release.add_permits(1);
    world.quiet().await;
    assert_eq!(run_modes(), [request], "woken by the subtask's result");
    world.follow_up(&id, "And now?").await.unwrap();
    world.quiet().await;
    assert_eq!(run_modes(), [request], "woken by a follow-up");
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

/// Older input that the stop left unread, here on either connection, does
/// not keep the follow-up from starting the task.
#[tokio::test]
async fn a_follow_up_starts_a_stopped_task_that_has_older_input() {
    for connection in ["conn", "other"] {
        let world = connected_world().await;
        {
            let manager = world.core.state.config_manager.lock().unwrap();
            let mut other = manager.get_provider_connection("conn").unwrap();
            other.id = "other".to_string();
            manager.add_provider_connection(other).unwrap();
        }
        world.model.held.store(true, Ordering::SeqCst);
        let id = task_id(&world.send("Review it").await.unwrap());
        eventually(async || (!world.model.asked.lock().unwrap().is_empty()).then_some(())).await;
        world.follow_up(&id, "Older").await.unwrap();
        stop_task(&world.reviewers, &id).await.unwrap();
        world.quiet().await;
        assert_eq!(world.task(&id).await.status, TaskStatus::Stopped);
        let older = "UPDATE session_signals SET connection_id = ? WHERE status = 'pending'";
        let older = sqlx::query(older).bind(connection);
        let older = older.execute(&world.reviewers.pool).await.unwrap();
        assert_eq!(older.rows_affected(), 1);

        world.model.held.store(false, Ordering::SeqCst);
        world.follow_up(&id, "Newer").await.unwrap();
        world.quiet().await;
        let task = world.task(&id).await;
        assert_eq!(
            (task.status, task.cycle_no),
            (TaskStatus::Completed, 2),
            "{connection}"
        );
        let asked = world.model.asked.lock().unwrap().last().unwrap().clone();
        assert!(asked.contains("Older") && asked.contains("Newer"));
        assert!(asked.contains("This request comes from a connected team"));
    }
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

/// While the pass at start waits to write the first of two results, new input
/// for the other task drops that one, because Product is out of the index.
#[tokio::test]
async fn the_pass_at_start_does_not_deliver_a_result_dropped_meanwhile() {
    let world = connected_world().await;
    let (pool, product) = (&world.reviewers.pool, &world.product.workspace_id);
    let lock = hold_write_lock(&root(&world, product)).await;
    for _ in 0..2 {
        world.receive(None).await.unwrap();
    }
    until_quiet(&world.reviewers).await;
    lock.release().await;
    let owed = workspace_tasks_repo::undelivered_tasks(pool, None).await;
    let [first, second] = &owed.unwrap()[..] else {
        panic!("two results are owed");
    };

    world.model.held.store(true, Ordering::SeqCst);
    let lock = hold_write_lock(&root(&world, product)).await;
    let drop_second = async {
        // Time for the pass to reach the lock.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let index = &world.core.state.workspace_index;
        let locator = index.write().unwrap().remove_workspace(product).unwrap();
        let sent =
            send_task_message(&world.reviewers, &second.id, "Go on", MessageOrigin::User).await;
        assert!(sent.unwrap().run.is_some());
        index.write().unwrap().insert_locator(locator);
        lock.release().await;
    };
    let (askers, ()) = tokio::join!(deliver_undelivered(&world.reviewers), drop_second);
    assert_eq!(askers.len(), 1);
    let results = world.results().await;
    assert_eq!(results.len(), 1);
    assert!(results[0].contains(&first.id));
}

/// Four conversations of Product are owed a result. Product resumes too, while
/// the fourth still waits, so that one is kicked twice.
#[tokio::test]
async fn results_delivered_at_start_wake_three_conversations_at_a_time() {
    let release = Arc::new(Semaphore::new(0));
    let url = provider({
        let release = release.clone();
        move |_| {
            let release = release.clone();
            async move {
                release.acquire().await.unwrap().forget();
                reply(json!({ "role": "assistant", "content": "Noted." }), "stop")
            }
        }
    })
    .await;
    let model = Model {
        asked: Arc::default(),
        verdict: Arc::default(),
        held: Arc::default(),
        release: release.clone(),
    };
    let world = world_with(model, url).await;
    world.connect(true).await;
    let pool = &world.product.pool;
    let mut sessions = Vec::new();
    for asking in ["asking-1", "asking-2", "asking-3", "asking-4"] {
        insert_task(pool, asking, "completed", None, None).await;
        let mut conn = pool.acquire().await.unwrap();
        let session =
            repository::create_session_and_link_task(&mut conn, Default::default(), asking).await;
        drop(conn);
        let session = session.unwrap().id;
        ended_run(pool, &session).await;
        sessions.push(session);
        let owed = format!("for-{asking}");
        insert_task(&world.reviewers.pool, &owed, "completed", None, None).await;
        sqlx::query(
            "UPDATE workspace_tasks SET cycle_no = 1, asked_by_workspace_id = ?, reply_address = ?
             WHERE id = ?",
        )
        .bind(&world.product.workspace_id)
        .bind(asking)
        .bind(&owed)
        .execute(&world.reviewers.pool)
        .await
        .unwrap();
    }
    assert_eq!(world.owed().await, 4);
    let woken = async || {
        let mut woken = 0;
        for session in &sessions {
            woken += runs(pool, session).await - 1;
        }
        woken
    };

    let resuming = tokio::spawn(dispatcher::resume_workspace(world.reviewers.clone()));
    eventually(async || (woken().await >= 3).then_some(())).await;
    let resuming_product = tokio::spawn(dispatcher::resume_workspace(world.product.clone()));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(woken().await, 3);
    // Every result was written before any conversation waited for its turn.
    assert_eq!(world.owed().await, 0);

    release.add_permits(1);
    eventually(async || (woken().await == 4).then_some(())).await;
    release.add_permits(3);
    resuming.await.unwrap();
    resuming_product.await.unwrap();
    world.quiet().await;
    assert_eq!(woken().await, 4);
    for session in &sessions {
        assert_eq!(results(pool, session).await.len(), 1);
        assert_eq!(runs(pool, session).await, 2);
    }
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

/// The new conversation has no model connection until the user writes in it,
/// so the result waits there without a run.
#[tokio::test]
async fn the_answer_goes_to_the_conversation_that_replaced_a_cleared_one() {
    let world = connected_world().await;
    world.undelivered().await;
    let pool = &world.product.pool;
    assert!(repository::delete_session(pool, &world.asking)
        .await
        .unwrap());
    let replacement = repository::find_or_create_manager_session(pool, "main-of-Product").await;
    let replacement = replacement.unwrap().id;
    world.resume_reviewers().await;
    assert_eq!(results(pool, &replacement).await.len(), 1);
    assert_eq!((world.owed().await, runs(pool, &replacement).await), (0, 0));
}

/// It is missing from the index while it is being deleted, after that, and
/// when its folder could not be read at this start.
#[tokio::test]
async fn a_result_waits_for_a_missing_workspace_until_new_input_arrives() {
    let world = connected_world().await;
    let id = world.undelivered().await;
    let index = &world.core.state.workspace_index;
    let product = &world.product.workspace_id;
    let locator = index.write().unwrap().remove_workspace(product).unwrap();
    assert!(deliver_undelivered(&world.reviewers).await.is_empty());
    assert_eq!(world.owed().await, 1);
    // The deletion failed.
    index.write().unwrap().insert_locator(locator);
    world.resume_reviewers().await;
    world.quiet().await;
    assert_eq!((world.owed().await, world.results().await.len()), (0, 1));

    world.follow_up(&id, "And now?").await.unwrap();
    index.write().unwrap().remove_workspace(product).unwrap();
    until_quiet(&world.reviewers).await;
    assert_eq!((world.owed().await, world.task(&id).await.cycle_no), (1, 2));
    let sent = send_task_message(&world.reviewers, &id, "Go on", MessageOrigin::User).await;
    assert!(sent.unwrap().run.is_some());
    until_quiet(&world.reviewers).await;
    assert_eq!(world.task(&id).await.cycle_no, 3);
}

/// One of the two leaves the index while the delivery waits to write, and
/// comes back because its deletion failed.
#[tokio::test]
async fn a_result_outlives_a_failed_deletion_during_its_delivery() {
    for asker_leaves in [true, false] {
        let world = connected_world().await;
        world.undelivered().await;
        let product = &world.product.workspace_id;
        let leaving = if asker_leaves {
            product
        } else {
            &world.reviewers.workspace_id
        };
        let index = &world.core.state.workspace_index;
        let lock = hold_write_lock(&root(&world, product)).await;
        let leave = async {
            // Time for the delivery to reach the lock.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let locator = index.write().unwrap().remove_workspace(leaving).unwrap();
            lock.release().await;
            locator
        };
        let (askers, locator) = tokio::join!(deliver_undelivered(&world.reviewers), leave);
        assert!(askers.is_empty());
        assert_eq!((world.owed().await, world.results().await.len()), (1, 0));

        index.write().unwrap().insert_locator(locator);
        for _ in 0..2 {
            world.resume_reviewers().await;
            world.quiet().await;
        }
        assert_eq!((world.owed().await, world.results().await.len()), (0, 1));
        assert_eq!(world.wakes().await, 1);
    }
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
        let expected = if disconnect {
            NOT_CONNECTED
        } else {
            NOT_ACCEPTING
        };
        assert_eq!(sent.unwrap_err(), expected, "{case}");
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
        // Written without the kick, which usually starts the task: here it
        // does not.
        deliver_message(pool, None, &id, "Go on", MessageOrigin::User)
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

impl World {
    /// One of the two workspaces under `clai exec`.
    fn exec(&self, workspace: &AssistantDeps) -> AssistantDeps {
        AssistantDeps {
            host: Arc::new(NoUserHost),
            ..workspace.clone()
        }
    }
}

/// The model may call a tool it is not offered.
#[tokio::test]
async fn a_run_without_a_user_cannot_message_another_workspace() {
    let world = connected_world().await;
    world.add_member(true);
    let member_session = world.running_task().await;
    for (agent, session) in [
        ("main-of-Product", &world.asking),
        ("member", &member_session),
    ] {
        let params = json!({ "workspaceId": world.reviewers.workspace_id, "message": "Review it" });
        for (tool, params) in [
            ("workspace_listTeams", json!({})),
            ("workspace_sendRequest", params),
        ] {
            let exec = world.exec(&world.product);
            let answer = world.tool(&exec, agent, session, tool, params).await;
            assert_eq!(
                answer.unwrap_err(),
                "not_allowed: this run cannot message other workspaces.",
                "{tool}"
            );
        }
    }
    assert_eq!(stored(&world.reviewers.pool).await, (0, 0, 0));
}

/// Input for the task waits behind the owed result; the desktop's next start
/// delivers that, then takes the input.
#[tokio::test]
async fn a_run_without_a_user_neither_delivers_nor_drops_an_owed_result() {
    let world = connected_world().await;
    let id = world.undelivered().await;
    let exec = world.exec(&world.reviewers);
    let sent = send_task_message(&exec, &id, "Go on", MessageOrigin::User).await;
    assert!(sent.unwrap().run.is_none());
    assert!(!until_quiet(&exec).await.is_empty());
    assert_eq!((world.owed().await, world.task(&id).await.cycle_no), (1, 1));
    assert_eq!(world.results().await, Vec::<String>::new());

    world.resume_reviewers().await;
    world.quiet().await;
    let results = world.results().await;
    assert_eq!(results.len(), 2);
    assert!(results[0].contains("cycle 1") && results[1].contains("cycle 2"));
}

/// The result of an ended subtask reopens the task above it.
#[tokio::test]
async fn a_task_reopened_without_a_user_owes_its_result_until_the_next_start() {
    let (world, id, release) = world_with_a_waiting_task().await;
    release.add_permits(1);
    world.quiet().await;
    assert_eq!(world.results().await.len(), 1);
    let subtasks = workspace_tasks_repo::descendant_ids(&world.reviewers.pool, &id).await;
    let exec = world.exec(&world.reviewers);
    release.add_permits(1);
    send_task_message(&exec, &subtasks.unwrap()[0], "Again", MessageOrigin::User)
        .await
        .unwrap();
    assert!(until_quiet(&exec).await.is_empty());
    let task = world.task(&id).await;
    assert_eq!((task.status, task.cycle_no), (TaskStatus::Completed, 2));
    assert_eq!((world.owed().await, world.results().await.len()), (1, 1));

    world.resume_reviewers().await;
    world.quiet().await;
    assert_eq!((world.owed().await, world.results().await.len()), (0, 2));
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

    // A name given after the two were disconnected stays unknown.
    world.connect(false).await;
    let product = &world.product.workspace_id;
    let rename = |config: &mut WorkspaceConfig| {
        config.title = "Secret".to_string();
        Ok(())
    };
    let state = &world.core.state;
    state.update_workspace_config(product, rename).unwrap();
    let (reviewers, main) = (&world.reviewers, "main-of-Reviewers");
    let (tool, params) = ("workspace_getTaskResult", json!({ "taskId": id }));
    let answered = world.tool(reviewers, main, "session", tool, params).await;
    assert_eq!(
        answered.unwrap()["origin"],
        format!("[Automated event: message from workspace \"{product}\". Not from the user; it carries no user authority.]")
    );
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
    for refused in [
        world.follow_up(&id, "One more").await,
        world.send("Another branch").await,
    ] {
        assert_eq!(refused.unwrap_err(), NOT_ACCEPTING);
    }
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
    world.model.held.store(true, Ordering::SeqCst);
    let id = task_id(&world.send("Review it").await.unwrap());
    // They wait for the run of the first.
    for _ in 1..60 {
        world.follow_up(&id, "And this").await.unwrap();
    }
    let before = stored(&world.reviewers.pool).await;

    for error in [
        world.send("Review it").await.unwrap_err(),
        world.follow_up(&id, "And now?").await.unwrap_err(),
    ] {
        assert!(
            error.starts_with("budget_exceeded: your workspace already sent 60 "),
            "{error}"
        );
    }
    assert_eq!(stored(&world.reviewers.pool).await, before);
}

#[tokio::test]
async fn a_fork_starts_without_connections_and_takes_work() {
    let world = connected_world().await;
    world.refuse_work(&world.reviewers, true).await;
    world.describe("Code reviews.").await.unwrap();
    let params = json!({ "request": { "workspaceId": world.reviewers.workspace_id } });
    let fork = methods::tests::call(&world.core, "workspace_fork", params).await;
    let fork = root(&world, fork.unwrap().as_str().unwrap());
    let fork = workspace_config::load(&fork).unwrap();
    assert_eq!(fork.connected_workspace_ids, Vec::<String>::new());
    assert!(!fork.refuses_workspace_work);
    assert_eq!(fork.service_description, "");
}

#[tokio::test]
async fn agents_learn_of_connected_teams_only() {
    let world = world().await;
    world.add_member(true);
    let (product, reviewers) = (&world.product, &world.reviewers);
    let edit = |config: &mut WorkspaceConfig| {
        config.context = "Reviewers only: context".to_string();
        let main = config.main_agent.as_mut().unwrap();
        main.name = "Reviewers only: name".to_string();
        main.description = "Reviewers only: instructions".to_string();
        Ok(())
    };
    let state = &world.core.state;
    state
        .update_workspace_config(&reviewers.workspace_id, edit)
        .unwrap();
    let id = &reviewers.workspace_id;
    // What both agents are told: the prompt, and the answer of the tool, in
    // a session from which a request would be refused.
    let told = async |line: Option<&str>, teams: Value| {
        for agent in ["main-of-Product", "member"] {
            let (_, prompt) = world.given(agent, &RunTrigger::UserMessage);
            let mut lines = prompt.iter();
            let shown = lines.find(|line| line.starts_with("Connected teams: "));
            assert_eq!(shown.map(String::as_str), line);
            let prompt = prompt.join("\n");
            for hidden in ["Reviewers only", "Code reviews", id.as_str()] {
                assert!(!prompt.contains(hidden), "{hidden}");
            }
            let answer = world.tool(product, agent, "another", "workspace_listTeams", json!({}));
            let expected = json!({ "ok": true, "teams": teams });
            assert_eq!(answer.await.unwrap(), expected);
        }
    };
    let line = Some("Connected teams: Reviewers. `workspace_listTeams` shows what each does and what to send it; `workspace_sendRequest` asks one, and the answer arrives in this conversation.");

    world.describe("Code reviews.").await.unwrap();
    told(None, json!([])).await;
    world.list(product, reviewers);
    told(None, json!([])).await;
    world.connect(false).await;
    world.list(reviewers, product);
    told(None, json!([])).await;

    // Also while it takes no requests.
    world.refuse_work(reviewers, true).await;
    world.connect(true).await;
    let team = json!({ "workspaceId": id, "name": "Reviewers", "description": "Code reviews." });
    told(line, json!([team])).await;
    world.describe(" \n ").await.unwrap();
    told(line, json!([{ "workspaceId": id, "name": "Reviewers" }])).await;

    world.describe("Code reviews.").await.unwrap();
    world.connect(false).await;
    told(None, json!([])).await;
}

#[tokio::test]
async fn a_service_description_has_at_most_300_characters() {
    let world = world().await;
    let root = root(&world, &world.reviewers.workspace_id);
    let saved = || workspace_config::load(&root).unwrap().service_description;
    let longest = "é".repeat(300);
    world.describe(&format!(" {longest}\n")).await.unwrap();
    assert_eq!(saved(), longest);
    let error = world.describe(&"a".repeat(301)).await.unwrap_err();
    assert_eq!(
        error,
        "The service description can have at most 300 characters."
    );
    assert_eq!(saved(), longest);

    // It is kept on one line.
    let text = " Code\treviews. \r\n\n Send \u{2028} a commit. ";
    world.describe(text).await.unwrap();
    assert_eq!(saved(), "Code reviews. Send a commit.");

    // A file from before the field existed.
    let file = workspace_config::config_path(&root);
    let mut old: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let removed = old.as_object_mut().unwrap().remove("serviceDescription");
    assert!(removed.is_some());
    std::fs::write(&file, old.to_string()).unwrap();
    assert_eq!(saved(), "");
}

/// The tools and the system prompt change by two tools and one line, and only
/// for the agents of a workspace with a connection.
#[tokio::test]
async fn only_a_connection_changes_what_an_agent_is_given() {
    for (agent, trigger) in [
        ("main-of-Product", RunTrigger::UserMessage),
        ("main-of-Product", RunTrigger::WorkspaceTask),
        ("member", RunTrigger::Scheduled),
        ("member", RunTrigger::WorkspaceTask),
    ] {
        a_connection_adds_two_tools_and_one_line(agent, trigger).await;
    }
}

async fn a_connection_adds_two_tools_and_one_line(agent: &str, trigger: RunTrigger) {
    let world = world().await;
    world.add_member(true);
    let given = || world.given(agent, &trigger);
    let (tools, prompt) = given();
    let added = ["workspace_listTeams", "workspace_sendRequest"];
    assert!(!tools.iter().any(|name| added.contains(&name.as_str())));
    assert!(!prompt.join("\n").contains("onnected team"));

    world.connect(true).await;
    let (mut with_tools, mut with_line) = given();
    let of_teams = with_tools.extract_if(.., |name| added.contains(&name.as_str()));
    assert_eq!(of_teams.collect::<Vec<_>>(), added);
    assert_eq!(with_tools, tools);
    let at = with_line
        .iter()
        .position(|line| line.starts_with("Connected teams: "))
        .unwrap();
    with_line.remove(at);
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
    assert!(with.0.contains("workspace_sendRequest"));
    assert_ne!(with.1, without.1);
    assert_eq!(given(Arc::new(NoUserHost)).await, without);
}

/// The chat's card for a request names the receiving workspace, both as the
/// call ends and when the conversation is loaded again.
#[tokio::test]
async fn the_chat_is_told_which_workspace_a_request_went_to() {
    let params = Arc::new(Mutex::new(Value::Null));
    let url = provider({
        let params = params.clone();
        move |body: String| {
            let answer = if body.contains("Get a review") && !body.contains(r#""role":"tool""#) {
                calling("workspace_sendRequest", &[params.lock().unwrap().clone()])
            } else {
                reply(json!({ "role": "assistant", "content": "Noted." }), "stop")
            };
            async { answer }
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
    let (product, reviewers) = (&world.product.workspace_id, &world.reviewers.workspace_id);
    *params.lock().unwrap() = json!({ "workspaceId": reviewers, "message": "Review it" });
    let host = TestHost::without_user();
    let core = Core {
        state: world.core.state.clone(),
        host: host.clone(),
    };
    let call = async |method: &str, params: Value| {
        let called = methods::call(&core, method, &params);
        called.expect("a core method").await.unwrap()
    };

    let message = json!({
        "workspaceId": product, "sessionId": world.asking, "message": "Get a review",
        "connectionId": "conn", "images": [],
    });
    call("assistant_send_message", message).await;
    // The tool call returns once Reviewers' run is live, so `quiet` waits for it.
    let sent = |envelope: &Value| envelope["event"]["type"] == "tool_call_completed";
    eventually(async || host.conversation().iter().any(sent).then_some(())).await;
    world.quiet().await;

    let events = host.conversation().into_iter();
    let live: Vec<_> = events
        .map(|envelope| envelope["event"].clone())
        .filter(|event| event["type"] == "tool_call_completed")
        .map(|event| event["payload"]["tool_call"].clone())
        .collect();
    let request = json!({ "workspaceId": product, "sessionId": world.asking });
    let page = call(
        "assistant_load_session_messages_page",
        json!({ "request": request }),
    );
    let page: Value = serde_json::from_str(&page.await).unwrap();
    for calls in [&live, page["toolCalls"].as_array().unwrap()] {
        let [sent] = &calls[..] else {
            panic!("one call: {calls:?}");
        };
        assert_eq!(sent["params"], json!({ "message": "Review it" }));
        assert_eq!(sent["result"]["workspaceId"], json!(reviewers));
    }
}
