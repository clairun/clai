//! Providers name their tool calls and may reuse a name: in one response,
//! in each response of a run, and in every session. CLAI gives each call it
//! runs an id of its own. These tests drive provider responses through the
//! turn's own request, dispatch and replay steps.

use super::*;
use crate::assistant::providers::{anthropic, openai};
use crate::assistant::repository::{
    create_run, create_user_message_with_content, CreateRunParams, CreateToolCallParams,
};
use crate::assistant::types::{
    new_tool_call_id, AuthMode, RunTrigger, SessionContext, ToolCallStatus,
};
use crate::db::test_support::{pool_migrated_before, run_all_migrations, workspace_pool};
use crate::db::DbPool;
use axum::body::Bytes;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;

/// `(kind, wire id, sql)` of one tool use or result in a provider request.
type Exchanged = (String, String, String);

/// `(tool_call_id, provider_call_id)` of stored tool uses or results.
type StoredIds = Vec<(String, Option<String>)>;

/// Runs every tool call by answering with its `sql` argument.
struct EchoHost {
    pool: DbPool,
    dispatched: Mutex<Vec<String>>,
}

impl EchoHost {
    fn new(pool: DbPool) -> Self {
        Self {
            pool,
            dispatched: Mutex::new(Vec::new()),
        }
    }

    fn dispatched(&self) -> Vec<String> {
        self.dispatched.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ApiTurnHost for EchoHost {
    fn pool(&self) -> &DbPool {
        &self.pool
    }
    fn provider_connection(&self, _: &str) -> Option<ProviderConnection> {
        None
    }
    fn emit_event(&self, _: &AssistantSession, _: &str, _: AssistantUiEvent) {}
    async fn fail(
        &self,
        _: &AssistantSession,
        _: &str,
        error: &str,
    ) -> Result<(), AssistantEngineError> {
        panic!("the run failed: {error}")
    }
    async fn cancel(&self, _: &AssistantSession, _: &str) -> Result<(), AssistantEngineError> {
        panic!("the run was cancelled")
    }
    async fn execute_tool(
        &self,
        _: &ToolExecutionContext,
        _: &str,
        params: Value,
    ) -> Result<Value, String> {
        let sql = params["sql"].as_str().unwrap_or_default().to_string();
        self.dispatched.lock().unwrap().push(sql.clone());
        Ok(json!({ "answer": sql }))
    }
}

#[derive(Clone, Copy, Debug)]
enum Wire {
    Anthropic,
    OpenAi,
}

const WIRES: [Wire; 2] = [Wire::Anthropic, Wire::OpenAi];

impl Wire {
    fn protocol(self) -> &'static str {
        match self {
            Wire::Anthropic => "anthropic",
            Wire::OpenAi => "openai",
        }
    }

    fn connection(self) -> ProviderConnection {
        ProviderConnection {
            id: "conn".into(),
            name: "test".into(),
            protocol_id: self.protocol().into(),
            provider_id: self.protocol().into(),
            auth_mode: AuthMode::DeveloperApiKey,
            base_url: None,
            secret_ref: String::new(),
            model_id: "m".into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        }
    }

    /// A streamed answer that calls `history_query` once per `(id, sql)`.
    fn tool_calls(self, calls: &[(&str, &str)]) -> String {
        match self {
            Wire::Anthropic => {
                let mut body = String::new();
                for (index, (id, sql)) in calls.iter().enumerate() {
                    let start = json!({ "index": index, "content_block": {
                        "type": "tool_use", "id": id, "name": "history_query",
                        "input": { "sql": sql },
                    }});
                    body.push_str(&format!("event: content_block_start\ndata: {start}\n\n"));
                    body.push_str(&format!(
                        "event: content_block_stop\ndata: {{\"index\":{index}}}\n\n"
                    ));
                }
                body + concat!(
                    "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
                    "event: message_stop\ndata: {}\n\n",
                )
            }
            Wire::OpenAi => {
                let calls: Vec<Value> = calls
                    .iter()
                    .enumerate()
                    .map(|(index, (id, sql))| {
                        json!({
                            "index": index, "id": id, "type": "function",
                            "function": {
                                "name": "history_query",
                                "arguments": json!({ "sql": sql }).to_string(),
                            },
                        })
                    })
                    .collect();
                openai_chunks(&calls)
            }
        }
    }

    /// A streamed answer with text only, which ends the turn.
    fn answer(self) -> String {
        match self {
            Wire::Anthropic => concat!(
                "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
                "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                "event: message_stop\ndata: {}\n\n",
            )
            .to_string(),
            Wire::OpenAi => concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            )
            .to_string(),
        }
    }

    fn stream(self, response: String) -> ProviderStream {
        let bytes = futures::stream::iter([Ok::<_, reqwest::Error>(Bytes::from(response))]);
        match self {
            Wire::Anthropic => {
                Box::pin(anthropic::sse_to_provider_events(bytes, "anthropic".into()))
            }
            Wire::OpenAi => Box::pin(openai::sse_to_provider_events(bytes, "openai".into())),
        }
    }

    /// The tool uses and results of `request` as this adapter sends it.
    fn sent_exchange(self, request: &CompletionRequest) -> Vec<Exchanged> {
        let body = match self {
            Wire::Anthropic => anthropic::build_request_body(&self.connection(), request),
            Wire::OpenAi => openai::build_request_body(request, false),
        };
        let mut sent = Vec::new();
        for message in body["messages"].as_array().unwrap() {
            match self {
                Wire::Anthropic => {
                    for block in message["content"].as_array().into_iter().flatten() {
                        match block["type"].as_str() {
                            Some("tool_use") => {
                                sent.push(exchanged("use", &block["id"], &block["input"]["sql"]));
                            }
                            Some("tool_result") => {
                                let payload = parsed(&block["content"]);
                                sent.push(exchanged(
                                    "result",
                                    &block["tool_use_id"],
                                    &payload["answer"],
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                Wire::OpenAi => {
                    for call in message["tool_calls"].as_array().into_iter().flatten() {
                        let arguments = parsed(&call["function"]["arguments"]);
                        sent.push(exchanged("use", &call["id"], &arguments["sql"]));
                    }
                    if message["role"] == "tool" {
                        let content = parsed(&message["content"]);
                        sent.push(exchanged(
                            "result",
                            &message["tool_call_id"],
                            &content["payload"]["answer"],
                        ));
                    }
                }
            }
        }
        sent
    }
}

fn openai_chunks(tool_calls: &[Value]) -> String {
    let chunk = json!({ "choices": [{
        "delta": { "tool_calls": tool_calls },
        "finish_reason": "tool_calls",
    }]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn parsed(text: &Value) -> Value {
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

fn exchanged(kind: &str, id: &Value, sql: &Value) -> Exchanged {
    (
        kind.to_string(),
        id.as_str().unwrap().to_string(),
        sql.as_str().unwrap().to_string(),
    )
}

/// What a response with `calls` adds to later requests: its uses, then
/// their results in the same order.
fn expected_exchange(calls: &[(&str, &str)]) -> Vec<Exchanged> {
    let entries = |kind: &str| {
        calls
            .iter()
            .map(|(id, sql)| (kind.to_string(), id.to_string(), sql.to_string()))
            .collect::<Vec<_>>()
    };
    [entries("use"), entries("result")].concat()
}

fn text(text: &str) -> ContentPart {
    ContentPart::Text {
        text: text.to_string(),
    }
}

async fn new_session(pool: &DbPool) -> AssistantSession {
    repository::create_session(pool, SessionContext::default())
        .await
        .unwrap()
}

/// The state `start_api_turn` sets up for `run_id`.
async fn turn_state(pool: &DbPool, session_id: &str, run_id: &str) -> ApiTurnState {
    ApiTurnState {
        conversation: RunConversation::load(pool, session_id).await.unwrap(),
        iteration: 0,
        retried_after_context_compaction: false,
        compaction_attempt: compaction::CompactionAttempt::NotAttempted,
        compaction_attempts: Default::default(),
        compaction_session: repository::get_session(pool, session_id)
            .await
            .unwrap()
            .expect("session"),
        tool_context: ToolExecutionContext {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            tool_call_id: None,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            run_context: Arc::new(RunContext::default()),
            had_warnings: Arc::default(),
            session_grants: Arc::default(),
            run_removed_ask_first: Arc::default(),
            run_network: Arc::default(),
        },
    }
}

/// One turn of `session`, through the steps `run_session_turn` takes: each
/// response answers the request built before it, and its tool calls run
/// before the next request. Returns the requests, in order.
async fn run_turn(
    host: &EchoHost,
    session: &AssistantSession,
    wire: Wire,
    responses: Vec<String>,
) -> Vec<CompletionRequest> {
    let pool = host.pool();
    create_user_message_with_content(pool, session.id.clone(), vec![text("go")], Some("conn"))
        .await
        .unwrap();
    let run = create_run(
        pool,
        CreateRunParams {
            session_id: session.id.clone(),
            status: RunStatus::Running,
            trigger: RunTrigger::UserMessage,
            connection_id: "conn".into(),
            protocol_id: wire.protocol().into(),
            model_id: "m".into(),
            error: None,
        },
    )
    .await
    .unwrap();
    let connection = wire.connection();
    let system = ProviderInputMessage {
        role: MessageRole::System,
        content: vec![text("system")],
    };
    let mut state = turn_state(pool, &session.id, &run.id).await;
    let mut requests = Vec::new();
    for response in responses {
        let (request, delivered, reply_order_key) = prepare_api_request(
            host,
            session,
            &connection,
            &run.id,
            &system,
            &[],
            &mut state,
        )
        .await
        .unwrap();
        requests.push(request);
        let reply = accept_api_stream(
            host,
            session,
            &run.id,
            &delivered,
            reply_order_key,
            &mut state,
        )
        .await
        .unwrap();
        let (exit, parts, calls) = consume_api_stream_with_sink(
            wire.stream(response),
            &state.tool_context.cancel_token,
            &reply.id,
            |_| {},
        )
        .await;
        assert!(matches!(exit, StreamExit::Completed), "{exit:?}");
        finalize_api_message(
            host,
            session,
            &run.id,
            &reply.id,
            &exit,
            parts,
            &mut state.conversation,
        )
        .await
        .unwrap();
        let outcome = execute_api_tool_calls(host, session, &run.id, &calls, &mut state)
            .await
            .unwrap();
        assert!(matches!(outcome, ToolLoopOutcome::Continue));
        state.iteration += 1;
    }
    repository::complete_run(pool, &run.id, RunStatus::Completed, None, None)
        .await
        .unwrap();
    requests
}

/// `(id, session_id, provider_call_id, answer)` of every tool call row, in
/// the order they were written.
async fn tool_rows(pool: &DbPool) -> Vec<(String, String, Option<String>, String)> {
    sqlx::query_as(
        "SELECT id, session_id, provider_call_id, result_json ->> '$.answer'
         FROM assistant_tool_calls ORDER BY rowid",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The stored uses of `session_id` and its stored results, in conversation
/// order.
async fn stored_calls(pool: &DbPool, session_id: &str) -> (StoredIds, StoredIds) {
    let mut uses = Vec::new();
    let mut results = Vec::new();
    for message in repository::list_messages(pool, session_id).await.unwrap() {
        for part in message.content {
            match part {
                ContentPart::ToolUse {
                    tool_call_id,
                    provider_call_id,
                    ..
                } => uses.push((tool_call_id, provider_call_id)),
                ContentPart::ToolResult {
                    tool_call_id,
                    provider_call_id,
                    ..
                } => results.push((tool_call_id, provider_call_id)),
                _ => {}
            }
        }
    }
    (uses, results)
}

/// Two sessions of one workspace whose providers both name their call
/// `functions.history_query:0`, as vLLM names Kimi K2 calls. Each call
/// runs once, keeps its own result and page, and goes back to its provider
/// under the name the provider gave it.
#[tokio::test]
async fn repeated_wire_id_across_sessions_dispatches_each_call_once() {
    const WIRE_ID: &str = "functions.history_query:0";
    for wire in WIRES {
        let (_tmp, pool) = workspace_pool().await;
        let host = EchoHost::new(pool.clone());
        let mut sessions = Vec::new();
        for sql in ["SELECT 'A'", "SELECT 'B'"] {
            let session = new_session(&pool).await;
            let calls = [(WIRE_ID, sql)];
            let requests = run_turn(
                &host,
                &session,
                wire,
                vec![wire.tool_calls(&calls), wire.answer()],
            )
            .await;
            assert_eq!(
                wire.sent_exchange(&requests[1]),
                expected_exchange(&calls),
                "{wire:?}"
            );
            sessions.push((session, sql));
        }

        assert_eq!(host.dispatched(), ["SELECT 'A'", "SELECT 'B'"], "{wire:?}");
        let rows = tool_rows(&pool).await;
        assert_eq!(rows.len(), 2, "{wire:?}");
        assert_ne!(rows[0].0, rows[1].0, "{wire:?}");
        for ((session, sql), (id, session_id, provider_call_id, answer)) in
            sessions.iter().zip(&rows)
        {
            assert_eq!(
                (session_id, provider_call_id.as_deref(), answer.as_str()),
                (&session.id, Some(WIRE_ID), *sql),
                "{wire:?}"
            );
            let messages = repository::list_messages(&pool, &session.id).await.unwrap();
            let page = repository::list_tool_calls_for_messages(&pool, &messages)
                .await
                .unwrap();
            let page_ids: Vec<&str> = page.iter().map(|call| call.id.as_str()).collect();
            assert_eq!(page_ids, [id.as_str()], "{wire:?}");
            let detail = repository::get_tool_call_for_session(&pool, &session.id, id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(detail.result, Some(json!({ "answer": sql })), "{wire:?}");
        }
    }
}

/// A provider that numbers calls per response reuses `call_0` in each
/// response of a run and again in the next run. Every call is its own
/// invocation, paired with its own result and replayed as `call_0`.
#[tokio::test]
async fn repeated_wire_id_across_iterations_and_turns_keeps_occurrences_distinct() {
    for wire in WIRES {
        let (_tmp, pool) = workspace_pool().await;
        let host = EchoHost::new(pool.clone());
        let session = new_session(&pool).await;
        let first = [("call_0", "SELECT 'A'")];
        let second = [("call_0", "SELECT 'B'")];
        let later = [("call_0", "SELECT 'C'")];

        let responses = vec![
            wire.tool_calls(&first),
            wire.tool_calls(&second),
            wire.answer(),
        ];
        let requests = run_turn(&host, &session, wire, responses).await;
        assert_eq!(
            wire.sent_exchange(&requests[1]),
            expected_exchange(&first),
            "{wire:?}"
        );
        assert_eq!(
            wire.sent_exchange(&requests[2]),
            [expected_exchange(&first), expected_exchange(&second)].concat(),
            "{wire:?}"
        );
        let requests = run_turn(
            &host,
            &session,
            wire,
            vec![wire.tool_calls(&later), wire.answer()],
        )
        .await;
        assert_eq!(
            wire.sent_exchange(&requests[1]),
            [
                expected_exchange(&first),
                expected_exchange(&second),
                expected_exchange(&later),
            ]
            .concat(),
            "{wire:?}"
        );

        assert_eq!(
            host.dispatched(),
            ["SELECT 'A'", "SELECT 'B'", "SELECT 'C'"],
            "{wire:?}"
        );
        let (uses, results) = stored_calls(&pool, &session.id).await;
        assert_eq!(uses, results, "{wire:?}");
        let ids: HashSet<&str> = uses.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids.len(), 3, "{wire:?}");
        assert!(
            uses.iter()
                .all(|(_, provider)| provider.as_deref() == Some("call_0")),
            "{wire:?}"
        );
        let answers: Vec<String> = tool_rows(&pool)
            .await
            .into_iter()
            .map(|(_, _, _, answer)| answer)
            .collect();
        assert_eq!(
            answers,
            ["SELECT 'A'", "SELECT 'B'", "SELECT 'C'"],
            "{wire:?}"
        );
    }
}

/// Two calls in one response under the same provider id both run, each with
/// its own arguments, and each result answers its own call on replay.
#[tokio::test]
async fn repeated_wire_id_within_one_response_runs_both_calls() {
    for wire in WIRES {
        let (_tmp, pool) = workspace_pool().await;
        let host = EchoHost::new(pool.clone());
        let session = new_session(&pool).await;
        let calls = [("call_0", "SELECT 'A'"), ("call_0", "SELECT 'B'")];

        let requests = run_turn(
            &host,
            &session,
            wire,
            vec![wire.tool_calls(&calls), wire.answer()],
        )
        .await;

        assert_eq!(
            wire.sent_exchange(&requests[1]),
            expected_exchange(&calls),
            "{wire:?}"
        );
        assert_eq!(host.dispatched(), ["SELECT 'A'", "SELECT 'B'"], "{wire:?}");
        let (uses, results) = stored_calls(&pool, &session.id).await;
        assert_eq!(uses, results, "{wire:?}");
        let rows = tool_rows(&pool).await;
        let row_ids: Vec<&str> = rows.iter().map(|(id, ..)| id.as_str()).collect();
        let use_ids: Vec<&str> = uses.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(row_ids, use_ids, "{wire:?}");
        assert_ne!(row_ids[0], row_ids[1], "{wire:?}");
    }
}

/// An Anthropic tool block runs once, with its final arguments, when its
/// stop repeats or stops without a valid index arrive while its arguments
/// still stream. Another block under the same provider id still runs.
#[tokio::test]
async fn repeated_block_stop_dispatches_its_call_once() {
    let (_tmp, pool) = workspace_pool().await;
    let host = EchoHost::new(pool.clone());
    let session = new_session(&pool).await;
    let wire = Wire::Anthropic;
    let calls = [("call_0", "SELECT 'A'"), ("call_0", "SELECT 'B'")];
    let frame = |event: &str, data: Value| format!("event: {event}\ndata: {data}\n\n");
    let start = |index: usize, input: Value| {
        let block =
            json!({ "type": "tool_use", "id": "call_0", "name": "history_query", "input": input });
        frame(
            "content_block_start",
            json!({ "index": index, "content_block": block }),
        )
    };
    let arguments = |partial: &str| {
        let delta = json!({ "type": "input_json_delta", "partial_json": partial });
        frame("content_block_delta", json!({ "index": 0, "delta": delta }))
    };
    let stop = |data: Value| frame("content_block_stop", data);
    let response = [
        start(0, json!({})),
        arguments(r#"{"sql":"#),
        stop(json!({ "index": 7 })),
        stop(json!({})),
        stop(json!({ "index": -1 })),
        stop(json!({ "index": "0" })),
        arguments(r#""SELECT 'A'"}"#),
        stop(json!({ "index": 0 })),
        stop(json!({ "index": 0 })),
        start(1, json!({ "sql": "SELECT 'B'" })),
        stop(json!({ "index": 1 })),
        frame(
            "message_delta",
            json!({ "delta": { "stop_reason": "tool_use" } }),
        ),
        frame("message_stop", json!({})),
    ]
    .concat();

    let requests = run_turn(&host, &session, wire, vec![response, wire.answer()]).await;

    assert_eq!(host.dispatched(), ["SELECT 'A'", "SELECT 'B'"]);
    assert_eq!(wire.sent_exchange(&requests[1]), expected_exchange(&calls));
    assert_eq!(tool_rows(&pool).await.len(), 2);
}

/// A stored `history_query` use under the provider id `call_0`.
fn shared_use(id: &str, sql: &str) -> ContentPart {
    ContentPart::ToolUse {
        tool_call_id: id.to_string(),
        provider_call_id: Some("call_0".into()),
        tool_name: "history_query".into(),
        arguments: json!({ "sql": sql }),
        thought_signature: None,
    }
}

/// The stored result of [`shared_use`] `id`, answering `sql`.
fn shared_result(id: &str, sql: &str) -> ContentPart {
    ContentPart::ToolResult {
        tool_call_id: id.to_string(),
        provider_call_id: Some("call_0".into()),
        payload: json!({ "answer": sql }),
        started_at: None,
        completed_at: None,
    }
}

/// Stores `messages` in `session_id`, in order, and returns the history
/// normalized for a provider.
async fn normalized_history(
    pool: &DbPool,
    session_id: &str,
    messages: Vec<(MessageRole, Vec<ContentPart>)>,
) -> Vec<ProviderInputMessage> {
    for (role, content) in messages {
        let params = CreateMessageParams {
            session_id: session_id.to_string(),
            role,
            content,
            provider_metadata: None,
            run_id: None,
        };
        repository::create_message(pool, params).await.unwrap();
    }
    let stored = repository::list_messages(pool, session_id).await.unwrap();
    normalize_history_for_provider(&stored)
}

/// The internal ids of the tool uses and results in `history`, in order.
fn kept_tool_call_ids(history: &[ProviderInputMessage]) -> Vec<&str> {
    history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|part| match part {
            ContentPart::ToolUse { tool_call_id, .. }
            | ContentPart::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect()
}

/// Of two calls under one provider id, only the second has a result. They
/// pair by their own ids: history keeps that call with its result, and each
/// adapter sends only that pair.
#[tokio::test]
async fn only_the_answered_call_of_a_shared_provider_id_is_replayed() {
    let (_tmp, pool) = workspace_pool().await;
    let session = new_session(&pool).await;
    let answered = new_tool_call_id();
    let messages = vec![
        (
            MessageRole::Assistant,
            vec![
                shared_use(&new_tool_call_id(), "SELECT 'A'"),
                shared_use(&answered, "SELECT 'B'"),
            ],
        ),
        (
            MessageRole::Tool,
            vec![shared_result(&answered, "SELECT 'B'")],
        ),
    ];

    let history = normalized_history(&pool, &session.id, messages).await;

    assert_eq!(
        kept_tool_call_ids(&history),
        [answered.as_str(), answered.as_str()]
    );
    let request = CompletionRequest {
        run_id: "r".into(),
        session_id: session.id.clone(),
        model_id: "m".into(),
        messages: history,
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        images: Default::default(),
    };
    for wire in WIRES {
        assert_eq!(
            wire.sent_exchange(&request),
            expected_exchange(&[("call_0", "SELECT 'B'")]),
            "{wire:?}"
        );
    }
}

/// A call's result stored after the user spoke and a newer call reused its
/// provider id still answers its own call: it follows that call, ahead of
/// the user's message, and the unanswered newer call is dropped.
#[tokio::test]
async fn a_late_result_follows_its_own_call_past_a_newer_shared_id() {
    let (_tmp, pool) = workspace_pool().await;
    let session = new_session(&pool).await;
    let answered = new_tool_call_id();
    let messages = vec![
        (
            MessageRole::Assistant,
            vec![shared_use(&answered, "SELECT 'A'")],
        ),
        (
            MessageRole::User,
            vec![ContentPart::Text {
                text: "and B?".into(),
            }],
        ),
        (
            MessageRole::Assistant,
            vec![shared_use(&new_tool_call_id(), "SELECT 'B'")],
        ),
        (
            MessageRole::Tool,
            vec![shared_result(&answered, "SELECT 'A'")],
        ),
    ];

    let history = normalized_history(&pool, &session.id, messages).await;

    let roles: Vec<MessageRole> = history.iter().map(|m| m.role.clone()).collect();
    assert_eq!(
        roles,
        [MessageRole::Assistant, MessageRole::Tool, MessageRole::User]
    );
    assert_eq!(
        kept_tool_call_ids(&history),
        [answered.as_str(), answered.as_str()]
    );
}

/// Gemini signs only the first of parallel calls; the signature goes back
/// on that call even when both calls share a provider id.
#[tokio::test]
async fn thought_signature_stays_with_its_call_when_ids_repeat() {
    let (_tmp, pool) = workspace_pool().await;
    let host = EchoHost::new(pool.clone());
    let session = new_session(&pool).await;
    let call = |sql: &str| {
        json!({
            "id": "call_0", "type": "function",
            "function": { "name": "history_query", "arguments": json!({ "sql": sql }).to_string() },
        })
    };
    let mut signed = call("SELECT 'A'");
    signed["index"] = json!(0);
    signed["extra_content"] = json!({ "google": { "thought_signature": "sig-A" } });
    let mut unsigned = call("SELECT 'B'");
    unsigned["index"] = json!(1);
    let responses = vec![openai_chunks(&[signed, unsigned]), Wire::OpenAi.answer()];

    let requests = run_turn(&host, &session, Wire::OpenAi, responses).await;

    let body = openai::build_request_body(&requests[1], true);
    let replayed: Vec<(&str, &str, Option<&str>)> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
        .map(|call| {
            (
                call["id"].as_str().unwrap(),
                call["function"]["arguments"].as_str().unwrap(),
                call["extra_content"]["google"]["thought_signature"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        replayed,
        [
            ("call_0", r#"{"sql":"SELECT 'A'"}"#, Some("sig-A")),
            ("call_0", r#"{"sql":"SELECT 'B'"}"#, None),
        ]
    );
}

/// A database written before tool calls kept provider ids opens with its
/// calls unchanged, and requests carry their stored id. A new call may then
/// reuse that provider id.
#[tokio::test]
async fn calls_recorded_before_provider_ids_replay_their_stored_id() {
    let pool = pool_migrated_before(20261210000000).await;
    for statement in [
        "INSERT INTO assistant_sessions (id, context_json, created_at, updated_at)
         VALUES ('s', '{}', 1, 1)",
        "INSERT INTO assistant_runs
             (id, session_id, status, \"trigger\", connection_id, protocol_id, model_id, started_at)
         VALUES ('r', 's', 'completed', 'user_message', 'c', 'anthropic', 'm', 1)",
        r#"INSERT INTO assistant_tool_calls
             (id, run_id, session_id, tool_name, params_json, status, result_json, started_at)
         VALUES ('toolu_1', 'r', 's', 'history_query', '{"sql":"old"}', 'completed',
                 '{"answer":"old"}', 1)"#,
        r#"INSERT INTO assistant_messages
             (id, session_id, role, content_json, created_at, order_key)
         VALUES ('m1', 's', 'assistant', '[{"type":"tool_use","tool_call_id":"toolu_1",
                     "tool_name":"history_query","arguments":{"sql":"old"}}]', 1, 1),
                ('m2', 's', 'tool', '[{"type":"tool_result","tool_call_id":"toolu_1",
                     "payload":{"answer":"old"}}]', 2, 2)"#,
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }

    run_all_migrations(&pool).await;

    let old = repository::get_tool_call_for_session(&pool, "s", "toolu_1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.provider_call_id, None);
    assert_eq!(old.result, Some(json!({ "answer": "old" })));
    let messages = repository::list_messages(&pool, "s").await.unwrap();
    let request = CompletionRequest {
        run_id: "r".into(),
        session_id: "s".into(),
        model_id: "m".into(),
        messages: normalize_history_for_provider(&messages),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        images: Default::default(),
    };
    for wire in WIRES {
        assert_eq!(
            wire.sent_exchange(&request),
            expected_exchange(&[("toolu_1", "old")]),
            "{wire:?}"
        );
    }

    let new_id = new_tool_call_id();
    repository::create_tool_call(
        &pool,
        CreateToolCallParams {
            id: new_id.clone(),
            provider_call_id: Some("toolu_1".into()),
            run_id: "r".into(),
            session_id: "s".into(),
            tool_name: "history_query".into(),
            params: json!({ "sql": "new" }),
            status: ToolCallStatus::Running,
        },
    )
    .await
    .unwrap();
    let stored: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id, provider_call_id FROM assistant_tool_calls ORDER BY rowid")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        [
            ("toolu_1".to_string(), None),
            (new_id, Some("toolu_1".to_string())),
        ]
    );
}
