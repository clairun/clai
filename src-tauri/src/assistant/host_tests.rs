//! The engine on a host that is not the desktop.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::assistant::approvals::network_access::{self, NetworkAccessDecision};
use crate::assistant::approvals::path_grants::{PathGrantDecision, PendingPathGrantOutcome};
use crate::assistant::dispatcher;
use crate::assistant::engine::AssistantDeps;
use crate::assistant::events::AssistantUiEvent;
use crate::assistant::host::{
    ApprovalKind, ApprovalRequest, EngineEvent, EngineHost, RequestRoute, UserRequest,
};
use crate::assistant::no_user_host::NoUserHost;
use crate::assistant::quiet::{run_until_quiet, PendingWork};
use crate::assistant::repository;
use crate::assistant::run_context::RunContext;
use crate::assistant::runtime;
use crate::assistant::tools::ask_user::{self, AskUserAnswer};
use crate::assistant::tools::local::{await_ask_first, await_network_access_decision};
use crate::assistant::tools::{execute_tool, ToolExecutionContext};
use crate::assistant::types::{AssistantSession, ContentPart, RunStatus};
use crate::assistant::workspace_tasks_repo::{self, TaskStatus};
use crate::config::FilesystemPathAccess;
use crate::core::methods::{tests::call, Core};
use crate::db::test_support::workspace_pool;
use crate::db::DbPool;
use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};

const WORKSPACE: &str = "ws-1";
const COMMAND: &str = "git push";
const HOST: &str = "mirror.example.org";
const NO_USER: &str = "No user is available to answer.";

/// Records what the engine sends it.
pub(crate) struct TestHost {
    route: RequestRoute,
    routed: Mutex<Vec<Routed>>,
    published: Mutex<Vec<Published>>,
    /// Every conversation event, as the window receives it.
    conversation: Mutex<Vec<serde_json::Value>>,
}

/// A request the host was asked to route.
#[derive(Debug, Clone)]
struct Routed {
    /// `None` for a question.
    kind: Option<ApprovalKind>,
    id: String,
}

/// A request event, with the request's id, for a resolved one its workspace,
/// and the pending count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Published {
    Requested(ApprovalKind, String, u32),
    Resolved(ApprovalKind, String, Option<String>, u32),
    Asked,
    Answered,
}

fn routed(request: UserRequest<'_>) -> Routed {
    let (kind, id) = match request {
        UserRequest::Approval(approval) => {
            let id = match approval {
                ApprovalRequest::Permission(request) => &request.request_id,
                ApprovalRequest::PathGrant(request) => &request.request_id,
                ApprovalRequest::NetworkAccess(request) => &request.request_id,
            };
            (Some(approval.kind()), id)
        }
        UserRequest::Question(ask) => (None, &ask.pending_id),
    };
    Routed {
        kind,
        id: id.clone(),
    }
}

impl TestHost {
    fn new(route: RequestRoute) -> Arc<Self> {
        Arc::new(Self {
            route,
            routed: Mutex::default(),
            published: Mutex::default(),
            conversation: Mutex::default(),
        })
    }

    pub(crate) fn without_user() -> Arc<Self> {
        Self::new(RequestRoute::Refuse(NO_USER.to_string()))
    }

    fn routed(&self) -> Vec<Routed> {
        self.routed.lock().unwrap().clone()
    }

    pub(crate) fn published(&self) -> Vec<Published> {
        self.published.lock().unwrap().clone()
    }

    pub(crate) fn conversation(&self) -> Vec<serde_json::Value> {
        self.conversation.lock().unwrap().clone()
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
                workspace_id,
                pending,
            } => Published::Resolved(
                kind,
                request_id.to_string(),
                workspace_id.map(str::to_string),
                pending,
            ),
            EngineEvent::Conversation(envelope) => {
                self.conversation.lock().unwrap().push(json!(envelope));
                match &envelope.event {
                    AssistantUiEvent::AskUserRequested { .. } => Published::Asked,
                    AssistantUiEvent::AskUserResolved { .. } => Published::Answered,
                    _ => return Ok(()),
                }
            }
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

pub(super) async fn eventually<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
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

/// The host of an unattended run gives each kind of request its own text,
/// and answers none: nothing was ever waiting.
#[tokio::test]
async fn the_no_user_host_refuses_each_request_with_its_text() {
    const NO_USER: &str =
        "No user is present in this run, so this request was refused without asking.";
    let mut fixture = Fixture::new(TestHost::without_user()).await;
    fixture.deps.host = Arc::new(NoUserHost);
    let context = fixture.context();

    assert_eq!(
        fixture.ask_first(&context).await.unwrap_err(),
        format!(
            "{NO_USER} The command was not run. Continue without it, \
             or end your turn and say what is blocked."
        )
    );
    assert_eq!(
        fixture.request_grant(&context).await.unwrap_err(),
        format!(
            "{NO_USER} Access to this path was not granted. Work inside the paths you \
             already have, or end your turn and say what is blocked."
        )
    );
    assert_eq!(
        fixture.request_host(&context).await.unwrap_err(),
        format!(
            "{NO_USER} Access to this host was not granted. Use the hosts you can \
             already reach, or end your turn and say what is blocked."
        )
    );
    assert_eq!(
        fixture.ask(&context).await.unwrap_err(),
        format!(
            "{NO_USER} Nobody can answer. Decide with what you know and state the \
             assumption in your final message, or end your turn and say what is blocked."
        )
    );

    let state = &fixture.deps.state;
    assert!(state.pending_approvals.counts_snapshot().await.is_empty());
    assert!(state.pending_path_grants.counts_snapshot().await.is_empty());
    let hosts = &state.pending_network_requests;
    assert!(hosts.counts_snapshot().await.is_empty());
    assert!(!ask_user::session_has_pending_ask(&fixture.session_id));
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

#[cfg(unix)]
#[tokio::test]
async fn a_bad_private_entry_stops_only_the_shell_before_approval() {
    use crate::assistant::approvals::permissions::{AskFirstDecision, PendingApprovalOutcome};
    use crate::assistant::tools::view_image::tests::{png, Fixture as ImageFixture};
    use crate::config::{FilesystemPathGrant, NetworkMode, SandboxSessionBusConfig};
    use std::fs;

    let mut fixture = ImageFixture::new("anthropic").await;
    let host = TestHost::without_user();
    fixture.deps.host = host.clone();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let private = root.join("private");
    fs::write(&private, "secret").unwrap();
    fs::write(root.join("README"), "public").unwrap();
    let entry = fixture.workspace.path().join(".clai/run");
    std::os::unix::fs::symlink(&private, &entry).unwrap();
    let launch = fixture.workspace.path().join("launched");
    let execution = &mut Arc::make_mut(&mut fixture.context.run_context).execution;
    execution.filesystem.extra_paths = vec![FilesystemPathGrant {
        path: root.display().to_string(),
        access: FilesystemPathAccess::ReadOnly,
        origin: None,
    }];
    execution.sandbox.network_access.mode = NetworkMode::Off;
    execution.sandbox.session_bus = SandboxSessionBusConfig::Deny;
    execution.shell.ask_first_command_prefixes = vec!["touch".into()];
    let command = json!({"command": format!(
        "touch launched && test ! -e '{}/marker' && cat '{}/README'", private.display(), root.display()
    )});
    let run = |deps| execute_tool(deps, &fixture.context, "bash_exec", command.clone());
    let error = bounded(run(&fixture.deps)).await.unwrap_err();
    assert!(
        error.contains(&entry.display().to_string()) && error.contains("directory"),
        "{error}"
    );
    assert!(host.routed().is_empty() && host.published().is_empty());
    assert!(!launch.exists());

    fixture.write("picture.png", &png(1, 1));
    fixture.view("picture.png").await.unwrap();
    let outside = tempfile::tempdir().unwrap();
    let params = json!({"path": outside.path(), "access": "read_only", "reason": "test"});
    let grant = execute_tool(&fixture.deps, &fixture.context, "fs_request_grant", params);
    assert_eq!(bounded(grant).await.unwrap_err(), NO_USER);
    assert_eq!(host.routed()[0].kind, Some(ApprovalKind::PathGrant));

    fs::remove_file(&private).unwrap();
    fs::create_dir(&private).unwrap();
    fs::write(private.join("marker"), "secret").unwrap();
    let asking = TestHost::new(RequestRoute::AskUser);
    let deps = AssistantDeps {
        host: asking.clone(),
        ..fixture.deps.clone()
    };
    let approve = async {
        let pending = &deps.state.pending_approvals;
        let request =
            eventually(async || pending.list_for_workspace(&deps.workspace_id).await.pop()).await;
        assert!(!launch.exists());
        let (entry, _) = pending.take(&request.request_id).await.unwrap();
        entry
            .sender
            .send(PendingApprovalOutcome::Decision(
                AskFirstDecision::AllowOnce,
            ))
            .unwrap();
    };
    let (result, ()) = tokio::join!(bounded(run(&deps)), approve);
    assert!(matches!(
        asking.published().as_slice(),
        [Published::Requested(ApprovalKind::Permission, _, 1)]
    ));
    #[cfg(target_os = "linux")]
    if let Err(error) = &result {
        if error.contains("Sandboxed shell is unavailable") {
            crate::assistant::sandbox::skip_without_bwrap(error);
            return;
        }
    }
    let output = result.unwrap();
    assert_eq!(output["stdout"], "public", "{output}");
    assert!(launch.exists());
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
                Published::Resolved(kind, id, Some(WORKSPACE.to_string()), 0)
            ]
        );
    }
}

/// A workspace whose Main, the agent `main`, uses the provider at `url`,
/// with Main's session and a host that has no user.
pub(crate) async fn workspace_with_main(
    workspace_id: &str,
    url: String,
) -> (
    tempfile::TempDir,
    AssistantDeps,
    Arc<TestHost>,
    AssistantSession,
) {
    use crate::config::{workspace_config, NetworkMode, SandboxSessionBusConfig, WorkspaceConfig};

    let connection: crate::assistant::types::ProviderConnection = serde_json::from_value(json!({
        "id": "conn",
        "name": "local",
        "protocolId": "openai",
        "providerId": "ollama",
        "authMode": "developer_api_key",
        "baseUrl": url,
        "secretRef": "provider-connection::conn",
        "modelId": "model",
        "enabled": true,
        "createdAt": 1,
        "updatedAt": 1,
    }))
    .unwrap();

    let (workspace, pool) = workspace_pool().await;
    let mut config = WorkspaceConfig::new(
        workspace_id.to_string(),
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
        workspace_id: workspace_id.to_string(),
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
    (workspace, deps, host, session)
}

/// One whole turn against a local provider: a permitted command runs, and
/// one that needs the user is refused without stopping the run.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_turn_runs_to_its_end_without_a_user() {
    use crate::assistant::types::ToolCallStatus;

    const ALLOWED: &str = "echo permitted";
    const ASKS_FIRST: &str = "git push origin main";

    if !crate::assistant::sandbox::status().available {
        return crate::assistant::sandbox::skip_without_bwrap("no sandbox");
    }

    let url = provider_calling(&[ALLOWED, ASKS_FIRST]).await;
    let (_workspace, deps, host, session) = workspace_with_main(WORKSPACE, url).await;
    let pool = deps.pool.clone();
    let sent = dispatcher::send_message(&deps, &session, text("go"), "conn").await;
    let run = sent.unwrap().run.expect("the run did not start");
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
    let kinds: Vec<_> = host.routed().iter().map(|r| r.kind).collect();
    assert_eq!(kinds, [Some(ApprovalKind::Permission)]);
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

/// One reply of an OpenAI-compatible server: a stream of one chunk.
pub(super) fn reply(delta: serde_json::Value, finish: &str) -> String {
    let chunk = json!({
        "id": "reply",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// A reply that ends the turn.
pub(crate) fn done() -> String {
    reply(json!({ "role": "assistant", "content": "done" }), "stop")
}

/// A reply that calls `tool` once per element of `arguments`.
pub(super) fn calling(tool: &str, arguments: &[serde_json::Value]) -> String {
    let calls: Vec<_> = arguments
        .iter()
        .enumerate()
        .map(|(index, arguments)| {
            json!({
                "index": index,
                "id": format!("call-{index}"),
                "type": "function",
                "function": { "name": tool, "arguments": arguments.to_string() },
            })
        })
        .collect();
    reply(
        json!({ "role": "assistant", "tool_calls": calls }),
        "tool_calls",
    )
}

/// The URL of an OpenAI-compatible server on this computer that answers
/// each request, given its body, with what `answer` returns.
pub(crate) async fn provider<F, Fut>(answer: F) -> String
where
    F: Fn(String) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output: axum::response::IntoResponse> + Send,
{
    let handler = move |body: String| {
        let answer = answer(body);
        async move { ([("content-type", "text/event-stream")], answer.await) }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(axum::routing::post(handler));
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

/// A provider whose first reply calls `bash_exec` once per command and
/// whose later ones end the turn.
#[cfg(target_os = "linux")]
async fn provider_calling(commands: &[&str]) -> String {
    let commands: Vec<_> = commands
        .iter()
        .map(|command| json!({ "command": command }))
        .collect();
    let first = calling("bash_exec", &commands);
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    provider(move |_| {
        let first = (!called.swap(true, Ordering::SeqCst)).then(|| first.clone());
        async move { first.unwrap_or_else(done) }
    })
    .await
}

fn text(text: &str) -> Vec<ContentPart> {
    vec![ContentPart::Text {
        text: text.to_string(),
    }]
}

/// Waits until the workspace is quiet; what is left when it cannot be.
pub(super) async fn until_quiet(deps: &AssistantDeps) -> PendingWork {
    bounded(run_until_quiet(&deps.workspace_id, &deps.pool))
        .await
        .unwrap()
}

/// The status of each run of the session, oldest first.
pub(super) async fn run_statuses(pool: &DbPool, session_id: &str) -> Vec<RunStatus> {
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM assistant_runs WHERE session_id = ? ORDER BY rowid")
            .bind(session_id)
            .fetch_all(pool)
            .await
            .unwrap();
    let mut statuses = Vec::new();
    for id in ids {
        let run = repository::get_run(pool, &id).await.unwrap().unwrap();
        statuses.push(run.status);
    }
    statuses
}

pub(crate) fn core(deps: &AssistantDeps) -> Core {
    Core {
        state: deps.state.clone(),
        host: deps.host.clone(),
    }
}

/// What the window's send button does: the message is saved and published,
/// and a run starts and answers it.
#[tokio::test]
async fn a_send_saves_the_message_publishes_it_and_starts_a_run() {
    const WS: &str = "ws-send";
    let url = provider(|_| async { done() }).await;
    let (_workspace, deps, host, session) = workspace_with_main(WS, url).await;

    let params = json!({
        "workspaceId": WS,
        "sessionId": session.id,
        "message": "go",
        "connectionId": "conn",
        "images": [],
    });
    let sent = bounded(call(&core(&deps), "assistant_send_message", params))
        .await
        .unwrap();

    assert_eq!(sent["session"]["id"], json!(session.id));
    assert_eq!(sent["queued"], false);
    let message_id = &sent["message"]["id"];
    let run_id = sent["run"]["id"].as_str().expect("the send starts a run");
    assert_eq!(sent["run"]["status"], "queued");
    let saved = repository::list_messages(&deps.pool, &session.id).await;
    assert_eq!(json!(saved.unwrap()[0].id), *message_id);

    assert!(until_quiet(&deps).await.is_empty());
    let run = repository::get_run(&deps.pool, run_id).await.unwrap();
    assert!(matches!(run.unwrap().status, RunStatus::Completed));
    let events = host.conversation();
    let kinds: Vec<_> = events.iter().map(|event| &event["event"]["type"]).collect();
    assert_eq!(
        kinds[..4],
        [
            "message_created",
            "queued_messages_delivered",
            "run_queued",
            "run_started"
        ]
    );
    assert_eq!(events[0]["event"]["payload"]["message"]["id"], *message_id);
    assert_eq!(events[2]["runId"], run_id);
}

/// "Compact" summarizes the conversation on the connection the workspace
/// uses, and is dropped when the workspace moved to another one.
#[tokio::test]
async fn compacting_stores_a_summary_unless_the_workspace_changed_connection() {
    const WS: &str = "ws-compact";
    let url = provider(|_| async { done() }).await;
    let (_workspace, deps, host, session) = workspace_with_main(WS, url).await;
    // The newest 20,000 tokens are kept, so only the first message is
    // summarized.
    for words in [15_000, 15_000, 30] {
        let message = repository::CreateMessageParams {
            session_id: session.id.clone(),
            role: crate::assistant::types::MessageRole::User,
            content: text(&"a ".repeat(words)),
            provider_metadata: None,
            run_id: None,
        };
        repository::create_message(&deps.pool, message)
            .await
            .unwrap();
    }
    let mut other = deps.provider_connection("conn").unwrap();
    other.id = "other".to_string();
    let added = deps
        .state
        .config_manager
        .lock()
        .unwrap()
        .add_provider_connection(other);
    added.unwrap();
    let core = core(&deps);
    let use_connection = |id: &str| {
        let params = json!({ "workspaceId": WS, "providerConnectionId": id });
        call(&core, "workspace_set_provider", params)
    };
    let compact = || {
        let params = json!({
            "workspaceId": WS, "sessionId": session.id, "connectionId": "conn",
        });
        bounded(call(&core, "assistant_compact_session", params))
    };
    let events = || -> Vec<_> {
        let events = host.conversation().into_iter();
        events.map(|envelope| envelope["event"].clone()).collect()
    };

    use_connection("other").await.unwrap();
    assert_eq!(
        compact().await,
        Err(json!(
            "Compaction was superseded by a newer change and was discarded."
        ))
    );
    let [failed] = &events()[..] else {
        panic!("one update: {:?}", events());
    };
    assert_eq!(failed["payload"]["update"]["phase"], "failed");
    assert_eq!(failed["payload"]["update"]["failure"], "superseded");

    use_connection("conn").await.unwrap();
    let compacted = compact().await.unwrap();
    assert_eq!(compacted["compaction"]["sessionId"], json!(session.id));
    let [_, started, stored, completed] = &events()[..] else {
        panic!("three more events: {:?}", events());
    };
    assert_eq!(started["payload"]["update"]["phase"], "started");
    assert_eq!(stored["type"], "session_compacted");
    assert_eq!(
        stored["payload"]["summary_message"]["id"],
        compacted["summaryMessage"]["id"]
    );
    assert_eq!(completed["payload"]["update"]["phase"], "completed");
    for envelope in host.conversation() {
        assert_eq!(envelope["workspaceId"], WS);
        assert_eq!(envelope["sessionId"], json!(session.id));
    }
}

/// The provider refuses every request with a picture, as it would a damaged
/// one: the turn that viewed it fails and the next message is answered.
#[tokio::test]
async fn a_refused_viewed_picture_fails_only_its_own_turn() {
    use axum::http::StatusCode;

    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let url = provider(move |body: String| {
        let answer = if body.contains("data:image/png") {
            (StatusCode::BAD_REQUEST, "invalid image".to_string())
        } else if body.contains("hello") {
            (StatusCode::OK, done())
        } else {
            let arguments = [json!({ "path": "shot.png" })];
            (StatusCode::OK, calling("view_image", &arguments))
        };
        seen.lock().unwrap().push(body);
        async move { answer }
    })
    .await;
    let (workspace, deps, _host, session) = workspace_with_main("ws-refused-picture", url).await;
    let picture = crate::assistant::tools::view_image::tests::png(640, 480);
    std::fs::write(workspace.path().join("shot.png"), picture).unwrap();

    for message in ["look", "hello"] {
        dispatcher::send_message(&deps, &session, text(message), "conn")
            .await
            .unwrap();
        assert!(until_quiet(&deps).await.is_empty());
    }

    let statuses = run_statuses(&deps.pool, &session.id).await;
    assert!(
        matches!(statuses[..], [RunStatus::Failed, RunStatus::Completed]),
        "{statuses:?}"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[1].contains("data:image/png"));
    assert!(bodies[2].contains("[picture shot.png no longer attached; view it again if needed]"));
}

/// A run starts its session's next input before it stops being live, so
/// the wait for a quiet workspace cannot end between the two.
#[tokio::test]
async fn a_message_sent_during_a_run_is_answered_before_the_workspace_is_idle() {
    const WS: &str = "ws-follow-up";
    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let url = provider({
        let (requests, release) = (requests.clone(), release.clone());
        move |_| {
            let first = requests.fetch_add(1, Ordering::SeqCst) == 0;
            let release = release.clone();
            async move {
                if first {
                    release.notified().await;
                }
                done()
            }
        }
    })
    .await;
    let (_workspace, deps, _host, session) = workspace_with_main(WS, url).await;
    let send = async |message| {
        bounded(dispatcher::send_message(
            &deps,
            &session,
            text(message),
            "conn",
        ))
        .await
        .unwrap()
    };

    let first = send("one").await;
    eventually(async || (requests.load(Ordering::SeqCst) == 1).then_some(())).await;
    let second = send("two").await;
    assert!(
        second.queued,
        "the first run is still waiting for its reply"
    );
    assert_eq!(second.run.unwrap().id, first.run.unwrap().id);
    release.notify_one();

    assert!(until_quiet(&deps).await.is_empty());
    let statuses = run_statuses(&deps.pool, &session.id).await;
    assert!(
        matches!(statuses[..], [RunStatus::Completed, RunStatus::Completed]),
        "{statuses:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(runtime::idle_moments(WS), 1, "idle only at the end");
}

/// A task that ends wakes the session that assigned it before the task's
/// run stops being live, so the wait cannot end between the two.
#[tokio::test]
async fn a_task_and_the_wake_of_its_parent_are_one_busy_period() {
    const WS: &str = "ws-task";
    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let assign = json!({ "workspaceAgentId": "main", "title": "Task", "instructions": "Do it" });
    let url = provider({
        let (requests, release) = (requests.clone(), release.clone());
        move |body: String| {
            requests.fetch_add(1, Ordering::SeqCst);
            let (release, assign) = (release.clone(), assign.clone());
            async move {
                if body.contains(r#""role":"tool""#) {
                    // Main, once it has assigned the task.
                    done()
                } else if body.contains("You have been assigned") {
                    // The worker, held until Main's first run has ended.
                    release.notified().await;
                    done()
                } else {
                    calling("workspace_assignTask", &[assign])
                }
            }
        }
    })
    .await;
    let (_workspace, deps, _host, session) = workspace_with_main(WS, url).await;
    let pool = &deps.pool;

    let sent = bounded(dispatcher::send_message(
        &deps,
        &session,
        text("go"),
        "conn",
    ))
    .await
    .unwrap();
    let assigning = sent.run.unwrap().id;
    eventually(async || {
        let run = repository::get_run(pool, &assigning)
            .await
            .unwrap()
            .unwrap();
        run.status.is_terminal().then_some(())
    })
    .await;
    release.notify_one();

    assert!(until_quiet(&deps).await.is_empty());
    let tasks = workspace_tasks_repo::list_recent_tasks(pool, 10)
        .await
        .unwrap();
    let [task] = &tasks[..] else {
        panic!("one task was assigned: {tasks:?}");
    };
    assert_eq!(task.status, TaskStatus::Completed);
    let statuses = run_statuses(pool, &session.id).await;
    assert!(
        matches!(statuses[..], [RunStatus::Completed, RunStatus::Completed]),
        "Main ran again for the task's result: {statuses:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    assert_eq!(runtime::idle_moments(WS), 1, "idle only at the end");
}
