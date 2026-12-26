//! Per-send accounting. Scope only the future dispatching provider work. Streams
//! take ownership at submission and may be polled outside that scope.
#[cfg(not(test))]
use super::repository::now_ms;
use super::{providers::cli::CLAUDE_CODE_PROVIDER_ID, types::ProviderConnection};
use crate::db::DbPool;
use serde_json::Value;
use std::{
    future::Future,
    sync::{Arc, OnceLock},
};
mod claude;
mod codex;
pub(crate) mod report;
mod writer;
#[cfg(any(test, target_os = "linux"))]
pub(crate) use writer::drain;
#[cfg(windows)]
pub(crate) use writer::{before_installer_exit, installer_failed};
pub(crate) use writer::{close_writer, shutdown};

/// What the usage rows saved after a given one add up to. A count is `None`
/// when a row lacks it or a row was lost on its way to the database: the sum
/// is then unknown, not smaller.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Totals {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub reasoning: Option<i64>,
    /// Every row was measured and none was lost on its way to the database.
    pub complete: bool,
}

/// The workspace's newest usage row, for [`totals_after`]; 0 when it has none.
#[cfg_attr(
    not(any(test, target_os = "linux")),
    expect(dead_code, reason = "only `clai exec` reads it, on Linux")
)]
pub(crate) async fn last_row(pool: &DbPool) -> Result<i64, String> {
    sqlx::query_scalar("SELECT coalesce(max(rowid), 0) FROM assistant_usage")
        .fetch_one(pool)
        .await
        .map_err(|error| format!("Failed to read usage: {error}"))
}

/// The totals of the usage rows saved after `row`. Rows still queued are not
/// in them: call [`drain`] first.
#[cfg_attr(
    not(any(test, target_os = "linux")),
    expect(dead_code, reason = "only `clai exec` reads it, on Linux")
)]
pub(crate) async fn totals_after(pool: &DbPool, row: i64) -> Result<Totals, String> {
    if writer::loss(pool.connect_options().get_filename()) {
        return Ok(Totals::default());
    }
    const SUM: &str = "SELECT
            CASE WHEN count(input) = count(*) THEN coalesce(sum(input), 0) END,
            CASE WHEN count(output) = count(*) THEN coalesce(sum(output), 0) END,
            CASE WHEN count(cache_read) = count(*) THEN coalesce(sum(cache_read), 0) END,
            CASE WHEN count(cache_write) = count(*) THEN coalesce(sum(cache_write), 0) END,
            CASE WHEN count(reasoning) = count(*) THEN coalesce(sum(reasoning), 0) END,
            count(gap)
         FROM assistant_usage WHERE rowid > ?";
    let (input, output, cache_read, cache_write, reasoning, gaps): (_, _, _, _, _, i64) =
        sqlx::query_as(SUM)
            .bind(row)
            .fetch_one(pool)
            .await
            .map_err(|error| format!("Failed to read usage: {error}"))?;
    Ok(Totals {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        complete: gaps == 0,
    })
}

#[cfg(test)]
tokio::task_local! { pub(super) static TEST_TIME: i64; }
#[cfg(test)]
fn now_ms() -> i64 {
    TEST_TIME
        .try_with(|ms| *ms)
        .unwrap_or_else(|_| super::repository::now_ms())
}

struct Context {
    pool: DbPool,
    session: String,
    task: Option<String>,
    run: Option<String>,
    purpose: &'static str,
    connection: String,
    protocol: String,
    model: String,
}
type Exit = Arc<OnceLock<(&'static str, i64)>>;
tokio::task_local! {
 pub(super) static DISPATCH_TASK: Option<String>;
 static CURRENT: Option<Arc<Context>>;
 static EXIT: Exit;
}

fn valid(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 256 && !id.contains('\0')
}

#[derive(Clone, Default)]
pub(super) struct Scope(Option<Arc<Context>>);
impl Scope {
    pub(super) fn cli(&self) -> Option<Attempt> {
        CURRENT.sync_scope(self.0.clone(), || Attempt::arm("cli", None, false))
    }
    pub(super) async fn run<T>(&self, work: impl Future<Output = T>) -> T {
        CURRENT.scope(self.0.clone(), work).await
    }
}
pub(super) async fn context(
    pool: &DbPool,
    session: &str,
    run: Option<&str>,
    purpose: &'static str,
    connection: &ProviderConnection,
) -> Scope {
    let task = if let Ok(task) = DISPATCH_TASK.try_with(Clone::clone) {
        task
    } else {
        // Manual compaction runs outside dispatch and has no captured owner.
        let lookup = sqlx::query_scalar::<_, String>(
            "SELECT id FROM workspace_tasks WHERE session_id=? LIMIT 2",
        )
        .bind(session)
        .fetch_all(pool);
        match tokio::time::timeout(std::time::Duration::from_millis(100), lookup).await {
            Ok(Ok(tasks)) if tasks.len() <= 1 => tasks.into_iter().next(),
            _ => {
                writer::lost(pool, "context", 1);
                return Scope::default();
            }
        }
    };
    if !task.as_deref().is_none_or(valid)
        || !run.is_none_or(valid)
        || ![session, &connection.id, &connection.protocol_id]
            .into_iter()
            .all(valid)
    {
        writer::lost(pool, "context", 1);
        return Scope::default();
    }
    Scope(Some(Arc::new(Context {
        pool: pool.clone(),
        session: session.into(),
        task,
        run: run.map(str::to_owned),
        purpose,
        connection: connection.id.clone(),
        protocol: connection.protocol_id.clone(),
        model: connection.model_id.clone(),
    })))
}

/// A scope with no owning task, built as dispatch builds it: without the
/// lookup, so its 100 ms limit cannot empty the scope.
#[cfg(test)]
pub(super) async fn dispatched(
    pool: &DbPool,
    session: &str,
    run: Option<&str>,
    purpose: &'static str,
    connection: &ProviderConnection,
) -> Scope {
    DISPATCH_TASK
        .scope(None, context(pool, session, run, purpose, connection))
        .await
}

pub(super) async fn summary_call<T>(
    deadline: tokio::time::Instant,
    work: impl Future<Output = T>,
) -> Option<T> {
    // The timer must record its win before dropping a pending provider guard.
    let exit = Exit::default();
    let call = EXIT.scope(exit.clone(), work);
    tokio::pin!(call);
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => {
            let _ = exit.set(("error", now_ms()));
            None
        },
        reply = &mut call => Some(reply),
    }
}
pub(super) fn stopped() {
    let _ = EXIT.try_with(|exit| exit.set(("cancelled", now_ms())));
}

#[derive(Default, PartialEq)]
struct Counts {
    base: Option<i64>,
    input: Option<i64>,
    output: Option<i64>,
    read: Option<i64>,
    write: Option<i64>,
    reasoning: Option<i64>,
    /// As reported, only to tell a repeated final report from a different one.
    total: Option<i64>,
}
struct Observation {
    context: Arc<Context>,
    attempt: String,
    unit: &'static str,
    transport: &'static str,
    model: String,
    reported: Option<String>,
    mixed: bool,
    outcome: &'static str,
    received: i64,
    gap: Option<&'static str>,
    counts: Counts,
}
impl Observation {
    /// Drops the counts received so far, so the gap dates from the attempt's end.
    fn reject(&mut self, gap: &'static str) {
        self.gap = Some(gap);
        self.received = 0;
    }
}
pub(super) struct Attempt {
    row: Option<Observation>,
    exit: Option<Exit>,
    started: bool,
    /// Reason and time of the first sign of tokens outside the final counts.
    /// They get a gap of their own beside the counted row, without its model.
    unfinished: Option<(&'static str, i64)>,
    /// Time of the first error reported before the end. It outweighs any later
    /// outcome and dates the gap if no result follows.
    failed: Option<i64>,
    /// Set once a Codex app-server thread can be counted.
    codex: Option<codex::Thread>,
}
impl Attempt {
    pub(super) fn fail(&mut self) {
        self.failed.get_or_insert_with(now_ms);
    }
    pub(super) fn arm(
        transport: &'static str,
        model: Option<&str>,
        supported: bool,
    ) -> Option<Self> {
        let context = CURRENT.try_with(Clone::clone).ok()??;
        let model = model.unwrap_or(&context.model);
        // Claude chat sends --model default. Other CLI turns and all CLI
        // summaries omit the argument for this sentinel.
        let sends_default =
            context.protocol == CLAUDE_CODE_PROVIDER_ID && context.purpose == "chat";
        let model = match (transport, model.trim()) {
            ("cli", "default") if !sends_default => "",
            ("cli", trimmed) => trimmed,
            _ => model,
        };
        if !model.is_empty() && !valid(model) {
            writer::lost(&context.pool, "model", 1);
            return None;
        }
        Some(Self {
            row: Some(Observation {
                attempt: uuid::Uuid::new_v4().to_string(),
                unit: "all",
                transport,
                model: model.into(),
                reported: None,
                mixed: false,
                context,
                outcome: "cancelled",
                received: 0,
                gap: Some(if supported {
                    "interrupted"
                } else {
                    "unsupported"
                }),
                counts: Counts::default(),
            }),
            exit: EXIT.try_with(Clone::clone).ok(),
            started: false,
            unfinished: None,
            failed: None,
            codex: None,
        })
    }
    pub(super) fn finish(&mut self, outcome: &'static str) {
        if let Some(mut row) = self.row.take() {
            let (outcome, time) = match self.failed {
                Some(time) => ("error", time),
                None => (outcome, now_ms()),
            };
            // The response completed without ever reporting usage.
            if outcome == "ok" && row.gap == Some("interrupted") {
                row.gap = Some("absent");
            }
            let (outcome, time) = self
                .exit
                .as_ref()
                .and_then(|exit| exit.get().copied())
                .unwrap_or((outcome, time));
            row.outcome = outcome;
            if row.received == 0 {
                row.received = time;
                row.counts = Counts::default();
            }
            // Codex reports while the turn runs, so only its end completes them.
            if self.codex.is_some() && outcome != "ok" {
                self.unfinished.get_or_insert(("interrupted", time));
            }
            let unfinished =
                self.unfinished
                    .filter(|_| row.gap.is_none())
                    .map(|(gap, received)| Observation {
                        context: row.context.clone(),
                        attempt: row.attempt.clone(),
                        unit: "unfinished",
                        transport: row.transport,
                        model: row.model.clone(),
                        reported: None,
                        mixed: false,
                        outcome,
                        received,
                        gap: Some(gap),
                        counts: Counts::default(),
                    });
            writer::enqueue(row);
            if let Some(unfinished) = unfinished {
                writer::enqueue(unfinished);
            }
        }
    }
    pub(super) fn frame(&mut self, event: &str, json: &Value) {
        let Some(row) = self.row.as_mut() else { return };
        if row.gap != Some("interrupted") {
            return;
        }
        if !matches!(event, "message_start" | "message_delta" | "message_stop") {
            // The SDK skips unnamed events. A conflicting or unnamed usage
            // snapshot makes the previous cumulative output unsafe to publish.
            if json.get("usage").is_some()
                || matches!(
                    json["type"].as_str(),
                    Some("message_start" | "message_delta" | "message_stop")
                )
            {
                row.gap = Some("ambiguous");
            }
            return;
        }
        if json["type"] != event {
            row.gap = Some("invalid");
            return;
        }
        if event == "message_start" {
            if self.started {
                row.gap = Some("ambiguous");
                return;
            }
            self.started = true;
            row.reported = json["message"]["model"]
                .as_str()
                .filter(|id| valid(id))
                .map(str::to_owned);
        }
        if !self.started {
            row.gap = Some("ambiguous");
            return;
        }
        if event == "message_stop" {
            row.received = now_ms();
            row.gap = match (row.counts.input, row.counts.output) {
                (Some(i), Some(o)) if i.checked_add(o).is_some() => None,
                (Some(_), Some(_)) => {
                    row.counts = Counts::default();
                    Some("invalid")
                }
                (None, None) => Some("absent"),
                _ => Some("partial"),
            };
        } else if row.counts.update(event, json).is_err() {
            row.gap = Some("invalid");
        }
    }

    /// A Chat Completions chunk. Usage covers the whole request, and is final
    /// on receipt, on a chunk with no choices (OpenAI) or with a finished one
    /// (OpenRouter, Z.ai, DeepSeek). Some servers also send running counts
    /// on unfinished chunks; those are ignored. All chunks that name a model
    /// must name the same one.
    pub(super) fn completion_chunk(&mut self, json: &Value) {
        let Some(row) = self.row.as_mut() else { return };
        let model = json["model"].as_str().filter(|id| valid(id));
        let seen = row.reported.as_deref();
        if seen.zip(model).is_some_and(|(seen, model)| seen != model) {
            row.reported = None;
            row.reject("ambiguous");
        } else if seen.is_none() && row.gap != Some("ambiguous") {
            row.reported = model.map(str::to_owned);
        }
        if matches!(row.gap, Some("ambiguous" | "invalid")) {
            return;
        }
        let usage = &json["usage"];
        let last = json["choices"].as_array().is_some_and(|choices| {
            // Some servers send an empty reason until the choice finishes.
            choices.first().is_none_or(|choice| {
                choice["finish_reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.is_empty())
            })
        });
        if usage.is_null() || !last {
            return;
        }
        // OpenRouter's main counts then cover only the last of several model calls
        // (openrouter.ai/openapi.json, `DeferredToolsDetails`).
        if !usage["deferred_tools_details"].is_null() {
            row.reject("ambiguous");
            return;
        }
        match Counts::completion(usage) {
            Ok(counts) if row.received == 0 => {
                let complete = counts.input.is_some() && counts.output.is_some();
                row.gap = (!complete).then_some("partial");
                row.received = now_ms();
                row.counts = counts;
            }
            Ok(counts) if counts == row.counts => {}
            Ok(_) => row.reject("ambiguous"),
            Err(()) => row.reject("invalid"),
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        self.finish(
            if self
                .row
                .as_ref()
                .is_some_and(|r| r.transport == "cli" && r.context.purpose == "chat")
            {
                "error"
            } else {
                "cancelled"
            },
        );
    }
}

fn token_count(value: Option<&Value>) -> Result<Option<i64>, ()> {
    value
        .filter(|v| !v.is_null())
        .map(|v| v.as_i64().filter(|n| *n >= 0).ok_or(()))
        .transpose()
}

// platform.claude.com/docs/en/build-with-claude/{streaming,prompt-caching}
// Start output is provisional. Delta counters are cumulative, never additive.
impl Counts {
    fn update(&mut self, event: &str, json: &Value) -> Result<(), ()> {
        let start = event == "message_start";
        let source = if start { &json["message"] } else { json };
        // MessageDeltaUsage requires fresh cumulative output on every delta.
        let usage = source.get("usage").and_then(Value::as_object).ok_or(())?;
        let count = |field: &str| token_count(usage.get(field));
        let output = count("output_tokens")?;
        let base = count("input_tokens")?;
        if start {
            // Start output is provisional and may be absent in reduced streams.
            if base.is_none() || (usage.contains_key("output_tokens") && output.is_none()) {
                return Err(());
            }
        } else {
            self.output = Some(output.ok_or(())?);
        }
        self.base = base.or(self.base);
        self.read = count("cache_read_input_tokens")?.or(self.read);
        self.write = count("cache_creation_input_tokens")?.or(self.write);
        self.input = match (self.base, self.read, self.write) {
            (Some(base), Some(read), Some(write)) => Some(
                base.checked_add(read)
                    .and_then(|v| v.checked_add(write))
                    .ok_or(())?,
            ),
            _ => None,
        };
        Ok(())
    }

    // openai/openai-python at 2bdd5f620922cc96a54fd478bc6730db1496d8eb,
    // src/openai/types/completion_usage.py. Prompt and completion totals
    // already include their details.
    fn completion(usage: &Value) -> Result<Self, ()> {
        let detail = |group: &str, field: &str| match &usage[group] {
            Value::Null => Ok(None),
            Value::Object(details) => token_count(details.get(field)),
            _ => Err(()),
        };
        let counts = Self {
            input: token_count(usage.get("prompt_tokens"))?,
            output: token_count(usage.get("completion_tokens"))?,
            read: detail("prompt_tokens_details", "cached_tokens")?,
            reasoning: detail("completion_tokens_details", "reasoning_tokens")?,
            total: token_count(usage.get("total_tokens"))?,
            ..Self::default()
        };
        // A side without its own count is at least as large as its subset.
        let input = counts.input.or(counts.read).unwrap_or(0);
        let output = counts.output.or(counts.reasoning).unwrap_or(0);
        let least = input.checked_add(output).ok_or(())?;
        let consistent = match (counts.input, counts.output) {
            (Some(_), Some(_)) => counts.total.is_none_or(|total| total == least),
            (None, None) => false,
            _ => counts.total.is_none_or(|total| total >= least),
        };
        let exceeds = |part: Option<i64>, whole: Option<i64>| {
            part.zip(whole).is_some_and(|(part, whole)| part > whole)
        };
        if !consistent
            || exceeds(counts.read, counts.input)
            || exceeds(counts.reasoning, counts.output)
        {
            return Err(());
        }
        Ok(counts)
    }
}

pub(super) fn finish(attempt: &mut Option<Attempt>, outcome: &'static str) {
    if let Some(mut attempt) = attempt.take() {
        attempt.finish(outcome);
    }
}

pub(super) fn cli_finished(attempt: &mut Option<Attempt>, success: bool) {
    finish(attempt, if success { "ok" } else { "error" });
}

#[cfg(test)]
mod totals_tests {
    use super::*;
    use crate::db::test_support::workspace_pool;

    /// A workspace with one usage row per element of `rows`: its gap and
    /// its input, output and cache-read counts.
    async fn pool_with(rows: &[(Option<&str>, Option<[i64; 3]>)]) -> (tempfile::TempDir, DbPool) {
        let (tmp, pool) = workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions (id, context_json, created_at, updated_at) VALUES ('s', '{}', 0, 0)")
            .execute(&pool)
            .await
            .unwrap();
        for (attempt, (gap, counts)) in rows.iter().enumerate() {
            let [input, output, read] = counts.map_or([None; 3], |counts| counts.map(Some));
            sqlx::query(
                "INSERT INTO assistant_usage (attempt_id, unit_id, session_id, received_ms,
                    purpose, transport, connection_id, protocol_id, origin, scope, outcome,
                    gap, input, output, cache_read)
                 VALUES (?, 'all', 's', 0, 'chat', 'api', 'c', 'openai', 'unknown', 'request',
                    'ok', ?, ?, ?, ?)",
            )
            .bind(attempt.to_string())
            .bind(gap)
            .bind(input)
            .bind(output)
            .bind(read)
            .execute(&pool)
            .await
            .unwrap();
        }
        (tmp, pool)
    }

    #[tokio::test]
    async fn totals_sum_later_rows_and_leave_unknown_counts_unknown() {
        let measured = [
            (None, Some([1000, 100, 10])),
            (None, Some([5, 3, 2])),
            (None, Some([7, 1, 0])),
        ];
        let (_tmp, pool) = pool_with(&measured).await;
        let last = last_row(&pool).await.unwrap();

        let none = totals_after(&pool, last).await.unwrap();
        assert_eq!(
            (none.input, none.reasoning, none.complete),
            (Some(0), Some(0), true)
        );
        let later = totals_after(&pool, 1).await.unwrap();
        assert_eq!(later.input, Some(12));
        assert_eq!(later.output, Some(4));
        assert_eq!(later.cache_read, Some(2));
        assert_eq!(later.reasoning, None, "no row reported it");
        assert!(later.complete);

        let (_tmp, pool) = pool_with(&[(None, Some([5, 3, 2])), (Some("absent"), None)]).await;
        let unknown = totals_after(&pool, 0).await.unwrap();
        assert_eq!(
            (unknown.input, unknown.output, unknown.complete),
            (None, None, false)
        );
    }

    #[tokio::test]
    async fn totals_are_unknown_once_a_row_was_lost() {
        let (_tmp, pool) = pool_with(&[(None, Some([5, 3, 2]))]).await;
        assert_eq!(totals_after(&pool, 0).await.unwrap().input, Some(5));

        writer::lost(&pool, "test", 1);

        assert_eq!(totals_after(&pool, 0).await.unwrap(), Totals::default());
    }
}
