//! The engine on a host that is not the desktop.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::assistant::approvals::network_access::{self, NetworkAccessDecision};
use crate::assistant::approvals::path_grants::{PathGrantDecision, PendingPathGrantOutcome};
use crate::assistant::engine::AssistantDeps;
use crate::assistant::events::AssistantUiEvent;
use crate::assistant::host::{
    ApprovalKind, ApprovalRequest, EngineEvent, EngineHost, RequestRoute, UserRequest,
};
use crate::assistant::repository;
use crate::assistant::run_context::RunContext;
use crate::assistant::tools::ask_user::{self, AskUserAnswer};
use crate::assistant::tools::local::{await_ask_first, await_network_access_decision};
use crate::assistant::tools::{execute_tool, ToolExecutionContext};
use crate::config::FilesystemPathAccess;
use crate::db::test_support::workspace_pool;
use crate::db::DbPool;
use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};

const WORKSPACE: &str = "ws-1";
const COMMAND: &str = "git push";
const HOST: &str = "mirror.example.org";
const NO_USER: &str = "No user is available to answer.";

/// Records what the engine sends it.
struct TestHost {
    route: RequestRoute,
    routed: Mutex<Vec<Routed>>,
    published: Mutex<Vec<Published>>,
}

/// A request the host was asked to route.
#[derive(Debug, Clone)]
struct Routed {
    /// `None` for a question.
    kind: Option<ApprovalKind>,
    id: String,
    asks_for: String,
}

/// A request event, with the request's id and the pending count.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Published {
    Requested(ApprovalKind, String, u32),
    Resolved(ApprovalKind, String, u32),
    Asked,
    Answered,
}

fn routed(request: UserRequest<'_>) -> Routed {
    let (kind, id, asks_for) = match request {
        UserRequest::Approval(approval) => {
            let (id, asks_for) = match approval {
                ApprovalRequest::Permission(request) => (&request.request_id, &request.command),
                ApprovalRequest::PathGrant(request) => {
                    (&request.request_id, &request.requested_path)
                }
                ApprovalRequest::NetworkAccess(request) => (&request.request_id, &request.host),
            };
            (Some(approval.kind()), id, asks_for)
        }
        UserRequest::Question(ask) => (None, &ask.pending_id, &ask.question),
    };
    Routed {
        kind,
        id: id.clone(),
        asks_for: asks_for.clone(),
    }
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

    fn routed(&self) -> Vec<Routed> {
        self.routed.lock().unwrap().clone()
    }

    fn published(&self) -> Vec<Published> {
        self.published.lock().unwrap().clone()
    }
}

impl EngineHost for TestHost {
    fn publish(&self, event: EngineEvent<'_>) -> Result<(), String> {
        let event = match event {
            EngineEvent::ApprovalRequested { request, pending } => {
                let id = routed(UserRequest::Approval(request)).id;
                Published::Requested(request.kind(), id, pending)
            }
            EngineEvent::ApprovalResolved {
                kind,
                request_id,
                pending,
                ..
            } => Published::Resolved(kind, request_id.to_string(), pending),
            EngineEvent::Conversation(envelope) => match &envelope.event {
                AssistantUiEvent::AskUserRequested { .. } => Published::Asked,
                AssistantUiEvent::AskUserResolved { .. } => Published::Answered,
                _ => return Ok(()),
            },
        };
        self.published.lock().unwrap().push(event);
        Ok(())
    }

    fn route_request(&self, request: UserRequest<'_>) -> RequestRoute {
        self.routed.lock().unwrap().push(routed(request));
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

    /// Asks to run a command, past the sandbox check `bash_exec` does first.
    async fn ask_first(&self, context: &ToolExecutionContext) -> Result<(), String> {
        bounded(await_ask_first(&self.deps, context, COMMAND, Vec::new())).await
    }

    /// Asks for a host, past the check `net_request_access` does first that
    /// this computer can enforce an allowlist.
    async fn request_host(
        &self,
        context: &ToolExecutionContext,
    ) -> Result<NetworkAccessDecision, String> {
        let request = network_access::tests::request(Some(WORKSPACE), None, HOST);
        bounded(await_network_access_decision(&self.deps, context, request)).await
    }

    async fn call(
        &self,
        context: &ToolExecutionContext,
        tool: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        bounded(execute_tool(&self.deps, context, tool, params)).await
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

/// A request that waits by mistake never returns.
async fn bounded<T>(call: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .expect("the tool call kept waiting")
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
    assert_eq!(fixture.ask_first(&context).await.unwrap_err(), NO_USER);
    assert_eq!(fixture.request_host(&context).await.unwrap_err(), NO_USER);
    assert_eq!(fixture.ask(&context).await.unwrap_err(), NO_USER);

    let kinds: Vec<_> = fixture.host.routed().iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [
            Some(ApprovalKind::PathGrant),
            Some(ApprovalKind::Permission),
            Some(ApprovalKind::NetworkAccess),
            None
        ]
    );
    assert!(fixture.host.published().is_empty(), "no card is shown");
    let state = &fixture.deps.state;
    assert!(state.pending_path_grants.counts_snapshot().await.is_empty());
    assert!(state.pending_approvals.counts_snapshot().await.is_empty());
    let hosts = &state.pending_network_requests;
    assert!(hosts.counts_snapshot().await.is_empty());
    assert!(!ask_user::session_has_pending_ask(&fixture.session_id));
    assert!(context.had_warnings(), "the run ends with warnings");
    assert!(!context.cancel_token.is_cancelled(), "the run goes on");
}

/// The older question's own call may still be waiting for its answer.
#[tokio::test]
async fn a_refused_question_leaves_an_older_one_waiting() {
    let fixture = Fixture::new(TestHost::new(RequestRoute::AskUser)).await;
    let (older, newer) = (fixture.context(), fixture.context());
    let without_user = AssistantDeps {
        host: TestHost::without_user(),
        ..fixture.deps.clone()
    };
    let is_waiting = || ask_user::session_has_pending_ask(&fixture.session_id);

    let refused = async {
        eventually(async || is_waiting().then_some(())).await;
        let params = json!({ "question": "And now?" });
        let result = bounded(execute_tool(&without_user, &newer, "ask_user", params)).await;
        assert_eq!(result.unwrap_err(), NO_USER);
        assert!(is_waiting(), "the older question was withdrawn");
    };
    tokio::select! {
        result = fixture.ask(&older) => panic!("nobody answered: {result:?}"),
        () = refused => {}
    }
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
    let ids = fixture.host.routed().into_iter().map(|request| request.id);
    let shown: Vec<_> = ids
        .map(|id| Published::Requested(ApprovalKind::PathGrant, id, 1))
        .collect();
    assert_eq!(shown.len(), 2);
    assert_eq!(fixture.host.published(), shown);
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
    assert_eq!(
        fixture.host.published(),
        [Published::Asked, Published::Answered]
    );
}

/// A cancelled run drops the tool call that waits.
#[tokio::test]
async fn dropping_a_waiting_request_withdraws_it_and_cancels_the_run() {
    for kind in [
        ApprovalKind::Permission,
        ApprovalKind::PathGrant,
        ApprovalKind::NetworkAccess,
    ] {
        let fixture = Fixture::new(TestHost::new(RequestRoute::AskUser)).await;
        let context = fixture.context();
        let host = &fixture.host;
        let call = async {
            match kind {
                ApprovalKind::Permission => drop(fixture.ask_first(&context).await),
                ApprovalKind::PathGrant => drop(fixture.request_grant(&context).await),
                ApprovalKind::NetworkAccess => drop(fixture.request_host(&context).await),
            }
        };

        tokio::select! {
            () = call => panic!("nobody answered the {kind:?} request"),
            () = eventually(async || (!host.published().is_empty()).then_some(())) => {}
        }

        assert!(context.cancel_token.is_cancelled());
        eventually(async || (host.published().len() == 2).then_some(())).await;
        let id = host.routed().remove(0).id;
        assert_eq!(
            host.published(),
            [
                Published::Requested(kind, id.clone(), 1),
                Published::Resolved(kind, id, 0)
            ]
        );
    }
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
    let asked: Vec<_> = host.routed().into_iter().map(|r| r.asks_for).collect();
    assert_eq!(asked, [ASKS_FIRST]);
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
