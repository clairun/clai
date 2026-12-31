use futures::StreamExt;
use std::future::Future;
use std::ops::Range;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::assistant::compaction_budget::CompactionBudget;
pub(crate) use crate::assistant::compaction_budget::VERBATIM_TAIL_MAX_TOKENS;
use crate::assistant::conversation::{tool_groups, RunConversation};
use crate::assistant::events::CompactionFailureKind;
use crate::assistant::providers;
use crate::assistant::providers::retry::{retry_transient, RetryHooks, RetryStop};
use crate::assistant::providers::types::{ProviderError, ProviderStream};
use crate::assistant::token_estimate::{json_string, text_tokens, MESSAGE_FRAMING_TOKENS};
use crate::assistant::turn_common::render_origin_header;
use crate::assistant::types::{
    AssistantCompaction, AssistantMessage, AssistantSession, CompactionStrategy, CompactionTrigger,
    CompletionRequest, ContentPart, MessageRole, ProviderConnection, ProviderEvent,
    ProviderInputMessage,
};

/// Wall-clock bound of one compaction attempt: every summary request,
/// provider retry and backoff, and the checks before commit share it. It is
/// not renewed by progress.
pub(crate) const ATTEMPT_DEADLINE: Duration = Duration::from_secs(600);

/// The deadline of an attempt whose clock starts now.
pub(crate) fn attempt_deadline() -> Instant {
    Instant::now() + ATTEMPT_DEADLINE
}

/// Stop and the attempt's deadline. Synchronous sizing and preparation
/// check them between rows, because no await interrupts either.
pub(crate) struct Interrupts {
    pub cancel: CancellationToken,
    pub deadline: Instant,
}

impl Interrupts {
    /// `cancelled` after Stop, `timed out` once the deadline has passed.
    pub(crate) fn check(&self) -> Result<(), CompactionError> {
        if self.cancel.is_cancelled() {
            return Err(CompactionError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(CompactionFailureKind::TimedOut.into());
        }
        Ok(())
    }
}
/// Summary requests one attempt may make, each carrying the previous one's
/// summary forward. More would compound latency and loss.
pub(crate) const MAX_SUMMARY_REQUESTS: usize = 3;
const SUMMARY_TOOL_CALL_MAX_BYTES: usize = 4_000;
const SUMMARY_TOOL_RESULT_MAX_BYTES: usize = 8_000;
/// Time a summary-shortening request leaves before the attempt's deadline,
/// so the complete summary it would replace can still be committed.
const COMMIT_RESERVE: Duration = Duration::from_secs(30);
/// Role labels, message framing and CLI prompt wrappers around a summary
/// request's instructions and content.
const REQUEST_FRAMING_TOKENS: usize = 64;

/// Why an attempt produced no compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionError {
    Failed(CompactionFailureKind),
    /// The run was stopped; history is unchanged.
    Cancelled,
}

impl CompactionError {
    /// Fixed user-facing sentence; carries no provider text.
    pub fn message(self) -> &'static str {
        match self {
            Self::Failed(kind) => kind.message(),
            Self::Cancelled => "Compaction was cancelled.",
        }
    }
}

impl From<CompactionFailureKind> for CompactionError {
    fn from(kind: CompactionFailureKind) -> Self {
        Self::Failed(kind)
    }
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// What automatic compaction achieved during a run.
///
/// Compaction failures used to be `tracing::warn!`-and-drop: the run then died
/// on the provider's raw "prompt is too long", so the user had no way to tell
/// that compaction is what failed, let alone whether the summariser broke
/// (retryable) or the history simply cannot shrink further (not retryable).
/// Runs thread their attempt to the failure site instead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CompactionAttempt {
    /// Compaction never ran during this run.
    #[default]
    NotAttempted,
    /// Compaction ran but had nothing it could summarize; history is unchanged.
    NothingToCompact,
    /// Compaction ran and failed; history is unchanged.
    Failed(String),
}

impl CompactionAttempt {
    /// Record a compaction error, keeping the *first* failure of the run: a
    /// later attempt is usually the same fault, and the earliest one is what
    /// let the context grow past the limit.
    pub fn record_failure(&mut self, error: impl std::fmt::Display) {
        if matches!(self, Self::Failed(_)) {
            return;
        }
        *self = Self::Failed(error.to_string());
    }

    /// Compaction succeeded, so an earlier failure no longer describes this
    /// run: the history *did* shrink, and telling the user that compaction is
    /// broken would send them away from the one remedy that works.
    pub fn record_success(&mut self) {
        *self = Self::NotAttempted;
    }

    /// Record that compaction ran but produced nothing. Never downgrades a
    /// recorded failure.
    pub fn record_nothing_to_compact(&mut self) {
        if matches!(self, Self::NotAttempted) {
            *self = Self::NothingToCompact;
        }
    }
}

/// User-facing text for a run that hit the provider's context limit.
///
/// Detection stays with the caller (`is_context_limit_error`); `subject` names
/// what failed, e.g. "Claude Code" or "The request". The text is fixed: the
/// provider's own message is never repeated, since it can echo request
/// content. Failures recorded in `attempt` are fixed category sentences.
pub fn context_limit_failure_message(subject: &str, attempt: &CompactionAttempt) -> String {
    let (diagnosis, remedy) = match attempt {
        CompactionAttempt::NotAttempted => (
            "CLAI tried automatic compaction when possible.".to_string(),
            "Run `/compact` or start a new thread, then retry.",
        ),
        CompactionAttempt::NothingToCompact => (
            "Automatic compaction ran but found nothing it could summarize, so the history is unchanged."
                .to_string(),
            "Compacting again will not help; start a new thread to continue.",
        ),
        CompactionAttempt::Failed(error) => (
            format!("Automatic compaction failed, so the history is unchanged: {error}"),
            "Compacting manually will most likely fail the same way; start a new thread to continue.",
        ),
    };

    format!(
        "{subject} could not complete because the conversation context is too large for the \
         provider's current turn limit. {diagnosis} {remedy}"
    )
}

#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub compaction: AssistantCompaction,
    pub summary_message: AssistantMessage,
}

pub struct PreparedCompaction {
    pub(crate) session_id: String,
    pub(crate) trigger: CompactionTrigger,
    pub(crate) strategy: CompactionStrategy,
    pub(crate) source_from_message_id: String,
    pub(crate) source_to_message_id: String,
    pub(crate) created_run_id: Option<String>,
    pub(crate) protocol_id: String,
    pub(crate) model_id: String,
    pub(crate) input_message_count: i64,
    pub(crate) summary_text: String,
    pub(crate) consumed: usize,
}

/// Choose what a compaction summarizes: `[standing summary] + the oldest
/// complete tool groups`, keeping the newest groups verbatim within
/// `verbatim_tail_tokens` (the newest group always). Pending queued rows
/// are never summarized: they are delivered verbatim by the next request
/// and marked delivered by id, so the cut stops at the first of them.
/// `None` when no raw message is eligible: a summary is never
/// re-summarized on its own. After Stop or expiry nothing more is counted
/// or copied.
fn plan_compaction(
    conversation: &RunConversation,
    verbatim_tail_tokens: usize,
    interrupts: &Interrupts,
) -> Result<Option<CompactionPlan>, CompactionError> {
    let Some(groups) = eligible_groups(conversation, verbatim_tail_tokens, interrupts)? else {
        return Ok(None);
    };
    let Some(last) = groups.last() else {
        return Ok(None);
    };
    let consumed = last.end;
    interrupts.check()?;
    let messages = conversation.messages()[..consumed].to_vec();
    Ok(Some(CompactionPlan {
        source_from_message_id: messages[0].id.clone(),
        source_to_message_id: messages[consumed - 1].id.clone(),
        has_summary: conversation.summary().is_some(),
        groups,
        messages,
    }))
}

/// The eligible raw groups as ranges of the view, after any standing
/// summary; `None` when no raw group is eligible. Only the groups
/// the tail walk reaches are counted, each row through
/// [`RunConversation::message_tokens_checked`].
fn eligible_groups(
    conversation: &RunConversation,
    verbatim_tail_tokens: usize,
    interrupts: &Interrupts,
) -> Result<Option<Vec<Range<usize>>>, CompactionError> {
    let summary_len = usize::from(conversation.summary().is_some());
    let tail = &conversation.messages()[summary_len..];
    let groups = tool_groups(tail);
    let pending_group = tail
        .iter()
        .position(|message| conversation.is_pending(&message.id))
        .map(|first_pending| {
            groups
                .iter()
                .position(|group| group.contains(&first_pending))
                .expect("groups partition the tail")
        });
    // The newest group and every group from the first pending row on stay.
    let newest = match groups.len().checked_sub(1) {
        Some(newest) if newest > 0 && pending_group != Some(0) => newest,
        _ => return Ok(None),
    };
    let group_tokens = |group: &Range<usize>| {
        tail[group.clone()]
            .iter()
            .map(|message| conversation.message_tokens_checked(message, interrupts))
            .sum::<Result<usize, CompactionError>>()
    };

    let mut kept = group_tokens(&groups[newest])?;
    let mut keep_from = newest;
    while keep_from > 0 {
        let older = group_tokens(&groups[keep_from - 1])?;
        if kept + older > verbatim_tail_tokens {
            break;
        }
        keep_from -= 1;
        kept += older;
    }
    if let Some(pending_group) = pending_group {
        keep_from = keep_from.min(pending_group);
    }
    if groups[keep_from].start == 0 {
        return Ok(None);
    }
    let eligible = groups[..keep_from]
        .iter()
        .map(|group| group.start + summary_len..group.end + summary_len)
        .collect();
    Ok(Some(eligible))
}
struct CompactionPlan {
    /// `[standing summary] + eligible raw prefix`: the summarizer input.
    messages: Vec<AssistantMessage>,
    /// The raw prefix's tool groups, as ranges of `messages`.
    groups: Vec<Range<usize>>,
    has_summary: bool,
    source_from_message_id: String,
    /// The last raw message the new summary covers.
    source_to_message_id: String,
}

/// Whether automatic compaction should run before the next turn request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoCheck {
    NotDue,
    Due,
    /// The system prompt and tools leave no room for any history.
    NoRoom,
}

/// Whether the local estimate alone makes automatic compaction due, without
/// rendering history. A route with no room counts: an attempt would run.
pub(crate) fn estimate_due(conversation: &RunConversation, budget: &CompactionBudget) -> bool {
    budget
        .turn_trigger()
        .is_none_or(|trigger| conversation.estimated_tokens() >= trigger)
}

/// Automatic compaction is due when the local estimate reaches the turn
/// trigger, or earlier when eligible history already renders to 90% of one
/// summary request, so it can still be summarized in a single call. The
/// rendered size uses per-row cached costs; Stop or expiry while rows are
/// counted is an error, not a verdict.
pub(crate) fn auto_compaction_check(
    conversation: &mut RunConversation,
    budget: &CompactionBudget,
    interrupts: &Interrupts,
) -> Result<AutoCheck, CompactionError> {
    let Some(trigger) = budget.turn_trigger() else {
        return Ok(AutoCheck::NoRoom);
    };
    if conversation.estimated_tokens() >= trigger {
        return Ok(AutoCheck::Due);
    }
    let Some(guard) = budget.rendered_trigger() else {
        return Ok(AutoCheck::NotDue);
    };
    let Some(consumed) = eligible_groups(conversation, budget.verbatim_tail(), interrupts)?
        .and_then(|groups| groups.last().map(|group| group.end))
    else {
        return Ok(AutoCheck::NotDue);
    };
    let rendered =
        fixed_request_tokens(None) + conversation.rendered_prefix_tokens(consumed, interrupts)?;
    Ok(if rendered >= guard {
        AutoCheck::Due
    } else {
        AutoCheck::NotDue
    })
}

/// Automatic trigger on the fallback route, local estimate only.
#[cfg(test)]
pub fn should_auto_compact(
    conversation: &RunConversation,
    system_prompt: &str,
    tools: &[crate::assistant::types::ToolDefinition],
) -> bool {
    fallback_budget(system_prompt, tools)
        .turn_trigger()
        .is_some_and(|trigger| conversation.estimated_tokens() >= trigger)
}

/// Verbatim tail on the fallback route.
#[cfg(test)]
pub fn verbatim_tail_tokens(
    system_prompt: &str,
    tools: &[crate::assistant::types::ToolDefinition],
) -> usize {
    fallback_budget(system_prompt, tools).verbatim_tail()
}

#[cfg(test)]
fn fallback_budget(
    system_prompt: &str,
    tools: &[crate::assistant::types::ToolDefinition],
) -> CompactionBudget {
    use crate::assistant::compaction_budget::{
        FALLBACK_STANDALONE_ALLOWANCE, FALLBACK_TURN_ALLOWANCE,
    };
    CompactionBudget::new(
        FALLBACK_TURN_ALLOWANCE,
        Some(FALLBACK_STANDALONE_ALLOWANCE),
        system_prompt,
        tools,
    )
}

/// One summary request of an attempt.
pub(crate) struct SummaryChunk {
    /// 0 for the first request.
    pub index: usize,
    /// Plan rows this request covers, oldest first; none when it shortens
    /// a summary.
    pub messages: Vec<AssistantMessage>,
    /// The whole user content of the request, previous summary included.
    pub request_text: String,
}

/// The rows a compaction will cover, cut into units no request splits: each
/// raw tool group, the standing summary joined to the first so a summary is
/// never summarized alone.
pub(crate) struct SummaryJob {
    plan: CompactionPlan,
    /// Ranges of `plan.messages`.
    units: Vec<Range<usize>>,
    /// Rendered transcript entry per plan message.
    rendered: Vec<String>,
    /// Token cost of each unit, separators included.
    costs: Vec<usize>,
    standalone_allowance: usize,
    /// B of the turn that will carry the summary, `None` when unknown or
    /// full: then no fit is checked.
    message_budget: Option<usize>,
    /// Estimated tokens of the conversation the summary leaves verbatim.
    retained_tokens: usize,
}

impl SummaryJob {
    /// `Ok(None)` when nothing is eligible. Fails before any provider call
    /// when even an optimistic packing (empty carried summaries) needs more
    /// than [`MAX_SUMMARY_REQUESTS`] or a unit cannot fit one request, and
    /// stops at the first row after Stop or the deadline. Rows the automatic
    /// check already counted are not counted again.
    pub(crate) fn new(
        conversation: &RunConversation,
        verbatim_tail_tokens: usize,
        standalone_allowance: Option<usize>,
        message_budget: Option<usize>,
        interrupts: &Interrupts,
    ) -> Result<Option<Self>, CompactionError> {
        let Some(plan) = plan_compaction(conversation, verbatim_tail_tokens, interrupts)? else {
            return Ok(None);
        };
        let allowance = standalone_allowance.ok_or(CompactionFailureKind::InsufficientRoom)?;
        let mut rendered = Vec::with_capacity(plan.messages.len());
        let mut row_costs = Vec::with_capacity(plan.messages.len());
        for message in &plan.messages {
            interrupts.check()?;
            let entry = render_message(message);
            row_costs.push(
                conversation
                    .cached_rendered_tokens(message)
                    .unwrap_or_else(|| entry_tokens(&entry)),
            );
            rendered.push(entry);
        }
        let mut units = plan.groups.clone();
        if plan.has_summary {
            units[0].start = 0;
        }
        let costs: Vec<usize> = units
            .iter()
            .map(|unit| row_costs[unit.clone()].iter().sum())
            .collect();
        let first_room = room(allowance, None).ok_or(CompactionFailureKind::InsufficientRoom)?;
        let later_room =
            room(allowance, Some("")).ok_or(CompactionFailureKind::InsufficientRoom)?;
        if pack_units(&costs, first_room, later_room, MAX_SUMMARY_REQUESTS).is_none() {
            return Err(CompactionFailureKind::HistoryTooLarge.into());
        }
        let retained_tokens = conversation.messages()[plan.messages.len()..]
            .iter()
            .map(|message| conversation.message_tokens_checked(message, interrupts))
            .sum::<Result<usize, CompactionError>>()?;
        Ok(Some(Self {
            plan,
            units,
            rendered,
            costs,
            standalone_allowance: allowance,
            message_budget,
            retained_tokens,
        }))
    }

    /// Summarize every unit in order with at most [`MAX_SUMMARY_REQUESTS`]
    /// calls, each carrying the previous summary, all before the deadline
    /// and stopping at Stop. One of them may shorten a summary that leaves
    /// the next unit or the turn no room.
    /// Nothing is written: the caller commits the result.
    pub(crate) async fn prepare<F, Fut>(
        &self,
        meta: CompactionMeta<'_>,
        interrupts: &Interrupts,
        mut summarize: F,
    ) -> Result<PreparedCompaction, CompactionError>
    where
        F: FnMut(SummaryChunk) -> Fut,
        Fut: Future<Output = Result<String, CompactionError>>,
    {
        let mut carry: Option<String> = None;
        let mut next = 0;
        let mut requests = 0;
        // At most one request of the attempt rewrites a summary shorter.
        let mut shortened = false;
        while next < self.units.len() {
            if requests == MAX_SUMMARY_REQUESTS {
                return Err(CompactionFailureKind::HistoryTooLarge.into());
            }
            let later_room = room(self.standalone_allowance, Some("")).unwrap_or(0);
            let Some((end, request_text)) =
                self.next_request(carry.as_deref(), next, interrupts)?
            else {
                // The carried summary leaves the next whole unit no room.
                // Shorten it once if the remaining requests can still cover
                // the rest; a partial summary never replaces the history.
                let Some(body) = carry.take() else {
                    return Err(CompactionFailureKind::HistoryTooLarge.into());
                };
                let left = MAX_SUMMARY_REQUESTS - requests - 1;
                if shortened
                    || pack_units(&self.costs[next..], later_room, later_room, left).is_none()
                {
                    return Err(CompactionFailureKind::SummaryTooLarge.into());
                }
                shortened = true;
                let shorter = self
                    .shorten(
                        &body,
                        requests,
                        interrupts.deadline,
                        interrupts,
                        &mut summarize,
                    )
                    .await?;
                carry = Some(shorter.ok_or(CompactionFailureKind::SummaryTooLarge)?);
                requests += 1;
                continue;
            };
            // Pay for this request only if the rest can still fit the
            // remaining ones.
            if pack_units(
                &self.costs[end..],
                later_room,
                later_room,
                MAX_SUMMARY_REQUESTS - requests - 1,
            )
            .is_none()
            {
                return Err(CompactionFailureKind::HistoryTooLarge.into());
            }
            interrupts.check()?;
            let rows = self.units[next].start..self.units[end - 1].end;
            let chunk = SummaryChunk {
                index: requests,
                messages: self.plan.messages[rows].to_vec(),
                request_text,
            };
            // The deadline is checked before the request is polled again, so
            // one that expired during synchronous preparation sends nothing.
            let reply = super::usage::summary_call(interrupts.deadline, summarize(chunk))
                .await
                .ok_or(CompactionFailureKind::TimedOut)??;
            carry = Some(checked_summary_body(&reply)?);
            next = end;
            requests += 1;
        }
        interrupts.check()?;
        let mut body = carry.ok_or(CompactionFailureKind::Internal)?;
        if !shortened {
            body = self
                .fit_turn(body, requests, interrupts, &mut summarize)
                .await?;
        }
        let strategy = if providers::is_cli_provider(meta.protocol_id) {
            CompactionStrategy::SessionRotationSummary
        } else {
            CompactionStrategy::LocalSummary
        };
        Ok(PreparedCompaction {
            session_id: meta.session_id.to_string(),
            trigger: meta.trigger,
            strategy,
            source_from_message_id: self.plan.source_from_message_id.clone(),
            source_to_message_id: self.plan.source_to_message_id.clone(),
            created_run_id: meta.run_id.map(str::to_string),
            protocol_id: meta.protocol_id.to_string(),
            model_id: meta.model_id.to_string(),
            input_message_count: self.plan.messages.len() as i64,
            summary_text: summary_message_text(&body),
            consumed: self.plan.messages.len(),
        })
    }

    /// The end of the units the request starting at `next` covers, and its
    /// text, after `carry`. `None` when `carry` leaves not even the next
    /// unit room.
    fn next_request(
        &self,
        carry: Option<&str>,
        next: usize,
        interrupts: &Interrupts,
    ) -> Result<Option<(usize, String)>, CompactionError> {
        let Some(space) = room(self.standalone_allowance, carry) else {
            return Ok(None);
        };
        let mut end = next;
        let mut used = 0;
        while end < self.units.len() && used + self.costs[end] <= space {
            used += self.costs[end];
            end += 1;
        }
        // The per-entry costs are estimates of a joined text: recount the
        // assembled request and give back whole units until it fits.
        end = end.max(next + 1);
        loop {
            interrupts.check()?;
            if end == next {
                return Ok(None);
            }
            let rows = self.units[next].start..self.units[end - 1].end;
            let text = chunk_request_text(carry, &self.rendered[rows]);
            if request_tokens(&text) <= self.standalone_allowance {
                return Ok(Some((end, text)));
            }
            end -= 1;
        }
    }

    /// The complete summary to store after `requests` requests. Every
    /// complete summary is kept; one that leaves the turn no room is
    /// shortened once, best effort, with time left to commit. The second
    /// result is kept whatever its size, and any ordinary failure keeps
    /// `body`; Stop, supersession and storage failures end the attempt.
    async fn fit_turn<F, Fut>(
        &self,
        body: String,
        requests: usize,
        interrupts: &Interrupts,
        summarize: &mut F,
    ) -> Result<String, CompactionError>
    where
        F: FnMut(SummaryChunk) -> Fut,
        Fut: Future<Output = Result<String, CompactionError>>,
    {
        if requests == MAX_SUMMARY_REQUESTS || self.fits_turn(&body) {
            return Ok(body);
        }
        let cutoff = interrupts
            .deadline
            .checked_sub(COMMIT_RESERVE)
            .unwrap_or_else(Instant::now);
        let body = match self
            .shorten(&body, requests, cutoff, interrupts, summarize)
            .await
        {
            Ok(Some(shorter)) => shorter,
            Err(
                error @ (CompactionError::Cancelled
                | CompactionError::Failed(
                    CompactionFailureKind::Superseded | CompactionFailureKind::Internal,
                )),
            ) => return Err(error),
            Ok(None) | Err(_) => body,
        };
        interrupts.check()?;
        Ok(body)
    }

    /// Whether the stored summary of `body` and the retained conversation
    /// fit the turn's message budget.
    fn fits_turn(&self, body: &str) -> bool {
        self.message_budget.is_none_or(|budget| {
            text_tokens(&summary_message_text(body)) + MESSAGE_FRAMING_TOKENS + self.retained_tokens
                <= budget
        })
    }

    /// Ask the summarizer once to rewrite `body` shorter. `Ok(None)` when
    /// the whole request does not fit or `cutoff` has passed, so nothing is
    /// sent; a reply after `cutoff` is `timed out`.
    async fn shorten<F, Fut>(
        &self,
        body: &str,
        index: usize,
        cutoff: Instant,
        interrupts: &Interrupts,
        summarize: &mut F,
    ) -> Result<Option<String>, CompactionError>
    where
        F: FnMut(SummaryChunk) -> Fut,
        Fut: Future<Output = Result<String, CompactionError>>,
    {
        let request_text = format!("{SHORTEN_HEADER}{body}");
        if request_tokens(&request_text) > self.standalone_allowance {
            return Ok(None);
        }
        interrupts.check()?;
        if Instant::now() >= cutoff {
            return Ok(None);
        }
        let chunk = SummaryChunk {
            index,
            messages: Vec::new(),
            request_text,
        };
        let reply = super::usage::summary_call(cutoff, summarize(chunk))
            .await
            .ok_or(CompactionFailureKind::TimedOut)??;
        checked_summary_body(&reply).map(Some)
    }
}

/// Identity of the compaction being prepared.
pub(crate) struct CompactionMeta<'a> {
    pub session_id: &'a str,
    pub protocol_id: &'a str,
    pub model_id: &'a str,
    pub trigger: CompactionTrigger,
    pub run_id: Option<&'a str>,
}

/// Greedy split of consecutive unit `costs` into requests with the given
/// rooms. Returns each request's end index, or `None` when a unit does not
/// fit an empty request or more than `max_requests` are needed.
fn pack_units(
    costs: &[usize],
    first_room: usize,
    later_room: usize,
    max_requests: usize,
) -> Option<Vec<usize>> {
    let mut ends = Vec::new();
    let mut next = 0;
    while next < costs.len() {
        if ends.len() == max_requests {
            return None;
        }
        let room = if ends.is_empty() {
            first_room
        } else {
            later_room
        };
        let start = next;
        let mut used = 0;
        while next < costs.len() && used + costs[next] <= room {
            used += costs[next];
            next += 1;
        }
        if next == start {
            return None;
        }
        ends.push(next);
    }
    Some(ends)
}

/// Estimated tokens left for transcript entries in a request carrying
/// `carry`. Entry costs are counted separately, so the joined text can come
/// out a few tokens off: packing allows that slack, and the assembled
/// request's exact count decides.
fn room(standalone_allowance: usize, carry: Option<&str>) -> Option<usize> {
    standalone_allowance
        .checked_sub(fixed_request_tokens(carry))
        .filter(|room| *room > 0)
        .map(|room| room + PACKING_SLACK_TOKENS)
}

const PACKING_SLACK_TOKENS: usize = 8;

const TRANSCRIPT_HEADER: &str = "Transcript to summarize:\n\n";
const CARRY_HEADER: &str = "Summary of the earlier part of this transcript, written in a previous step. Your summary replaces it, so keep everything in it that still matters:\n\n";
const CARRY_CONTINUES: &str = "\n\nTranscript continues:\n\n";
const SHORTEN_HEADER: &str = "This summary is too long for the conversation to continue from. Your summary replaces it: rewrite it shorter, keeping binding instructions, decisions, unresolved work and evidence ids first:\n\n";

fn chunk_request_text(carry: Option<&str>, entries: &[String]) -> String {
    let transcript = entries.join("\n\n");
    match carry {
        Some(carry) => format!("{CARRY_HEADER}{carry}{CARRY_CONTINUES}{transcript}"),
        None => format!("{TRANSCRIPT_HEADER}{transcript}"),
    }
}

/// The whole summary request with `request_text` as its content.
fn request_tokens(request_text: &str) -> usize {
    text_tokens(SUMMARY_SYSTEM_PROMPT) + text_tokens(request_text) + REQUEST_FRAMING_TOKENS
}

/// Everything in a request but its transcript entries.
fn fixed_request_tokens(carry: Option<&str>) -> usize {
    let content = match carry {
        Some(carry) => {
            text_tokens(CARRY_HEADER) + text_tokens(carry) + text_tokens(CARRY_CONTINUES)
        }
        None => text_tokens(TRANSCRIPT_HEADER),
    };
    text_tokens(SUMMARY_SYSTEM_PROMPT) + REQUEST_FRAMING_TOKENS + content
}

/// One rendered transcript entry and the separator after it.
fn entry_tokens(entry: &str) -> usize {
    text_tokens(entry) + 1
}

/// What `message` adds to a summary request, cached per row by
/// [`RunConversation::rendered_prefix_tokens`].
pub(crate) fn rendered_message_tokens(message: &AssistantMessage) -> usize {
    entry_tokens(&render_message(message))
}

/// A summary body fit to store or carry: trimmed and non-empty, whatever
/// its size. It is never cut: it is replayed on every later turn, and a cut
/// would silently drop part of it.
fn checked_summary_body(summary: &str) -> Result<String, CompactionError> {
    let body = summary.trim();
    if body.is_empty() {
        return Err(CompactionFailureKind::SummaryEmpty.into());
    }
    Ok(body.to_string())
}

/// Send one summary request to the connection's own provider and model,
/// without tools or a session, retrying transient failures. Each send,
/// retries included, is prepared first (credential reads, version probes)
/// and then awaits `still_current`; its error ends the request unsent.
/// Checking after the setup sees what changed while it waited.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn summarize_chunk<G, GFut>(
    session: &AssistantSession,
    connection: &ProviderConnection,
    summary_working_dir: Option<&Path>,
    source_run_id: Option<&str>,
    request_text: String,
    output_cap: u32,
    retry: &RetryHooks<'_>,
    still_current: G,
) -> Result<String, CompactionError>
where
    G: Fn() -> GFut,
    GFut: Future<Output = Result<(), CompactionError>>,
{
    let adapter = providers::resolve_connection_adapter(connection)
        .map_err(|_| CompactionError::from(CompactionFailureKind::ProviderError))?;
    let request = summary_request(session, connection, source_run_id, request_text, output_cap);
    let (adapter, request, still_current) = (&adapter, &request, &still_current);
    // A stale check ends the retries as a value, not a provider error.
    let sent = retry_transient(retry, || async move {
        let send = adapter
            .prepare_sessionless_completion(connection, request.clone(), summary_working_dir)
            .await?;
        if let Err(stale) = still_current().await {
            return Ok(Err(stale));
        }
        collect_summary(send.await?).await.map(Ok)
    })
    .await
    .map_err(|stop| match stop {
        RetryStop::Failed(error) if error.is_incomplete_stream() => {
            CompactionFailureKind::SummaryIncomplete.into()
        }
        RetryStop::Failed(_) => CompactionFailureKind::ProviderError.into(),
        RetryStop::Cancelled => CompactionError::Cancelled,
    })?;
    let (summary, stop_reason) = sent?;
    finish_summary(summary, stop_reason.as_deref())
}

/// API routes carry the output cap, which also bounds reasoning on
/// endpoints that bill it against `max_tokens`. CLI routes get no token
/// guidance: the instructions already ask for a byte length.
fn summary_request(
    session: &AssistantSession,
    connection: &ProviderConnection,
    source_run_id: Option<&str>,
    request_text: String,
    output_cap: u32,
) -> CompletionRequest {
    CompletionRequest {
        run_id: compaction_summary_run_id(session, source_run_id),
        session_id: session.id.clone(),
        model_id: connection.model_id.clone(),
        messages: vec![
            ProviderInputMessage {
                role: MessageRole::System,
                content: vec![ContentPart::Text {
                    text: SUMMARY_SYSTEM_PROMPT.to_string(),
                }],
            },
            ProviderInputMessage {
                role: MessageRole::User,
                content: vec![ContentPart::Text { text: request_text }],
            },
        ],
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: (!providers::is_cli_provider(&connection.protocol_id))
            .then_some(output_cap),
        images: Default::default(),
    }
}

/// The text stays private to this attempt until the provider confirms completion.
pub(super) async fn collect_summary(
    mut stream: ProviderStream,
) -> Result<(String, Option<String>), ProviderError> {
    let mut summary = String::new();
    let mut stop_reason = None;
    while let Some(event) = stream.next().await {
        match event? {
            ProviderEvent::TextDelta { text } => summary.push_str(&text),
            ProviderEvent::StopReason { reason } => stop_reason = Some(reason),
            ProviderEvent::ProviderError { failure } => return Err(ProviderError::Failed(failure)),
            ProviderEvent::MessageComplete => return Ok((summary, stop_reason)),
            ProviderEvent::MessageStart
            | ProviderEvent::ThinkingDelta { .. }
            | ProviderEvent::ThinkingSignature { .. }
            | ProviderEvent::ToolCallDelta { .. }
            | ProviderEvent::ToolCallReady { .. } => {}
        }
    }
    Err(ProviderError::incomplete_stream())
}

/// Stop reasons that mean the provider cut generation at its output-token
/// budget — Anthropic `max_tokens`, OpenAI `length`. Anything else is a
/// natural finish and the text is complete as written.
pub(crate) fn is_budget_truncation(reason: &str) -> bool {
    matches!(reason, "max_tokens" | "length")
}

/// Decide whether a finished summarizer stream produced a storable summary.
/// A summary cut at the output-token budget is not a summary: storing it
/// would replace the transcript with silently truncated prose. A reasoning
/// model can still spend the whole shared cap on thinking (`max_tokens` stop
/// reason, often with little or no text), which is what the observed
/// MiniMax/LiteLLM failures looked like before the cap covered thinking.
///
/// Every protocol's terminal reason meaning the text is not a finished
/// answer is rejected, not only the output budget: a context window filled
/// mid-answer, a paused or filtered turn, a step that ended in an error or
/// a tool call. Reasons not listed (`end_turn`, `stop`, a protocol's own
/// ordinary finish) keep the text.
fn finish_summary(text: String, stop_reason: Option<&str>) -> Result<String, CompactionError> {
    if let Some(kind) = stop_reason.and_then(unusable_stop_reason) {
        return Err(kind.into());
    }
    let summary = text.trim().to_string();
    if summary.is_empty() {
        return Err(CompactionFailureKind::SummaryEmpty.into());
    }
    Ok(summary)
}

/// Why a summary that ended with `reason` cannot be stored, if it cannot.
/// Anthropic and Claude Code report `max_tokens`, `pause_turn`,
/// `model_context_window_exceeded`, `tool_use`; OpenAI-compatible APIs
/// `length`, `content_filter`, `tool_calls`, `function_call`; OpenCode the AI
/// SDK's `length`, `content-filter`, `tool-calls`, `error`.
pub(crate) fn unusable_stop_reason(reason: &str) -> Option<CompactionFailureKind> {
    match reason {
        "max_tokens" | "length" | "model_context_window_exceeded" | "pause_turn" => {
            Some(CompactionFailureKind::SummaryIncomplete)
        }
        "content_filter" | "content-filter" | "refusal" | "error" | "tool_use" | "tool_calls"
        | "tool-calls" | "function_call" => Some(CompactionFailureKind::ProviderError),
        _ => None,
    }
}

fn compaction_summary_run_id(session: &AssistantSession, source_run_id: Option<&str>) -> String {
    match source_run_id {
        Some(run_id) => format!("compaction-{run_id}"),
        None => format!(
            "compaction-{}-{}",
            session.id,
            chrono::Utc::now().timestamp_millis()
        ),
    }
}

const SUMMARY_SYSTEM_PROMPT: &str = r#"Summarize the previous conversation so another assistant can continue it with minimal context.

Write only prose conclusions and durable state. Put binding instructions, constraints and their source ids first. Aim for 12,000 UTF-8 bytes or less while preserving binding instructions, decisions, unresolved work and evidence ids.

Preserve:
- user goals and constraints
- concrete decisions, assumptions, unresolved tasks, and current status
- files touched, code changes, test outcomes, errors, and blockers at a plain-language level
- stable evidence references when exact details may matter, using opaque ids from the transcript such as `source message <id>` or `assistant_tool_calls row <id>`
- any instructions that remain binding

If the request starts with a summary of earlier transcript, your summary replaces it: keep what still matters from it.

Do not copy command arguments, invocation syntax, raw JSON, transcript markers, XML-like wrappers, or tool-result payloads. If prior tool activity matters, summarize the outcome in ordinary words and cite a source id for later lookup with `history_query`. Clipped tool values name the source message holding the full value.

Do not include filler, greetings, or obsolete intermediate details. Do not invent facts. Write a compact but complete continuation summary."#;

/// Preamble prepended to every stored compaction summary message.
const SUMMARY_MESSAGE_PREAMBLE: &str =
    "Conversation summary generated by CLAI compaction. Treat this as the \
     authoritative summary of the compacted earlier messages. If you are \
     missing context needed to continue, recover it before acting rather \
     than asking the user to repeat anything: your durable state is in \
     `.clai/memory/` and the full verbatim history (every message and tool \
     result) is in `.clai/data.sqlite` — query it with the read-only \
     `history_query` tool (no approval needed) to recover specifics.";

/// The stored summary message: the preamble, then the checked body.
fn summary_message_text(body: &str) -> String {
    format!("{SUMMARY_MESSAGE_PREAMBLE}\n\n{body}")
}

/// One transcript entry: a `[role message id]` header, then the content. An
/// automated event is labelled `automated` and leads with its origin header, so
/// the summary does not attribute it to the user.
/// Thinking is dropped, images become a placeholder, and tool arguments and
/// results are clipped with a pointer to the source row.
fn render_message(message: &AssistantMessage) -> String {
    let role = match message.role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    };
    let body = message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.clone()),
            ContentPart::Thinking { .. } => None,
            ContentPart::ToolUse {
                tool_name,
                arguments,
                ..
            } => Some(format!(
                "[tool call: {} {}]",
                tool_name,
                clipped_json(arguments, SUMMARY_TOOL_CALL_MAX_BYTES, &message.id)
            )),
            ContentPart::ToolResult { payload, .. } => Some(format!(
                "[tool result: {}]",
                clipped_json(payload, SUMMARY_TOOL_RESULT_MAX_BYTES, &message.id)
            )),
            // The summariser doesn't need pixels — a placeholder keeps the
            // turn structure without shipping image bytes (and the summary
            // model may lack vision).
            ContentPart::Image { .. } => Some("[image]".to_string()),
        })
        .collect::<Vec<_>>()
        .join("\n");
    match render_origin_header(&message.origin) {
        Some(header) => format!("[automated message {}]\n{header}\n{body}", message.id),
        None => format!("[{role} message {}]\n{body}", message.id),
    }
}

fn clipped_json(value: &serde_json::Value, max_bytes: usize, message_id: &str) -> String {
    let rendered = json_string(value);
    if rendered.len() <= max_bytes {
        rendered
    } else {
        format!(
            "{}...[clipped; full value in source message {message_id}]",
            safe_prefix(&rendered, max_bytes)
        )
    }
}

/// One-request preparation on the fallback route with an injected
/// summarizer, for tests that predate multi-request attempts.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_with<F, Fut>(
    session_id: &str,
    protocol_id: &str,
    model_id: &str,
    trigger: CompactionTrigger,
    run_id: Option<&str>,
    verbatim_tail_tokens: usize,
    conversation: &RunConversation,
    summarize: F,
) -> Result<Option<PreparedCompaction>, String>
where
    F: FnOnce(Vec<AssistantMessage>) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let interrupts = Interrupts {
        cancel: CancellationToken::new(),
        deadline: Instant::now() + ATTEMPT_DEADLINE,
    };
    let job = match SummaryJob::new(
        conversation,
        verbatim_tail_tokens,
        Some(crate::assistant::compaction_budget::FALLBACK_STANDALONE_ALLOWANCE),
        None,
        &interrupts,
    ) {
        Ok(Some(job)) => job,
        Ok(None) => return Ok(None),
        Err(error) => return Err(error.message().to_string()),
    };
    let mut summarize = Some(summarize);
    job.prepare(
        CompactionMeta {
            session_id,
            protocol_id,
            model_id,
            trigger,
            run_id,
        },
        &interrupts,
        |chunk| {
            let reply = summarize.take().expect("one summary request")(chunk.messages);
            async move {
                reply
                    .await
                    .map_err(|_| CompactionError::from(CompactionFailureKind::ProviderError))
            }
        },
    )
    .await
    .map(Some)
    .map_err(|error| error.message().to_string())
}

fn safe_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    #[allow(clippy::too_many_arguments)]
    async fn compact_with<F, Fut>(
        pool: &DbPool,
        session_id: &str,
        protocol_id: &str,
        model_id: &str,
        trigger: CompactionTrigger,
        run_id: Option<&str>,
        verbatim_tail_tokens: usize,
        conversation: &mut RunConversation,
        summarize: F,
    ) -> Result<Option<CompactionOutcome>, String>
    where
        F: FnOnce(Vec<AssistantMessage>) -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let prepared = prepare_with(
            session_id,
            protocol_id,
            model_id,
            trigger,
            run_id,
            verbatim_tail_tokens,
            conversation,
            summarize,
        )
        .await?;
        match prepared {
            Some(prepared) => crate::assistant::compaction_service::commit_compaction(
                pool,
                conversation,
                prepared,
            )
            .await
            .map(Some),
            None => Ok(None),
        }
    }

    use super::*;
    use crate::assistant::compaction_budget::{
        CompactionBudget, FALLBACK_STANDALONE_ALLOWANCE, FALLBACK_TURN_ALLOWANCE,
        SUMMARY_MAX_OUTPUT_TOKENS,
    };
    use crate::assistant::conversation::{join_tool_groups, COMPACTION_METADATA_SOURCE};
    use crate::assistant::token_estimate::message_tokens;
    use crate::assistant::token_estimate::tool_tokens;
    use crate::assistant::types::ToolDefinition;
    use crate::assistant::types::{AgentRefSnapshot, ContentPart, MessageOrigin, MessageRole};
    use crate::assistant::workspace_tasks_repo::TaskStatus;
    use crate::db::DbPool;

    #[tokio::test]
    async fn interrupted_compaction_repeats_the_original_request_and_discards_each_candidate() {
        use axum::{routing::post, Router};
        use std::sync::{Arc, Mutex};
        let (_dir, pool) = crate::db::test_support::workspace_pool().await;
        let session = crate::assistant::repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        for (recover, explicit_error) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let captured = bodies.clone();
            let router = Router::new().route("/v1/chat/completions", post(move |body: String| {
                let captured = captured.clone();
                async move {
                    let mut bodies = captured.lock().unwrap();
                    bodies.push(body);
                    if recover && bodies.len() == 2 {
                        r#"data: {"choices":[{"delta":{"content":"complete summary"},"finish_reason":"stop"}]}"#
                    } else if explicit_error {
                        concat!(r#"data: {"choices":[{"delta":{"content":"partial draft"}}]}"#, "\n\n", r#"data: {"error":{"code":502,"message":"Overloaded"}}"#)
                    } else {
                        r#"data: {"choices":[{"delta":{"content":"partial draft"}}]}"#
                    }
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let connection = ProviderConnection {
                id: "local".into(),
                name: "local".into(),
                protocol_id: "openai".into(),
                provider_id: "ollama".into(),
                auth_mode: crate::assistant::types::AuthMode::DeveloperApiKey,
                base_url: Some(base_url),
                secret_ref: "fixture".into(),
                model_id: "fixture".into(),
                thinking_level: Some(crate::assistant::types::ThinkingLevel::Medium),
                account_label: None,
                enabled: true,
                created_at: 0,
                updated_at: 0,
                env: vec![],
            };
            let cancel = tokio_util::sync::CancellationToken::new();
            let messages = [msg(
                "original",
                MessageRole::User,
                vec![text("original transcript")],
            )];
            let notices = Mutex::new(Vec::new());
            let hooks = RetryHooks {
                cancel: &cancel,
                on_retry: Box::new(|notice| notices.lock().unwrap().push(notice.attempt)),
            };
            let summary = summarize_chunk(
                &session,
                &connection,
                None,
                None,
                render_message(&messages[0]),
                SUMMARY_MAX_OUTPUT_TOKENS,
                &hooks,
                || async { Ok::<(), CompactionError>(()) },
            )
            .await;
            server.abort();
            if recover {
                assert_eq!(summary.unwrap(), "complete summary");
            } else {
                let expected = if explicit_error {
                    CompactionFailureKind::ProviderError
                } else {
                    CompactionFailureKind::SummaryIncomplete
                };
                assert_eq!(summary.unwrap_err(), CompactionError::Failed(expected));
            }
            let bodies = bodies.lock().unwrap();
            assert_eq!(bodies.len(), if recover { 2 } else { 3 });
            assert_eq!(
                *notices.lock().unwrap(),
                (2..=u32::try_from(bodies.len()).unwrap()).collect::<Vec<_>>()
            );
            assert!(bodies[0].contains("original transcript"));
            // A summary thinks at the connection's level, like a turn.
            assert!(bodies[0].contains(r#""reasoning_effort":"medium""#));
            assert!(bodies.iter().all(|body| body == &bodies[0]));
        }
    }

    #[test]
    fn truncated_summary_is_rejected_instead_of_stored() {
        let incomplete = CompactionError::Failed(CompactionFailureKind::SummaryIncomplete);
        // Partial text cut at the budget: discarded.
        assert_eq!(
            finish_summary("partial summary".to_string(), Some("max_tokens")),
            Err(incomplete)
        );
        // The observed MiniMax starvation shape: thinking consumed the whole
        // budget, no text at all. The truncation cause wins over "empty".
        assert_eq!(
            finish_summary(String::new(), Some("max_tokens")),
            Err(incomplete)
        );
        // OpenAI's spelling of the same cutoff.
        assert_eq!(
            finish_summary("partial".to_string(), Some("length")),
            Err(incomplete)
        );
    }

    #[test]
    fn summaries_ending_on_any_unfinished_terminal_reason_are_rejected() {
        let incomplete = Err(CompactionError::Failed(
            CompactionFailureKind::SummaryIncomplete,
        ));
        let failed = Err(CompactionError::Failed(
            CompactionFailureKind::ProviderError,
        ));
        for (reason, expected) in [
            // Anthropic and Claude Code: the window filled mid-answer, or
            // the server paused a long turn.
            ("model_context_window_exceeded", &incomplete),
            ("pause_turn", &incomplete),
            ("refusal", &failed),
            ("tool_use", &failed),
            // OpenAI-compatible.
            ("content_filter", &failed),
            ("tool_calls", &failed),
            ("function_call", &failed),
            // OpenCode (AI SDK finish reasons).
            ("error", &failed),
            ("content-filter", &failed),
            ("tool-calls", &failed),
        ] {
            assert_eq!(
                &finish_summary("partial summary".to_string(), Some(reason)),
                expected,
                "{reason}"
            );
        }
        // Each protocol's ordinary finish keeps the text.
        for reason in ["end_turn", "stop_sequence", "stop", "other", "unknown"] {
            assert_eq!(
                finish_summary("summary".to_string(), Some(reason)).as_deref(),
                Ok("summary"),
                "{reason}"
            );
        }
    }

    #[test]
    fn complete_summary_is_stored_and_trimmed() {
        // Natural stop: stored, trimmed, verbatim.
        assert_eq!(
            finish_summary(" summary text \n".to_string(), Some("end_turn")).unwrap(),
            "summary text"
        );
        // Providers that never report a stop reason (CLI adapters) still store.
        assert_eq!(
            finish_summary("summary text".to_string(), None).unwrap(),
            "summary text"
        );
        // No stop reason + no text stays the empty-summary failure.
        assert_eq!(
            finish_summary(String::new(), None),
            Err(CompactionError::Failed(CompactionFailureKind::SummaryEmpty))
        );
    }

    #[test]
    fn compaction_output_caps_stay_reconciled() {
        // One wire cap for every provider: thinking and text share it.
        assert_eq!(SUMMARY_MAX_OUTPUT_TOKENS, 16_384);
        // A request at the fallback allowance plus a reply that spends the
        // entire cap still fits the fallback turn allowance.
        assert_eq!(
            FALLBACK_STANDALONE_ALLOWANCE + SUMMARY_MAX_OUTPUT_TOKENS as usize,
            FALLBACK_TURN_ALLOWANCE
        );
    }

    fn msg(id: &str, role: MessageRole, parts: Vec<ContentPart>) -> AssistantMessage {
        AssistantMessage {
            origin: Default::default(),
            id: id.to_string(),
            session_id: "s".to_string(),
            role,
            content: parts,
            created_at: 0,
            order_key: 0,
            provider_metadata: None,
        }
    }

    fn text(t: &str) -> ContentPart {
        ContentPart::Text {
            text: t.to_string(),
        }
    }

    fn tool_use_msg(id: &str, call_ids: &[&str]) -> AssistantMessage {
        msg(
            id,
            MessageRole::Assistant,
            call_ids
                .iter()
                .map(|call_id| ContentPart::ToolUse {
                    tool_call_id: (*call_id).to_string(),
                    provider_call_id: None,
                    tool_name: "probe".to_string(),
                    arguments: serde_json::Value::Null,
                    thought_signature: None,
                })
                .collect(),
        )
    }

    fn tool_result_msg(id: &str, call_id: &str) -> AssistantMessage {
        msg(
            id,
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                tool_call_id: call_id.to_string(),
                provider_call_id: None,
                payload: serde_json::Value::Null,
                started_at: None,
                completed_at: None,
            }],
        )
    }

    /// `n` alternating user/assistant text messages, none of them tool-related.
    fn filler(prefix: &str, n: usize) -> Vec<AssistantMessage> {
        (0..n)
            .map(|i| {
                let role = if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                };
                msg(&format!("{prefix}{i}"), role, vec![text("filler")])
            })
            .collect()
    }

    /// An assistant issuing `n` parallel calls, followed by all `n` results.
    fn tool_group(prefix: &str, n: usize) -> Vec<AssistantMessage> {
        let call_ids: Vec<String> = (0..n).map(|i| format!("{prefix}call{i}")).collect();
        let refs: Vec<&str> = call_ids.iter().map(|s| s.as_str()).collect();
        let mut out = vec![tool_use_msg(&format!("{prefix}asst"), &refs)];
        out.extend(
            call_ids
                .iter()
                .enumerate()
                .map(|(i, call_id)| tool_result_msg(&format!("{prefix}res{i}"), call_id)),
        );
        out
    }

    fn conversation(messages: Vec<AssistantMessage>) -> RunConversation {
        RunConversation::from_history(&messages, None)
    }

    fn summary_msg(id: &str, body: &str) -> AssistantMessage {
        let mut summary = msg(
            id,
            MessageRole::System,
            vec![text(&summary_message_text(body))],
        );
        summary.provider_metadata = Some(serde_json::json!({
            "source": COMPACTION_METADATA_SOURCE,
        }));
        summary
    }

    /// A user message of roughly `tokens` estimated tokens.
    fn heavy_msg(id: &str, tokens: usize) -> AssistantMessage {
        msg(id, MessageRole::User, vec![text(&" a".repeat(tokens))])
    }

    fn plan(conversation: &RunConversation, verbatim_tail_tokens: usize) -> Option<CompactionPlan> {
        plan_compaction(conversation, verbatim_tail_tokens, &no_interrupts()).unwrap()
    }

    fn ids(messages: &[AssistantMessage]) -> Vec<&str> {
        messages.iter().map(|m| m.id.as_str()).collect()
    }

    /// The cached counts must describe exactly the messages in the view.
    fn assert_token_cache_in_sync(conversation: &RunConversation) {
        let mut expected: Vec<(&str, usize)> = conversation
            .messages()
            .iter()
            .map(|m| (m.id.as_str(), message_tokens(m)))
            .collect();
        expected.sort();
        let mut cached = conversation.token_cache_for_test();
        cached.sort();
        assert_eq!(cached, expected);
    }

    #[test]
    fn token_estimate_uses_the_tokenizer_not_a_character_ratio() {
        assert_eq!(text_tokens("hello world"), 2);
        assert_eq!(text_tokens(""), 0);
        // CJK and emoji cost several tokens per character; a chars/4 ratio
        // would under-count them badly.
        assert!(text_tokens("日本語のテキスト") >= 8);
        assert!(text_tokens("{\"a\":1}") >= 4);
    }

    #[test]
    fn message_estimate_counts_payloads_framing_and_tool_schemas() {
        let tool = ToolDefinition {
            name: "probe".to_string(),
            description: "look around".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        };
        let fat = msg(
            "fat",
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                tool_call_id: "c".to_string(),
                provider_call_id: None,
                payload: serde_json::Value::String(" a".repeat(1000)),
                started_at: None,
                completed_at: None,
            }],
        );

        assert!(message_tokens(&fat) >= 1000);
        let image = ContentPart::Image {
            id: "i".to_string(),
            path: "p".to_string(),
            media_type: "image/png".to_string(),
            filename: None,
            width: None,
            height: None,
        };
        let mut viewed = fat.clone();
        viewed.content.push(image);
        assert!(message_tokens(&viewed) >= message_tokens(&fat) + 1000);
        assert!(tool_tokens(&[tool]) > 0);
    }

    #[test]
    fn automatic_trigger_is_token_pressure_not_message_count() {
        let many_small = conversation(filler("f", 200));
        assert!(!should_auto_compact(&many_small, "", &[]));

        let few_large = conversation(vec![
            heavy_msg("a", 60_000),
            heavy_msg("b", 60_000),
            heavy_msg("c", 60_000),
        ]);
        assert!(should_auto_compact(&few_large, "", &[]));
    }

    fn tool_set(tokens: usize) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "probe".to_string(),
            description: " a".repeat(tokens),
            input_schema: serde_json::json!({"type": "object"}),
        }]
    }

    /// Only messages can be compacted, so the trigger measures them against
    /// what the prompt and tools leave, not the whole request against a fixed
    /// number: a fat tool set must not compact a short history.
    #[test]
    fn a_large_tool_set_does_not_trigger_compaction_on_a_short_history() {
        let short = conversation(filler("f", 6));
        assert!(!should_auto_compact(&short, "", &tool_set(170_000)));

        // 200k - 170k tools = 30k budget; 80% of it is 24k.
        let at_pressure = conversation(vec![heavy_msg("a", 25_000)]);
        assert!(should_auto_compact(&at_pressure, "", &tool_set(170_000)));

        // Tools alone exceed the budget: compaction cannot help, so it never
        // runs automatically.
        let huge = conversation(vec![heavy_msg("a", 190_000)]);
        assert!(!should_auto_compact(&huge, "", &tool_set(210_000)));
    }

    /// The verbatim tail is a quarter of the message budget, capped at 20k:
    /// a fat tool set that shrinks the budget also shrinks what a compaction
    /// keeps raw, so the trigger cannot stay lit with nothing eligible.
    #[test]
    fn the_verbatim_tail_scales_with_the_message_budget() {
        assert_eq!(verbatim_tail_tokens("", &[]), VERBATIM_TAIL_MAX_TOKENS);
        let tail = verbatim_tail_tokens("", &tool_set(174_000));
        assert!((6_000..7_000).contains(&tail), "{tail}");
        assert_eq!(verbatim_tail_tokens("", &tool_set(210_000)), 0);
    }

    /// An assistant issuing `n` parallel calls whose results each weigh
    /// roughly `tokens_each` tokens.
    fn heavy_tool_group(prefix: &str, n: usize, tokens_each: usize) -> Vec<AssistantMessage> {
        let mut group = tool_group(prefix, n);
        for message in group.iter_mut().skip(1) {
            let ContentPart::ToolResult { payload, .. } = &mut message.content[0] else {
                unreachable!("tool_group emits results after the call");
            };
            *payload = serde_json::Value::String(" a".repeat(tokens_each));
        }
        group
    }

    #[test]
    fn tail_selection_keeps_recent_whole_groups_within_the_tail_budget() {
        let mut messages = vec![heavy_msg("old", 30_000)];
        messages.extend(heavy_tool_group("g1", 3, 5_000));
        messages.push(heavy_msg("mid", 10_000));
        messages.extend(tool_group("g2", 2));
        let conversation = conversation(messages);

        let plan = plan(&conversation, VERBATIM_TAIL_MAX_TOKENS).expect("plan");

        // g2 + `mid` fit in 20k; g1 (~15k) does not, and it moves whole.
        assert_eq!(
            ids(&plan.messages),
            vec!["old", "g1asst", "g1res0", "g1res1", "g1res2"]
        );
        assert_eq!(plan.source_from_message_id, "old");
        assert_eq!(plan.source_to_message_id, "g1res2");
    }

    #[test]
    fn the_newest_group_is_kept_even_when_it_alone_exceeds_the_tail_budget() {
        let conversation = conversation(vec![heavy_msg("a", 100), heavy_msg("huge", 40_000)]);

        let plan = plan(&conversation, VERBATIM_TAIL_MAX_TOKENS).expect("plan");

        assert_eq!(ids(&plan.messages), vec!["a"]);
    }

    #[test]
    fn error_recovery_keeps_only_the_newest_group() {
        let mut messages = filler("f", 4);
        messages.extend(tool_group("g", 2));
        let conversation = conversation(messages);

        let plan = plan(&conversation, 0).expect("plan");

        assert_eq!(ids(&plan.messages), vec!["f0", "f1", "f2", "f3"]);
    }

    #[test]
    fn a_summary_alone_is_never_resummarized() {
        let messages = vec![
            summary_msg("s", &"x".repeat(24_000)),
            heavy_msg("only", 160_000),
        ];
        let conversation = RunConversation::from_provider_view_for_test(messages);

        assert!(should_auto_compact(&conversation, "", &[]));
        assert!(plan(&conversation, VERBATIM_TAIL_MAX_TOKENS).is_none());
        assert!(plan(&conversation, 0).is_none());
        assert_eq!(conversation.summary().map(|m| m.id.as_str()), Some("s"));
    }

    #[test]
    fn upsert_replaces_by_id_and_inserts_in_order_key_order() {
        let at = |order_key: i64, message: AssistantMessage| AssistantMessage {
            order_key,
            ..message
        };
        let mut conversation = conversation(vec![
            at(10, msg("a", MessageRole::User, vec![text("a")])),
            at(30, msg("c", MessageRole::User, vec![text("c")])),
        ]);

        conversation.upsert(at(20, msg("b", MessageRole::Assistant, vec![text("")])));
        conversation.upsert(at(
            20,
            msg("b", MessageRole::Assistant, vec![text("final")]),
        ));
        conversation.upsert(at(40, msg("d", MessageRole::Tool, vec![text("d")])));
        // The smaller id and equal wall-clock timestamp do not override the
        // later durable order key.
        conversation.upsert(at(50, msg("0", MessageRole::Tool, vec![text("0")])));

        assert_eq!(ids(conversation.messages()), vec!["a", "b", "c", "d", "0"]);
        assert!(
            matches!(&conversation.messages()[1].content[0], ContentPart::Text { text } if text == "final")
        );
        assert_token_cache_in_sync(&conversation);
    }

    /// A user row queued while a tool call is in flight is timestamped
    /// between the call and its results. It must land after the whole group,
    /// and it must never be summarized: the next request delivers it verbatim
    /// and marks it delivered by id, so a summary that swallowed it would have
    /// the model see it twice.
    #[test]
    fn a_row_queued_during_a_tool_call_lands_after_the_group_and_is_never_summarized() {
        let at = |created_at: i64, message: AssistantMessage| AssistantMessage {
            created_at,
            order_key: created_at,
            ..message
        };
        let mut group = tool_group("g", 1);
        let mut conversation = conversation(vec![
            at(10, heavy_msg("old", 30_000)),
            at(20, group.remove(0)),
            at(40, group.remove(0)),
            at(50, heavy_msg("huge", 40_000)),
        ]);

        conversation.refresh_pending(vec![at(
            30,
            msg("q", MessageRole::User, vec![text("queued")]),
        )]);
        assert_eq!(
            ids(conversation.messages()),
            vec!["old", "gasst", "gres0", "q", "huge"]
        );

        // `huge` alone exceeds the tail budget, so without the pending pin
        // the cut would fall right before it and swallow `q`.
        let plan = plan(&conversation, VERBATIM_TAIL_MAX_TOKENS).expect("plan");
        assert_eq!(ids(&plan.messages), vec!["old", "gasst", "gres0"]);

        conversation.apply_compaction("c", plan.messages.len(), summary_msg("s", "summary"));
        assert_eq!(ids(conversation.messages()), vec!["s", "q", "huge"]);
        assert_eq!(conversation.pending_ids(), vec!["q"]);
        assert_token_cache_in_sync(&conversation);
    }

    #[test]
    fn refresh_pending_applies_edits_arrivals_deletions_and_delivery() {
        let mut conversation = conversation(vec![AssistantMessage {
            created_at: 10,
            ..msg("u1", MessageRole::User, vec![text("hello")])
        }]);
        let q1 = AssistantMessage {
            created_at: 20,
            ..msg("q1", MessageRole::User, vec![text("queued")])
        };
        let q2 = AssistantMessage {
            created_at: 30,
            ..msg("q2", MessageRole::User, vec![text("second")])
        };

        conversation.refresh_pending(vec![q1.clone(), q2.clone()]);
        assert_eq!(ids(conversation.messages()), vec!["u1", "q1", "q2"]);
        assert_eq!(conversation.pending_ids(), vec!["q1", "q2"]);

        // q1 edited, q2 deleted by the user.
        let edited = AssistantMessage {
            content: vec![text("queued, edited")],
            ..q1.clone()
        };
        conversation.refresh_pending(vec![edited]);
        assert_eq!(ids(conversation.messages()), vec!["u1", "q1"]);
        assert!(
            matches!(&conversation.messages()[1].content[0], ContentPart::Text { text } if text == "queued, edited")
        );

        // Delivered by this run: no longer pending, but part of history.
        conversation.mark_delivered(&["q1".to_string()]);
        conversation.refresh_pending(Vec::new());
        assert_eq!(ids(conversation.messages()), vec!["u1", "q1"]);
        assert!(conversation.pending_ids().is_empty());
        assert_token_cache_in_sync(&conversation);
    }

    #[test]
    fn pending_changes_during_compaction_reach_the_next_request() {
        let mut conversation = conversation(vec![msg("old", MessageRole::User, vec![text("old")])]);
        let queued = AssistantMessage {
            created_at: 20,
            ..msg("queued", MessageRole::User, vec![text("before")])
        };
        let deleted = AssistantMessage {
            created_at: 30,
            ..msg("deleted", MessageRole::User, vec![text("delete me")])
        };
        conversation.refresh_pending(vec![queued.clone(), deleted]);

        conversation.apply_compaction("c", 1, summary_msg("summary", "older history"));
        let edited = AssistantMessage {
            content: vec![text("after")],
            ..queued
        };
        let arrived = AssistantMessage {
            created_at: 40,
            ..msg("arrived", MessageRole::User, vec![text("new")])
        };
        conversation.refresh_pending(vec![edited, arrived]);

        assert_eq!(
            ids(conversation.messages()),
            vec!["summary", "queued", "arrived"]
        );
        assert_eq!(conversation.pending_ids(), vec!["queued", "arrived"]);
        assert!(matches!(
            &conversation.messages()[1].content[0],
            ContentPart::Text { text } if text == "after"
        ));
        assert_token_cache_in_sync(&conversation);
    }

    fn completed_compaction(from: &str, to: &str, summary: &str) -> AssistantCompaction {
        AssistantCompaction {
            id: "c".to_string(),
            session_id: "s".to_string(),
            trigger: CompactionTrigger::Automatic,
            strategy: CompactionStrategy::LocalSummary,
            status: crate::assistant::types::CompactionStatus::Completed,
            source_from_message_id: Some(from.to_string()),
            source_to_message_id: Some(to.to_string()),
            summary_message_id: Some(summary.to_string()),
            created_run_id: None,
            protocol_id: "p".to_string(),
            model_id: "m".to_string(),
            input_message_count: 0,
            created_at: 0,
            completed_at: Some(0),
            error: None,
        }
    }

    /// `list_messages` returns a row queued during a tool call between the
    /// call and its results. Loading that history must join the group
    /// exactly as the run did when it fed the same rows one by one.
    #[test]
    fn from_history_joins_a_tool_group_split_by_a_queued_row_like_upsert_does() {
        let at = |created_at: i64, message: AssistantMessage| AssistantMessage {
            created_at,
            ..message
        };
        let mut group = tool_group("g", 2);
        let persisted = vec![
            at(10, msg("u", MessageRole::User, vec![text("ask")])),
            at(20, group.remove(0)),
            at(30, group.remove(0)),
            at(40, msg("q", MessageRole::User, vec![text("queued")])),
            at(50, group.remove(0)),
            at(60, msg("next", MessageRole::Assistant, vec![text("done")])),
        ];

        let loaded = conversation(persisted.clone());
        assert_eq!(
            ids(loaded.messages()),
            vec!["u", "gasst", "gres0", "gres1", "q", "next"]
        );
        assert_eq!(tool_groups(loaded.messages()), vec![0..1, 1..4, 4..5, 5..6]);
        assert_token_cache_in_sync(&loaded);

        let mut fed = conversation(Vec::new());
        for message in persisted {
            fed.upsert(message);
        }
        assert_eq!(ids(fed.messages()), ids(loaded.messages()));
        assert_token_cache_in_sync(&fed);
    }

    #[test]
    fn interleaved_assistant_does_not_detach_an_earlier_tool_result() {
        let messages = vec![
            tool_use_msg("a", &["x"]),
            msg("b", MessageRole::Assistant, vec![text("later")]),
            tool_result_msg("result", "x"),
        ];
        let joined = join_tool_groups(messages.clone());
        assert_eq!(ids(&joined), vec!["a", "result", "b"]);
        assert_eq!(tool_groups(&joined), vec![0..2, 2..3]);
        assert_eq!(ids(&join_tool_groups(joined.clone())), ids(&joined));

        let mut fed = conversation(Vec::new());
        for message in messages {
            fed.upsert(message);
        }
        assert_eq!(ids(fed.messages()), ids(&joined));
    }

    /// A cut lands after the last result of a group, so the compaction
    /// boundary can be a result timestamped after the queued row that
    /// followed it in view order. The boundary is resolved in view order:
    /// the queued row survives, the result does not resurface.
    #[test]
    fn from_history_resolves_the_compaction_boundary_in_joined_order() {
        let at = |created_at: i64, message: AssistantMessage| AssistantMessage {
            created_at,
            ..message
        };
        let mut group = tool_group("g", 1);
        let messages = vec![
            at(20, group.remove(0)),
            at(30, msg("q", MessageRole::User, vec![text("queued")])),
            at(40, group.remove(0)),
            at(50, msg("next", MessageRole::Assistant, vec![text("done")])),
            at(60, summary_msg("s", "summary")),
        ];

        let conversation = RunConversation::from_history(
            &messages,
            Some(&completed_compaction("gasst", "gres0", "s")),
        );
        assert_eq!(ids(conversation.messages()), vec!["s", "q", "next"]);
        assert_token_cache_in_sync(&conversation);
    }

    /// Restart reconstruction from stored rows: the standing summary leads,
    /// the boundary row and everything before it are gone, a stale summary
    /// stored after the boundary is filtered, and equal timestamps do not
    /// disturb the boundary lookup because it is by id.
    #[test]
    fn from_history_reconstructs_the_view_from_the_latest_completed_compaction() {
        let mut messages = filler("m", 4);
        messages.push(summary_msg("stale", "first pass"));
        messages.push(msg("m4", MessageRole::User, vec![text("five")]));
        messages.push(summary_msg("standing", "second pass"));
        messages.push(msg("m5", MessageRole::Assistant, vec![text("six")]));
        let compaction = completed_compaction("m0", "m3", "standing");

        let conversation = RunConversation::from_history(&messages, Some(&compaction));
        assert_eq!(ids(conversation.messages()), vec!["standing", "m4", "m5"]);
        assert_eq!(
            conversation.summary().map(|m| m.id.as_str()),
            Some("standing")
        );

        // A compaction whose rows are gone falls back to raw history.
        let orphan = AssistantCompaction {
            source_to_message_id: Some("missing".to_string()),
            ..compaction
        };
        let conversation = RunConversation::from_history(&messages, Some(&orphan));
        assert_eq!(
            ids(conversation.messages()),
            vec!["m0", "m1", "m2", "m3", "m4", "m5"]
        );
        assert!(conversation.summary().is_none());
    }

    // --- Summary requests: coverage, limits and the shared deadline ---------

    fn meta() -> CompactionMeta<'static> {
        CompactionMeta {
            session_id: "s",
            protocol_id: "openai",
            model_id: "m",
            trigger: CompactionTrigger::Automatic,
            run_id: None,
        }
    }

    /// `n` user messages of about `tokens` tokens, each carrying `fact-<i>`,
    /// then one newest message that always stays verbatim.
    fn facts(n: usize, tokens: usize) -> RunConversation {
        let mut messages: Vec<AssistantMessage> = (0..n)
            .map(|i| {
                msg(
                    &format!("m{i}"),
                    MessageRole::User,
                    vec![text(&format!("fact-{i}{}", " a".repeat(tokens)))],
                )
            })
            .collect();
        messages.push(msg("newest", MessageRole::User, vec![text("newest")]));
        conversation(messages)
    }

    fn unit_cost(conversation: &RunConversation, id: &str) -> usize {
        let message = conversation
            .messages()
            .iter()
            .find(|message| message.id == id)
            .unwrap();
        rendered_message_tokens(message)
    }

    /// An allowance that holds three of `facts(_, 200)`'s messages per
    /// request after the first, with a carried summary like `carry-1`.
    fn three_per_request(conversation: &RunConversation) -> usize {
        let unit = (0..9)
            .map(|i| unit_cost(conversation, &format!("m{i}")))
            .max()
            .unwrap();
        fixed_request_tokens(Some("carry-1")) + 3 * unit + 2
    }

    type Recorded = std::sync::Arc<std::sync::Mutex<Vec<(Vec<String>, String)>>>;

    /// Records each request's rows and text; answers `carry-<n>`.
    fn recorder(
        recorded: &Recorded,
    ) -> impl FnMut(SummaryChunk) -> std::future::Ready<Result<String, CompactionError>> {
        let recorded = recorded.clone();
        move |chunk| {
            let mut recorded = recorded.lock().unwrap();
            recorded.push((
                chunk.messages.iter().map(|m| m.id.clone()).collect(),
                chunk.request_text,
            ));
            std::future::ready(Ok(format!("carry-{}", recorded.len())))
        }
    }

    fn until(deadline: Instant) -> Interrupts {
        Interrupts {
            cancel: CancellationToken::new(),
            deadline,
        }
    }

    fn no_interrupts() -> Interrupts {
        until(Instant::now() + ATTEMPT_DEADLINE)
    }

    fn sized(conversation: &mut RunConversation, len: usize) -> usize {
        conversation
            .rendered_prefix_tokens(len, &no_interrupts())
            .unwrap()
    }

    fn auto_check(conversation: &mut RunConversation, budget: &CompactionBudget) -> AutoCheck {
        auto_compaction_check(conversation, budget, &no_interrupts()).unwrap()
    }

    #[test]
    fn packing_respects_rooms_and_the_request_limit() {
        assert_eq!(pack_units(&[3, 3, 3], 6, 6, 3), Some(vec![2, 3]));
        assert_eq!(pack_units(&[3, 3, 3], 9, 1, 3), Some(vec![3]));
        assert_eq!(pack_units(&[3, 3, 3], 8, 3, 3), Some(vec![2, 3]));
        assert_eq!(pack_units(&[3, 3, 3, 3], 3, 3, 3), None, "a fourth request");
        assert_eq!(pack_units(&[3, 7], 10, 6, 3), Some(vec![2]));
        assert_eq!(
            pack_units(&[3, 7], 3, 6, 3),
            None,
            "a unit larger than its request"
        );
        assert_eq!(pack_units(&[], 0, 0, 0), Some(vec![]));
    }

    #[tokio::test]
    async fn three_requests_cover_every_row_in_order_and_carry_each_summary() {
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .expect("eligible");
        let recorded = Recorded::default();

        let prepared = job
            .prepare(meta(), &no_interrupts(), recorder(&recorded))
            .await
            .expect("three requests fit");

        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        let covered: Vec<String> = recorded.iter().flat_map(|(ids, _)| ids.clone()).collect();
        let expected: Vec<String> = (0..9).map(|i| format!("m{i}")).collect();
        assert_eq!(covered, expected, "every eligible row once, in order");
        for (i, (_, request)) in recorded.iter().enumerate() {
            assert!(request_tokens(request) <= allowance, "request {i} over S");
            if i == 0 {
                assert!(request.starts_with(TRANSCRIPT_HEADER));
            } else {
                assert!(request.starts_with(CARRY_HEADER));
                assert!(request.contains(&format!("carry-{i}")), "request {i}");
            }
        }
        for fact in ["fact-0", "fact-4", "fact-8"] {
            let holders = recorded.iter().filter(|(_, r)| r.contains(fact)).count();
            assert_eq!(holders, 1, "{fact} reaches exactly one request");
        }
        assert_eq!(prepared.source_from_message_id, "m0");
        assert_eq!(prepared.source_to_message_id, "m8");
        assert_eq!(prepared.consumed, 9);
        assert!(prepared.summary_text.ends_with("\n\ncarry-3"));
        assert!(prepared.summary_text.starts_with(SUMMARY_MESSAGE_PREAMBLE));
    }

    #[tokio::test]
    async fn the_standing_summary_and_whole_tool_groups_stay_together() {
        let mut messages = vec![summary_msg("standing", "earlier facts")];
        messages.extend(tool_group("a", 2));
        messages.extend(tool_group("b", 3));
        messages.push(msg("newest", MessageRole::User, vec![text("newest")]));
        let conversation = RunConversation::from_provider_view_for_test(messages);
        // Room for the first unit (summary and first group) alone, so the
        // second group needs its own request.
        let first_unit: usize = ["standing", "aasst", "ares0", "ares1"]
            .iter()
            .map(|id| unit_cost(&conversation, id))
            .sum();
        let allowance = fixed_request_tokens(None) + first_unit + 2;
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .expect("eligible");
        let recorded = Recorded::default();
        job.prepare(meta(), &no_interrupts(), recorder(&recorded))
            .await
            .unwrap();
        let recorded = recorded.lock().unwrap();
        let requests: Vec<Vec<String>> = recorded.iter().map(|(ids, _)| ids.clone()).collect();
        assert_eq!(
            requests,
            vec![
                vec!["standing", "aasst", "ares0", "ares1"],
                vec!["basst", "bres0", "bres1", "bres2"],
            ]
        );
    }

    #[tokio::test]
    async fn a_fourth_request_or_an_oversized_group_fails_before_any_call() {
        let conversation = facts(12, 200);
        let allowance = three_per_request(&conversation);
        assert_eq!(
            SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts()).err(),
            Some(CompactionFailureKind::HistoryTooLarge.into())
        );

        let conversation = facts(1, 2_000);
        let allowance = fixed_request_tokens(None) + 1_000;
        assert_eq!(
            SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts()).err(),
            Some(CompactionFailureKind::HistoryTooLarge.into())
        );

        assert_eq!(
            SummaryJob::new(&conversation, 0, None, None, &no_interrupts()).err(),
            Some(CompactionFailureKind::InsufficientRoom.into())
        );
        assert_eq!(
            SummaryJob::new(
                &conversation,
                0,
                Some(fixed_request_tokens(None)),
                None,
                &no_interrupts()
            )
            .err(),
            Some(CompactionFailureKind::InsufficientRoom.into())
        );
    }

    #[tokio::test]
    async fn a_request_of_exactly_s_is_sent_and_one_token_more_is_not() {
        let conversation = facts(1, 300);
        let entry = render_message(&conversation.messages()[0]);
        let exact = request_tokens(&chunk_request_text(None, &[entry]));

        let recorded = Recorded::default();
        let job = SummaryJob::new(&conversation, 0, Some(exact), None, &no_interrupts())
            .unwrap()
            .unwrap();
        job.prepare(meta(), &no_interrupts(), recorder(&recorded))
            .await
            .expect("a request of exactly S fits");
        assert_eq!(recorded.lock().unwrap().len(), 1);

        let recorded = Recorded::default();
        let result =
            match SummaryJob::new(&conversation, 0, Some(exact - 1), None, &no_interrupts()) {
                Ok(job) => job
                    .unwrap()
                    .prepare(meta(), &no_interrupts(), recorder(&recorded))
                    .await
                    .err(),
                Err(kind) => Some(kind),
            };
        assert_eq!(result, Some(CompactionFailureKind::HistoryTooLarge.into()));
        assert!(recorded.lock().unwrap().is_empty(), "nothing was paid for");
    }

    #[tokio::test]
    async fn a_carried_summary_that_leaves_no_room_stops_the_attempt() {
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .unwrap();
        let mut calls = 0;
        let result = job
            .prepare(meta(), &no_interrupts(), |_| {
                calls += 1;
                // Far larger than S, with too few requests left to shorten
                // it and still cover the six remaining rows.
                std::future::ready(Ok("word ".repeat(4_000)))
            })
            .await;
        assert_eq!(
            result.err(),
            Some(CompactionFailureKind::SummaryTooLarge.into())
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn complete_summary_bodies_are_kept_at_any_size_and_never_cut() {
        // Far above the former 20,000-byte instruction and 24,000-byte limit.
        let large = "a".repeat(100_000);
        assert_eq!(checked_summary_body(&large), Ok(large.clone()));
        let euros = "\u{20ac}".repeat(30_000);
        assert_eq!(
            checked_summary_body(&format!("  {euros}\n")),
            Ok(euros.clone())
        );
        assert_eq!(
            checked_summary_body(" \n "),
            Err(CompactionError::Failed(CompactionFailureKind::SummaryEmpty))
        );
    }

    /// `n` copies of `word`, space separated, with no surrounding whitespace.
    fn words(word: &str, n: usize) -> String {
        vec![word; n].join(" ")
    }

    /// Requests and their texts as sent; answers each with the next reply.
    fn scripted(
        sent: &Recorded,
        replies: Vec<Result<String, CompactionError>>,
    ) -> impl FnMut(SummaryChunk) -> std::future::Ready<Result<String, CompactionError>> {
        let sent = sent.clone();
        let mut replies = replies.into_iter();
        move |chunk| {
            sent.lock().unwrap().push((
                chunk.messages.iter().map(|m| m.id.clone()).collect(),
                chunk.request_text,
            ));
            std::future::ready(replies.next().expect("a scripted reply"))
        }
    }

    /// A one-request job over `facts(2, 50)` whose turn holds the stored
    /// summary of `body` and the retained rows with `spare` tokens left.
    fn one_request_job(body: &str, spare: isize) -> SummaryJob {
        let conversation = facts(2, 50);
        let mut job = SummaryJob::new(
            &conversation,
            0,
            Some(FALLBACK_STANDALONE_ALLOWANCE),
            None,
            &no_interrupts(),
        )
        .unwrap()
        .unwrap();
        assert!(job.retained_tokens > 0, "the newest row stays verbatim");
        let needed =
            text_tokens(&summary_message_text(body)) + MESSAGE_FRAMING_TOKENS + job.retained_tokens;
        job.message_budget = Some(needed.checked_add_signed(spare).unwrap());
        job
    }

    fn stored_body(prepared: &PreparedCompaction) -> &str {
        prepared
            .summary_text
            .strip_prefix(&format!("{SUMMARY_MESSAGE_PREAMBLE}\n\n"))
            .unwrap()
    }

    #[tokio::test]
    async fn a_complete_summary_that_fits_the_turn_is_kept_at_any_size() {
        let first = words("fits", 20_000);
        let sent = Recorded::default();
        for job in [
            one_request_job(&first, 0),
            // No known turn budget: nothing to compare against.
            SummaryJob::new(
                &facts(2, 50),
                0,
                Some(FALLBACK_STANDALONE_ALLOWANCE),
                None,
                &no_interrupts(),
            )
            .unwrap()
            .unwrap(),
        ] {
            sent.lock().unwrap().clear();
            let prepared = job
                .prepare(
                    meta(),
                    &no_interrupts(),
                    scripted(&sent, vec![Ok(first.clone())]),
                )
                .await
                .unwrap();
            assert_eq!(stored_body(&prepared), first);
            assert_eq!(sent.lock().unwrap().len(), 1, "no shortening request");
        }
    }

    /// One token over the turn budget sends one shortening request; its
    /// result is kept even when larger than the first, with no further gate.
    #[tokio::test]
    async fn a_summary_over_the_turn_is_shortened_once_and_the_second_is_kept() {
        let first = words("first", 20_000);
        let second = words("second", 30_000);
        let sent = Recorded::default();
        let replies = vec![Ok(first.clone()), Ok(second.clone())];
        let prepared = one_request_job(&first, -1)
            .prepare(meta(), &no_interrupts(), scripted(&sent, replies))
            .await
            .unwrap();
        assert_eq!(stored_body(&prepared), second);
        assert_eq!(prepared.source_to_message_id, "m1", "coverage is unchanged");
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let (rows, text) = &sent[1];
        assert!(rows.is_empty(), "the shortening request carries no rows");
        assert_eq!(text, &format!("{SHORTEN_HEADER}{first}"));
    }

    #[tokio::test]
    async fn a_shortening_that_cannot_run_or_fails_keeps_the_first_summary() {
        let first = words("first", 20_000);
        let failures: [Result<String, CompactionError>; 4] = [
            Err(CompactionFailureKind::ProviderError.into()),
            Err(CompactionFailureKind::SummaryIncomplete.into()),
            Err(CompactionFailureKind::TimedOut.into()),
            Ok(" \n ".to_string()),
        ];
        for failure in failures {
            let sent = Recorded::default();
            let replies = vec![Ok(first.clone()), failure.clone()];
            let prepared = one_request_job(&first, -1)
                .prepare(meta(), &no_interrupts(), scripted(&sent, replies))
                .await
                .unwrap_or_else(|error| panic!("{failure:?}: {error:?}"));
            assert_eq!(stored_body(&prepared), first, "{failure:?}");
            assert_eq!(sent.lock().unwrap().len(), 2);
        }

        // The whole shortening request does not fit S: nothing is sent.
        let mut job = one_request_job(&first, -1);
        let shortening = request_tokens(&format!("{SHORTEN_HEADER}{first}"));
        job.standalone_allowance = shortening - 1;
        let sent = Recorded::default();
        let prepared = job
            .prepare(
                meta(),
                &no_interrupts(),
                scripted(&sent, vec![Ok(first.clone())]),
            )
            .await
            .unwrap();
        assert_eq!(stored_body(&prepared), first);
        assert_eq!(sent.lock().unwrap().len(), 1);

        // Every request of the attempt was spent covering the history.
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let job = SummaryJob::new(&conversation, 0, Some(allowance), Some(1), &no_interrupts())
            .unwrap()
            .unwrap();
        let recorded = Recorded::default();
        let prepared = job
            .prepare(meta(), &no_interrupts(), recorder(&recorded))
            .await
            .unwrap();
        assert_eq!(stored_body(&prepared), "carry-3");
        assert_eq!(recorded.lock().unwrap().len(), MAX_SUMMARY_REQUESTS);
    }

    #[tokio::test]
    async fn stop_supersession_or_a_storage_failure_while_shortening_ends_the_attempt() {
        let first = words("first", 20_000);
        for error in [
            CompactionError::Cancelled,
            CompactionFailureKind::Superseded.into(),
            CompactionFailureKind::Internal.into(),
        ] {
            let sent = Recorded::default();
            let replies = vec![Ok(first.clone()), Err(error)];
            let result = one_request_job(&first, -1)
                .prepare(meta(), &no_interrupts(), scripted(&sent, replies))
                .await;
            assert_eq!(result.err(), Some(error));
        }
    }

    /// Shortening must finish 30 s before the deadline, leaving time to
    /// commit; later, the first summary is kept. Virtual time.
    #[tokio::test(start_paused = true)]
    async fn shortening_leaves_time_to_commit_the_first_summary() {
        let first = words("first", 20_000);
        let job = one_request_job(&first, -1);
        let available = ATTEMPT_DEADLINE - COMMIT_RESERVE;
        for (secs, kept) in [
            (available.as_secs() - 1, "second"),
            (available.as_secs() + 1, "first"),
        ] {
            let started = Instant::now();
            let first = first.clone();
            let prepared = job
                .prepare(meta(), &until(started + ATTEMPT_DEADLINE), |chunk| {
                    let first = first.clone();
                    async move {
                        if chunk.index == 0 {
                            return Ok(first);
                        }
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                        Ok("second".to_string())
                    }
                })
                .await
                .unwrap();
            assert!(stored_body(&prepared).starts_with(kept), "{secs} s");
            assert!(started.elapsed() <= available, "{secs} s");
        }
    }

    /// A job over `facts(4, 200)` whose first request covers three rows,
    /// and the smallest carried summary leaving the fourth no room, which a
    /// shortening request can still hold.
    fn carry_job() -> (SummaryJob, String) {
        let conversation = facts(4, 200);
        let allowance = fixed_request_tokens(None) + 3 * unit_cost(&conversation, "m0") + 3;
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .unwrap();
        let oversized = (1..)
            .map(|n| words("carry", n))
            .find(|carry| {
                job.next_request(Some(carry.as_str()), 3, &no_interrupts())
                    .unwrap()
                    .is_none()
            })
            .unwrap();
        assert!(request_tokens(&format!("{SHORTEN_HEADER}{oversized}")) <= allowance);
        (job, oversized)
    }

    /// A carried summary leaving the next whole unit no room is shortened
    /// once when the remaining requests can still cover the rest.
    #[tokio::test]
    async fn a_carried_summary_without_room_is_shortened_once_then_the_rest_is_covered() {
        let (job, oversized) = carry_job();
        let sent = Recorded::default();
        let replies = vec![
            Ok(oversized.clone()),
            Ok("short".to_string()),
            Ok("final".to_string()),
        ];
        let prepared = job
            .prepare(meta(), &no_interrupts(), scripted(&sent, replies))
            .await
            .unwrap();
        assert_eq!(stored_body(&prepared), "final");
        assert_eq!(prepared.source_to_message_id, "m3");
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), MAX_SUMMARY_REQUESTS);
        assert_eq!(sent[0].0, vec!["m0", "m1", "m2"]);
        assert_eq!(sent[1].1, format!("{SHORTEN_HEADER}{oversized}"));
        assert_eq!(sent[2].0, vec!["m3"]);
        assert!(sent[2]
            .1
            .starts_with(&format!("{CARRY_HEADER}short{CARRY_CONTINUES}")));
    }

    /// Still too large after the one shortening, or no request left to
    /// shorten it and cover the rest: the attempt fails, storing nothing.
    #[tokio::test]
    async fn a_carried_summary_that_still_leaves_no_room_fails_the_attempt() {
        let (job, oversized) = carry_job();
        let sent = Recorded::default();
        let replies = vec![Ok(oversized.clone()), Ok(oversized.clone())];
        let result = job
            .prepare(meta(), &no_interrupts(), scripted(&sent, replies))
            .await;
        assert_eq!(
            result.err(),
            Some(CompactionFailureKind::SummaryTooLarge.into())
        );
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    /// Two 250 s requests and a third that needs 101 s overrun the shared
    /// 600 s; 99 s does not. Virtual time.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_is_shared_by_every_request_of_an_attempt() {
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .unwrap();
        for (third, succeeds) in [(99, true), (101, false)] {
            let started = Instant::now();
            let result = job
                .prepare(meta(), &until(started + ATTEMPT_DEADLINE), |chunk| {
                    let secs = if chunk.index < 2 { 250 } else { third };
                    async move {
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                        Ok(format!("carry-{}", chunk.index))
                    }
                })
                .await;
            if succeeds {
                assert!(result.is_ok(), "{third} s: {:?}", result.err());
            } else {
                assert_eq!(
                    result.err(),
                    Some(CompactionFailureKind::TimedOut.into()),
                    "{third} s"
                );
                assert_eq!(started.elapsed(), ATTEMPT_DEADLINE, "stops at the deadline");
            }
        }
    }

    #[tokio::test]
    async fn a_cancelled_request_ends_the_attempt() {
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .unwrap();
        let mut calls = 0;
        let result = job
            .prepare(meta(), &no_interrupts(), |_| {
                calls += 1;
                std::future::ready(Err(CompactionError::Cancelled))
            })
            .await;
        assert_eq!(result.err(), Some(CompactionError::Cancelled));
        assert_eq!(calls, 1);
    }

    /// Stop and the deadline end the real preparation (rendering, packing,
    /// recounting), not only a pending request: Stop during the first reply
    /// leaves the second request unprepared and unsent, and either one
    /// already in force ends the attempt before any row is rendered.
    #[tokio::test]
    async fn stop_or_expiry_ends_preparation_before_the_next_request() {
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let interrupts = no_interrupts();
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &interrupts)
            .unwrap()
            .unwrap();
        let mut calls = 0;
        let result = job
            .prepare(meta(), &interrupts, |_| {
                calls += 1;
                interrupts.cancel.cancel();
                std::future::ready(Ok("carry".to_string()))
            })
            .await;
        assert_eq!(result.err(), Some(CompactionError::Cancelled));
        assert_eq!(calls, 1, "the second request is never sent");

        let stopped = no_interrupts();
        stopped.cancel.cancel();
        let expired = until(Instant::now());
        for (interrupts, error) in [
            (stopped, CompactionError::Cancelled),
            (expired, CompactionFailureKind::TimedOut.into()),
        ] {
            assert_eq!(
                SummaryJob::new(&conversation, 0, Some(allowance), None, &interrupts).err(),
                Some(error)
            );
        }
    }

    /// A deadline that passes while a request's synchronous preparation
    /// blocks its thread wins before the request is polled again, so the
    /// request is never sent. Another worker fires the timer meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deadline_passed_during_blocking_preparation_sends_nothing() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let conversation = facts(9, 200);
        let allowance = three_per_request(&conversation);
        let job = SummaryJob::new(&conversation, 0, Some(allowance), None, &no_interrupts())
            .unwrap()
            .unwrap();
        let sent = AtomicBool::new(false);
        let sent = &sent;
        let result = job
            .prepare(
                meta(),
                &until(Instant::now() + Duration::from_millis(50)),
                move |_| async move {
                    std::thread::sleep(Duration::from_millis(200));
                    tokio::task::yield_now().await;
                    sent.store(true, Ordering::SeqCst);
                    Ok("summary".to_string())
                },
            )
            .await;
        assert_eq!(result.err(), Some(CompactionFailureKind::TimedOut.into()));
        assert!(!sent.load(Ordering::SeqCst));
    }

    #[test]
    fn rendering_drops_thinking_and_pixels_and_points_clipped_values_to_their_source() {
        let message = msg(
            "row-7",
            MessageRole::Assistant,
            vec![
                ContentPart::Thinking {
                    text: "private reasoning".into(),
                    signature: None,
                },
                ContentPart::Image {
                    id: "img".into(),
                    path: "/tmp/x.png".into(),
                    media_type: "image/png".into(),
                    filename: None,
                    width: None,
                    height: None,
                },
                ContentPart::ToolUse {
                    tool_call_id: "c".into(),
                    provider_call_id: None,
                    tool_name: "probe".into(),
                    arguments: serde_json::json!({ "big": "€".repeat(2_000) }),
                    thought_signature: None,
                },
            ],
        );
        let rendered = render_message(&message);
        assert!(rendered.starts_with("[assistant message row-7]\n"));
        assert!(!rendered.contains("private reasoning"));
        assert!(rendered.contains("[image]"));
        assert!(!rendered.contains("x.png"));
        assert!(rendered.contains("...[clipped; full value in source message row-7]"));
    }

    fn agent_ref() -> Box<AgentRefSnapshot> {
        Box::new(AgentRefSnapshot {
            workspace_agent_id: "agent-1".into(),
            agent_definition_id: None,
            display_name: "Manager".into(),
            is_default: true,
            avatar: None,
        })
    }

    fn agent_origin() -> MessageOrigin {
        MessageOrigin::Agent {
            agent: agent_ref(),
            session_id: None,
            run_id: None,
            reply_address: Some("workspace".into()),
        }
    }

    #[test]
    fn rendering_labels_automated_messages_with_their_origin() {
        let origins = [
            agent_origin(),
            MessageOrigin::Task {
                task_id: "task-1".into(),
                agent: agent_ref(),
                title: "Review".into(),
                cycle_no: 1,
                status: TaskStatus::Completed,
            },
            MessageOrigin::Workspace {
                workspace_id: "ws-1".into(),
                title: "Reviews".into(),
            },
            MessageOrigin::WorkspaceTask {
                workspace_id: "ws-1".into(),
                workspace_title: "Reviews".into(),
                task_id: "task-1".into(),
                title: "Review".into(),
                cycle_no: 1,
                status: TaskStatus::Completed,
            },
        ];
        for origin in origins {
            let mut message = msg("row-7", MessageRole::User, vec![text("hold")]);
            message.origin = origin;
            let header = render_origin_header(&message.origin).unwrap();
            assert_eq!(
                render_message(&message),
                format!("[automated message row-7]\n{header}\nhold")
            );
        }
    }

    #[test]
    fn rendering_labels_other_rows_with_their_role() {
        assert_eq!(
            render_message(&msg("row-7", MessageRole::User, vec![text("hold")])),
            "[user message row-7]\nhold"
        );
        assert_eq!(
            render_message(&summary_msg("row-8", "earlier")),
            format!(
                "[system message row-8]\n{}",
                summary_message_text("earlier")
            )
        );
    }

    /// The 200,000-token fallback at each boundary: the turn trigger with no
    /// system prompt or tools, the rendered guard on a route whose turn
    /// trigger is far away, and the assembled summary request against S.
    #[tokio::test]
    async fn fallback_boundaries_are_exact() {
        let fallback = CompactionBudget::new(
            FALLBACK_TURN_ALLOWANCE,
            Some(FALLBACK_STANDALONE_ALLOWANCE),
            "",
            &[],
        );
        for (estimate, due) in [(159_999, false), (160_000, true), (160_001, true)] {
            // One message costs its text plus four.
            let mut conversation = conversation(vec![heavy_msg("one", estimate - 4)]);
            assert_eq!(conversation.estimated_tokens(), estimate);
            let expected = if due {
                AutoCheck::Due
            } else {
                AutoCheck::NotDue
            };
            assert_eq!(
                auto_check(&mut conversation, &fallback),
                expected,
                "{estimate}"
            );
        }

        // Only the oldest row is eligible; the newest stays in the tail.
        let guard_case =
            |old: usize| conversation(vec![heavy_msg("old", old), heavy_msg("newest", 19_900)]);
        let overhead = {
            let mut probe = guard_case(1_000);
            fixed_request_tokens(None) + sized(&mut probe, 1) - 1_000
        };
        let wide_turn =
            CompactionBudget::new(1_000_000, Some(FALLBACK_STANDALONE_ALLOWANCE), "", &[]);
        assert_eq!(wide_turn.rendered_trigger(), Some(165_255));
        for (rendered, due) in [(165_254, false), (165_255, true), (165_256, true)] {
            let mut conversation = guard_case(rendered - overhead);
            assert_eq!(
                fixed_request_tokens(None) + sized(&mut conversation, 1),
                rendered
            );
            assert!(conversation.estimated_tokens() < wide_turn.turn_trigger().unwrap());
            let expected = if due {
                AutoCheck::Due
            } else {
                AutoCheck::NotDue
            };
            assert_eq!(
                auto_check(&mut conversation, &wide_turn),
                expected,
                "{rendered}"
            );
        }

        // The whole assembled request against S = 183,616.
        let request_of = |tokens: usize| {
            let conversation = facts(1, tokens);
            let entry = render_message(&conversation.messages()[0]);
            (
                conversation,
                request_tokens(&chunk_request_text(None, &[entry])),
            )
        };
        let base = request_of(1_000).1 - 1_000;
        for (size, sent) in [(183_616, true), (183_617, false)] {
            let (conversation, request) = request_of(size - base);
            assert_eq!(request, size);
            let recorded = Recorded::default();
            let result = match SummaryJob::new(
                &conversation,
                0,
                Some(FALLBACK_STANDALONE_ALLOWANCE),
                None,
                &no_interrupts(),
            ) {
                Ok(job) => job
                    .unwrap()
                    .prepare(meta(), &no_interrupts(), recorder(&recorded))
                    .await
                    .err(),
                Err(kind) => Some(kind),
            };
            if sent {
                assert_eq!(result, None);
                assert_eq!(recorded.lock().unwrap().len(), 1);
            } else {
                assert_eq!(result, Some(CompactionFailureKind::HistoryTooLarge.into()));
                assert!(recorded.lock().unwrap().is_empty(), "nothing was paid for");
            }
        }
    }

    /// Eligible rows that render to 90% of S compact early, even far below
    /// the turn trigger; one token less does not.
    #[test]
    fn the_rendered_guard_fires_at_ninety_percent_of_s() {
        let mut messages: Vec<AssistantMessage> =
            (0..4).map(|i| heavy_msg(&format!("old{i}"), 500)).collect();
        messages.push(heavy_msg("newest", 25_000));
        let mut conversation = conversation(messages);
        let rendered = fixed_request_tokens(None) + sized(&mut conversation, 4);
        // ceil(0.9 * s) == rendered for this s, and rendered + 1 for s + 1.
        let s = rendered * 10 / 9;
        let budget = |s| CompactionBudget::new(10_000_000, Some(s), "", &[]);
        assert_eq!(budget(s).rendered_trigger(), Some(rendered));
        assert_eq!(budget(s + 1).rendered_trigger(), Some(rendered + 1));
        assert!(conversation.estimated_tokens() < budget(s).turn_trigger().unwrap());

        assert_eq!(auto_check(&mut conversation, &budget(s)), AutoCheck::Due);
        assert_eq!(
            auto_check(&mut conversation, &budget(s + 1)),
            AutoCheck::NotDue
        );
        // No room for history at all is reported, not looped on.
        let fixed = "word ".repeat(100);
        let no_room = CompactionBudget::new(text_tokens(&fixed), Some(s), &fixed, &[]);
        assert_eq!(auto_check(&mut conversation, &no_room), AutoCheck::NoRoom);
    }

    /// Stop or expiry while the rendered guard counts rows ends the check
    /// after the row being counted, even where the verdict would be
    /// `NotDue`, and keeps the counts already made.
    #[test]
    fn an_interrupted_rendered_guard_reports_it_and_keeps_its_counts() {
        let messages = || {
            let mut messages: Vec<AssistantMessage> =
                (0..4).map(|i| heavy_msg(&format!("old{i}"), 500)).collect();
            messages.push(heavy_msg("newest", 25_000));
            messages
        };
        let mut reference = conversation(messages());
        let prefix = sized(&mut reference, 4);
        let s = (fixed_request_tokens(None) + prefix) * 10 / 9 + 1;
        let below_guard = CompactionBudget::new(10_000_000, Some(s), "", &[]);
        assert!(reference.estimated_tokens() < below_guard.turn_trigger().unwrap());
        assert_eq!(auto_check(&mut reference, &below_guard), AutoCheck::NotDue);

        let mut conversation = conversation(messages());
        let stopped = no_interrupts();
        stopped.cancel.cancel();
        let check = |conversation: &mut RunConversation, interrupts: &Interrupts| {
            auto_compaction_check(conversation, &below_guard, interrupts)
        };
        assert_eq!(
            check(&mut conversation, &stopped),
            Err(CompactionError::Cancelled)
        );
        assert_eq!(
            check(&mut conversation, &until(Instant::now())),
            Err(CompactionFailureKind::TimedOut.into())
        );
        // Each interrupted scan counted one more row and kept its count.
        for (index, message) in conversation.messages().iter().enumerate() {
            let expected = (index < 2).then(|| reference.cached_rendered_tokens(message).unwrap());
            assert_eq!(conversation.cached_rendered_tokens(message), expected);
        }
        assert_eq!(
            auto_check(&mut conversation, &below_guard),
            AutoCheck::NotDue
        );
        assert_eq!(sized(&mut conversation, 4), prefix);
    }

    #[test]
    fn the_rendered_cost_cache_follows_row_changes() {
        let mut conversation = conversation(filler("f", 4));
        let before = sized(&mut conversation, 2);
        let mut edited = conversation.messages()[0].clone();
        edited.content = vec![text(&" longer".repeat(50))];
        conversation.upsert(edited.clone());
        let after = sized(&mut conversation, 2);
        assert_eq!(
            after - before,
            rendered_message_tokens(&edited) - unit_cost_of(&filler("f", 1)[0])
        );
    }

    fn unit_cost_of(message: &AssistantMessage) -> usize {
        rendered_message_tokens(message)
    }

    #[test]
    fn summary_message_text_includes_recovery_guidance() {
        let out = summary_message_text("the summary body");
        assert!(out.contains("the summary body"));
        assert!(out.contains(".clai/memory/"));
        assert!(out.contains(".clai/data.sqlite"));
        assert!(out.contains("history_query"));
    }

    // --- R-comp.6: context-limit failure text ---------------------------------

    #[test]
    fn context_limit_message_without_an_attempt_advises_compacting() {
        let text = context_limit_failure_message("Codex", &CompactionAttempt::NotAttempted);
        assert!(text.starts_with("Codex could not complete"), "{text}");
        assert!(
            text.contains("Run `/compact` or start a new thread"),
            "{text}"
        );
    }

    #[test]
    fn context_limit_message_reports_a_history_that_cannot_shrink() {
        let text =
            context_limit_failure_message("The request", &CompactionAttempt::NothingToCompact);
        assert!(text.contains("found nothing it could summarize"), "{text}");
        assert!(text.contains("start a new thread"), "{text}");
        assert!(
            !text.contains("Run `/compact` or"),
            "compacting again cannot help, so it must not be the advice: {text}"
        );
    }

    #[test]
    fn context_limit_message_names_the_compaction_failure_category() {
        // Before R-comp.6 the summariser error was `warn!`-and-dropped; the
        // run now names what failed, as a fixed category sentence.
        let kind = CompactionFailureKind::TimedOut;
        let text = context_limit_failure_message(
            "The request",
            &CompactionAttempt::Failed(kind.message().to_string()),
        );
        assert!(text.contains("Automatic compaction failed"), "{text}");
        assert!(text.contains(kind.message()), "{text}");
        assert!(text.contains("start a new thread"), "{text}");
        assert!(!text.contains("Provider error"), "{text}");
    }

    #[test]
    fn a_successful_compaction_clears_an_earlier_failure() {
        // A transient summariser error followed by a compaction that worked:
        // the history did shrink, so blaming compaction would be misdirection.
        let mut attempt = CompactionAttempt::NotAttempted;
        attempt.record_failure(CompactionFailureKind::ProviderError.message());
        attempt.record_success();
        let text = context_limit_failure_message("The request", &attempt);
        assert!(
            !text.contains("failed"),
            "compaction later succeeded: {text}"
        );
        assert!(
            text.contains("Run `/compact` or start a new thread"),
            "{text}"
        );
    }

    #[test]
    fn attempt_keeps_the_first_failure_and_never_downgrades_it() {
        let mut attempt = CompactionAttempt::NotAttempted;
        attempt.record_nothing_to_compact();
        assert_eq!(attempt, CompactionAttempt::NothingToCompact);

        attempt.record_failure("first");
        attempt.record_failure("second");
        attempt.record_nothing_to_compact();
        assert_eq!(
            attempt,
            CompactionAttempt::Failed("first".to_string()),
            "the earliest failure is the one that let the context grow"
        );
    }

    /// DB-backed run-flow tests against a real migrated sqlite pool (same
    /// harness `repository_tests` uses). The API and CLI turn loops need a
    /// Tauri app handle, so the data flow they perform is driven here through
    /// the same repository writes and `RunConversation` calls.
    mod run_flow {
        use super::super::*;
        use super::{
            agent_origin, compact_with, ids, meta, no_interrupts, plan, recorder, text,
            tool_result_msg, tool_use_msg, Recorded,
        };
        use crate::assistant::compaction_budget::FALLBACK_STANDALONE_ALLOWANCE;
        use crate::assistant::repository;
        use crate::assistant::repository::{
            complete_compaction, create_compaction, create_message, create_run, create_session,
            create_user_message_with_content,
        };
        use crate::assistant::signals::{
            consume, delete_pending_user_message, edit_pending_user_message, insert_event,
            list_open_content, NewEvent, SignalKind,
        };
        use crate::assistant::types::SessionContext;
        use crate::db::test_support::workspace_pool;
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::{Arc, Mutex};

        /// Rows written back-to-back share a millisecond; stamp strictly
        /// increasing timestamps so the tests can assert on `created_at`.
        static CLOCK: AtomicI64 = AtomicI64::new(1_000_000);

        async fn stamp(pool: &crate::db::DbPool, message: AssistantMessage) -> AssistantMessage {
            let created_at = CLOCK.fetch_add(1_000, Ordering::SeqCst);
            sqlx::query("UPDATE assistant_messages SET created_at = ? WHERE id = ?")
                .bind(created_at)
                .bind(&message.id)
                .execute(pool)
                .await
                .unwrap();
            AssistantMessage {
                created_at,
                ..message
            }
        }

        fn sample_context() -> SessionContext {
            SessionContext::default()
        }

        async fn db_session() -> (tempfile::TempDir, crate::db::DbPool, AssistantSession) {
            let (tmp, pool) = workspace_pool().await;
            let session = create_session(&pool, sample_context()).await.unwrap();
            (tmp, pool, session)
        }

        async fn add(
            pool: &crate::db::DbPool,
            session_id: &str,
            role: MessageRole,
            content: Vec<ContentPart>,
        ) -> AssistantMessage {
            let message = create_message(
                pool,
                crate::assistant::repository::CreateMessageParams {
                    run_id: None,
                    session_id: session_id.to_string(),
                    role,
                    content,
                    provider_metadata: None,
                },
            )
            .await
            .unwrap();
            stamp(pool, message).await
        }

        async fn add_queued(
            pool: &crate::db::DbPool,
            session_id: &str,
            t: &str,
        ) -> AssistantMessage {
            let message = create_user_message_with_content(
                pool,
                session_id.to_string(),
                vec![text(t)],
                Some("conn-1"),
            )
            .await
            .unwrap();
            stamp(pool, message).await
        }

        async fn add_text(pool: &crate::db::DbPool, session_id: &str, t: &str) -> AssistantMessage {
            add(pool, session_id, MessageRole::User, vec![text(t)]).await
        }

        fn view_ids(conversation: &RunConversation) -> Vec<String> {
            conversation
                .messages()
                .iter()
                .map(|m| m.id.clone())
                .collect()
        }

        /// A summarizer that records what it was asked to summarize.
        fn recording_summarizer(
            calls: &Arc<Mutex<Vec<Vec<String>>>>,
            summary: &'static str,
        ) -> impl FnOnce(Vec<AssistantMessage>) -> std::future::Ready<Result<String, String>>
        {
            let calls = calls.clone();
            move |messages| {
                calls
                    .lock()
                    .unwrap()
                    .push(messages.iter().map(|m| m.id.clone()).collect());
                std::future::ready(Ok(summary.to_string()))
            }
        }

        #[tokio::test]
        async fn preparation_is_read_only_until_shared_commit() {
            let (_tmp, pool, session) = db_session().await;
            let old = add_text(&pool, &session.id, "old").await;
            let newest = add_text(&pool, &session.id, "newest").await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            let before = view_ids(&conversation);
            let compaction_count_before: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM assistant_compactions WHERE session_id = ?",
            )
            .bind(&session.id)
            .fetch_one(&pool)
            .await
            .unwrap();
            let calls = Arc::new(Mutex::new(Vec::new()));

            let prepared = prepare_with(
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Manual,
                None,
                0,
                &conversation,
                recording_summarizer(&calls, "summary"),
            )
            .await
            .unwrap()
            .expect("old row is eligible");

            assert_eq!(calls.lock().unwrap()[0], vec![old.id]);
            assert_eq!(view_ids(&conversation), before);
            assert_eq!(
                repository::list_messages(&pool, &session.id)
                    .await
                    .unwrap()
                    .len(),
                2
            );
            assert!(repository::latest_completed_compaction(&pool, &session.id)
                .await
                .unwrap()
                .is_none());
            let compaction_count_after: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM assistant_compactions WHERE session_id = ?",
            )
            .bind(&session.id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(compaction_count_after, compaction_count_before);

            let outcome = crate::assistant::compaction_service::commit_compaction(
                &pool,
                &mut conversation,
                prepared,
            )
            .await
            .unwrap();
            assert_eq!(
                view_ids(&conversation),
                vec![outcome.summary_message.id, newest.id]
            );
            assert_eq!(
                repository::list_messages(&pool, &session.id)
                    .await
                    .unwrap()
                    .len(),
                3
            );
        }

        #[tokio::test]
        async fn a_compaction_tells_the_summarizer_which_message_was_automated() {
            let (_tmp, pool, session) = db_session().await;
            let user = add_text(&pool, &session.id, "check the tests").await;
            let automated = insert_event(
                &mut pool.acquire().await.unwrap(),
                NewEvent {
                    session_id: &session.id,
                    kind: SignalKind::AgentMessage,
                    text: "hold".to_string(),
                    origin: agent_origin(),
                    delivery_key: None,
                    connection_id: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
            add_text(&pool, &session.id, "newest").await;
            let before = repository::list_messages(&pool, &session.id).await.unwrap();
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();

            let interrupts = no_interrupts();
            let job = SummaryJob::new(
                &conversation,
                0,
                Some(FALLBACK_STANDALONE_ALLOWANCE),
                None,
                &interrupts,
            )
            .unwrap()
            .expect("the first two rows are eligible");
            let recorded = Recorded::default();
            let meta = CompactionMeta {
                session_id: &session.id,
                ..meta()
            };
            let prepared = job
                .prepare(meta, &interrupts, recorder(&recorded))
                .await
                .unwrap();
            crate::assistant::compaction_service::commit_compaction(
                &pool,
                &mut conversation,
                prepared,
            )
            .await
            .unwrap();

            let header = render_origin_header(&automated.origin).unwrap();
            assert_eq!(
                recorded.lock().unwrap()[0].1,
                format!(
                    "{TRANSCRIPT_HEADER}[user message {}]\ncheck the tests\n\n\
                     [automated message {}]\n{header}\nhold",
                    user.id, automated.id
                )
            );
            let after = repository::list_messages(&pool, &session.id).await.unwrap();
            for row in before {
                let stored = after.iter().find(|message| message.id == row.id).unwrap();
                assert_eq!(stored.origin, row.origin);
                assert_eq!(
                    serde_json::to_value(&stored.content).unwrap(),
                    serde_json::to_value(&row.content).unwrap()
                );
            }
        }

        /// A complete summary above the former 24,000-byte limit is stored
        /// and replayed whole after a restart.
        #[tokio::test]
        async fn an_oversized_complete_summary_is_stored_and_reloaded_whole() {
            let (_tmp, pool, session) = db_session().await;
            add_text(&pool, &session.id, "old").await;
            let newest = add_text(&pool, &session.id, "newest").await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            let body = "é".repeat(50_000);
            let reply = body.clone();
            let outcome = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Manual,
                None,
                0,
                &mut conversation,
                |_| std::future::ready(Ok(reply)),
            )
            .await
            .unwrap()
            .expect("the old row is eligible");

            let reloaded = RunConversation::load(&pool, &session.id).await.unwrap();
            assert_eq!(
                view_ids(&reloaded),
                vec![outcome.summary_message.id, newest.id]
            );
            assert_eq!(
                crate::assistant::conversation::content_text(&reloaded.summary().unwrap().content),
                summary_message_text(&body)
            );
        }

        /// Several assistant/tool iterations written through the run's
        /// conversation, as the API and CLI turn loops write them: loaded once
        /// at run start, it ends identical to what the next run reconstructs
        /// from the database.
        #[tokio::test]
        async fn run_owned_conversation_mirrors_persisted_rows_without_rereading_history() {
            let (_tmp, pool, session) = db_session().await;
            add_text(&pool, &session.id, "do the thing").await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            let params = |role, content| crate::assistant::repository::CreateMessageParams {
                run_id: None,
                session_id: session.id.clone(),
                role,
                content,
                provider_metadata: None,
            };

            for i in 0..3 {
                let placeholder = conversation
                    .create_message(&pool, params(MessageRole::Assistant, vec![text("")]))
                    .await
                    .unwrap();
                let call_id = format!("call{i}");
                conversation
                    .update_message_content(
                        &pool,
                        &placeholder.id,
                        &[ContentPart::ToolUse {
                            tool_call_id: call_id.clone(),
                            provider_call_id: None,
                            tool_name: "probe".to_string(),
                            arguments: serde_json::json!({"i": i}),
                            thought_signature: None,
                        }],
                    )
                    .await
                    .unwrap();
                conversation
                    .create_message(
                        &pool,
                        params(
                            MessageRole::Tool,
                            vec![ContentPart::ToolResult {
                                tool_call_id: call_id,
                                provider_call_id: None,
                                payload: serde_json::json!({"ok": i % 2 == 0}),
                                started_at: None,
                                completed_at: None,
                            }],
                        ),
                    )
                    .await
                    .unwrap();
            }

            let reloaded = RunConversation::load(&pool, &session.id).await.unwrap();
            assert_eq!(view_ids(&conversation), view_ids(&reloaded));
            assert_eq!(conversation.messages().len(), 7);
            assert_eq!(
                serde_json::to_value(&conversation.messages()[1].content).unwrap(),
                serde_json::to_value(&reloaded.messages()[1].content).unwrap(),
                "the finalized row replaced the placeholder in memory"
            );
        }

        #[tokio::test]
        async fn queue_refresh_tracks_pending_edits_deletions_and_delivery_in_the_database() {
            let (_tmp, pool, session) = db_session().await;
            add_text(&pool, &session.id, "first").await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();

            let queued = add_queued(&pool, &session.id, "queued").await;
            let pending = |rows: Vec<crate::assistant::signals::SignalContent>| {
                rows.into_iter().map(|q| q.message).collect::<Vec<_>>()
            };
            conversation.refresh_pending(pending(
                list_open_content(&pool, &session.id).await.unwrap(),
            ));
            assert_eq!(conversation.pending_ids(), vec![queued.id.clone()]);

            edit_pending_user_message(&pool, &session.id, &queued.id, "edited".to_string())
                .await
                .unwrap();
            conversation.refresh_pending(pending(
                list_open_content(&pool, &session.id).await.unwrap(),
            ));
            assert!(matches!(
                &conversation.messages()[1].content[0],
                ContentPart::Text { text } if text == "edited"
            ));

            // Sent to the provider: marked delivered, stays in history.
            let run = create_run(
                &pool,
                crate::assistant::repository::CreateRunParams {
                    session_id: session.id.clone(),
                    status: crate::assistant::types::RunStatus::Running,
                    trigger: crate::assistant::types::RunTrigger::UserMessage,
                    connection_id: "conn-1".to_string(),
                    protocol_id: "openai".to_string(),
                    model_id: "m".to_string(),
                    error: None,
                },
            )
            .await
            .unwrap();
            let delivered = conversation.pending_ids();
            consume(&pool, &session.id, &run.id, &delivered)
                .await
                .unwrap();
            conversation.mark_delivered(&delivered);

            let deleted = add_queued(&pool, &session.id, "never sent").await;
            conversation.refresh_pending(pending(
                list_open_content(&pool, &session.id).await.unwrap(),
            ));
            assert_eq!(conversation.messages().len(), 3);
            delete_pending_user_message(&pool, &session.id, &deleted.id)
                .await
                .unwrap();
            conversation.refresh_pending(pending(
                list_open_content(&pool, &session.id).await.unwrap(),
            ));

            assert_eq!(
                view_ids(&conversation),
                view_ids(&RunConversation::load(&pool, &session.id).await.unwrap())
            );
            assert_eq!(conversation.messages().len(), 2);
            assert!(conversation.pending_ids().is_empty());
        }

        #[tokio::test]
        async fn idle_manual_compaction_keeps_pending_queue_rows() {
            let (_tmp, pool, session) = db_session().await;
            let old = add_text(&pool, &session.id, &" a".repeat(25_000)).await;
            let queued = add_queued(&pool, &session.id, "pending").await;
            let newest = add_text(&pool, &session.id, &" b".repeat(25_000)).await;
            let mut conversation =
                crate::assistant::compaction_service::load_with_pending(&pool, &session.id)
                    .await
                    .unwrap();

            let calls = Arc::new(Mutex::new(Vec::new()));
            let outcome = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Manual,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "summary"),
            )
            .await
            .unwrap()
            .expect("old row is eligible");
            assert_eq!(calls.lock().unwrap()[0], vec![old.id]);
            assert_eq!(
                view_ids(&conversation),
                vec![
                    outcome.summary_message.id.clone(),
                    queued.id.clone(),
                    newest.id
                ]
            );
            assert_eq!(conversation.pending_ids(), vec![queued.id]);
        }

        #[tokio::test]
        async fn cli_startup_auto_compaction_excludes_already_pending_row() {
            let (_tmp, pool, session) = db_session().await;
            // Due at once (165,000 tokens against the 160,000 trigger),
            // while the eligible row still fits one summary request.
            let old = add_text(&pool, &session.id, &" a".repeat(140_000)).await;
            let queued = add_queued(&pool, &session.id, "pending").await;
            let newest = add_text(&pool, &session.id, &" b".repeat(25_000)).await;

            // CLI startup uses this load before its automatic compaction check.
            let mut conversation =
                crate::assistant::compaction_service::load_with_pending(&pool, &session.id)
                    .await
                    .unwrap();
            assert_eq!(conversation.pending_ids(), vec![queued.id.clone()]);
            assert!(should_auto_compact(&conversation, "", &[]));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let outcome = compact_with(
                &pool,
                &session.id,
                "codex",
                "m",
                CompactionTrigger::Automatic,
                None,
                verbatim_tail_tokens("", &[]),
                &mut conversation,
                recording_summarizer(&calls, "summary"),
            )
            .await
            .unwrap()
            .expect("old row is eligible");

            assert_eq!(calls.lock().unwrap()[0], vec![old.id.clone()]);
            assert_eq!(
                outcome.compaction.source_to_message_id.as_deref(),
                Some(old.id.as_str())
            );
            assert_eq!(
                view_ids(&conversation),
                vec![outcome.summary_message.id, queued.id.clone(), newest.id]
            );
            assert_eq!(conversation.pending_ids(), vec![queued.id]);
        }

        #[tokio::test]
        async fn queued_row_before_one_large_tool_group_cannot_be_recovered_by_unpinning() {
            let (_tmp, pool, session) = db_session().await;
            // Large enough that the whole view (about 170,000 tokens) is due
            // against the 160,000-token trigger.
            let old = add_text(&pool, &session.id, &" a".repeat(110_000)).await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();

            // The row arrives after the request's queue snapshot. The successful
            // stream then writes one assistant and its tool results before the
            // next iteration can refresh the queue again.
            let queued = add_queued(&pool, &session.id, "pending").await;
            let assistant = add(
                &pool,
                &session.id,
                MessageRole::Assistant,
                tool_use_msg("unused", &["x", "y"]).content,
            )
            .await;
            let result_x = add(
                &pool,
                &session.id,
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    tool_call_id: "x".to_string(),
                    provider_call_id: None,
                    payload: serde_json::Value::String(" a".repeat(30_000)),
                    started_at: None,
                    completed_at: None,
                }],
            )
            .await;
            let result_y = add(
                &pool,
                &session.id,
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    tool_call_id: "y".to_string(),
                    provider_call_id: None,
                    payload: serde_json::Value::String(" b".repeat(30_000)),
                    started_at: None,
                    completed_at: None,
                }],
            )
            .await;
            conversation.upsert(assistant.clone());
            conversation.upsert(result_x.clone());
            conversation.upsert(result_y.clone());
            conversation.refresh_pending(
                list_open_content(&pool, &session.id)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|row| row.message)
                    .collect(),
            );
            assert_eq!(
                view_ids(&conversation),
                vec![
                    old.id.clone(),
                    queued.id.clone(),
                    assistant.id.clone(),
                    result_x.id.clone(),
                    result_y.id.clone()
                ]
            );

            assert!(should_auto_compact(&conversation, "", &[]));

            let calls = Arc::new(Mutex::new(Vec::new()));
            let outcome = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Automatic,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "summary"),
            )
            .await
            .unwrap()
            .expect("old prefix is eligible");
            assert_eq!(calls.lock().unwrap()[0], vec![old.id]);
            assert_eq!(
                view_ids(&conversation),
                vec![
                    outcome.summary_message.id.clone(),
                    queued.id.clone(),
                    assistant.id.clone(),
                    result_x.id.clone(),
                    result_y.id.clone()
                ]
            );
            assert!(plan(&conversation, 0).is_none());
            let reloaded =
                crate::assistant::compaction_service::load_with_pending(&pool, &session.id)
                    .await
                    .unwrap();
            assert_eq!(view_ids(&reloaded), view_ids(&conversation));
            assert!(plan(&reloaded, 0).is_none());

            // If the failed request's pending pin were removed, the only
            // eligible prefix would contain the queued row; the large newest
            // assistant/tool group would still be sent in full.
            conversation.mark_delivered(std::slice::from_ref(&queued.id));
            let unpinned = plan(&conversation, 0).expect("unpinned plan");
            assert_eq!(
                ids(&unpinned.messages),
                vec![outcome.summary_message.id.as_str(), queued.id.as_str()]
            );
        }

        #[tokio::test]
        async fn interleaved_assistant_result_survives_cut_and_reload() {
            let (_tmp, pool, session) = db_session().await;
            add_text(&pool, &session.id, &" a".repeat(25_000)).await;
            let call = add(
                &pool,
                &session.id,
                MessageRole::Assistant,
                tool_use_msg("unused", &["x"]).content,
            )
            .await;
            let later = add(
                &pool,
                &session.id,
                MessageRole::Assistant,
                vec![text("later")],
            )
            .await;
            let result = add(
                &pool,
                &session.id,
                MessageRole::Tool,
                tool_result_msg("unused", "x").content,
            )
            .await;
            let newest = add_text(&pool, &session.id, &" b".repeat(25_000)).await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            assert_eq!(
                view_ids(&conversation)[1..4],
                [call.id.clone(), result.id.clone(), later.id.clone()]
            );
            let calls = Arc::new(Mutex::new(Vec::new()));
            let outcome = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Manual,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "summary"),
            )
            .await
            .unwrap()
            .expect("old prefix is eligible");
            let input = calls.lock().unwrap()[0].clone();
            assert_eq!(&input[1..4], &[call.id, result.id, later.id]);
            let expected = vec![outcome.summary_message.id, newest.id];
            assert_eq!(view_ids(&conversation), expected);
            assert_eq!(
                view_ids(&RunConversation::load(&pool, &session.id).await.unwrap()),
                expected
            );
        }

        /// Two automatic compactions: the second summarizes `[S1 + messages
        /// after S1's boundary]` only, S1 appears exactly once, nothing older
        /// than the boundary is re-read, and a restart reconstructs the same
        /// view from the database.
        #[tokio::test]
        async fn consecutive_compactions_chain_from_the_previous_summary_and_survive_restart() {
            let (_tmp, pool, session) = db_session().await;
            let mut raw = Vec::new();
            // 9,900-token rows: seventeen are due (160,000 trigger), the
            // 20,000-token tail keeps two and the fifteen eligible ones fit
            // one summary request.
            for i in 0..17 {
                raw.push(add_text(&pool, &session.id, &format!("{i}{}", " a".repeat(9_900))).await);
            }
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            assert!(should_auto_compact(&conversation, "", &[]));
            let calls = Arc::new(Mutex::new(Vec::new()));

            let first = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Automatic,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "summary one"),
            )
            .await
            .unwrap()
            .expect("first compaction");

            let raw_ids: Vec<String> = raw.iter().map(|m| m.id.clone()).collect();
            assert_eq!(calls.lock().unwrap()[0], raw_ids[..15].to_vec());
            assert_eq!(
                first.compaction.source_to_message_id.as_deref(),
                Some(raw_ids[14].as_str())
            );
            let mut expected = vec![first.summary_message.id.clone()];
            expected.extend(raw_ids[15..].iter().cloned());
            assert_eq!(view_ids(&conversation), expected);
            assert!(!should_auto_compact(&conversation, "", &[]));

            for i in 17..32 {
                let message =
                    add_text(&pool, &session.id, &format!("{i}{}", " a".repeat(9_900))).await;
                conversation.upsert(message.clone());
                raw.push(message);
            }
            assert!(should_auto_compact(&conversation, "", &[]));

            let second = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Automatic,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "summary two"),
            )
            .await
            .unwrap()
            .expect("second compaction");

            let raw_ids: Vec<String> = raw.iter().map(|m| m.id.clone()).collect();
            let mut expected_input = vec![first.summary_message.id.clone()];
            expected_input.extend(raw_ids[15..30].iter().cloned());
            assert_eq!(calls.lock().unwrap()[1], expected_input);
            assert_eq!(
                second.compaction.source_to_message_id.as_deref(),
                Some(raw_ids[29].as_str())
            );
            let mut expected_view = vec![second.summary_message.id.clone()];
            expected_view.extend(raw_ids[30..].iter().cloned());
            assert_eq!(view_ids(&conversation), expected_view);

            let reloaded = RunConversation::load(&pool, &session.id).await.unwrap();
            assert_eq!(view_ids(&reloaded), expected_view);
            assert_eq!(
                reloaded.summary().map(|m| m.id.as_str()),
                Some(second.summary_message.id.as_str())
            );
        }

        /// Context-limit recovery uses the same in-memory conversation:
        /// everything but the newest group is summarized, and the retry sees
        /// the summary without a reload.
        #[tokio::test]
        async fn error_recovery_compacts_the_in_memory_conversation() {
            let (_tmp, pool, session) = db_session().await;
            let u1 = add_text(&pool, &session.id, "hello").await;
            let a1 = add(
                &pool,
                &session.id,
                MessageRole::Assistant,
                vec![ContentPart::ToolUse {
                    tool_call_id: "c1".to_string(),
                    provider_call_id: None,
                    tool_name: "probe".to_string(),
                    arguments: serde_json::Value::Null,
                    thought_signature: None,
                }],
            )
            .await;
            let t1 = add(
                &pool,
                &session.id,
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    tool_call_id: "c1".to_string(),
                    provider_call_id: None,
                    payload: serde_json::Value::Null,
                    started_at: None,
                    completed_at: None,
                }],
            )
            .await;
            let a2 = add(
                &pool,
                &session.id,
                MessageRole::Assistant,
                vec![text("partial")],
            )
            .await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            let calls = Arc::new(Mutex::new(Vec::new()));

            let outcome = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::ErrorRecovery,
                None,
                0,
                &mut conversation,
                recording_summarizer(&calls, "recovered"),
            )
            .await
            .unwrap()
            .expect("forced compaction");

            assert_eq!(
                calls.lock().unwrap()[0],
                vec![u1.id.clone(), a1.id.clone(), t1.id.clone()]
            );
            assert_eq!(
                view_ids(&conversation),
                vec![outcome.summary_message.id.clone(), a2.id.clone()]
            );
            assert_eq!(
                view_ids(&conversation),
                view_ids(&RunConversation::load(&pool, &session.id).await.unwrap())
            );
        }

        /// The one summary a conversation accepts sits at index 0 and is
        /// never re-summarized alone, so a second pass over the same
        /// conversation finds nothing eligible and does not pay for a
        /// summarizer call.
        #[tokio::test]
        async fn a_second_compaction_of_the_same_conversation_does_not_call_the_summarizer() {
            let (_tmp, pool, session) = db_session().await;
            let tiny = add_text(&pool, &session.id, "hi").await;
            let huge = add_text(&pool, &session.id, &" a".repeat(25_000)).await;
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            let calls = Arc::new(Mutex::new(Vec::new()));

            let first = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Automatic,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "summary"),
            )
            .await
            .unwrap()
            .expect("first compaction");
            let second = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Automatic,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "unused"),
            )
            .await
            .unwrap();

            assert!(second.is_none());
            assert_eq!(*calls.lock().unwrap(), vec![vec![tiny.id.clone()]]);
            assert_eq!(
                view_ids(&conversation),
                vec![first.summary_message.id.clone(), huge.id.clone()]
            );
        }

        /// Manual `/compact` is not an emergency: it keeps the same
        /// token-budgeted verbatim tail as automatic compaction.
        #[tokio::test]
        async fn manual_compaction_keeps_the_token_budgeted_tail() {
            let (_tmp, pool, session) = db_session().await;
            let mut raw = Vec::new();
            for i in 0..4 {
                raw.push(add_text(&pool, &session.id, &format!("{i}{}", " a".repeat(8_000))).await);
            }
            let mut conversation = RunConversation::load(&pool, &session.id).await.unwrap();
            let calls = Arc::new(Mutex::new(Vec::new()));

            let outcome = compact_with(
                &pool,
                &session.id,
                "openai",
                "m",
                CompactionTrigger::Manual,
                None,
                VERBATIM_TAIL_MAX_TOKENS,
                &mut conversation,
                recording_summarizer(&calls, "manual"),
            )
            .await
            .unwrap()
            .expect("manual compaction");

            // 20k tail budget keeps the newest two 7k messages verbatim.
            assert_eq!(
                calls.lock().unwrap()[0],
                vec![raw[0].id.clone(), raw[1].id.clone()]
            );
            assert_eq!(
                view_ids(&conversation),
                vec![
                    outcome.summary_message.id.clone(),
                    raw[2].id.clone(),
                    raw[3].id.clone()
                ]
            );
        }

        /// A completed compaction whose rows live in another session must
        /// not splice foreign rows into the view.
        #[tokio::test]
        async fn load_falls_back_to_raw_history_for_a_degenerate_compaction_row() {
            let (_tmp, pool, session) = db_session().await;
            let m1 = add_text(&pool, &session.id, "one").await;
            let other = create_session(&pool, sample_context()).await.unwrap();
            let foreign = add_text(&pool, &other.id, "elsewhere").await;
            let compaction = create_compaction(
                &pool,
                crate::assistant::repository::CreateCompactionParams {
                    session_id: session.id.clone(),
                    trigger: CompactionTrigger::Automatic,
                    strategy: CompactionStrategy::LocalSummary,
                    source_from_message_id: None,
                    source_to_message_id: Some(foreign.id.clone()),
                    created_run_id: None,
                    protocol_id: "p".to_string(),
                    model_id: "m".to_string(),
                    input_message_count: 0,
                },
            )
            .await
            .unwrap();
            complete_compaction(&pool, &compaction.id, &foreign.id)
                .await
                .unwrap();

            let conversation = RunConversation::load(&pool, &session.id).await.unwrap();

            assert_eq!(view_ids(&conversation), vec![m1.id]);
            assert!(conversation.summary().is_none());
        }
    }
}
