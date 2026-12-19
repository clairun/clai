//! One compaction attempt from trigger to commit, shared by API turns, CLI
//! turns and the manual command: due check, pause, budgets, summary
//! requests under one deadline, coverage check, commit, CLI rotation and
//! the status updates the session shows.

use crate::assistant::{conversation::RunConversation, conversation::COMPACTION_METADATA_SOURCE};
use std::path::Path;
use tokio::time::Instant;

use crate::assistant::compaction::{
    self, AutoCheck, CompactionError, CompactionMeta, CompactionOutcome, PreparedCompaction,
    SummaryJob, ATTEMPT_DEADLINE, VERBATIM_TAIL_MAX_TOKENS,
};
use crate::assistant::compaction_budget::{route_capacity, summary_output_cap, CompactionBudget};
use crate::assistant::compaction_pause;
use crate::assistant::events::{
    AssistantUiEvent, CompactionFailureKind, CompactionPhase, CompactionUpdate,
};
use crate::assistant::providers::retry::RetryHooks;
use crate::assistant::repository::{self, CreateCompactionParams, CreateMessageParams};
use crate::assistant::types::{
    AssistantSession, CompactionTrigger, ContentPart, MessageRole, ProviderConnection,
};
use crate::db::DbPool;
use sqlx::SqliteConnection;

/// Load a conversation with queued rows marked pending before any compaction cut.
pub async fn load_with_pending(pool: &DbPool, session_id: &str) -> Result<RunConversation, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let conversation = load_with_pending_on(&mut tx, session_id).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(conversation)
}

/// [`load_with_pending`] on `conn`; inside a transaction every read sees one
/// snapshot.
pub async fn load_with_pending_on(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<RunConversation, String> {
    let mut conversation = RunConversation::load_on(&mut *conn, session_id).await?;
    let pending = crate::assistant::signals::list_open_content_on(&mut *conn, session_id).await?;
    conversation.refresh_pending(pending.into_iter().map(|queued| queued.message).collect());
    Ok(conversation)
}

/// Commit a prepared summary, then update the run's provider view.
#[cfg(test)]
pub async fn commit_compaction(
    pool: &DbPool,
    conversation: &mut RunConversation,
    prepared: PreparedCompaction,
) -> Result<CompactionOutcome, String> {
    commit_compaction_with_order(pool, conversation, prepared, None)
        .await
        .map_err(|failure| failure.error)
}

/// A commit that failed; `wrote` when the summary row already exists.
struct CommitFailure {
    error: String,
    wrote: bool,
}

async fn commit_compaction_with_order(
    pool: &DbPool,
    conversation: &mut RunConversation,
    prepared: PreparedCompaction,
    summary_order_key: Option<i64>,
) -> Result<CompactionOutcome, CommitFailure> {
    let PreparedCompaction {
        session_id,
        trigger,
        strategy,
        source_from_message_id,
        source_to_message_id,
        created_run_id,
        protocol_id,
        model_id,
        input_message_count,
        summary_text,
        consumed,
    } = prepared;
    let unwritten = |error: String| CommitFailure {
        error,
        wrote: false,
    };
    let compaction = repository::create_compaction(
        pool,
        CreateCompactionParams {
            session_id: session_id.clone(),
            trigger: trigger.clone(),
            strategy: strategy.clone(),
            source_from_message_id: Some(source_from_message_id.clone()),
            source_to_message_id: Some(source_to_message_id.clone()),
            created_run_id: created_run_id.clone(),
            protocol_id,
            model_id,
            input_message_count,
        },
    )
    .await
    .map_err(unwritten)?;
    let summary_params = CreateMessageParams {
        session_id,
        role: MessageRole::System,
        content: vec![ContentPart::Text { text: summary_text }],
        provider_metadata: Some(serde_json::json!({
            "source": COMPACTION_METADATA_SOURCE,
            "compactionId": compaction.id,
            "trigger": trigger,
            "strategy": strategy,
            "sourceFromMessageId": source_from_message_id,
            "sourceToMessageId": source_to_message_id,
            "createdAt": chrono::Utc::now().timestamp_millis(),
        })),
        run_id: created_run_id,
    };
    let summary_message = match summary_order_key {
        Some(order_key) => {
            repository::create_message_at(
                pool,
                summary_params,
                repository::now_ms(),
                Some(order_key),
            )
            .await
        }
        None => repository::create_message(pool, summary_params).await,
    }
    .map_err(unwritten)?;
    // From here a summary row exists; until the compaction completes, the
    // loader ignores it, but the attempt no longer left history untouched.
    let compaction = repository::complete_compaction(pool, &compaction.id, &summary_message.id)
        .await
        .map_err(|error| CommitFailure { error, wrote: true })?;
    conversation.apply_compaction(consumed, summary_message.clone());
    Ok(CompactionOutcome {
        compaction,
        summary_message,
    })
}

/// How one attempt ended.
#[derive(Debug)]
pub(crate) enum AttemptOutcome {
    Committed(CompactionOutcome),
    /// Automatic compaction is not due.
    NotDue,
    /// An unexpired pause suppressed an automatic attempt.
    Paused,
    /// No raw history is eligible; no event was sent.
    NothingToCompact,
    Failed(CompactionError),
}

/// Session status sink: receives each update with the session as it is at
/// that point (rotation updates it).
pub(crate) type EmitUpdate<'a> = &'a (dyn Fn(&AssistantSession, AssistantUiEvent) + Send + Sync);

/// Where the attempt runs and how it reports.
pub(crate) struct AttemptRoute<'a> {
    pub pool: &'a DbPool,
    pub connection: &'a ProviderConnection,
    pub summary_working_dir: Option<&'a Path>,
    pub run_id: Option<&'a str>,
    /// Row position for the summary; `None` appends it.
    pub summary_order_key: Option<i64>,
    pub emit: EmitUpdate<'a>,
}

/// Run one compaction attempt of `trigger` against `conversation`.
///
/// Automatic attempts run only when [`compaction::auto_compaction_check`]
/// finds them due and the route is not paused; `skip_announced` keeps the
/// `skipped` update to once per run. Manual and recovery attempts ignore
/// pauses. Every failure except cancellation and `superseded` pauses the
/// route; any success clears the session's pauses. A CLI session rotates
/// after commit. Nothing is written unless every summary request completed
/// within [`ATTEMPT_DEADLINE`] and no other compaction committed meanwhile.
pub(crate) async fn run_compaction(
    route: &AttemptRoute<'_>,
    session: &mut AssistantSession,
    trigger: CompactionTrigger,
    budget: CompactionBudget,
    conversation: &mut RunConversation,
    retry: &RetryHooks<'_>,
    skip_announced: &mut bool,
) -> AttemptOutcome {
    let attempt = Attempt {
        id: uuid::Uuid::new_v4().to_string(),
        route,
        trigger: trigger.clone(),
    };
    let verbatim_tail = match trigger {
        CompactionTrigger::Automatic => budget.verbatim_tail(),
        CompactionTrigger::Manual => VERBATIM_TAIL_MAX_TOKENS,
        CompactionTrigger::ErrorRecovery => 0,
    };

    if trigger == CompactionTrigger::Automatic {
        let check = compaction::auto_compaction_check(conversation, &budget);
        if check == AutoCheck::NotDue {
            return AttemptOutcome::NotDue;
        }
        match compaction_pause::active_pause(
            route.pool,
            &session.id,
            route.connection,
            repository::now_ms(),
        )
        .await
        {
            Ok(Some(paused_until)) => {
                if !*skip_announced {
                    *skip_announced = true;
                    attempt.emit(
                        session,
                        CompactionPhase::Skipped,
                        None,
                        true,
                        Some(paused_until),
                    );
                }
                return AttemptOutcome::Paused;
            }
            Ok(None) => {}
            // Fail open: an unreadable pause must not block compaction.
            Err(_) => tracing::warn!(
                session_id = %session.id,
                "Could not read the compaction pause; attempting compaction"
            ),
        }
        if check == AutoCheck::NoRoom {
            return attempt
                .fail(
                    session,
                    CompactionFailureKind::InsufficientRoom.into(),
                    true,
                )
                .await;
        }
    }

    // The deadline starts before any preparation and is never renewed.
    let deadline = Instant::now() + ATTEMPT_DEADLINE;
    let base = match repository::latest_completed_compaction(route.pool, &session.id).await {
        Ok(latest) => latest.map(|compaction| compaction.id),
        Err(_) => {
            return attempt
                .fail(session, CompactionFailureKind::Internal.into(), true)
                .await
        }
    };
    let job = match SummaryJob::new(conversation, verbatim_tail, budget.standalone_allowance) {
        Ok(Some(job)) => job,
        Ok(None) => return AttemptOutcome::NothingToCompact,
        Err(kind) => return attempt.fail(session, kind.into(), true).await,
    };
    attempt.emit(session, CompactionPhase::Started, None, true, None);

    let output_cap = summary_output_cap(route_capacity(route.connection));
    let prepared = {
        let session: &AssistantSession = session;
        job.prepare(
            CompactionMeta {
                session_id: &session.id,
                protocol_id: &route.connection.protocol_id,
                model_id: &route.connection.model_id,
                trigger: trigger.clone(),
                run_id: route.run_id,
            },
            deadline,
            |chunk| {
                tracing::debug!(
                    session_id = %session.id,
                    request = chunk.index + 1,
                    rows = chunk.messages.len(),
                    "Sending a compaction summary request"
                );
                compaction::summarize_chunk(
                    session,
                    route.connection,
                    route.summary_working_dir,
                    route.run_id,
                    chunk.request_text,
                    output_cap,
                    retry,
                )
            },
        )
        .await
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return attempt.fail(session, error, true).await,
    };
    if retry.cancel.is_cancelled() {
        return attempt
            .fail(session, CompactionError::Cancelled, true)
            .await;
    }
    if Instant::now() >= deadline {
        return attempt
            .fail(session, CompactionFailureKind::TimedOut.into(), true)
            .await;
    }
    match repository::latest_completed_compaction(route.pool, &session.id).await {
        Ok(latest)
            if latest.as_ref().map(|compaction| compaction.id.as_str()) == base.as_deref() => {}
        Ok(_) => {
            return attempt
                .fail(session, CompactionFailureKind::Superseded.into(), true)
                .await
        }
        Err(_) => {
            return attempt
                .fail(session, CompactionFailureKind::Internal.into(), true)
                .await
        }
    }

    let outcome = match commit_compaction_with_order(
        route.pool,
        conversation,
        prepared,
        route.summary_order_key,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(failure) => {
            tracing::warn!(
                session_id = %session.id,
                wrote = failure.wrote,
                error = %failure.error,
                "Committing the compaction failed"
            );
            return attempt
                .fail(
                    session,
                    CompactionFailureKind::Internal.into(),
                    !failure.wrote,
                )
                .await;
        }
    };
    if let Err(error) = compaction_pause::clear_session_pauses(route.pool, &session.id).await {
        tracing::warn!(session_id = %session.id, error = %error, "Could not clear compaction pauses");
    }
    (route.emit)(
        session,
        AssistantUiEvent::SessionCompacted {
            compaction: outcome.compaction.clone(),
            summary_message: outcome.summary_message.clone(),
        },
    );
    // The summary is committed, but a CLI that kept its old session would
    // resume the uncompacted thread.
    if crate::assistant::providers::is_cli_provider(&route.connection.protocol_id)
        && crate::assistant::cli_session::reset_cli_session_for_rotation(route.pool, session)
            .await
            .is_err()
    {
        return attempt
            .fail(session, CompactionFailureKind::Internal.into(), false)
            .await;
    }
    attempt.emit(session, CompactionPhase::Completed, None, false, None);
    AttemptOutcome::Committed(outcome)
}

struct Attempt<'a> {
    id: String,
    route: &'a AttemptRoute<'a>,
    trigger: CompactionTrigger,
}

impl Attempt<'_> {
    fn emit(
        &self,
        session: &AssistantSession,
        phase: CompactionPhase,
        failure: Option<CompactionFailureKind>,
        history_unchanged: bool,
        paused_until: Option<i64>,
    ) {
        (self.route.emit)(
            session,
            AssistantUiEvent::CompactionUpdate {
                update: CompactionUpdate {
                    attempt_id: self.id.clone(),
                    trigger: self.trigger.clone(),
                    phase,
                    failure,
                    history_unchanged,
                    paused_until,
                    connection_id: self.route.connection.id.clone(),
                    model_id: self.route.connection.model_id.clone(),
                },
            },
        );
    }

    /// Report a failed or cancelled attempt; failures other than
    /// `superseded` pause the route.
    async fn fail(
        &self,
        session: &AssistantSession,
        error: CompactionError,
        history_unchanged: bool,
    ) -> AttemptOutcome {
        match error {
            CompactionError::Cancelled => {
                self.emit(session, CompactionPhase::Cancelled, None, true, None);
            }
            CompactionError::Failed(kind) => {
                let paused_until = if kind == CompactionFailureKind::Superseded {
                    None
                } else {
                    compaction_pause::start_pause(
                        self.route.pool,
                        &session.id,
                        self.route.connection,
                        repository::now_ms(),
                    )
                    .await
                    .inspect_err(
                        |_| tracing::warn!(session_id = %session.id, "Could not pause compaction"),
                    )
                    .ok()
                };
                tracing::warn!(
                    session_id = %session.id,
                    run_id = ?self.route.run_id,
                    trigger = ?self.trigger,
                    failure = ?kind,
                    history_unchanged,
                    "Compaction failed"
                );
                self.emit(
                    session,
                    CompactionPhase::Failed,
                    Some(kind),
                    history_unchanged,
                    paused_until,
                );
            }
        }
        AttemptOutcome::Failed(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::types::{AssistantMessage, AuthMode, CompactionStrategy};
    use axum::{http::StatusCode, routing::post, Router};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    const SENTINEL: &str = "SECRET-SENTINEL-7f3a";
    const S: usize = 79_616;

    /// `(phase, failure, history_unchanged, paused)` of one update.
    type Update = (CompactionPhase, Option<CompactionFailureKind>, bool, bool);

    /// A local OpenAI-compatible endpoint: a complete summary while `ok`,
    /// otherwise a non-transient error whose text carries a secret. With a
    /// gate, the first request is answered only once the gate's sender
    /// fires.
    struct Fake {
        calls: Arc<AtomicUsize>,
        ok: Arc<AtomicBool>,
        base_url: String,
        server: tokio::task::JoinHandle<()>,
    }

    type Gate = Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>;

    async fn fake(gate: Option<Gate>) -> Fake {
        let calls = Arc::new(AtomicUsize::new(0));
        let ok = Arc::new(AtomicBool::new(false));
        let (seen, answer) = (calls.clone(), ok.clone());
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |_body: String| {
                let (seen, answer, gate) = (seen.clone(), answer.clone(), gate.clone());
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    if let Some(gate) = gate {
                        if let Some(release) = gate.lock().await.take() {
                            let _ = release.await;
                        }
                    }
                    if answer.load(Ordering::SeqCst) {
                        (
                            StatusCode::OK,
                            r#"data: {"choices":[{"delta":{"content":"complete summary"},"finish_reason":"stop"}]}"#
                                .to_string(),
                        )
                    } else {
                        (
                            StatusCode::BAD_REQUEST,
                            format!(r#"{{"error":{{"message":"rejected {SENTINEL}"}}}}"#),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Fake {
            calls,
            ok,
            base_url,
            server,
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        pool: DbPool,
        session: AssistantSession,
        connection: ProviderConnection,
        events: Arc<Mutex<Vec<AssistantUiEvent>>>,
    }

    /// Two old rows of 15,000 tokens and a short newest one: manual
    /// compaction (20,000-token tail) covers the first, automatic with a
    /// tiny budget covers both.
    async fn harness(base_url: &str, rows: &[usize]) -> Harness {
        let (dir, pool) = crate::db::test_support::workspace_pool().await;
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        for (i, tokens) in rows.iter().enumerate() {
            repository::create_message(
                &pool,
                CreateMessageParams {
                    session_id: session.id.clone(),
                    role: if i % 2 == 0 {
                        MessageRole::User
                    } else {
                        MessageRole::Assistant
                    },
                    content: vec![ContentPart::Text {
                        text: format!("row-{i}{}", " a".repeat(*tokens)),
                    }],
                    provider_metadata: None,
                    run_id: None,
                },
            )
            .await
            .unwrap();
        }
        Harness {
            _dir: dir,
            pool,
            session,
            connection: ProviderConnection {
                id: "conn".into(),
                name: "conn".into(),
                protocol_id: "openai".into(),
                provider_id: "ollama".into(),
                auth_mode: AuthMode::DeveloperApiKey,
                base_url: Some(base_url.to_string()),
                secret_ref: "fixture".into(),
                model_id: "model".into(),
                account_label: None,
                enabled: true,
                created_at: 0,
                updated_at: 0,
                env: vec![],
            },
            events: Arc::default(),
        }
    }

    const ROWS: [usize; 3] = [15_000, 15_000, 30];

    /// Due at once: B = 40 tokens.
    fn due() -> CompactionBudget {
        CompactionBudget::new(40, Some(S), "", &[])
    }

    impl Harness {
        async fn attempt(
            &mut self,
            trigger: CompactionTrigger,
            budget: CompactionBudget,
            cancel: &CancellationToken,
            skip_announced: &mut bool,
        ) -> AttemptOutcome {
            let events = self.events.clone();
            let emit = move |_: &AssistantSession, event: AssistantUiEvent| {
                events.lock().unwrap().push(event);
            };
            let route = AttemptRoute {
                pool: &self.pool,
                connection: &self.connection,
                summary_working_dir: None,
                run_id: None,
                summary_order_key: None,
                emit: &emit,
            };
            let mut conversation = load_with_pending(&self.pool, &self.session.id)
                .await
                .unwrap();
            run_compaction(
                &route,
                &mut self.session,
                trigger,
                budget,
                &mut conversation,
                &RetryHooks::silent(cancel),
                skip_announced,
            )
            .await
        }

        /// `(phase, failure, history_unchanged, paused)` of each update,
        /// and `session_compacted` as `None`.
        fn updates(&self) -> Vec<Option<Update>> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .map(|event| match event {
                    AssistantUiEvent::CompactionUpdate { update } => Some((
                        update.phase,
                        update.failure,
                        update.history_unchanged,
                        update.paused_until.is_some(),
                    )),
                    AssistantUiEvent::SessionCompacted { .. } => None,
                    other => panic!("unexpected event {other:?}"),
                })
                .collect()
        }

        async fn pause(&self) -> Option<i64> {
            compaction_pause::active_pause(
                &self.pool,
                &self.session.id,
                &self.connection,
                repository::now_ms(),
            )
            .await
            .unwrap()
        }

        async fn message_count(&self) -> usize {
            repository::list_messages(&self.pool, &self.session.id)
                .await
                .unwrap()
                .len()
        }

        fn assert_no_secret_in_events(&self) {
            for event in self.events.lock().unwrap().iter() {
                let json = serde_json::to_string(event).unwrap();
                assert!(!json.contains(SENTINEL), "{json}");
            }
        }
    }

    use CompactionFailureKind as Kind;
    use CompactionPhase as Phase;

    /// Baseline failure mode: each automatic launch repeated a failing
    /// summary. Now one attempt pauses the route and the follow-up turn
    /// proceeds without another summary request.
    #[tokio::test]
    async fn a_failed_automatic_attempt_pauses_the_route_and_later_ones_skip_without_a_call() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        let before = h.message_count().await;

        let outcome = h
            .attempt(CompactionTrigger::Automatic, due(), &cancel, &mut false)
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::ProviderError))
        ));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        let paused_until = h.pause().await.expect("the route is paused");
        let now = repository::now_ms();
        assert!(paused_until > now + compaction_pause::PAUSE_DURATION_MS - 60_000);
        assert_eq!(h.message_count().await, before, "nothing written");
        assert!(
            repository::latest_completed_compaction(&h.pool, &h.session.id)
                .await
                .unwrap()
                .is_none()
        );

        // The next run: skipped once, without a provider call.
        let mut announced = false;
        for _ in 0..2 {
            let outcome = h
                .attempt(CompactionTrigger::Automatic, due(), &cancel, &mut announced)
                .await;
            assert!(matches!(outcome, AttemptOutcome::Paused));
        }
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            h.updates(),
            vec![
                Some((Phase::Started, None, true, false)),
                Some((Phase::Failed, Some(Kind::ProviderError), true, true)),
                Some((Phase::Skipped, None, true, true)),
            ]
        );
        h.assert_no_secret_in_events();

        // Another model on the same connection is not paused.
        h.connection.model_id = "other-model".into();
        assert_eq!(h.pause().await, None);
        provider.server.abort();
    }

    #[tokio::test]
    async fn manual_attempts_bypass_the_pause_and_a_success_clears_it() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut false)
            .await;
        assert!(h.pause().await.is_some());

        let outcome = h
            .attempt(CompactionTrigger::Manual, due(), &cancel, &mut false)
            .await;
        let AttemptOutcome::Failed(error) = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            2,
            "manual ignores the pause"
        );
        assert_eq!(error.message(), Kind::ProviderError.message());
        assert!(!error.message().contains(SENTINEL));

        provider.ok.store(true, Ordering::SeqCst);
        h.events.lock().unwrap().clear();
        let outcome = h
            .attempt(CompactionTrigger::Manual, due(), &cancel, &mut false)
            .await;
        let AttemptOutcome::Committed(outcome) = outcome else {
            panic!("expected a commit, got {outcome:?}");
        };
        assert_eq!(
            h.updates(),
            vec![
                Some((Phase::Started, None, true, false)),
                None,
                Some((Phase::Completed, None, false, false)),
            ]
        );
        assert_eq!(h.pause().await, None, "success clears the session's pauses");
        assert!(
            crate::assistant::conversation::content_text(&outcome.summary_message.content)
                .ends_with("\n\ncomplete summary")
        );
        // Manual keeps the newest 20,000 tokens: only the first row is covered.
        let rows = repository::list_messages(&h.pool, &h.session.id)
            .await
            .unwrap();
        assert_eq!(
            outcome.compaction.source_to_message_id.as_deref(),
            Some(rows[0].id.as_str())
        );
        h.assert_no_secret_in_events();
        provider.server.abort();
    }

    #[tokio::test]
    async fn a_compaction_committed_meanwhile_supersedes_the_result_without_a_pause() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let gate: Gate = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let provider = fake(Some(gate)).await;
        provider.ok.store(true, Ordering::SeqCst);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let pool = h.pool.clone();
        let session_id = h.session.id.clone();
        let calls = provider.calls.clone();
        let cancel = CancellationToken::new();

        let concurrent = async move {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let rows: Vec<AssistantMessage> =
                repository::list_messages(&pool, &session_id).await.unwrap();
            let other = repository::create_compaction(
                &pool,
                CreateCompactionParams {
                    session_id: session_id.clone(),
                    trigger: CompactionTrigger::Manual,
                    strategy: CompactionStrategy::LocalSummary,
                    source_from_message_id: Some(rows[0].id.clone()),
                    source_to_message_id: Some(rows[0].id.clone()),
                    created_run_id: None,
                    protocol_id: "openai".into(),
                    model_id: "model".into(),
                    input_message_count: 1,
                },
            )
            .await
            .unwrap();
            let summary = repository::create_message(
                &pool,
                CreateMessageParams {
                    session_id: session_id.clone(),
                    role: MessageRole::System,
                    content: vec![ContentPart::Text {
                        text: "other summary".into(),
                    }],
                    provider_metadata: Some(serde_json::json!({
                        "source": COMPACTION_METADATA_SOURCE,
                        "compactionId": other.id,
                    })),
                    run_id: None,
                },
            )
            .await
            .unwrap();
            repository::complete_compaction(&pool, &other.id, &summary.id)
                .await
                .unwrap();
            release_tx.send(()).unwrap();
        };
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut false),
            concurrent
        );

        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
        ));
        assert_eq!(
            h.updates(),
            vec![
                Some((Phase::Started, None, true, false)),
                Some((Phase::Failed, Some(Kind::Superseded), true, false)),
            ]
        );
        assert_eq!(h.pause().await, None);
        let compactions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM assistant_compactions WHERE session_id = ?")
                .bind(&h.session.id)
                .fetch_one(&h.pool)
                .await
                .unwrap();
        assert_eq!(compactions, 1, "only the concurrent compaction exists");
        provider.server.abort();
    }

    #[tokio::test]
    async fn a_stopped_attempt_reports_cancelled_and_never_pauses() {
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let gate: Gate = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let provider = fake(Some(gate)).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let calls = provider.calls.clone();
        let before = h.message_count().await;

        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut false),
            async move {
                while calls.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                stop.cancel();
            }
        );

        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Cancelled)
        ));
        assert_eq!(
            h.updates(),
            vec![
                Some((Phase::Started, None, true, false)),
                Some((Phase::Cancelled, None, true, false)),
            ]
        );
        assert_eq!(h.pause().await, None);
        assert_eq!(h.message_count().await, before);
        provider.server.abort();
    }

    #[tokio::test]
    async fn no_room_for_history_fails_visibly_without_a_call() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let no_room = CompactionBudget::new(0, Some(S), "", &[]);
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                no_room,
                &CancellationToken::new(),
                &mut false,
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::InsufficientRoom))
        ));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            h.updates(),
            vec![Some((
                Phase::Failed,
                Some(Kind::InsufficientRoom),
                true,
                true
            ))]
        );
        provider.server.abort();
    }

    #[tokio::test]
    async fn nothing_eligible_or_not_due_sends_nothing() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &[30]).await;
        let cancel = CancellationToken::new();
        let outcome = h
            .attempt(CompactionTrigger::Manual, due(), &cancel, &mut false)
            .await;
        assert!(matches!(outcome, AttemptOutcome::NothingToCompact));
        let roomy = CompactionBudget::new(96_000, Some(S), "", &[]);
        let outcome = h
            .attempt(CompactionTrigger::Automatic, roomy, &cancel, &mut false)
            .await;
        assert!(matches!(outcome, AttemptOutcome::NotDue));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        assert!(h.updates().is_empty());
        assert_eq!(h.pause().await, None);
        provider.server.abort();
    }
}
