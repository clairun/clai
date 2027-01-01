//! The CLIs report each tool call more than once: Claude Code streams it,
//! repeats it in the complete message and can send its result first or
//! twice; Codex and OpenCode can repeat a finished item. These tests feed
//! those notifications through the handlers the CLI turns use and check what
//! the runs record and announce.

use super::*;
use crate::assistant::repository::{create_run, CreateRunParams};
use crate::assistant::types::{AuthMode, RunTrigger};
use crate::db::test_support::workspace_pool;
use crate::db::DbPool;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Mutex;

/// `(id, run_id, provider_call_id, status, result)` of a tool call row.
type ToolRow = (String, String, Option<String>, String, Value);

/// A [`ToolRow`] as stored, with `result_json` still unparsed.
type StoredToolRow = (String, String, Option<String>, String, Option<String>);

/// `(tool_call_id, provider_call_id)` of a stored tool use.
type StoredUse = (String, Option<String>);

/// `(tool_call_id, provider_call_id, payload)` of a stored tool result.
type StoredResult = (String, Option<String>, Value);

/// Records to the workspace database and keeps the UI events it is given.
struct RecordingReporter {
    pool: DbPool,
    events: Mutex<Vec<AssistantUiEvent>>,
}

impl RunReporter for RecordingReporter {
    fn pool(&self) -> &DbPool {
        &self.pool
    }

    fn emit(
        &self,
        _: &AssistantSession,
        _: Option<&str>,
        event: AssistantUiEvent,
    ) -> Result<(), String> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

/// A stdin whose writes fail with `BrokenPipe`, because its peer is dropped.
/// Tests that use it cover the handling of a failed write, not the operating
/// system reporting a closed child pipe.
#[cfg(unix)]
fn broken_stdin() -> tokio::io::DuplexStream {
    tokio::io::duplex(1024).0
}

/// A reporter on a fresh workspace database, and a session in it.
async fn setup() -> (tempfile::TempDir, RecordingReporter, AssistantSession) {
    let (tmp, pool) = workspace_pool().await;
    let reporter = RecordingReporter {
        pool,
        events: Mutex::default(),
    };
    let session = repository::create_session(reporter.pool(), SessionContext::default())
        .await
        .unwrap();
    (tmp, reporter, session)
}

/// A run being answered in `session`.
struct Run {
    id: String,
    assistant_message: AssistantMessage,
    conversation: RunConversation,
}

async fn start_run(pool: &DbPool, session: &AssistantSession, protocol_id: &str) -> Run {
    let run = create_run(
        pool,
        CreateRunParams {
            session_id: session.id.clone(),
            status: RunStatus::Running,
            trigger: RunTrigger::UserMessage,
            connection_id: "conn".into(),
            protocol_id: protocol_id.into(),
            model_id: "m".into(),
            error: None,
        },
    )
    .await
    .unwrap();
    let mut conversation = RunConversation::load(pool, &session.id).await.unwrap();
    let assistant_message = conversation
        .create_message(
            pool,
            CreateMessageParams {
                session_id: session.id.clone(),
                role: MessageRole::Assistant,
                content: vec![ContentPart::Text {
                    text: String::new(),
                }],
                provider_metadata: None,
                run_id: Some(run.id.clone()),
            },
        )
        .await
        .unwrap();
    Run {
        id: run.id,
        assistant_message,
        conversation,
    }
}

/// Ends `run`, so the session can start another.
async fn finish_run(pool: &DbPool, run: &Run) {
    repository::update_run_status(pool, &run.id, RunStatus::Completed, None)
        .await
        .unwrap();
}

fn connection(protocol_id: &str) -> ProviderConnection {
    ProviderConnection {
        id: "conn".into(),
        name: "conn".into(),
        protocol_id: protocol_id.into(),
        provider_id: protocol_id.into(),
        auth_mode: AuthMode::DeveloperApiKey,
        base_url: None,
        secret_ref: "provider-connection::conn".into(),
        model_id: "m".into(),
        thinking_level: None,
        account_label: None,
        enabled: true,
        created_at: 0,
        updated_at: 0,
        env: Vec::new(),
    }
}

/// Every tool call row, in the order they were written.
async fn tool_rows(pool: &DbPool) -> Vec<ToolRow> {
    let rows: Vec<StoredToolRow> = sqlx::query_as(
        "SELECT id, run_id, provider_call_id, status, result_json
         FROM assistant_tool_calls ORDER BY rowid",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, run_id, provider_call_id, status, result)| {
            let result = result.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap());
            (id, run_id, provider_call_id, status, result)
        })
        .collect()
}

/// The stored uses and results of `session_id`, in conversation order.
async fn stored_calls(pool: &DbPool, session_id: &str) -> (Vec<StoredUse>, Vec<StoredResult>) {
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
                    payload,
                    ..
                } => results.push((tool_call_id, provider_call_id, payload)),
                _ => {}
            }
        }
    }
    (uses, results)
}

/// The ids of the calls the UI was told started and completed, and how many
/// tool result messages it was told about.
fn announced(reporter: &RecordingReporter) -> (Vec<String>, Vec<String>, usize) {
    let mut started = Vec::new();
    let mut completed = Vec::new();
    let mut result_messages = 0;
    for event in reporter.events.lock().unwrap().iter() {
        match event {
            AssistantUiEvent::ToolCallStarted { tool_call } => started.push(tool_call.id.clone()),
            AssistantUiEvent::ToolCallCompleted { tool_call }
            | AssistantUiEvent::ToolCallFailed { tool_call } => {
                completed.push(tool_call.id.clone());
            }
            AssistantUiEvent::MessageCreated { message } if message.role == MessageRole::Tool => {
                result_messages += 1;
            }
            _ => {}
        }
    }
    (started, completed, result_messages)
}

/// Checks that the rows are `expected` — `(id, run, provider id, result)`,
/// all completed, where an empty id is not checked — that each has one
/// stored result agreeing with it, and that the UI heard of each call
/// starting and completing once. Returns the rows.
async fn assert_recorded(
    reporter: &RecordingReporter,
    session: &AssistantSession,
    expected: &[(&str, &str, Option<&str>, Value)],
) -> Vec<ToolRow> {
    let rows = tool_rows(reporter.pool()).await;
    assert_eq!(rows.len(), expected.len(), "{rows:?}");
    for (row, (id, run, provider, result)) in rows.iter().zip(expected) {
        let (row_id, run_id, provider_call_id, status, answer) = row;
        if !id.is_empty() {
            assert_eq!(row_id, id);
        }
        assert_eq!(run_id, run);
        assert_eq!(provider_call_id.as_deref(), *provider);
        assert_eq!(status, "completed");
        assert_eq!(answer, result);
    }
    let ids: Vec<String> = rows.iter().map(|row| row.0.clone()).collect();
    let distinct: HashSet<&str> = ids.iter().map(String::as_str).collect();
    assert_eq!(distinct.len(), ids.len(), "{ids:?}");

    let (_, results) = stored_calls(reporter.pool(), &session.id).await;
    let row_results: Vec<StoredResult> = rows
        .iter()
        .map(|row| (row.0.clone(), row.2.clone(), row.4.clone()))
        .collect();
    assert_eq!(results, row_results);

    assert_eq!(announced(reporter), (ids.clone(), ids, rows.len()));
    rows
}

/// Checks that the stored uses are `rows`' calls, in order.
async fn assert_uses_stored(
    reporter: &RecordingReporter,
    session: &AssistantSession,
    rows: &[ToolRow],
) {
    let (uses, _) = stored_calls(reporter.pool(), &session.id).await;
    let row_calls: Vec<StoredUse> = rows
        .iter()
        .map(|row| (row.0.clone(), row.2.clone()))
        .collect();
    assert_eq!(uses, row_calls);
}

/// The encoded picture in the `view_image` echoes below.
const ENCODED: &str = "iVBORw0KGgoAAAANSUhEUg";

/// The copy those echoes refer to.
const COPY: &str = ".clai/images/7f1f7f0e-4a53-4c39-9d0b-2f4f4a0c9f11.png";

/// The text block of a `view_image` echo, with its reference to the copy.
fn view_image_text() -> Value {
    let answer = json!({
        "path": "shot.png", "mediaType": "image/png", "width": 640, "height": 480, "bytes": 24,
        "image": { "type": "image", "id": "copy", "path": COPY,
                   "media_type": "image/png", "filename": "shot.png", "width": 640, "height": 480 },
    });
    json!({ "type": "text", "text": answer.to_string() })
}

/// Checks that the only call is a `view_image` stored as an API turn stores
/// it: the answer, the reference to the copy, and no encoded picture.
async fn assert_view_image_stored(pool: &DbPool, session: &AssistantSession) {
    let answer = json!({
        "path": "shot.png", "mediaType": "image/png", "width": 640, "height": 480, "bytes": 24,
    });
    let rows = tool_rows(pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].4, answer);

    let messages = repository::list_messages(pool, &session.id).await.unwrap();
    let stored = messages
        .iter()
        .find(|message| message.role == MessageRole::Tool)
        .unwrap();
    let [ContentPart::ToolResult { payload, .. }, ContentPart::Image { path, .. }] =
        stored.content.as_slice()
    else {
        panic!("{stored:?}");
    };
    assert_eq!(payload, &answer);
    assert_eq!(path, COPY);
    assert!(!serde_json::to_string(&messages).unwrap().contains(ENCODED));
}

mod claude {
    use super::*;

    #[tokio::test]
    async fn a_viewed_picture_is_stored_as_a_reference() {
        let (_tmp, reporter, session) = setup().await;
        let events = [
            json!({ "type": "assistant", "message": { "content": [{
                "type": "tool_use", "id": "toolu_a", "name": "mcp__clai__view_image",
                "input": { "path": "shot.png" },
            }]}}),
            json!({ "type": "user", "message": { "content": [{
                "type": "tool_result", "tool_use_id": "toolu_a", "content": [
                    view_image_text(),
                    { "type": "image", "source": {
                        "type": "base64", "media_type": "image/png", "data": ENCODED,
                    }},
                ],
            }]}}),
        ];
        run_claude(&reporter, &session, &[events.as_slice()]).await;
        assert_view_image_stored(reporter.pool(), &session).await;
    }

    #[tokio::test]
    async fn a_failed_view_keeps_its_reason_and_no_encoded_picture() {
        let (_tmp, reporter, session) = setup().await;
        let reason = json!({ "type": "text", "text": "too large to show" });
        let events = [
            json!({ "type": "assistant", "message": { "content": [{
                "type": "tool_use", "id": "toolu_a", "name": "mcp__clai__view_image",
                "input": { "path": "shot.png" },
            }]}}),
            json!({ "type": "user", "message": { "content": [{
                "type": "tool_result", "tool_use_id": "toolu_a", "is_error": true, "content": [
                    reason,
                    { "type": "image", "source": {
                        "type": "base64", "media_type": "image/png", "data": ENCODED,
                    }},
                ],
            }]}}),
        ];
        run_claude(&reporter, &session, &[events.as_slice()]).await;

        assert_eq!(tool_rows(reporter.pool()).await[0].3, "failed");
        let (_, results) = stored_calls(reporter.pool(), &session.id).await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].2, json!([reason]));
    }

    const TOOL: &str = "mcp__clai__history_query";

    /// A `tool_use` streamed as content block `index`.
    fn streamed_use(index: u64, id: &str, sql: &str) -> [Value; 3] {
        let input = json!({ "sql": sql }).to_string();
        [
            json!({ "type": "stream_event", "event": {
                "type": "content_block_start", "index": index,
                "content_block": { "type": "tool_use", "id": id, "name": TOOL, "input": {} },
            }}),
            json!({ "type": "stream_event", "event": {
                "type": "content_block_delta", "index": index,
                "delta": { "type": "input_json_delta", "partial_json": input },
            }}),
            json!({ "type": "stream_event", "event": {
                "type": "content_block_stop", "index": index,
            }}),
        ]
    }

    /// A `tool_use` in a complete assistant message.
    fn complete_use(id: &str, sql: &str) -> Value {
        json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": id, "name": TOOL, "input": { "sql": sql } },
        ]}})
    }

    fn result(id: &str, text: &str) -> Value {
        json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": id, "content": text },
        ]}})
    }

    /// One run of `session`. Each process of the run starts as in
    /// `run_claude_turn`, from the run's assistant message and tool calls,
    /// and each notification goes through the handler it gives every stdout
    /// line. Returns the run id.
    async fn run_claude(
        reporter: &RecordingReporter,
        session: &AssistantSession,
        processes: &[&[Value]],
    ) -> String {
        let mut run = start_run(reporter.pool(), session, "claude-code").await;
        let mut tool_calls = ClaudeToolCalls::default();
        for notifications in processes {
            let started = start_claude_process(
                reporter.pool(),
                &run.assistant_message.id,
                &mut tool_calls,
                || Ok(()),
            )
            .await;
            let Ok((mut state, ())) = started else {
                panic!("starting a process for the run failed");
            };
            let mut result_error = None;
            for value in *notifications {
                let handled = handle_claude_event(
                    reporter,
                    session,
                    &run.id,
                    &run.assistant_message,
                    value,
                    &mut state,
                    &mut result_error,
                    &mut run.conversation,
                )
                .await;
                assert!(handled.is_ok(), "handling {value} failed");
            }
            assert_eq!(result_error, None);
        }
        finish_run(reporter.pool(), &run).await;
        run.id
    }

    #[cfg(unix)]
    fn reporting_child(steering: bool) -> tokio::process::Child {
        let script = if steering {
            r#"echo '{"type":"stream_event","event":{"type":"message_start"}}'
                echo '{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}}}'
                echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"tail"}}}'
                echo '{"type":"result","is_error":false}'; exec sleep 60"#
        } else {
            r#"echo '{"type":"result","is_error":false,"result":"answer"}'; exec sleep 60"#
        };
        tokio::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn usage_failed_claude_delivery_preserves_answer_and_keeps_queue() {
        use crate::assistant::usage;
        use tokio::io::AsyncBufReadExt;
        let (root, reporter, session) = setup().await;
        let pool = reporter.pool();
        let mut run = start_run(pool, &session, "claude-code").await;
        let enqueue = |text: &str| {
            repository::create_user_message(pool, session.id.clone(), text.to_owned(), Some("conn"))
        };
        let pending = enqueue("pending").await.unwrap();
        let queued = enqueue("queued").await.unwrap();
        let scope = usage::dispatched(
            pool,
            &session.id,
            Some(&run.id),
            "chat",
            &connection("claude-code"),
        )
        .await;
        for steering in [false, true] {
            let mut child = reporting_child(steering);
            let mut stdin = Some(broken_stdin());
            let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
            let mut live = ClaudeLiveInput::new(&scope);
            live.ensure_observation();
            let mut tools = ClaudeToolCalls::default();
            let mut state = ClaudeStreamState::new(&mut tools);
            let mut result_error = None;
            let cancel = CancellationToken::new();
            let run_loop = async {
                while !live.finished_after_write_failure() {
                    let line = lines
                        .next_line()
                        .await
                        .unwrap()
                        .expect("missing Claude result");
                    let value: Value = serde_json::from_str(&line).unwrap();
                    let step = live.on_event(&value);
                    assert!(handle_claude_event(
                        &reporter,
                        &session,
                        &run.id,
                        &run.assistant_message,
                        &value,
                        &mut state,
                        &mut result_error,
                        &mut run.conversation
                    )
                    .await
                    .is_ok());
                    if let Some(mut input) = stdin.take() {
                        assert_eq!(step.may_close, !steering);
                        let delivery = try_deliver_queued_to_claude(
                            &reporter,
                            root.path(),
                            &session,
                            &run.id,
                            "conn",
                            &mut input,
                            &mut run.conversation,
                            &mut live,
                            &cancel,
                        )
                        .await;
                        assert!(delivery == ClaudeDelivery::NoTurn);
                        assert!(live.queued_write_failed);
                    }
                }
                ClaudeLiveInput::finish_after_write_failure(
                    &mut child,
                    result_error,
                    &Arc::new(Mutex::new(VecDeque::new())),
                )
                .await
            };
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(10), run_loop)
                    .await
                    .unwrap()
                    .is_ok()
            );
            let expected = if steering { "tail" } else { "answer" };
            assert!(
                matches!(state.parts.as_slice(), [ContentPart::Text {text}] if text == expected)
            );
            assert!(child.id().is_none());
            let open = signals::list_open_content(pool, &session.id).await.unwrap();
            let ids: Vec<_> = open.iter().map(|row| row.message.id.as_str()).collect();
            assert_eq!(ids, [pending.id.as_str(), queued.id.as_str()]);
        }
        usage::drain(pool).await;
        let outcomes: Vec<String> =
            sqlx::query_scalar("SELECT outcome FROM assistant_usage ORDER BY rowid")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(outcomes, ["ok", "error", "ok"]);
    }

    /// In one run, every copy of a call reaches the one call it opened, and
    /// its first result is the one recorded, whether it came before the call
    /// or after. A later run that reuses a CLI id opens a new call.
    #[tokio::test]
    async fn notifications_record_each_call_once_per_run() {
        let (_tmp, reporter, session) = setup().await;

        let mut first_run = vec![result("toolu_a", "a first"), result("toolu_a", "a copy")];
        first_run.extend(streamed_use(0, "toolu_a", "a"));
        first_run.push(complete_use("toolu_a", "a"));
        first_run.extend(streamed_use(1, "toolu_b", "b"));
        first_run.extend([
            complete_use("toolu_b", "b"),
            result("toolu_b", "b first"),
            result("toolu_b", "b copy"),
            complete_use("toolu_b", "b"),
        ]);
        let first = run_claude(&reporter, &session, &[first_run.as_slice()]).await;
        let second_run = [
            complete_use("toolu_a", "a again"),
            result("toolu_a", "a in a new run"),
            result("toolu_a", "a copy"),
        ];
        let second = run_claude(&reporter, &session, &[second_run.as_slice()]).await;

        let rows = assert_recorded(
            &reporter,
            &session,
            &[
                ("", first.as_str(), Some("toolu_a"), json!("a first")),
                ("", first.as_str(), Some("toolu_b"), json!("b first")),
                (
                    "",
                    second.as_str(),
                    Some("toolu_a"),
                    json!("a in a new run"),
                ),
            ],
        )
        .await;
        assert_uses_stored(&reporter, &session, &rows).await;
        assert!(
            rows.iter().all(|row| !row.0.starts_with("toolu_")),
            "{rows:?}"
        );
    }

    /// When the state a process resumes from fails to load, the turn fails
    /// before starting the process, which it would then leave unattended.
    #[tokio::test]
    async fn a_failed_resume_starts_no_process() {
        let (_tmp, reporter, session) = setup().await;
        let run = start_run(reporter.pool(), &session, "claude-code").await;
        reporter.pool().close().await;
        let mut tool_calls = ClaudeToolCalls::default();
        let mut spawned = false;

        let started = start_claude_process(
            reporter.pool(),
            &run.assistant_message.id,
            &mut tool_calls,
            || {
                spawned = true;
                Ok(())
            },
        )
        .await;

        assert!(started.is_err(), "the closed database was read");
        assert!(!spawned, "a process started before its state loaded");
    }

    /// A process restarted within the run still reaches the calls the first
    /// one opened, and a call it reports for the first time opens normally.
    /// The run's assistant message keeps every use, as first reported.
    #[tokio::test]
    async fn a_restarted_process_keeps_the_runs_calls() {
        let (_tmp, reporter, session) = setup().await;

        let mut before_restart = streamed_use(0, "toolu_a", "a").to_vec();
        before_restart.extend([result("toolu_a", "a first"), complete_use("toolu_b", "b")]);
        let mut after_restart = vec![
            complete_use("toolu_a", "a again"),
            result("toolu_a", "a copy"),
            result("toolu_b", "b"),
        ];
        after_restart.extend(streamed_use(0, "toolu_c", "c"));
        after_restart.push(result("toolu_c", "c"));
        let run = run_claude(
            &reporter,
            &session,
            &[before_restart.as_slice(), after_restart.as_slice()],
        )
        .await;

        let rows = assert_recorded(
            &reporter,
            &session,
            &[
                ("", run.as_str(), Some("toolu_a"), json!("a first")),
                ("", run.as_str(), Some("toolu_b"), json!("b")),
                ("", run.as_str(), Some("toolu_c"), json!("c")),
            ],
        )
        .await;
        assert_uses_stored(&reporter, &session, &rows).await;
        let messages = repository::list_messages(reporter.pool(), &session.id)
            .await
            .unwrap();
        let arguments: Vec<Value> = messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|part| match part {
                ContentPart::ToolUse { arguments, .. } => Some(arguments["sql"].clone()),
                _ => None,
            })
            .collect();
        assert_eq!(arguments, [json!("a"), json!("b"), json!("c")]);
    }
}

/// OpenCode stores the model's `callID` apart from its own part id, which
/// keys the call; a repeated part is recorded once.
#[tokio::test]
async fn opencode_tool_parts_keep_the_models_call_id() {
    let (_tmp, reporter, mut session) = setup().await;
    let mut run = start_run(reporter.pool(), &session, "opencode").await;
    let part = |id: &str, call_id: Option<&str>, output: &str| {
        let mut body = json!({
            "id": id, "type": "tool", "tool": "clai_history_query",
            "state": { "status": "completed", "input": { "sql": "q" }, "output": output },
        });
        if let Some(call_id) = call_id {
            body["callID"] = json!(call_id);
        }
        json!({ "type": "tool_use", "part": body })
    };
    let events = [
        part("prt_1", Some("call_x"), "first"),
        part("prt_1", Some("call_x"), "again"),
        part("prt_2", None, "second"),
    ];
    let mut state = OpenCodeStreamState::new();
    let mut result_error = None;
    for value in &events {
        let handled = handle_opencode_event(
            &reporter,
            &mut session,
            &connection("opencode"),
            &run.id,
            &run.assistant_message,
            value,
            &mut state,
            &mut result_error,
            &mut run.conversation,
        )
        .await;
        assert!(handled.is_ok(), "handling {value} failed");
    }
    assert_eq!(result_error, None);

    let first = opencode_tool_call_id(&run.id, "prt_1");
    let second = opencode_tool_call_id(&run.id, "prt_2");
    let rows = assert_recorded(
        &reporter,
        &session,
        &[
            (
                first.as_str(),
                run.id.as_str(),
                Some("call_x"),
                json!("first"),
            ),
            (second.as_str(), run.id.as_str(), None, json!("second")),
        ],
    )
    .await;
    assert_uses_stored(&reporter, &session, &rows).await;
}

/// A Codex MCP tool item, as `codex exec` or the app server reports it.
fn codex_item(kind: &str, id: &str, text: Option<&str>) -> Value {
    let mut item = json!({
        "type": kind, "id": id, "server": LOCAL_MCP_SERVER_NAME,
        "tool": "history_query", "arguments": { "sql": "q" }, "status": "in_progress",
    });
    if let Some(text) = text {
        item["status"] = json!("completed");
        item["result"] = json!({ "content": [{ "type": "text", "text": text }] });
    }
    item
}

fn codex_text(text: &str) -> Value {
    json!([{ "type": "text", "text": text }])
}

/// `codex exec` and the app server echo a picture alike, but for the spelling
/// of the empty structured content.
#[tokio::test]
async fn a_picture_viewed_by_codex_is_stored_as_a_reference() {
    for structured in ["structured_content", "structuredContent"] {
        let (_tmp, reporter, session) = setup().await;
        let mut run = start_run(reporter.pool(), &session, "codex").await;
        let mut item = codex_item("mcp_tool_call", "item_0", Some(""));
        item["tool"] = json!("view_image");
        item["arguments"] = json!({ "path": "shot.png" });
        item["result"] = json!({
            "content": [
                view_image_text(),
                { "type": "image", "data": ENCODED, "mimeType": "image/png" },
            ],
            structured: null,
        });
        let handled = handle_codex_item(
            &reporter,
            &session,
            &run.id,
            &run.assistant_message,
            &mut CodexStreamState::exec(),
            &item,
            true,
            &mut run.conversation,
        )
        .await;
        assert!(handled.is_ok(), "{structured}");
        assert_view_image_stored(reporter.pool(), &session).await;
    }
}

/// `codex exec` numbers its items, so the item id is not the model's and is
/// not stored as one. A repeated completion is recorded once.
#[tokio::test]
async fn codex_exec_records_a_repeated_completion_once() {
    let (_tmp, reporter, mut session) = setup().await;
    let mut run = start_run(reporter.pool(), &session, "codex").await;
    let item = |text| codex_item("mcp_tool_call", "item_0", text);
    let events = [
        json!({ "type": "item.started", "item": item(None) }),
        json!({ "type": "item.completed", "item": item(Some("first")) }),
        json!({ "type": "item.completed", "item": item(Some("again")) }),
    ];
    let mut state = CodexStreamState::exec();
    let mut result_error = None;
    for value in &events {
        let handled = handle_codex_event(
            &reporter,
            &mut session,
            &connection("codex"),
            &run.id,
            &run.assistant_message,
            value,
            &mut state,
            &mut result_error,
            &mut run.conversation,
        )
        .await;
        assert!(handled.is_ok(), "handling {value} failed");
    }
    assert_eq!(result_error, None);

    let id = codex_tool_call_id(&run.id, "item_0");
    let rows = assert_recorded(
        &reporter,
        &session,
        &[(id.as_str(), run.id.as_str(), None, codex_text("first"))],
    )
    .await;
    assert_uses_stored(&reporter, &session, &rows).await;
}

#[cfg(unix)]
async fn codex_with_broken_stdin() -> codex_app_server::AppServerTransport<tokio::io::DuplexStream>
{
    let mut command = tokio::process::Command::new("sh");
    use tokio::io::AsyncReadExt;
    let script = r#"echo '{"method":"turn/started"}'
        echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"final"}}}'
        echo '{"method":"turn/completed","params":{"turn":{"id":"t","status":"completed"}}}'"#;
    command.kill_on_drop(true).args(["-c", script]);
    let mut transport = codex_app_server::AppServerTransport::spawn(command)
        .unwrap()
        .with_stdin(broken_stdin());
    // EOF on stderr proves the child has written the entire reply and exited.
    let mut stderr = transport.take_stderr().unwrap();
    assert_eq!(stderr.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(transport.recv().await.unwrap()["method"], "turn/started");
    transport
}

#[cfg(unix)]
#[tokio::test]
async fn usage_codex_broken_steer_preserves_queue_and_buffered_completion() {
    use crate::assistant::usage;
    let (_tmp, reporter, mut session) = setup().await;
    let pool = reporter.pool();
    let mut run = start_run(pool, &session, CODEX_PROVIDER_ID).await;
    let conn = connection(CODEX_PROVIDER_ID);
    let queued =
        repository::create_user_message(pool, session.id.clone(), "queued".into(), Some("conn"))
            .await
            .unwrap();
    let scope = usage::dispatched(pool, &session.id, Some(&run.id), "chat", &conn).await;
    let mut observation = scope.cli();
    let mut transport = codex_with_broken_stdin().await;
    let mut interval =
        tokio::time::interval(std::time::Duration::from_millis(STEER_POLL_INTERVAL_MS));
    let mut inflight = HashSet::new();
    let lookup = build_codex_steer(pool, &session, &conn.id, "thread", "t", 10, &mut inflight);
    assert!(poll_codex_steer(
        &mut interval,
        &CancellationToken::new(),
        &mut transport,
        lookup
    )
    .await
    .is_none());
    assert!(inflight.contains(&queued.id));
    assert!(!transport.can_send());
    let mut state = CodexStreamState::app_server();
    let mut result_error = None;
    let mut active = Some("t".to_owned());
    loop {
        let msg = transport.recv().await.expect("completion before EOF");
        let method = codex_app_server::notification_method(&msg).unwrap();
        observe_app_server_terminal(method, &msg, &mut observation);
        let handled = handle_app_server_notification(
            &reporter,
            &mut session,
            &conn,
            &run.id,
            &run.assistant_message,
            method,
            &msg,
            &mut state,
            &mut result_error,
            &mut active,
            &mut run.conversation,
        )
        .await;
        match handled {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => panic!("failed to handle {method}"),
        }
    }
    usage::finish(&mut observation, "error");
    transport.kill().await;
    assert!(result_error.is_none());
    assert!(matches!(state.parts.as_slice(), [ContentPart::Text {text}] if text == "final"));
    let open = signals::list_open_content(pool, &session.id).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].message.id, queued.id);
    usage::drain(pool).await;
    let outcomes: Vec<String> = sqlx::query_scalar("SELECT outcome FROM assistant_usage")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(outcomes, ["ok"]);
}

#[cfg(unix)]
#[tokio::test]
async fn slow_codex_steer_lookups_leave_time_for_ready_replies() {
    let mut transport = codex_with_broken_stdin().await;
    tokio::time::pause();
    let period = std::time::Duration::from_millis(STEER_POLL_INTERVAL_MS);
    let mut interval = tokio::time::interval(period);
    let cancel = CancellationToken::new();
    for _ in 0..8 {
        interval.tick().await;
        let slow = async {
            tokio::time::sleep(period * 2).await;
            None
        };
        assert!(
            poll_codex_steer(&mut interval, &cancel, &mut transport, slow)
                .await
                .is_none()
        );
        tokio::select! {
            biased;
            _ = interval.tick() => panic!("overdue steering tick starved a ready reply"),
            () = std::future::ready(()) => {},
        }
    }
    let stalled = std::future::pending();
    let stop = async {
        tokio::task::yield_now().await;
        cancel.cancel();
    };
    let poll = poll_codex_steer(&mut interval, &cancel, &mut transport, stalled);
    let (sent, ()) = tokio::time::timeout(period, async { tokio::join!(poll, stop) })
        .await
        .expect("Stop interrupts a stalled lookup");
    assert!(sent.is_none());
    assert!(transport.can_send());
    tokio::time::resume();
    transport.kill().await;
}

/// The app server reports the model's call id as the item id, which is
/// stored as the provider's. A repeated completion is recorded once.
#[tokio::test]
async fn codex_app_server_keeps_the_models_call_id() {
    let (_tmp, reporter, mut session) = setup().await;
    let mut run = start_run(reporter.pool(), &session, "codex").await;
    let item = |text| codex_item("mcpToolCall", "call_m", text);
    let notifications = [
        ("item/started", item(None)),
        ("item/completed", item(Some("first"))),
        ("item/completed", item(Some("again"))),
    ];
    let mut state = CodexStreamState::app_server();
    let mut result_error = None;
    let mut active_turn_id = None;
    for (method, item) in &notifications {
        let message = json!({ "method": method, "params": { "item": item } });
        let handled = handle_app_server_notification(
            &reporter,
            &mut session,
            &connection("codex"),
            &run.id,
            &run.assistant_message,
            method,
            &message,
            &mut state,
            &mut result_error,
            &mut active_turn_id,
            &mut run.conversation,
        )
        .await;
        assert!(matches!(handled, Ok(false)), "handling {message} failed");
    }
    assert_eq!(result_error, None);

    let id = codex_tool_call_id(&run.id, "call_m");
    let rows = assert_recorded(
        &reporter,
        &session,
        &[(
            id.as_str(),
            run.id.as_str(),
            Some("call_m"),
            codex_text("first"),
        )],
    )
    .await;
    assert_uses_stored(&reporter, &session, &rows).await;
}
