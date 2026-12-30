//! One compaction attempt from trigger to commit, shared by API turns, CLI
//! turns and the manual command: due check, pause, budgets, summary
//! requests under one deadline, coverage check, commit, CLI rotation and
//! the status updates the session shows.

use crate::assistant::{conversation::RunConversation, conversation::COMPACTION_METADATA_SOURCE};
use std::path::Path;
use tokio::time::Instant;

use crate::assistant::compaction::{
    self, AutoCheck, CompactionError, CompactionMeta, CompactionOutcome, Interrupts,
    PreparedCompaction, SummaryJob, VERBATIM_TAIL_MAX_TOKENS,
};
use crate::assistant::compaction_budget::{
    route_capacity, same_connection_version, summary_output_cap, CompactionBudget,
};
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
use tokio_util::sync::CancellationToken;

/// Load a conversation with queued rows marked pending before any compaction cut.
pub async fn load_with_pending(pool: &DbPool, session_id: &str) -> Result<RunConversation, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let conversation = load_with_pending_on(&mut tx, session_id).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(conversation)
}

/// The latest completed compaction a view was read from: `Some(None)` when
/// there was none, `None` when a read failed before it was known.
type KnownBase = Option<Option<String>>;

/// [`load_with_pending`] with no row's token cost counted, for a manual
/// attempt: it counts only the rows it plans with, under its deadline. The
/// base is read first in the same snapshot, so a failure reports whether it
/// was known.
async fn load_manual(pool: &DbPool, session_id: &str) -> Result<RunConversation, KnownBase> {
    let mut tx = pool.begin().await.map_err(|_| None::<Option<String>>)?;
    let base = repository::latest_completed_compaction_on(&mut *tx, session_id)
        .await
        .map_err(|_| None::<Option<String>>)?
        .map(|compaction| compaction.id);
    let conversation = load_uncounted_with_pending_on(&mut tx, session_id)
        .await
        .map_err(|_| Some(base.clone()))?;
    tx.commit().await.map_err(|_| Some(base.clone()))?;
    Ok(conversation)
}

/// [`load_with_pending`] on `conn`; inside a transaction every read sees one
/// snapshot.
pub async fn load_with_pending_on(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<RunConversation, String> {
    let mut conversation = load_uncounted_with_pending_on(conn, session_id).await?;
    conversation.count_tokens();
    Ok(conversation)
}

async fn load_uncounted_with_pending_on(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<RunConversation, String> {
    let mut conversation = RunConversation::load_uncounted_on(&mut *conn, session_id).await?;
    let pending = crate::assistant::signals::list_open_content_on(&mut *conn, session_id).await?;
    conversation.reconcile_pending(pending.into_iter().map(|queued| queued.message).collect());
    Ok(conversation)
}

/// Commit a prepared summary without the attempt's checks, then update the
/// run's provider view.
#[cfg(test)]
pub async fn commit_compaction(
    pool: &DbPool,
    conversation: &mut RunConversation,
    prepared: PreparedCompaction,
) -> Result<CompactionOutcome, String> {
    let consumed = prepared.consumed;
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let outcome = write_compaction_on(&mut tx, prepared, None).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    conversation.apply_compaction(
        &outcome.compaction.id,
        consumed,
        outcome.summary_message.clone(),
    );
    Ok(outcome)
}

/// Write the summary row, then its compaction, already completed. The
/// summary row names the compaction, so the id is chosen first.
async fn write_compaction_on(
    conn: &mut SqliteConnection,
    prepared: PreparedCompaction,
    summary_order_key: Option<i64>,
) -> Result<CompactionOutcome, String> {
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
        consumed: _,
    } = prepared;
    let compaction_id = uuid::Uuid::new_v4().to_string();
    let summary_message = repository::insert_message_on(
        &mut *conn,
        CreateMessageParams {
            session_id: session_id.clone(),
            role: MessageRole::System,
            content: vec![ContentPart::Text { text: summary_text }],
            provider_metadata: Some(serde_json::json!({
                "source": COMPACTION_METADATA_SOURCE,
                "compactionId": compaction_id,
                "trigger": trigger,
                "strategy": strategy,
                "sourceFromMessageId": source_from_message_id,
                "sourceToMessageId": source_to_message_id,
                "createdAt": chrono::Utc::now().timestamp_millis(),
            })),
            run_id: created_run_id.clone(),
        },
        repository::now_ms(),
        summary_order_key,
    )
    .await?;
    let compaction = repository::insert_completed_compaction_on(
        &mut *conn,
        compaction_id,
        CreateCompactionParams {
            session_id: session_id.clone(),
            trigger,
            strategy,
            source_from_message_id: Some(source_from_message_id),
            source_to_message_id: Some(source_to_message_id),
            created_run_id,
            protocol_id,
            model_id,
            input_message_count,
        },
        &summary_message.id,
    )
    .await?;
    repository::touch_session_on(&mut *conn, &session_id).await?;
    Ok(CompactionOutcome {
        compaction,
        summary_message,
    })
}

/// How one attempt ended.
#[derive(Debug)]
pub(crate) enum AttemptOutcome {
    Committed(Box<CompactionOutcome>),
    /// Automatic compaction is not due.
    NotDue,
    /// An unexpired pause suppressed an automatic attempt.
    Paused,
    /// No raw history is eligible; no event was sent.
    NothingToCompact,
    Failed(CompactionError),
}

/// What earlier attempts in one run learned.
#[derive(Debug, Default)]
pub(crate) struct RunAttempts {
    /// The `skipped` update was sent; it is sent once per run.
    skip_announced: bool,
    /// An attempt was superseded. The run keeps its conversation and route
    /// to the end, so they stay stale: later automatic attempts report
    /// `NotDue` instead of paying for summaries that cannot be stored.
    superseded: bool,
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
    /// The connection as configured now, `None` once removed. A summary is
    /// stored only while it is the same version as `connection`.
    pub current_connection: CurrentConnection<'a>,
    /// When the attempt ends, from [`compaction::attempt_deadline`] taken
    /// before any work the attempt waits on, such as loading its history.
    /// It is never renewed.
    pub deadline: Instant,
}

pub(crate) type CurrentConnection<'a> = &'a (dyn Fn() -> Option<ProviderConnection> + Send + Sync);

/// The manual command's attempt. No run owns an idle session's
/// conversation, so it is loaded here, under the route's deadline, then
/// compacted through [`run_compaction`]. A failed read is the attempt's
/// sanitized `internal` failure: once the base was read, the pause is
/// guarded by that base as after any other failure; before, there is none.
pub(crate) async fn run_manual_compaction(
    route: &AttemptRoute<'_>,
    session: &mut AssistantSession,
    budget: CompactionBudget,
    retry: &RetryHooks<'_>,
    run: &mut RunAttempts,
) -> AttemptOutcome {
    match load_manual(route.pool, &session.id).await {
        Ok(mut conversation) => {
            let trigger = CompactionTrigger::Manual;
            run_compaction(
                route,
                session,
                trigger,
                budget,
                &mut conversation,
                retry,
                run,
            )
            .await
        }
        Err(base) => {
            manual_load_failed(route, session, retry, base.as_ref().map(Option::as_deref)).await
        }
    }
}

/// Report a manual attempt whose history could not be read, after a read
/// of `base` (see [`KnownBase`]).
async fn manual_load_failed(
    route: &AttemptRoute<'_>,
    session: &AssistantSession,
    retry: &RetryHooks<'_>,
    base: Option<Option<&str>>,
) -> AttemptOutcome {
    let attempt = Attempt {
        id: uuid::Uuid::new_v4().to_string(),
        route,
        trigger: CompactionTrigger::Manual,
        cancel: retry.cancel,
    };
    let error = CompactionFailureKind::Internal.into();
    attempt.fail_on(session, base, error).await
}

/// Run one compaction attempt of `trigger` against `conversation`.
///
/// Automatic attempts run only when the route is not paused, no earlier
/// attempt of the run was superseded, and
/// [`compaction::auto_compaction_check`] finds them due. Manual and
/// recovery attempts ignore pauses. Every attempt checks that its view of
/// the session is current (see [`current_session_on`]) immediately before
/// each summary is dispatched, retries included, and again in the
/// transaction that stores it or pauses the route; a stale view ends the
/// attempt as `superseded`. Every other failure pauses the route unless
/// Stop came first. Nothing is written unless every summary request
/// completed before the route's deadline; the commit, with the rotation of
/// any native CLI session and the clearing of the session's pauses, is one
/// transaction.
pub(crate) async fn run_compaction(
    route: &AttemptRoute<'_>,
    session: &mut AssistantSession,
    trigger: CompactionTrigger,
    budget: CompactionBudget,
    conversation: &mut RunConversation,
    retry: &RetryHooks<'_>,
    run: &mut RunAttempts,
) -> AttemptOutcome {
    let attempt = Attempt {
        id: uuid::Uuid::new_v4().to_string(),
        route,
        trigger: trigger.clone(),
        cancel: retry.cancel,
    };
    let interrupts = Interrupts {
        cancel: retry.cancel.clone(),
        deadline: route.deadline,
    };
    if trigger == CompactionTrigger::Automatic {
        if run.superseded {
            return AttemptOutcome::NotDue;
        }
        let gate = automatic_gate(&attempt, session, &budget, conversation, &interrupts, run);
        if let Some(outcome) = gate.await {
            return outcome;
        }
    }
    let verbatim_tail = match trigger {
        CompactionTrigger::Automatic => budget.verbatim_tail(),
        CompactionTrigger::Manual => VERBATIM_TAIL_MAX_TOKENS,
        CompactionTrigger::ErrorRecovery => 0,
    };
    let allowance = budget.standalone_allowance;
    let job = match SummaryJob::new(
        conversation,
        verbatim_tail,
        allowance,
        budget.message_budget,
        &interrupts,
    ) {
        Ok(Some(job)) => job,
        Ok(None) => return AttemptOutcome::NothingToCompact,
        Err(error) => return attempt.fail(session, conversation, error).await,
    };
    let stored = async {
        // A stale view is found before the first paid request, not only in
        // the commit.
        check_current(route, session, conversation).await?;
        attempt.emit(session, CompactionPhase::Started, None, true, None);
        let prepared = summarize(
            route,
            session,
            &*conversation,
            trigger,
            job,
            &interrupts,
            retry,
        )
        .await?;
        let deadline = interrupts.deadline;
        commit(route, session, conversation, prepared, retry, deadline).await
    };
    let stored = stored.await;
    let outcome = match stored {
        Ok(outcome) => outcome,
        Err(error) => {
            let outcome = attempt.fail(session, conversation, error).await;
            run.superseded |= matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(CompactionFailureKind::Superseded))
            );
            return outcome;
        }
    };
    (route.emit)(
        session,
        AssistantUiEvent::SessionCompacted {
            compaction: outcome.compaction.clone(),
            summary_message: Box::new(outcome.summary_message.clone()),
        },
    );
    attempt.emit(session, CompactionPhase::Completed, None, false, None);
    AttemptOutcome::Committed(Box::new(outcome))
}

/// `superseded` unless [`current_session_on`] finds the attempt's view
/// current. One read transaction, so every check sees the same snapshot.
async fn check_current(
    route: &AttemptRoute<'_>,
    session: &AssistantSession,
    conversation: &RunConversation,
) -> Result<(), CompactionError> {
    let mut tx = route.pool.begin().await.map_err(internal)?;
    let current = current_session_on(&mut tx, route, session, conversation.base_compaction_id())
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    match current {
        Some(_) => Ok(()),
        None => Err(CompactionFailureKind::Superseded.into()),
    }
}

/// Send `job`'s summary requests on the route until Stop or the deadline in
/// `interrupts`. Each request, retries included, is dispatched only if
/// [`check_current`] first finds the attempt's view current, so a stale
/// attempt pays for nothing more.
async fn summarize(
    route: &AttemptRoute<'_>,
    session: &AssistantSession,
    conversation: &RunConversation,
    trigger: CompactionTrigger,
    job: SummaryJob,
    interrupts: &Interrupts,
    retry: &RetryHooks<'_>,
) -> Result<PreparedCompaction, CompactionError> {
    let output_cap = summary_output_cap(route_capacity(route.connection));
    let still_current = || check_current(route, session, conversation);
    let purpose = if matches!(trigger, CompactionTrigger::Manual) {
        "manual"
    } else {
        "auto"
    };
    let usage = super::usage::context(
        route.pool,
        &session.id,
        route.run_id,
        purpose,
        route.connection,
    )
    .await;
    let work = job.prepare(
        CompactionMeta {
            session_id: &session.id,
            protocol_id: &route.connection.protocol_id,
            model_id: &route.connection.model_id,
            trigger,
            run_id: route.run_id,
        },
        interrupts,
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
                &still_current,
            )
        },
    );
    usage.run(work).await
}

/// Whether an automatic attempt stops before preparing: `Some` with the
/// outcome when the route is paused (announcing `skipped` once per run),
/// not due, has no room, or was stopped or timed out while sizing.
async fn automatic_gate(
    attempt: &Attempt<'_>,
    session: &AssistantSession,
    budget: &CompactionBudget,
    conversation: &mut RunConversation,
    interrupts: &Interrupts,
    run: &mut RunAttempts,
) -> Option<AttemptOutcome> {
    // The pause is read before any history is rendered: a paused route
    // costs one indexed read per request, not a render.
    if let Some(paused_until) = active_pause(attempt.route, session).await {
        if !compaction::estimate_due(conversation, budget) {
            return Some(AttemptOutcome::NotDue);
        }
        if !run.skip_announced {
            run.skip_announced = true;
            attempt.emit(
                session,
                CompactionPhase::Skipped,
                None,
                true,
                Some(paused_until),
            );
        }
        return Some(AttemptOutcome::Paused);
    }
    let error = match compaction::auto_compaction_check(conversation, budget, interrupts) {
        Ok(AutoCheck::NotDue) => return Some(AttemptOutcome::NotDue),
        Ok(AutoCheck::Due) => return None,
        Ok(AutoCheck::NoRoom) => CompactionFailureKind::InsufficientRoom.into(),
        Err(error) => error,
    };
    Some(attempt.fail(session, conversation, error).await)
}

/// The route's unexpired pause. An unreadable pause must not block
/// compaction, so it reads as none.
async fn active_pause(route: &AttemptRoute<'_>, session: &AssistantSession) -> Option<i64> {
    compaction_pause::active_pause(
        route.pool,
        &session.id,
        route.connection,
        repository::now_ms(),
    )
    .await
    .inspect_err(|_| {
        tracing::warn!(
            session_id = %session.id,
            "Could not read the compaction pause; attempting compaction"
        );
    })
    .ok()
    .flatten()
}

/// The session as stored, if the attempt's view of it is still current: the
/// latest completed compaction is still `base`, the one its view was read
/// from, the attempt's run is still active and the only active one (no run
/// at all for a manual attempt), the CLI session is the one `session` holds, and
/// the route is the same version and still selected. `None` means
/// superseded. The route lives in the app config, not the database, so an
/// edit landing after this check is not seen.
async fn current_session_on(
    conn: &mut SqliteConnection,
    route: &AttemptRoute<'_>,
    session: &AssistantSession,
    base: Option<&str>,
) -> Result<Option<AssistantSession>, String> {
    let latest = repository::latest_completed_compaction_on(&mut *conn, &session.id).await?;
    if latest.as_ref().map(|compaction| compaction.id.as_str()) != base {
        return Ok(None);
    }
    if !repository::owns_session_on(&mut *conn, &session.id, route.run_id).await? {
        return Ok(None);
    }
    let Some(stored) = repository::get_session_on(&mut *conn, &session.id).await? else {
        return Ok(None);
    };
    let same_cli_session = stored.context.cli_session_id == session.context.cli_session_id
        && stored.context.cli_session_provider == session.context.cli_session_provider;
    let same_route = (route.current_connection)()
        .is_some_and(|current| same_connection_version(&current, route.connection));
    Ok((same_cli_session && same_route).then_some(stored))
}

/// Store `prepared` in one IMMEDIATE transaction: the summary, its
/// compaction, the rotation of any native CLI session the session holds
/// and the clearing of the session's pauses, so a stored summary never
/// leaves a CLI on its uncompacted thread or the route paused. The write
/// lock is held from [`current_session_on`] to the commit, so neither two
/// attempts nor a run ending can slip between them; Stop and the deadline
/// are checked after the writes, just before the commit.
///
/// The rotation rewrites the session row as read inside the transaction,
/// never the attempt's older copy.
async fn commit(
    route: &AttemptRoute<'_>,
    session: &mut AssistantSession,
    conversation: &mut RunConversation,
    prepared: PreparedCompaction,
    retry: &RetryHooks<'_>,
    deadline: Instant,
) -> Result<CompactionOutcome, CompactionError> {
    let consumed = prepared.consumed;
    let mut tx = route
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(internal)?;
    let base = conversation.base_compaction_id();
    let Some(stored) = current_session_on(&mut tx, route, session, base)
        .await
        .map_err(internal)?
    else {
        return Err(CompactionFailureKind::Superseded.into());
    };
    let outcome = write_compaction_on(&mut tx, prepared, route.summary_order_key)
        .await
        .map_err(internal)?;
    let rotated = rotated_cli_session(&stored);
    if let Some(rotated) = &rotated {
        repository::update_session_on(&mut *tx, rotated)
            .await
            .map_err(internal)?;
    }
    compaction_pause::clear_session_pauses(&mut *tx, &session.id)
        .await
        .map_err(internal)?;
    if retry.cancel.is_cancelled() {
        return Err(CompactionError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(CompactionFailureKind::TimedOut.into());
    }
    tx.commit().await.map_err(internal)?;
    if let Some(rotated) = rotated {
        *session = rotated;
    }
    conversation.apply_compaction(
        &outcome.compaction.id,
        consumed,
        outcome.summary_message.clone(),
    );
    Ok(outcome)
}

/// A database failure while storing: fixed category only, the error text
/// is neither logged nor shown.
fn internal<E>(_: E) -> CompactionError {
    CompactionFailureKind::Internal.into()
}

/// A session holding a native CLI session id and its owner, with both
/// dropped. Whichever protocol summarized, the native thread lacks the
/// summary, and after an API compaction also the API turns since it was
/// used: the next CLI turn starts fresh from the summary and the tail.
fn rotated_cli_session(session: &AssistantSession) -> Option<AssistantSession> {
    let holds_id =
        session.context.cli_session_id.is_some() || session.context.cli_session_provider.is_some();
    if !holds_id {
        return None;
    }
    let mut rotated = session.clone();
    rotated.context.cli_session_id = None;
    rotated.context.cli_session_provider = None;
    rotated.updated_at = repository::now_ms();
    Some(rotated)
}

struct Attempt<'a> {
    id: String,
    route: &'a AttemptRoute<'a>,
    trigger: CompactionTrigger,
    cancel: &'a CancellationToken,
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

    /// Report a failed or cancelled attempt on `conversation`. History is
    /// unchanged: the commit is one transaction.
    async fn fail(
        &self,
        session: &AssistantSession,
        conversation: &RunConversation,
        error: CompactionError,
    ) -> AttemptOutcome {
        let base = Some(conversation.base_compaction_id());
        self.fail_on(session, base, error).await
    }

    /// Report a failed or cancelled attempt whose view was read from `base`
    /// (see [`KnownBase`]). A failure other than `superseded` pauses the
    /// route through [`Self::pause_route`], which may find it superseded or
    /// stopped instead; with the base unknown nothing is paused.
    async fn fail_on(
        &self,
        session: &AssistantSession,
        base: Option<Option<&str>>,
        error: CompactionError,
    ) -> AttemptOutcome {
        let (error, paused_until) = match (error, base) {
            (CompactionError::Failed(kind), Some(base))
                if kind != CompactionFailureKind::Superseded =>
            {
                match self.pause_route(session, base).await {
                    Ok(Ok(paused_until)) => (error, Some(paused_until)),
                    Ok(Err(stop)) => (stop, None),
                    Err(_) => {
                        tracing::warn!(session_id = %session.id, "Could not pause compaction");
                        (error, None)
                    }
                }
            }
            (error, _) => (error, None),
        };
        match error {
            CompactionError::Cancelled => {
                self.emit(session, CompactionPhase::Cancelled, None, true, None);
            }
            CompactionError::Failed(kind) => {
                tracing::warn!(
                    session_id = %session.id,
                    run_id = ?self.route.run_id,
                    trigger = ?self.trigger,
                    failure = ?kind,
                    "Compaction failed"
                );
                self.emit(
                    session,
                    CompactionPhase::Failed,
                    Some(kind),
                    true,
                    paused_until,
                );
            }
        }
        AttemptOutcome::Failed(error)
    }

    /// Pause the route after a failure, returning the pause's expiry, in
    /// one IMMEDIATE transaction that first confirms the failure still
    /// applies: a view no longer current (another attempt committed and
    /// cleared the pauses, the run ended, the route changed) is `superseded`
    /// and Stop is `cancelled`, both without a pause. The write lock keeps
    /// the stored checks true until the commit; Stop is checked just
    /// before it.
    async fn pause_route(
        &self,
        session: &AssistantSession,
        base: Option<&str>,
    ) -> Result<Result<i64, CompactionError>, String> {
        let mut tx = self
            .route
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        if current_session_on(&mut tx, self.route, session, base)
            .await?
            .is_none()
        {
            return Ok(Err(CompactionFailureKind::Superseded.into()));
        }
        let paused_until = compaction_pause::start_pause_on(
            &mut tx,
            &session.id,
            self.route.connection,
            repository::now_ms(),
        )
        .await?;
        if self.cancel.is_cancelled() {
            return Ok(Err(CompactionError::Cancelled));
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Ok(paused_until))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::compaction_budget::{
        FALLBACK_STANDALONE_ALLOWANCE, FALLBACK_TURN_ALLOWANCE,
    };
    use crate::assistant::types::{AssistantMessage, AuthMode, CompactionStrategy};
    use axum::{http::StatusCode, routing::post, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::Semaphore;
    use tokio_util::sync::CancellationToken;

    const SENTINEL: &str = "SECRET-SENTINEL-7f3a";
    const S: usize = FALLBACK_STANDALONE_ALLOWANCE;
    const COMPLETE: &str =
        r#"data: {"choices":[{"delta":{"content":"complete summary"},"finish_reason":"stop"}]}"#;

    /// `(phase, failure, history_unchanged, paused)` of one update.
    type Update = (CompactionPhase, Option<CompactionFailureKind>, bool, bool);

    /// How the fake endpoint answers a summary request.
    #[derive(Clone, Copy, Debug)]
    enum Answer {
        Complete,
        /// A non-transient error whose text carries a secret.
        Reject,
        /// An unreadable frame carrying a secret, then a complete summary.
        Malformed,
        /// Rejects bodies over this many bytes as a context-length error,
        /// like a model smaller than the fallback assumes.
        RejectAbove(usize),
        /// A transient 503, which the request retries after a delay.
        Unavailable,
    }

    /// A local OpenAI-compatible endpoint recording each request body. With
    /// a gate, every request waits for one permit.
    struct Fake {
        calls: Arc<AtomicUsize>,
        answer: Arc<Mutex<Answer>>,
        bodies: Arc<Mutex<Vec<String>>>,
        base_url: String,
        server: tokio::task::JoinHandle<()>,
    }

    impl Fake {
        fn answer(&self, answer: Answer) {
            *self.answer.lock().unwrap() = answer;
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        async fn wait_for_calls(&self, n: usize) {
            while self.calls() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn fake(gate: Option<Arc<Semaphore>>) -> Fake {
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = Arc::new(Mutex::new(Answer::Reject));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let (seen, chosen, recorded) = (calls.clone(), answer.clone(), bodies.clone());
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |body: String| {
                let (seen, chosen, recorded, gate) =
                    (seen.clone(), chosen.clone(), recorded.clone(), gate.clone());
                async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                    let size = body.len();
                    recorded.lock().unwrap().push(body);
                    if let Some(gate) = gate {
                        gate.acquire().await.unwrap().forget();
                    }
                    let answer = *chosen.lock().unwrap();
                    match answer {
                        Answer::Complete => (StatusCode::OK, COMPLETE.to_string()),
                        Answer::RejectAbove(limit) if size <= limit => {
                            (StatusCode::OK, COMPLETE.to_string())
                        }
                        Answer::Reject => (
                            StatusCode::BAD_REQUEST,
                            format!(r#"{{"error":{{"message":"rejected {SENTINEL}"}}}}"#),
                        ),
                        Answer::RejectAbove(_) => (
                            StatusCode::BAD_REQUEST,
                            format!(
                                r#"{{"error":{{"code":"context_length_exceeded","message":"This model's maximum context length is 8192 tokens {SENTINEL}"}}}}"#
                            ),
                        ),
                        Answer::Malformed => (
                            StatusCode::OK,
                            format!("data: {{broken {SENTINEL}\n\n{COMPLETE}"),
                        ),
                        Answer::Unavailable => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            format!(r#"{{"error":{{"message":"overloaded {SENTINEL}"}}}}"#),
                        ),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Fake {
            calls,
            answer,
            bodies,
            base_url,
            server,
        }
    }

    /// What [`Harness::drive`] runs on its route.
    enum Step<'c> {
        Run(&'c mut RunConversation),
        /// Load as the manual command does, then run.
        Manual,
        LoadFailed(Option<Option<&'c str>>),
    }

    struct Harness {
        dir: tempfile::TempDir,
        pool: DbPool,
        session: AssistantSession,
        connection: ProviderConnection,
        /// What the route hook reports as configured now.
        current: Arc<Mutex<Option<ProviderConnection>>>,
        events: Arc<Mutex<Vec<AssistantUiEvent>>>,
        /// The run the attempts belong to; `None` for a manual attempt.
        run_id: Option<String>,
        /// The attempts' deadline, as a caller that started the clock
        /// earlier sets it; `None` starts it with each attempt.
        deadline: Option<Instant>,
    }

    /// One row per entry of `rows`, `row-<i>` followed by that many tokens,
    /// alternating user and assistant.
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
        let connection = ProviderConnection {
            id: "conn".into(),
            name: "conn".into(),
            protocol_id: "openai".into(),
            provider_id: "ollama".into(),
            auth_mode: AuthMode::DeveloperApiKey,
            base_url: Some(base_url.to_string()),
            secret_ref: "fixture".into(),
            model_id: "model".into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: vec![],
        };
        Harness {
            dir,
            pool,
            session,
            current: Arc::new(Mutex::new(Some(connection.clone()))),
            connection,
            events: Arc::default(),
            run_id: None,
            deadline: None,
        }
    }

    /// Two old rows of 15,000 tokens and a short newest one: manual
    /// compaction (20,000-token tail) covers the first, automatic with
    /// `due()` (4,250-token tail) covers both.
    const ROWS: [usize; 3] = [15_000, 15_000, 30];

    /// B = 17,000 tokens, trigger 13,600: due for `ROWS` (about 30,050
    /// tokens) and again for what a manual compaction of them leaves, the
    /// summary and the two newest rows (about 15,150). That view fits B, so
    /// a committed summary needs no shortening request.
    fn due() -> CompactionBudget {
        CompactionBudget::new(17_000, Some(S), "", &[])
    }

    /// The unknown route: A = 200,000, S = 183,616.
    fn fallback() -> CompactionBudget {
        CompactionBudget::new(FALLBACK_TURN_ALLOWANCE, Some(S), "", &[])
    }

    impl Harness {
        /// Load the conversation as the trigger's caller does, then run one
        /// attempt: a run counts every row, the manual command none.
        async fn attempt(
            &mut self,
            trigger: CompactionTrigger,
            budget: CompactionBudget,
            cancel: &CancellationToken,
            run_attempts: &mut RunAttempts,
        ) -> AttemptOutcome {
            let mut session = self.session.clone();
            let outcome = if trigger == CompactionTrigger::Manual {
                let step = Step::Manual;
                self.drive(&mut session, step, trigger, budget, cancel, run_attempts)
                    .await
            } else {
                let mut conversation = load_with_pending(&self.pool, &self.session.id)
                    .await
                    .unwrap();
                let step = Step::Run(&mut conversation);
                self.drive(&mut session, step, trigger, budget, cancel, run_attempts)
                    .await
            };
            self.session = session;
            outcome
        }

        async fn run(
            &self,
            session: &mut AssistantSession,
            conversation: &mut RunConversation,
            trigger: CompactionTrigger,
            budget: CompactionBudget,
            cancel: &CancellationToken,
            run_attempts: &mut RunAttempts,
        ) -> AttemptOutcome {
            let step = Step::Run(conversation);
            self.drive(session, step, trigger, budget, cancel, run_attempts)
                .await
        }

        /// Report a manual load failure after a read of `base`.
        async fn load_failed(&self, base: Option<Option<&str>>) -> AttemptOutcome {
            let budget = fallback();
            let (cancel, mut run_attempts) = (CancellationToken::new(), RunAttempts::default());
            let mut session = self.session.clone();
            let step = Step::LoadFailed(base);
            let trigger = CompactionTrigger::Manual;
            self.drive(
                &mut session,
                step,
                trigger,
                budget,
                &cancel,
                &mut run_attempts,
            )
            .await
        }

        async fn drive(
            &self,
            session: &mut AssistantSession,
            step: Step<'_>,
            trigger: CompactionTrigger,
            budget: CompactionBudget,
            cancel: &CancellationToken,
            run_attempts: &mut RunAttempts,
        ) -> AttemptOutcome {
            let events = self.events.clone();
            let emit = move |_: &AssistantSession, event: AssistantUiEvent| {
                events.lock().unwrap().push(event);
            };
            let current = self.current.clone();
            let current_connection = move || current.lock().unwrap().clone();
            let route = AttemptRoute {
                pool: &self.pool,
                connection: &self.connection,
                summary_working_dir: None,
                run_id: self.run_id.as_deref(),
                summary_order_key: None,
                emit: &emit,
                current_connection: &current_connection,
                deadline: self.deadline.unwrap_or_else(compaction::attempt_deadline),
            };
            let retry = RetryHooks::silent(cancel);
            match step {
                Step::Run(conversation) => {
                    run_compaction(
                        &route,
                        session,
                        trigger,
                        budget,
                        conversation,
                        &retry,
                        run_attempts,
                    )
                    .await
                }
                Step::Manual => {
                    run_manual_compaction(&route, session, budget, &retry, run_attempts).await
                }
                Step::LoadFailed(base) => manual_load_failed(&route, session, &retry, base).await,
            }
        }

        #[cfg(unix)]
        fn set_connection(&mut self, connection: ProviderConnection) {
            *self.current.lock().unwrap() = Some(connection.clone());
            self.connection = connection;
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

        async fn compaction_count(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM assistant_compactions WHERE session_id = ?")
                .bind(&self.session.id)
                .fetch_one(&self.pool)
                .await
                .unwrap()
        }

        /// The provider view a later run reconstructs, by id.
        async fn reloaded_view(&self) -> Vec<String> {
            view_ids(
                &load_with_pending(&self.pool, &self.session.id)
                    .await
                    .unwrap(),
            )
        }

        async fn stored_session(&self) -> AssistantSession {
            repository::get_session(&self.pool, &self.session.id)
                .await
                .unwrap()
                .unwrap()
        }

        /// History unchanged: every row still there, no compaction, and the
        /// reconstructed view is still the raw history.
        async fn assert_history_untouched(&self, rows: usize) {
            assert_eq!(self.message_count().await, rows);
            assert_eq!(self.compaction_count().await, 0);
            assert_eq!(self.reloaded_view().await.len(), rows);
        }

        fn assert_no_secret_in_events(&self) {
            for event in self.events.lock().unwrap().iter() {
                let json = serde_json::to_string(event).unwrap();
                assert!(!json.contains(SENTINEL), "{json}");
            }
        }
    }

    fn view_ids(conversation: &RunConversation) -> Vec<String> {
        conversation
            .messages()
            .iter()
            .map(|message| message.id.clone())
            .collect()
    }

    /// Store another compaction of the first row, as a concurrent attempt
    /// would.
    async fn commit_other(pool: &DbPool, session_id: &str) {
        let rows: Vec<AssistantMessage> =
            repository::list_messages(pool, session_id).await.unwrap();
        let other = repository::create_compaction(
            pool,
            CreateCompactionParams {
                session_id: session_id.to_string(),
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
            pool,
            CreateMessageParams {
                session_id: session_id.to_string(),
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
        repository::complete_compaction(pool, &other.id, &summary.id)
            .await
            .unwrap();
    }

    /// `row-<i>` numbers in the order the requests carried them.
    fn rows_sent(bodies: &[String]) -> Vec<usize> {
        bodies
            .iter()
            .flat_map(|body| body.split("row-").skip(1))
            .map(|rest| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().unwrap()
            })
            .collect()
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

        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::ProviderError))
        ));
        assert_eq!(provider.calls(), 1);
        let paused_until = h.pause().await.expect("the route is paused");
        let now = repository::now_ms();
        assert!(paused_until > now + compaction_pause::PAUSE_DURATION_MS - 60_000);
        h.assert_history_untouched(ROWS.len()).await;

        // The next run: skipped once, without a provider call.
        let mut announced = RunAttempts::default();
        for _ in 0..2 {
            let outcome = h
                .attempt(CompactionTrigger::Automatic, due(), &cancel, &mut announced)
                .await;
            assert!(matches!(outcome, AttemptOutcome::Paused));
        }
        assert_eq!(provider.calls(), 1);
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
    }

    #[tokio::test]
    async fn the_pause_survives_a_restart() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        h.attempt(
            CompactionTrigger::Automatic,
            due(),
            &cancel,
            &mut RunAttempts::default(),
        )
        .await;
        h.pool.close().await;
        h.pool = crate::db::test_support::restart(h.dir.path()).await;
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(outcome, AttemptOutcome::Paused));
        assert_eq!(provider.calls(), 1);
    }

    /// A paused route reads the pause before rendering anything: history
    /// that only the rendered guard would find due is not rendered, and no
    /// `skipped` is sent for it.
    #[tokio::test]
    async fn a_paused_route_renders_nothing_and_skips_only_when_due() {
        let provider = fake(None).await;
        let h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        compaction_pause::start_pause_on(
            &mut h.pool.acquire().await.unwrap(),
            &h.session.id,
            &h.connection,
            repository::now_ms(),
        )
        .await
        .unwrap();
        // The estimate is far below this turn trigger; the eligible first
        // row renders above 90% of S = 10,000.
        let guard_only = CompactionBudget::new(1_000_000, Some(10_000), "", &[]);
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut session = h.session.clone();
        let mut announced = RunAttempts::default();
        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Automatic,
                guard_only,
                &cancel,
                &mut announced,
            )
            .await;
        assert!(matches!(outcome, AttemptOutcome::NotDue), "{outcome:?}");
        assert_eq!(conversation.rendered_cache_len_for_test(), 0);
        assert!(h.updates().is_empty());

        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Automatic,
                due(),
                &cancel,
                &mut announced,
            )
            .await;
        assert!(matches!(outcome, AttemptOutcome::Paused));
        assert_eq!(conversation.rendered_cache_len_for_test(), 0);
        assert_eq!(h.updates(), vec![Some((Phase::Skipped, None, true, true))]);
        assert_eq!(provider.calls(), 0);
    }

    /// A manual attempt whose deadline passed while its history loaded
    /// counts no row, sends and stores nothing and pauses the route as
    /// timed out, even with a tail larger than the verbatim tail and a
    /// queued row. With nothing to compact it is still a silent no-op.
    #[tokio::test]
    async fn a_manual_deadline_spent_loading_sends_nothing() {
        let counted = || crate::assistant::token_estimate::MESSAGES_COUNTED.with(|n| n.get());
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let cancel = CancellationToken::new();
        let rows = [[15_000, 15_000].as_slice(), &[500; 60]].concat();
        let mut h = harness(&provider.base_url, &rows).await;
        repository::create_user_message_with_content(
            &h.pool,
            h.session.id.clone(),
            vec![ContentPart::Text {
                text: "queued".into(),
            }],
            Some("conn"),
        )
        .await
        .unwrap();
        let before = counted();
        load_with_pending(&h.pool, &h.session.id).await.unwrap();
        assert_eq!(counted() - before, rows.len() + 1, "a run counts every row");

        h.deadline = Some(Instant::now());
        let before = counted();
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                fallback(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert_eq!(counted(), before, "no row is counted after expiry");
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::TimedOut))
            ),
            "{outcome:?}"
        );
        assert_eq!(provider.calls(), 0);
        assert_eq!(h.compaction_count().await, 0);
        assert_eq!(h.message_count().await, rows.len() + 1);
        let timed_out = Some((Phase::Failed, Some(Kind::TimedOut), true, true));
        assert_eq!(h.updates(), vec![timed_out]);
        assert!(h.pause().await.is_some());

        let mut idle = harness(&provider.base_url, &[30]).await;
        idle.deadline = Some(Instant::now());
        let before = counted();
        let outcome = idle
            .attempt(
                CompactionTrigger::Manual,
                fallback(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::NothingToCompact),
            "{outcome:?}"
        );
        assert_eq!(counted(), before);
        assert!(idle.updates().is_empty());
    }

    /// A manual attempt whose history cannot be read fails as `internal`
    /// with a typed update and sends nothing. Once the base was read (here
    /// none), the route is paused guarded by that base; before, it is not.
    /// A success committed since that read supersedes the pause.
    #[tokio::test]
    async fn a_manual_read_failure_is_reported_and_pauses_only_against_its_base() {
        let provider = fake(None).await;
        let internal = |paused| Some((Phase::Failed, Some(Kind::Internal), true, paused));
        async fn manual(h: &mut Harness) -> AttemptOutcome {
            let cancel = CancellationToken::new();
            h.attempt(
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await
        }

        // An undecodable row fails the history read after the base read.
        let mut after_base = harness(&provider.base_url, &ROWS).await;
        sqlx::query(
            "INSERT INTO assistant_messages (session_id, id, role, created_at, order_key, content_json) \
             VALUES (?, 'undecodable', 'assistant', 0, 999, '[{\"type\":\"unknown\"}]')",
        )
        .bind(&after_base.session.id)
        .execute(&after_base.pool)
        .await
        .unwrap();
        let outcome = manual(&mut after_base).await;
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Internal))
            ),
            "{outcome:?}"
        );
        assert_eq!(after_base.updates(), vec![internal(true)]);
        assert!(after_base.pause().await.is_some());

        // A missing table fails the base read itself.
        let mut before_base = harness(&provider.base_url, &ROWS).await;
        sqlx::query("ALTER TABLE assistant_compactions RENAME TO hidden_compactions")
            .execute(&before_base.pool)
            .await
            .unwrap();
        let outcome = manual(&mut before_base).await;
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Internal))
            ),
            "{outcome:?}"
        );
        assert_eq!(before_base.updates(), vec![internal(false)]);
        assert_eq!(before_base.pause().await, None);
        assert_eq!(provider.calls(), 0);

        // A failure after reading the empty base, reported once a success
        // has committed, must not pause; against the new base it does.
        let mut h = harness(&provider.base_url, &ROWS).await;
        provider.answer(Answer::Complete);
        let outcome = manual(&mut h).await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        h.events.lock().unwrap().clear();
        let outcome = h.load_failed(Some(None)).await;
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
            ),
            "{outcome:?}"
        );
        assert_eq!(
            h.updates(),
            vec![Some((Phase::Failed, Some(Kind::Superseded), true, false))]
        );
        assert_eq!(h.pause().await, None);
        let latest: String =
            sqlx::query_scalar("SELECT id FROM assistant_compactions WHERE session_id = ?")
                .bind(&h.session.id)
                .fetch_one(&h.pool)
                .await
                .unwrap();
        h.load_failed(Some(Some(&latest))).await;
        assert!(h.pause().await.is_some());
    }

    #[tokio::test]
    async fn manual_attempts_bypass_the_pause_and_a_success_clears_it() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        h.attempt(
            CompactionTrigger::Automatic,
            due(),
            &cancel,
            &mut RunAttempts::default(),
        )
        .await;
        assert!(h.pause().await.is_some());

        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        let AttemptOutcome::Failed(error) = outcome else {
            panic!("expected a failure, got {outcome:?}");
        };
        assert_eq!(provider.calls(), 2, "manual ignores the pause");
        assert_eq!(error.message(), Kind::ProviderError.message());
        assert!(!error.message().contains(SENTINEL));

        provider.answer(Answer::Complete);
        h.events.lock().unwrap().clear();
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut session = h.session.clone();
        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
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
        // A later run reconstructs exactly the view this run continues with.
        assert_eq!(h.reloaded_view().await, view_ids(&conversation));
        assert_eq!(
            view_ids(&conversation),
            vec![
                outcome.summary_message.id.clone(),
                rows[1].id.clone(),
                rows[2].id.clone()
            ]
        );
        h.assert_no_secret_in_events();
    }

    #[tokio::test]
    async fn a_compaction_committed_meanwhile_supersedes_the_result_without_a_pause() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate.clone())).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let (pool, session_id) = (h.pool.clone(), h.session.id.clone());
        let cancel = CancellationToken::new();
        let mut announced = RunAttempts::default();

        let concurrent = async {
            provider.wait_for_calls(1).await;
            commit_other(&pool, &session_id).await;
            gate.add_permits(1);
        };
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut announced),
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
        assert_eq!(h.compaction_count().await, 1, "only the concurrent one");
    }

    /// Coverage is checked against the history the attempt summarized, not
    /// against whatever is latest when the attempt starts.
    #[tokio::test]
    async fn history_loaded_before_another_compaction_is_superseded() {
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let h = harness(&provider.base_url, &ROWS).await;
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        commit_other(&h.pool, &h.session.id).await;
        let before = h.message_count().await;

        let mut session = h.session.clone();
        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
        ));
        assert_eq!(provider.calls(), 0, "a stale view is found before paying");
        assert_eq!(h.compaction_count().await, 1);
        assert_eq!(h.message_count().await, before);
    }

    /// Runs through `wait_for_calls(1)`, then `change`, then releases the
    /// summary: `change` happens while the attempt summarizes.
    async fn during_summary<F: std::future::Future<Output = ()>>(
        provider: &Fake,
        gate: &Semaphore,
        change: F,
    ) {
        provider.wait_for_calls(1).await;
        change.await;
        gate.add_permits(1);
    }

    /// A run that starts while a manual attempt summarizes the idle
    /// session owns it: the summary is discarded.
    #[tokio::test]
    async fn a_run_starting_during_a_manual_summary_supersedes_it() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate.clone())).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        let mut run = RunAttempts::default();
        let (pool, session_id) = (h.pool.clone(), h.session.id.clone());
        let start_run = during_summary(&provider, &gate, async {
            repository::create_run(
                &pool,
                repository::CreateRunParams {
                    session_id,
                    status: crate::assistant::types::RunStatus::Running,
                    trigger: crate::assistant::types::RunTrigger::UserMessage,
                    connection_id: "conn".into(),
                    protocol_id: "openai".into(),
                    model_id: "model".into(),
                    error: None,
                },
            )
            .await
            .unwrap();
        });
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Manual, due(), &cancel, &mut run),
            start_run
        );
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
            ),
            "{outcome:?}"
        );
        h.assert_history_untouched(ROWS.len()).await;
    }

    /// Superseded once, a run makes no further automatic attempt: its
    /// route and conversation stay stale, and each attempt would pay for
    /// a summary the commit must discard.
    #[tokio::test]
    async fn a_superseded_run_makes_no_further_paid_attempts() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate.clone())).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let current = h.current.clone();
        let cancel = CancellationToken::new();
        let mut run = RunAttempts::default();
        let edit = during_summary(&provider, &gate, async {
            current.lock().unwrap().as_mut().unwrap().updated_at += 1;
        });
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run),
            edit
        );
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
        ));
        for _ in 0..3 {
            let outcome = h
                .attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run)
                .await;
            assert!(matches!(outcome, AttemptOutcome::NotDue), "{outcome:?}");
        }
        assert_eq!(provider.calls(), 1);

        // A forced attempt still checks first, and pays nothing either.
        let outcome = h
            .attempt(CompactionTrigger::ErrorRecovery, due(), &cancel, &mut run)
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
        ));
        assert_eq!(provider.calls(), 1);
        h.assert_history_untouched(ROWS.len()).await;
        assert_eq!(h.pause().await, None);
    }

    /// The pause is cleared in the commit's transaction: if clearing it
    /// fails, nothing is stored, so a success never leaves the route paused.
    #[tokio::test]
    async fn clearing_the_pause_is_part_of_the_commit() {
        let provider = fake(None).await;
        provider.answer(Answer::Reject);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        h.attempt(
            CompactionTrigger::Automatic,
            due(),
            &cancel,
            &mut RunAttempts::default(),
        )
        .await;
        assert!(h.pause().await.is_some());
        sqlx::query(
            "CREATE TRIGGER broken BEFORE DELETE ON assistant_compaction_pauses \
             BEGIN SELECT RAISE(FAIL, 'synthetic'); END",
        )
        .execute(&h.pool)
        .await
        .unwrap();
        provider.answer(Answer::Complete);
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Internal))
        ));
        h.assert_history_untouched(ROWS.len()).await;
    }

    /// Two attempts summarizing the same history, both answered at once:
    /// the check and the write are one transaction, so exactly one stores.
    #[tokio::test]
    async fn two_concurrent_attempts_store_one_summary() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate.clone())).await;
        provider.answer(Answer::Complete);
        let h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        let mut first = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut second = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let (mut session_a, mut session_b) = (h.session.clone(), h.session.clone());
        let (mut skip_a, mut skip_b) = (RunAttempts::default(), RunAttempts::default());

        let release = async {
            provider.wait_for_calls(2).await;
            gate.add_permits(2);
        };
        let (a, b, ()) = tokio::join!(
            h.run(
                &mut session_a,
                &mut first,
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut skip_a
            ),
            h.run(
                &mut session_b,
                &mut second,
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut skip_b
            ),
            release
        );
        let committed = [&a, &b]
            .iter()
            .filter(|outcome| matches!(outcome, AttemptOutcome::Committed(_)))
            .count();
        let superseded = [&a, &b]
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome,
                    AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
                )
            })
            .count();
        assert_eq!((committed, superseded), (1, 1), "{a:?} {b:?}");
        assert_eq!(h.compaction_count().await, 1);
    }

    /// A connection edited while its summary was being written: the
    /// result is discarded, not stored for a route that no longer exists.
    #[tokio::test]
    async fn a_connection_edit_during_the_summary_supersedes_it() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate.clone())).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let current = h.current.clone();
        let cancel = CancellationToken::new();
        let mut announced = RunAttempts::default();

        let edit = async {
            provider.wait_for_calls(1).await;
            if let Some(connection) = current.lock().unwrap().as_mut() {
                connection.updated_at += 1;
            }
            gate.add_permits(1);
        };
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Manual, due(), &cancel, &mut announced),
            edit
        );
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
        ));
        h.assert_history_untouched(ROWS.len()).await;
        assert_eq!(h.pause().await, None);

        // A removed connection is not current either.
        *h.current.lock().unwrap() = None;
        provider.answer(Answer::Complete);
        gate.add_permits(1);
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
        ));
        h.assert_history_untouched(ROWS.len()).await;
    }

    /// Edits the connection while the first summary request is answered.
    async fn edit_during_first_request(
        provider: &Fake,
        gate: &Semaphore,
        current: Arc<Mutex<Option<ProviderConnection>>>,
    ) {
        during_summary(provider, gate, async move {
            current.lock().unwrap().as_mut().unwrap().updated_at += 1;
        })
        .await;
    }

    /// An attempt needing two requests whose connection is edited during
    /// the first: the second is never sent to the old route.
    #[tokio::test]
    async fn an_edit_during_one_request_stops_the_next_one() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate.clone())).await;
        provider.answer(Answer::Complete);
        let mut rows = vec![613; 300];
        rows.push(19_890);
        let mut h = harness(&provider.base_url, &rows).await;
        let cancel = CancellationToken::new();
        let mut run = RunAttempts::default();
        let edit = edit_during_first_request(&provider, &gate, h.current.clone());
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Automatic, fallback(), &cancel, &mut run),
            edit
        );
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
            ),
            "{outcome:?}"
        );
        assert_eq!(provider.calls(), 1);
        assert_eq!(h.pause().await, None);
        h.assert_history_untouched(rows.len()).await;
    }

    /// A request that fails after its connection was edited: a transient
    /// failure is not retried on the old route, and no failure pauses the
    /// route, since it says nothing about the one configured now.
    #[tokio::test]
    async fn a_failure_after_an_edit_is_superseded_and_not_retried() {
        for answer in [Answer::Unavailable, Answer::Reject] {
            let gate = Arc::new(Semaphore::new(0));
            let provider = fake(Some(gate.clone())).await;
            provider.answer(answer);
            let mut h = harness(&provider.base_url, &ROWS).await;
            let cancel = CancellationToken::new();
            let mut run = RunAttempts::default();
            let edit = edit_during_first_request(&provider, &gate, h.current.clone());
            let (outcome, ()) = tokio::join!(
                h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run),
                edit
            );
            assert!(
                matches!(
                    outcome,
                    AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
                ),
                "{answer:?}: {outcome:?}"
            );
            assert_eq!(provider.calls(), 1, "{answer:?}");
            assert_eq!(h.pause().await, None, "{answer:?}");
            h.assert_history_untouched(ROWS.len()).await;
            h.assert_no_secret_in_events();
        }
    }

    /// A session switched from a CLI to an API connection: the API summary
    /// drops the native CLI session it still holds, in storage and in the
    /// attempt's session, so the CLI resumes nothing that lacks the summary.
    /// The next attempt with that session is not mistaken for a replaced
    /// CLI session.
    #[tokio::test]
    async fn an_api_summary_drops_the_native_cli_session() {
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        h.session.context.cli_session_id = Some("native-1".into());
        h.session.context.cli_session_provider = Some("claude-conn".into());
        h.session.context.automation_id = Some("agent-a".into());
        h.session = repository::update_session(&h.pool, &h.session)
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let mut run = RunAttempts::default();
        let outcome = h
            .attempt(CompactionTrigger::Manual, due(), &cancel, &mut run)
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        for session in [h.session.clone(), h.stored_session().await] {
            assert_eq!(session.context.cli_session_id, None);
            assert_eq!(session.context.cli_session_provider, None);
            assert_eq!(session.context.automation_id.as_deref(), Some("agent-a"));
        }
        let outcome = h
            .attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run)
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        assert_eq!(h.compaction_count().await, 2);
    }

    #[tokio::test]
    async fn a_stopped_attempt_reports_cancelled_and_never_pauses() {
        let gate = Arc::new(Semaphore::new(0));
        let provider = fake(Some(gate)).await;
        let mut h = harness(&provider.base_url, &ROWS).await;
        let cancel = CancellationToken::new();
        let mut announced = RunAttempts::default();

        let stop = async {
            provider.wait_for_calls(1).await;
            cancel.cancel();
        };
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut announced),
            stop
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
        h.assert_history_untouched(ROWS.len()).await;
    }

    /// The summary is complete, but the stop comes while the commit waits
    /// for another writer's lock: the final check, under the lock, sees it.
    #[tokio::test]
    async fn a_stop_while_the_commit_waits_for_the_lock_stores_nothing() {
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let lock = crate::db::test_support::hold_write_lock(h.dir.path()).await;
        let cancel = CancellationToken::new();
        let mut announced = RunAttempts::default();

        let stop = async {
            provider.wait_for_calls(1).await;
            // The answer is immediate; the commit is now waiting on the lock.
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
            lock.release().await;
        };
        let (outcome, ()) = tokio::join!(
            h.attempt(CompactionTrigger::Manual, due(), &cancel, &mut announced),
            stop
        );
        assert!(
            matches!(outcome, AttemptOutcome::Failed(CompactionError::Cancelled)),
            "{outcome:?}"
        );
        h.assert_history_untouched(ROWS.len()).await;
    }

    /// A write that fails halfway leaves nothing: the summary row is rolled
    /// back with the compaction.
    #[tokio::test]
    async fn a_failed_write_leaves_no_partial_history() {
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let mut h = harness(&provider.base_url, &ROWS).await;
        sqlx::query(
            "CREATE TRIGGER broken BEFORE INSERT ON assistant_compactions \
             BEGIN SELECT RAISE(FAIL, 'synthetic'); END",
        )
        .execute(&h.pool)
        .await
        .unwrap();
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Internal))
        ));
        h.assert_history_untouched(ROWS.len()).await;
        assert_eq!(
            h.updates().last(),
            Some(&Some((Phase::Failed, Some(Kind::Internal), true, true)))
        );
    }

    /// Summary requests fail on an unreadable frame instead of skipping it,
    /// and its content reaches no event.
    #[tokio::test]
    async fn a_malformed_summary_stream_fails_closed() {
        let provider = fake(None).await;
        provider.answer(Answer::Malformed);
        let mut h = harness(&provider.base_url, &ROWS).await;
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::ProviderError))
        ));
        assert_eq!(provider.calls(), 1);
        h.assert_history_untouched(ROWS.len()).await;
        h.assert_no_secret_in_events();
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
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::InsufficientRoom))
        ));
        assert_eq!(provider.calls(), 0);
        assert_eq!(
            h.updates(),
            vec![Some((
                Phase::Failed,
                Some(Kind::InsufficientRoom),
                true,
                true
            ))]
        );
    }

    #[tokio::test]
    async fn nothing_eligible_or_not_due_sends_nothing() {
        let provider = fake(None).await;
        let mut h = harness(&provider.base_url, &[30]).await;
        let cancel = CancellationToken::new();
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(outcome, AttemptOutcome::NothingToCompact));
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                fallback(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(outcome, AttemptOutcome::NotDue));
        assert_eq!(provider.calls(), 0);
        assert!(h.updates().is_empty());
        assert_eq!(h.pause().await, None);
    }

    /// About 205,000 estimated tokens with a 19,890-token tail on the
    /// unknown route: due, two summary requests carry every eligible row
    /// once and in order, and a later run reconstructs the same view.
    #[tokio::test]
    async fn the_unknown_route_compacts_a_large_history_in_two_requests() {
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let mut rows = vec![613; 300];
        rows.push(19_890);
        let h = harness(&provider.base_url, &rows).await;
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let estimate = conversation.estimated_tokens();
        assert!((200_000..210_000).contains(&estimate), "{estimate}");

        let mut session = h.session.clone();
        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Automatic,
                fallback(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        let bodies = provider.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert_eq!(rows_sent(&bodies), (0..300).collect::<Vec<_>>());
        assert!(!bodies[0].contains("complete summary"));
        assert!(
            bodies[1].contains("complete summary"),
            "the first is carried"
        );
        assert_eq!(conversation.messages().len(), 2);
        assert_eq!(h.reloaded_view().await, view_ids(&conversation));
    }

    /// Twice the history: three requests, the most one attempt sends.
    /// Beyond that, nothing is sent and the failure is visible.
    #[tokio::test]
    async fn three_requests_at_most_then_history_too_large() {
        let provider = fake(None).await;
        provider.answer(Answer::Complete);
        let mut rows = vec![613; 600];
        rows.push(19_890);
        let mut h = harness(&provider.base_url, &rows).await;
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                fallback(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        let bodies = provider.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3);
        assert_eq!(rows_sent(&bodies), (0..600).collect::<Vec<_>>());

        let mut rows = vec![613; 900];
        rows.push(19_890);
        let mut h = harness(&provider.base_url, &rows).await;
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                fallback(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::HistoryTooLarge))
        ));
        assert_eq!(provider.calls(), 3, "nothing was sent for it");
        h.assert_history_untouched(rows.len()).await;
        assert!(h.pause().await.is_some());
    }

    /// A model smaller than the 200,000-token fallback rejects the summary
    /// request: the failure is visible, the route pauses, recovery still
    /// tries once more, and source history survives every step.
    #[tokio::test]
    async fn a_smaller_unknown_model_rejects_without_losing_history() {
        let provider = fake(None).await;
        provider.answer(Answer::RejectAbove(100_000));
        let mut rows = vec![613; 300];
        rows.push(19_890);
        let mut h = harness(&provider.base_url, &rows).await;
        let cancel = CancellationToken::new();

        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                fallback(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::ProviderError))
        ));
        assert_eq!(provider.calls(), 1, "no further request after a rejection");
        assert!(h.pause().await.is_some());
        let outcome = h
            .attempt(
                CompactionTrigger::Automatic,
                fallback(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(outcome, AttemptOutcome::Paused));

        let outcome = h
            .attempt(
                CompactionTrigger::ErrorRecovery,
                fallback(),
                &cancel,
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::ProviderError))
        ));
        assert_eq!(provider.calls(), 2);
        h.assert_history_untouched(rows.len()).await;
        h.assert_no_secret_in_events();
    }

    /// A stand-in Claude Code CLI: records its stdin under `dir`, answers
    /// one summary and finishes with `stop_reason`.
    #[cfg(unix)]
    async fn fake_claude(dir: &std::path::Path, stop_reason: &str) -> std::path::PathBuf {
        let script = dir.join("claude");
        let requests = dir.join("requests");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >> '{}'\nprintf '%s\\n' \
                 '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"cli summary\"}}}}}}' \
                 '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"cli summary\",\"stop_reason\":\"{stop_reason}\"}}'\n",
                requests.display()
            ),
        )
        .unwrap();
        install_script(&script).await;
        let _ = std::fs::remove_file(&requests);
        script
    }

    /// Makes the stand-in CLI at `script` executable and runs it once with
    /// no arguments: a freshly written script can be briefly busy (ETXTBSY)
    /// while another test's fork still holds the write descriptor.
    #[cfg(unix)]
    async fn install_script(script: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..40 {
            match std::process::Command::new(script)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .status()
            {
                Err(error) if error.raw_os_error() == Some(26) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                result => {
                    result.expect("the stand-in CLI runs");
                    break;
                }
            }
        }
    }

    /// A CLI session that holds a native session id.
    #[cfg(unix)]
    async fn cli_harness(stop_reason: &str) -> (Harness, std::path::PathBuf) {
        let mut h = harness("unused", &ROWS).await;
        let script = fake_claude(h.dir.path(), stop_reason).await;
        let mut connection = h.connection.clone();
        connection.protocol_id = "claude-code".into();
        connection.provider_id = "claude-code".into();
        connection.auth_mode = AuthMode::SubscriptionLogin;
        connection.base_url = Some(script.to_string_lossy().into_owned());
        h.set_connection(connection);
        h.session.context.cli_session_id = Some("native-1".into());
        h.session.context.cli_session_provider = Some("conn".into());
        h.session = repository::update_session(&h.pool, &h.session)
            .await
            .unwrap();
        let requests = h.dir.path().join("requests");
        (h, requests)
    }

    /// The summary and the CLI session's rotation commit together, and the
    /// next run reconstructs the compacted view.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_summary_commits_with_the_session_rotation() {
        let (h, requests) = cli_harness("end_turn").await;
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut session = h.session.clone();
        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        assert_eq!(session.context.cli_session_id, None);
        assert_eq!(h.stored_session().await.context.cli_session_id, None);
        assert_eq!(h.stored_session().await.context.cli_session_provider, None);
        assert_eq!(h.reloaded_view().await, view_ids(&conversation));
        let sent = std::fs::read_to_string(requests).unwrap();
        assert_eq!(rows_sent(&[sent]), vec![0]);
    }

    /// The rotation fails inside the commit: no summary is stored and the
    /// CLI keeps the thread that still matches history.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_rotation_stores_no_summary() {
        let (mut h, _) = cli_harness("end_turn").await;
        sqlx::query(
            "CREATE TRIGGER no_rotation BEFORE UPDATE OF context_json ON assistant_sessions \
             BEGIN SELECT RAISE(ABORT, 'synthetic'); END",
        )
        .execute(&h.pool)
        .await
        .unwrap();
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::Internal))
        ));
        h.assert_history_untouched(ROWS.len()).await;
        assert_eq!(
            h.session.context.cli_session_id.as_deref(),
            Some("native-1")
        );
        assert_eq!(
            h.stored_session().await.context.cli_session_id.as_deref(),
            Some("native-1")
        );
    }

    /// A CLI that reports its answer was cut at the output budget: the text
    /// is not a summary.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_summary_cut_at_its_budget_is_rejected() {
        let (mut h, _) = cli_harness("max_tokens").await;
        let outcome = h
            .attempt(
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed(CompactionError::Failed(Kind::SummaryIncomplete))
        ));
        h.assert_history_untouched(ROWS.len()).await;
        assert_eq!(
            h.stored_session().await.context.cli_session_id.as_deref(),
            Some("native-1")
        );
    }

    /// Another run recorded a new native session after this attempt read
    /// the session: summarizing for the old one would rotate away the new
    /// thread, so the attempt is superseded before the CLI is launched.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_cli_session_supersedes_the_attempt() {
        let (h, requests) = cli_harness("end_turn").await;
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut session = h.session.clone();
        let mut replaced = h.session.clone();
        replaced.context.cli_session_id = Some("native-2".into());
        repository::update_session(&h.pool, &replaced)
            .await
            .unwrap();

        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
            ),
            "{outcome:?}"
        );
        assert!(!requests.exists(), "the CLI was launched");
        h.assert_history_untouched(ROWS.len()).await;
        assert_eq!(
            h.stored_session().await.context.cli_session_id.as_deref(),
            Some("native-2")
        );
    }

    /// The rotation clears the CLI fields of the session row read in the
    /// commit, not of the attempt's older copy: a field written meanwhile
    /// survives.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_rotation_keeps_what_was_stored_meanwhile() {
        let (h, _) = cli_harness("end_turn").await;
        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut session = h.session.clone();
        let mut stored = h.session.clone();
        stored.context.automation_id = Some("agent-b".into());
        repository::update_session(&h.pool, &stored).await.unwrap();

        let outcome = h
            .run(
                &mut session,
                &mut conversation,
                CompactionTrigger::Manual,
                due(),
                &CancellationToken::new(),
                &mut RunAttempts::default(),
            )
            .await;
        assert!(
            matches!(outcome, AttemptOutcome::Committed(_)),
            "{outcome:?}"
        );
        let stored = h.stored_session().await;
        assert_eq!(stored.context.automation_id.as_deref(), Some("agent-b"));
        assert_eq!(stored.context.cli_session_id, None);
        assert_eq!(stored.context.cli_session_provider, None);
        assert_eq!(session.context.automation_id.as_deref(), Some("agent-b"));
    }

    /// A failure handled while another transaction holds the write lock is
    /// checked once the pause write gets the lock: a summary committed
    /// meanwhile supersedes it, and a Stop meanwhile cancels it. Neither
    /// leaves a pause.
    #[tokio::test]
    async fn a_failure_pauses_only_if_still_current_once_it_holds_the_lock() {
        for stop in [false, true] {
            let gate = Arc::new(Semaphore::new(0));
            let provider = fake(Some(gate.clone())).await;
            provider.answer(Answer::Reject);
            let mut h = harness(&provider.base_url, &ROWS).await;
            let (pool, session_id) = (h.pool.clone(), h.session.id.clone());
            let first = repository::list_messages(&pool, &session_id).await.unwrap()[0]
                .id
                .clone();
            let cancel = CancellationToken::new();
            let mut run = RunAttempts::default();
            let other = async {
                provider.wait_for_calls(1).await;
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
                if !stop {
                    let prepared = PreparedCompaction {
                        session_id: session_id.clone(),
                        trigger: CompactionTrigger::Manual,
                        strategy: CompactionStrategy::LocalSummary,
                        source_from_message_id: first.clone(),
                        source_to_message_id: first,
                        created_run_id: None,
                        protocol_id: "openai".into(),
                        model_id: "model".into(),
                        input_message_count: 1,
                        summary_text: "other summary".into(),
                        consumed: 1,
                    };
                    write_compaction_on(&mut tx, prepared, None).await.unwrap();
                    compaction_pause::clear_session_pauses(&mut *tx, &session_id)
                        .await
                        .unwrap();
                }
                // The rejection arrives and its pause waits for the lock.
                gate.add_permits(1);
                tokio::time::sleep(Duration::from_millis(300)).await;
                if stop {
                    cancel.cancel();
                }
                tx.commit().await.unwrap();
            };
            let (outcome, ()) = tokio::join!(
                h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run),
                other
            );
            let expected = if stop {
                CompactionError::Cancelled
            } else {
                Kind::Superseded.into()
            };
            assert!(
                matches!(outcome, AttemptOutcome::Failed(error) if error == expected),
                "stop {stop}: {outcome:?}"
            );
            assert_eq!(h.pause().await, None, "stop {stop}");
            assert_eq!(h.compaction_count().await, i64::from(!stop), "stop {stop}");
            assert_eq!(provider.calls(), 1, "stop {stop}");
        }
    }

    /// The attempt's run ending in storage supersedes the attempt even
    /// while its Stop token never fires: before dispatch nothing is sent,
    /// during the request nothing is stored. While it runs, it commits.
    #[tokio::test]
    async fn an_ended_owning_run_supersedes_the_attempt() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum RunEnds {
            Never,
            BeforeDispatch,
            DuringRequest,
        }
        for ends in [
            RunEnds::Never,
            RunEnds::BeforeDispatch,
            RunEnds::DuringRequest,
        ] {
            let gate = Arc::new(Semaphore::new(0));
            let provider = fake(Some(gate.clone())).await;
            provider.answer(Answer::Complete);
            let mut h = harness(&provider.base_url, &ROWS).await;
            let owner = repository::create_run(
                &h.pool,
                repository::CreateRunParams {
                    session_id: h.session.id.clone(),
                    status: crate::assistant::types::RunStatus::Running,
                    trigger: crate::assistant::types::RunTrigger::UserMessage,
                    connection_id: "conn".into(),
                    protocol_id: "openai".into(),
                    model_id: "model".into(),
                    error: None,
                },
            )
            .await
            .unwrap();
            h.run_id = Some(owner.id.clone());
            let pool = h.pool.clone();
            let end_run = async move {
                sqlx::query("UPDATE assistant_runs SET status = 'cancelled' WHERE id = ?")
                    .bind(&owner.id)
                    .execute(&pool)
                    .await
                    .unwrap();
            };
            let cancel = CancellationToken::new();
            let mut run = RunAttempts::default();
            let outcome = match ends {
                RunEnds::Never | RunEnds::BeforeDispatch => {
                    if ends == RunEnds::BeforeDispatch {
                        end_run.await;
                    }
                    gate.add_permits(1);
                    h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run)
                        .await
                }
                RunEnds::DuringRequest => {
                    tokio::join!(
                        h.attempt(CompactionTrigger::Automatic, due(), &cancel, &mut run),
                        during_summary(&provider, &gate, end_run)
                    )
                    .0
                }
            };
            if ends == RunEnds::Never {
                assert!(
                    matches!(outcome, AttemptOutcome::Committed(_)),
                    "{outcome:?}"
                );
                continue;
            }
            assert!(
                matches!(
                    outcome,
                    AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
                ),
                "{ends:?}: {outcome:?}"
            );
            let sent = usize::from(ends == RunEnds::DuringRequest);
            assert_eq!(provider.calls(), sent, "{ends:?}");
            assert_eq!(h.pause().await, None, "{ends:?}");
            h.assert_history_untouched(ROWS.len()).await;
        }
    }

    /// Codex probes its version before each summary. The owning run ending
    /// during the probe is found just before the summary would launch: the
    /// history reaches no summarizer, and nothing pauses.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_ended_during_the_codex_version_probe_launches_nothing() {
        let mut h = harness("unused", &ROWS).await;
        let root = h.dir.path().to_owned();
        let script = root.join("codex");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cd "$(dirname "$0")"
echo "$1" >> args
if [ "$1" = --version ]; then
  touch probing
  while [ ! -e go ]; do sleep 0.02; done
  echo 'codex-cli 0.147.0'
  exit 0
fi
cat > payload
echo '{"type":"item.completed","item":{"type":"agent_message","text":"codex summary"}}'
echo '{"type":"turn.completed"}'
"#,
        )
        .unwrap();
        install_script(&script).await;
        for file in ["args", "payload"] {
            let _ = std::fs::remove_file(root.join(file));
        }
        let mut connection = h.connection.clone();
        connection.protocol_id = "codex".into();
        connection.provider_id = "codex".into();
        connection.auth_mode = AuthMode::SubscriptionLogin;
        connection.base_url = Some(script.to_string_lossy().into_owned());
        h.set_connection(connection);
        let owner = repository::create_run(
            &h.pool,
            repository::CreateRunParams {
                session_id: h.session.id.clone(),
                status: crate::assistant::types::RunStatus::Running,
                trigger: crate::assistant::types::RunTrigger::UserMessage,
                connection_id: "conn".into(),
                protocol_id: "codex".into(),
                model_id: "model".into(),
                error: None,
            },
        )
        .await
        .unwrap();

        let mut conversation = load_with_pending(&h.pool, &h.session.id).await.unwrap();
        let mut session = h.session.clone();
        let current = h.current.clone();
        let current_connection = move || current.lock().unwrap().clone();
        let route = AttemptRoute {
            pool: &h.pool,
            connection: &h.connection,
            summary_working_dir: Some(&root),
            run_id: Some(owner.id.as_str()),
            summary_order_key: None,
            emit: &|_, _| {},
            current_connection: &current_connection,
            deadline: compaction::attempt_deadline(),
        };
        let end_run = async {
            tokio::time::timeout(Duration::from_secs(30), async {
                while !root.join("probing").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the version probe starts");
            sqlx::query("UPDATE assistant_runs SET status = 'cancelled' WHERE id = ?")
                .bind(&owner.id)
                .execute(&h.pool)
                .await
                .unwrap();
            std::fs::write(root.join("go"), "").unwrap();
        };
        let cancel = CancellationToken::new();
        let hooks = RetryHooks::silent(&cancel);
        let mut attempts = RunAttempts::default();
        let (outcome, ()) = tokio::join!(
            run_compaction(
                &route,
                &mut session,
                CompactionTrigger::Automatic,
                due(),
                &mut conversation,
                &hooks,
                &mut attempts,
            ),
            end_run
        );
        assert!(
            matches!(
                outcome,
                AttemptOutcome::Failed(CompactionError::Failed(Kind::Superseded))
            ),
            "{outcome:?}"
        );
        let launched = std::fs::read_to_string(root.join("args")).unwrap();
        assert_eq!(launched, "--version\n");
        assert!(!root.join("payload").exists());
        assert_eq!(h.pause().await, None);
        h.assert_history_untouched(ROWS.len()).await;
    }
}
