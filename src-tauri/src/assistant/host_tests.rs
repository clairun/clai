//! The engine on a host that is not the desktop.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::assistant::approvals::path_grants::{PathGrantDecision, PendingPathGrantOutcome};
use crate::assistant::engine::AssistantDeps;
use crate::assistant::events::AssistantUiEvent;
use crate::assistant::host::{ApprovalRequest, EngineEvent, EngineHost, RequestRoute, UserRequest};
use crate::assistant::repository;
use crate::assistant::run_context::RunContext;
use crate::assistant::tools::ask_user::{self, AskUserAnswer};
use crate::assistant::tools::{execute_tool, ToolExecutionContext};
use crate::config::FilesystemPathAccess;
use crate::db::test_support::workspace_pool;
use crate::db::DbPool;
use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};

const WORKSPACE: &str = "ws-1";
const NO_USER: &str = "No user is available to answer.";

/// Records what the engine sends it.
struct TestHost {
    route: RequestRoute,
    /// The requests it was asked to route, by what they ask for.
    routed: Mutex<Vec<String>>,
    /// The request events published, with the pending count they carry.
    published: Mutex<Vec<String>>,
}

impl TestHost {
    fn new(route: RequestRoute) -> Arc<Self> {
        Arc::new(Self {
            route,
            routed: Mutex::default(),
            published: Mutex::default(),
        })
    }

    fn without_user() -> Arc<Self> {
        Self::new(RequestRoute::Refuse(NO_USER.to_string()))
    }

    fn published(&self) -> Vec<String> {
        self.published.lock().unwrap().clone()
    }
}

impl EngineHost for TestHost {
    fn publish(&self, event: EngineEvent<'_>) -> Result<(), String> {
        let line = match event {
            EngineEvent::ApprovalRequested { pending, .. } => format!("requested {pending}"),
            EngineEvent::ApprovalResolved { pending, .. } => format!("resolved {pending}"),
            EngineEvent::Conversation(envelope) => match &envelope.event {
                AssistantUiEvent::AskUserRequested { .. } => "asked".to_string(),
                AssistantUiEvent::AskUserResolved { .. } => "answered".to_string(),
                _ => return Ok(()),
            },
        };
        self.published.lock().unwrap().push(line);
        Ok(())
    }

    fn route_request(&self, request: UserRequest<'_>) -> RequestRoute {
        self.routed.lock().unwrap().push(match request {
            UserRequest::Approval(ApprovalRequest::Permission(request)) => request.command.clone(),
            UserRequest::Approval(ApprovalRequest::PathGrant(request)) => {
                request.requested_path.clone()
            }
            UserRequest::Approval(ApprovalRequest::NetworkAccess(request)) => request.host.clone(),
            UserRequest::Question(ask) => ask.question.clone(),
        });
        self.route.clone()
    }
}

/// Dependencies over an empty configuration that is never saved.
fn deps(pool: DbPool, host: Arc<TestHost>) -> AssistantDeps {
    let config = ConfigManager::new_for_tests(AppConfig::default(), Default::default());
    AssistantDeps {
        workspace_id: WORKSPACE.to_string(),
        pool,
        state: AppState::new(config, WorkspaceIndex::default()),
        host,
    }
}

pub(super) fn deps_without_user(pool: DbPool) -> AssistantDeps {
    deps(pool, TestHost::without_user())
}

struct Fixture {
    workspace: tempfile::TempDir,
    outside: tempfile::TempDir,
    deps: AssistantDeps,
    host: Arc<TestHost>,
    session_id: String,
}

impl Fixture {
    async fn new(host: Arc<TestHost>) -> Self {
        let (workspace, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        Self {
            workspace,
            outside: tempfile::tempdir().unwrap(),
            deps: deps(pool, host.clone()),
            host,
            session_id: session.id,
        }
    }

    fn context(&self) -> ToolExecutionContext {
        ToolExecutionContext {
            session_id: self.session_id.clone(),
            run_id: "run".to_string(),
            tool_call_id: None,
            cancel_token: CancellationToken::new(),
            run_context: Arc::new(RunContext {
                workspace_root: self.workspace.path().to_path_buf(),
                ..RunContext::default()
            }),
            had_warnings: Default::default(),
            session_grants: Default::default(),
            run_removed_ask_first: Default::default(),
            run_network: Default::default(),
        }
    }

    async fn request_grant(
        &self,
        context: &ToolExecutionContext,
    ) -> Result<serde_json::Value, String> {
        let params = json!({
            "path": self.outside.path(),
            "access": "read_only",
            "reason": "test",
        });
        self.call(context, "fs_request_grant", params).await
    }

    async fn ask(&self, context: &ToolExecutionContext) -> Result<serde_json::Value, String> {
        self.call(context, "ask_user", json!({ "question": "Why?" }))
            .await
    }

    /// Bounded, because a request that waits by mistake never returns.
    async fn call(
        &self,
        context: &ToolExecutionContext,
        tool: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let call = execute_tool(&self.deps, context, tool, params);
        tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .expect("the tool call kept waiting")
    }

    /// Answers the path grant once it waits, as the desktop command does.
    async fn answer_grant(&self, decision: PathGrantDecision) {
        let pending = &self.deps.state.pending_path_grants;
        let request = eventually(async || pending.list_for_workspace(WORKSPACE).await.pop()).await;
        let (entry, _) = pending.take(&request.request_id).await.unwrap();
        let _ = entry
            .sender
            .send(PendingPathGrantOutcome::Decision(decision));
    }
}

async fn eventually<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(found) = probe().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("nothing happened in time")
}

#[tokio::test]
async fn a_request_the_host_refuses_fails_at_once_and_leaves_nothing_waiting() {
    let fixture = Fixture::new(TestHost::without_user()).await;
    let context = fixture.context();

    assert_eq!(fixture.request_grant(&context).await.unwrap_err(), NO_USER);
    assert_eq!(fixture.ask(&context).await.unwrap_err(), NO_USER);

    assert_eq!(fixture.host.routed.lock().unwrap().len(), 2);
    assert!(fixture.host.published().is_empty(), "no card is shown");
    let state = &fixture.deps.state;
    assert!(state.pending_path_grants.counts_snapshot().await.is_empty());
    assert!(!ask_user::session_has_pending_ask(&fixture.session_id));
    assert!(context.had_warnings(), "the run ends with warnings");
    assert!(!context.cancel_token.is_cancelled(), "the run goes on");
}

#[tokio::test]
async fn a_forwarded_grant_waits_for_the_answer() {
    let fixture = Fixture::new(TestHost::new(RequestRoute::AskUser)).await;
    let context = fixture.context();

    let allow = PathGrantDecision::AllowOnce {
        path: fixture.outside.path().display().to_string(),
        access: FilesystemPathAccess::ReadOnly,
    };
    let (allowed, ()) = tokio::join!(fixture.request_grant(&context), fixture.answer_grant(allow));
    assert_eq!(allowed.unwrap()["granted"], true);

    let context = fixture.context();
    let (denied, ()) = tokio::join!(
        fixture.request_grant(&context),
        fixture.answer_grant(PathGrantDecision::Deny)
    );
    assert!(denied.unwrap_err().starts_with("User denied path grant"));
    assert_eq!(fixture.host.published(), ["requested 1", "requested 1"]);
}

#[tokio::test]
async fn a_forwarded_question_returns_the_answer() {
    let fixture = Fixture::new(TestHost::new(RequestRoute::AskUser)).await;
    let context = fixture.context();

    let answer = async {
        let id = eventually(async || {
            ask_user::pending_for_workspace(WORKSPACE)
                .into_iter()
                .find(|ask| ask.session_id == fixture.session_id)
        })
        .await
        .pending_id;
        let answer = AskUserAnswer {
            text: "Because".to_string(),
            selected_option_index: None,
            selected_option_indexes: None,
        };
        ask_user::submit_answer(&id, answer).unwrap();
    };
    let (result, ()) = tokio::join!(fixture.ask(&context), answer);

    assert_eq!(result.unwrap()["answer"], "Because");
    assert_eq!(fixture.host.published(), ["asked", "answered"]);
}

/// A cancelled run drops the tool call that waits.
#[tokio::test]
async fn dropping_a_waiting_request_withdraws_it_and_cancels_the_run() {
    let fixture = Fixture::new(TestHost::new(RequestRoute::AskUser)).await;
    let context = fixture.context();
    let pending = &fixture.deps.state.pending_path_grants;

    tokio::select! {
        result = fixture.request_grant(&context) => panic!("nobody answered: {result:?}"),
        _ = eventually(async || pending.list_for_workspace(WORKSPACE).await.pop()) => {}
    }

    assert!(context.cancel_token.is_cancelled());
    eventually(async || (fixture.host.published().len() == 2).then_some(())).await;
    assert_eq!(fixture.host.published(), ["requested 1", "resolved 0"]);
    assert!(pending.counts_snapshot().await.is_empty());
}

/// One whole turn against a local provider: a permitted command runs, and
/// one that needs the user is refused without stopping the run.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_turn_runs_to_its_end_without_a_user() {
    use crate::assistant::dispatcher::{self, Kick};
    use crate::assistant::types::{ContentPart, RunStatus, ToolCallStatus};
    use crate::config::{workspace_config, NetworkMode, SandboxSessionBusConfig, WorkspaceConfig};

    const ALLOWED: &str = "echo permitted";
    const ASKS_FIRST: &str = "git push origin main";

    if !crate::assistant::sandbox::status().available {
        return crate::assistant::sandbox::skip_without_bwrap("no sandbox");
    }

    let connection: crate::assistant::types::ProviderConnection = serde_json::from_value(json!({
        "id": "conn",
        "name": "local",
        "protocolId": "openai",
        "providerId": "ollama",
        "authMode": "developer_api_key",
        "baseUrl": provider_calling(&[ALLOWED, ASKS_FIRST]).await,
        "secretRef": "provider-connection::conn",
        "modelId": "model",
        "enabled": true,
        "createdAt": 1,
        "updatedAt": 1,
    }))
    .unwrap();

    let (workspace, pool) = workspace_pool().await;
    let mut config = WorkspaceConfig::new(
        WORKSPACE.to_string(),
        "Workspace".to_string(),
        1,
        "main".to_string(),
    );
    let main = config.main_agent.as_mut().unwrap();
    main.provider_connection_ids = vec!["conn".to_string()];
    // The unit test binary has no sandbox helper beside it, which the
    // network and session bus proxies need.
    main.execution.sandbox.network_access.mode = NetworkMode::HostNetwork;
    main.execution.sandbox.session_bus = SandboxSessionBusConfig::Deny;
    workspace_config::save(workspace.path(), &config).unwrap();
    let mut index = WorkspaceIndex::default();
    index.insert_config(workspace.path().to_path_buf(), &config);
    let app_config = AppConfig {
        provider_connections: vec![connection],
        ..AppConfig::default()
    };
    let host = TestHost::without_user();
    let deps = AssistantDeps {
        workspace_id: WORKSPACE.to_string(),
        pool: pool.clone(),
        state: AppState::new(
            ConfigManager::new_for_tests(app_config, workspace.path().join("app.json")),
            index,
        ),
        host: host.clone(),
    };
    let session = repository::find_or_create_manager_session(&pool, "main")
        .await
        .unwrap();
    let text = ContentPart::Text {
        text: "go".to_string(),
    };
    repository::create_user_message_with_content(
        &pool,
        session.id.clone(),
        vec![text],
        Some("conn"),
    )
    .await
    .unwrap();

    let Kick::Started { run, .. } = dispatcher::kick(&deps, &session.id).await.unwrap() else {
        panic!("the run did not start");
    };
    let run = eventually(async || {
        let run = repository::get_run(&pool, &run.id).await.unwrap().unwrap();
        run.status.is_terminal().then_some(run)
    })
    .await;

    assert!(
        matches!(run.status, RunStatus::CompletedWithWarnings),
        "{run:?}"
    );
    let calls = tool_calls(&pool, &run.id).await;
    let call = |command: &str| {
        calls
            .iter()
            .find(|call| call.params["command"] == command)
            .unwrap()
    };
    let allowed = call(ALLOWED);
    assert_eq!(allowed.error, None);
    assert_eq!(allowed.result.as_ref().unwrap()["stdout"], "permitted\n");
    let refused = call(ASKS_FIRST);
    assert!(matches!(refused.status, ToolCallStatus::Failed));
    assert_eq!(refused.error.as_deref(), Some(NO_USER));
    assert_eq!(*host.routed.lock().unwrap(), [ASKS_FIRST]);
    assert!(host.published().is_empty());
}

#[cfg(target_os = "linux")]
async fn tool_calls(pool: &DbPool, run_id: &str) -> Vec<crate::assistant::types::ToolInvocation> {
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM assistant_tool_calls WHERE run_id = ?")
            .bind(run_id)
            .fetch_all(pool)
            .await
            .unwrap();
    repository::list_tool_calls_by_ids(pool, &ids)
        .await
        .unwrap()
}

/// The URL of an OpenAI-compatible server on this computer whose first
/// reply calls `bash_exec` once per command and whose later ones end the
/// turn.
#[cfg(target_os = "linux")]
async fn provider_calling(commands: &[&str]) -> String {
    use std::sync::atomic::{AtomicBool, Ordering};

    let chunk = |delta: serde_json::Value, finish: &str| {
        let chunk = json!({
            "id": "reply",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "model",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    };
    let calls: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(index, command)| {
            json!({
                "index": index,
                "id": format!("call-{index}"),
                "type": "function",
                "function": {
                    "name": "bash_exec",
                    "arguments": json!({ "command": command }).to_string(),
                },
            })
        })
        .collect();
    let first = chunk(
        json!({ "role": "assistant", "tool_calls": calls }),
        "tool_calls",
    );
    let last = chunk(json!({ "role": "assistant", "content": "done" }), "stop");
    let called = Arc::new(AtomicBool::new(false));
    let reply = move || {
        let body = if called.swap(true, Ordering::SeqCst) {
            last.clone()
        } else {
            first.clone()
        };
        async move { ([("content-type", "text/event-stream")], body) }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(axum::routing::post(reply));
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}
