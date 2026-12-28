//! How much conversation a request may hold, per route.
//!
//! Two budgets come from one resolver: the *turn* allowance for the real
//! request and the *standalone* allowance for the separate summary request.
//! Both are recomputed on every check from the connection in use, so after a
//! model or connection switch the new limits apply to all remaining history.
//!
//! Capacities are facts, never guesses: an entry matches an exact protocol,
//! resolved API root and model, and cites its source. An editable proxy or a
//! similar display name cannot establish capacity, so anything unmatched
//! uses the fixed fallbacks. A verified limit replaces the fallback even
//! when it is smaller.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::assistant::token_estimate::{text_tokens, tool_tokens};
use crate::assistant::types::{ProviderConnection, ToolDefinition};

/// Turn allowance when the route's capacity is unknown: an input allowance
/// with the reply's headroom assumed beyond it. A smaller model the catalog
/// does not know can reject a request this size; the turn then fails or
/// recovers through compaction like any context-limit error.
pub(crate) const FALLBACK_TURN_ALLOWANCE: usize = 200_000;
/// Output cap every summary request carries; thinking and text share it on
/// endpoints that bill reasoning against `max_tokens`.
pub(crate) const SUMMARY_MAX_OUTPUT_TOKENS: u32 = 16_384;
/// Standalone allowance when the summary route's capacity is unknown: the
/// fallback turn allowance less the summary output cap.
pub(crate) const FALLBACK_STANDALONE_ALLOWANCE: usize =
    FALLBACK_TURN_ALLOWANCE - SUMMARY_MAX_OUTPUT_TOKENS as usize;
/// Reply reserve for a turn whose output limit is neither configured nor
/// documented, such as a CLI turn.
const UNSPECIFIED_REPLY_RESERVE: usize = 16_384;
/// Newest history a compaction keeps verbatim at most.
pub(crate) const VERBATIM_TAIL_MAX_TOKENS: usize = 20_000;
/// Anthropic adapter's `max_tokens` when neither request nor catalog sets one.
const ANTHROPIC_DEFAULT_MAX_TOKENS: usize = 64_000;
/// Context windows above this are treated as corrupt evidence.
const MAX_PLAUSIBLE_WINDOW: u64 = 100_000_000;

/// Documented limits of one route, in provider tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RouteCapacity {
    /// Whole context window: input plus output.
    pub total: Option<usize>,
    pub max_input: Option<usize>,
    pub max_output: Option<usize>,
}

struct CapacityEntry {
    protocol_id: &'static str,
    api_root: &'static str,
    model_id: &'static str,
    capacity: RouteCapacity,
}

/// Verified capacities. Add an entry only with a source and the date it was
/// checked; a wrong entry overflows requests or compacts needlessly.
const CAPACITIES: &[CapacityEntry] = &[
    // Source: https://developers.openai.com/api/docs/models/gpt-6.3-astra,
    // checked 2026-12-19: 1,050,000 context window, 922,000 max input
    // tokens, 128,000 max output tokens.
    CapacityEntry {
        protocol_id: "openai",
        api_root: "https://api.openai.com/v1",
        model_id: "gpt-6.3-astra",
        capacity: RouteCapacity {
            total: Some(1_050_000),
            max_input: Some(922_000),
            max_output: Some(128_000),
        },
    },
];

/// The verified capacity of `connection`'s exact endpoint and model.
pub(crate) fn route_capacity(connection: &ProviderConnection) -> Option<RouteCapacity> {
    if crate::assistant::providers::is_cli_provider(&connection.protocol_id) {
        return None;
    }
    let root = crate::assistant::providers::api_root(connection)?;
    CAPACITIES
        .iter()
        .find(|entry| {
            entry.protocol_id == connection.protocol_id
                && entry.api_root == root
                && entry.model_id == connection.model_id.trim()
        })
        .map(|entry| entry.capacity)
}

/// Output the turn request actually reserves, when the adapter sets one.
pub(crate) fn configured_turn_output(connection: &ProviderConnection) -> Option<usize> {
    (connection.protocol_id == "anthropic").then(|| {
        crate::assistant::providers::catalog::default_max_output_tokens(connection)
            .map_or(ANTHROPIC_DEFAULT_MAX_TOKENS, |tokens| tokens as usize)
    })
}

/// A: input the turn request may hold, before system prompt and tools.
pub(crate) fn turn_allowance(
    capacity: Option<RouteCapacity>,
    configured_output: Option<usize>,
) -> usize {
    let Some(capacity) = capacity else {
        return FALLBACK_TURN_ALLOWANCE;
    };
    let reserve = configured_output
        .or(capacity.max_output)
        .unwrap_or(UNSPECIFIED_REPLY_RESERVE);
    let from_total = capacity.total.map(|total| total.saturating_sub(reserve));
    min_known(capacity.max_input, from_total).unwrap_or(FALLBACK_TURN_ALLOWANCE)
}

/// S: the whole summary request may hold this much, wrappers included. On a
/// known route 10% is kept for tokenizer and framing error. `None` when the
/// route cannot hold any summary request.
pub(crate) fn standalone_allowance(capacity: Option<RouteCapacity>) -> Option<usize> {
    let Some(capacity) = capacity else {
        return Some(FALLBACK_STANDALONE_ALLOWANCE);
    };
    let output = capacity
        .max_output
        .map_or(SUMMARY_MAX_OUTPUT_TOKENS as usize, |max| {
            max.min(SUMMARY_MAX_OUTPUT_TOKENS as usize)
        });
    if output == 0 {
        return None;
    }
    let from_total = capacity.total.map(|total| total.saturating_sub(output));
    let base = min_known(capacity.max_input, from_total)?;
    Some(base / 10 * 9 + base % 10 * 9 / 10).filter(|allowance| *allowance > 0)
}

/// Output cap of a summary request on this route.
pub(crate) fn summary_output_cap(capacity: Option<RouteCapacity>) -> u32 {
    capacity
        .and_then(|capacity| capacity.max_output)
        .map_or(SUMMARY_MAX_OUTPUT_TOKENS, |max| {
            u32::try_from(max).map_or(SUMMARY_MAX_OUTPUT_TOKENS, |max| {
                max.min(SUMMARY_MAX_OUTPUT_TOKENS)
            })
        })
}

fn min_known(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Budgets of one check, derived from the allowances and the fixed parts of
/// the turn request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompactionBudget {
    /// B: tokens the conversation may occupy in the turn request; `None`
    /// when the system prompt and tools leave no room.
    pub message_budget: Option<usize>,
    /// S, or `None` when the summary route cannot hold a request.
    pub standalone_allowance: Option<usize>,
}

impl CompactionBudget {
    pub(crate) fn new(
        turn_allowance: usize,
        standalone_allowance: Option<usize>,
        system_prompt: &str,
        tools: &[ToolDefinition],
    ) -> Self {
        let message_budget = turn_allowance
            .checked_sub(text_tokens(system_prompt) + tool_tokens(tools))
            .filter(|budget| *budget > 0);
        Self {
            message_budget,
            standalone_allowance,
        }
    }

    /// Budget for an API connection, or a CLI one with no transient window.
    pub(crate) fn for_connection(
        connection: &ProviderConnection,
        system_prompt: &str,
        tools: &[ToolDefinition],
    ) -> Self {
        let capacity = route_capacity(connection);
        Self::new(
            turn_allowance(capacity, configured_turn_output(connection)),
            standalone_allowance(capacity),
            system_prompt,
            tools,
        )
    }

    /// Local token estimate at which automatic compaction fires: 80% of B,
    /// the remaining fifth absorbing estimation error and growth.
    pub(crate) fn turn_trigger(&self) -> Option<usize> {
        self.message_budget.map(|budget| budget / 5 * 4)
    }

    /// Newest history kept verbatim: a quarter of B, at most 20,000 tokens.
    pub(crate) fn verbatim_tail(&self) -> usize {
        self.message_budget
            .map_or(0, |budget| (budget / 4).min(VERBATIM_TAIL_MAX_TOKENS))
    }

    /// Rendered summary request size at which automatic compaction fires so
    /// the eligible history still fits one summary request: the first whole
    /// token reaching 90% of S.
    pub(crate) fn rendered_trigger(&self) -> Option<usize> {
        self.standalone_allowance
            .map(|allowance| (allowance * 9).div_ceil(10))
    }
}

// ---------------------------------------------------------------------------
// Codex usable-window evidence
// ---------------------------------------------------------------------------

/// What a Codex window applies to: the same workspace, session, connection
/// configuration and thread as the turn that reported it.
#[derive(Debug, Clone)]
pub(crate) struct CodexWindowScope {
    /// Workspace and session: one window is kept per session.
    session: (String, String),
    /// Connection configuration and thread; must match to apply.
    evidence: String,
    /// The model the connection asks for; empty when it leaves the choice
    /// to Codex.
    requested_model: String,
}

impl CodexWindowScope {
    pub(crate) fn new(
        workspace_id: &str,
        session_id: &str,
        connection: &ProviderConnection,
        thread_id: &str,
    ) -> Self {
        let model = connection.model_id.trim();
        Self {
            session: (workspace_id.to_string(), session_id.to_string()),
            evidence: format!("{}\u{0}{thread_id}", connection_fingerprint(connection)),
            requested_model: if model == "default" { "" } else { model }.to_string(),
        }
    }
}

/// Whether `a` and `b` are the same version of one connection: any edit
/// changes `updated_at`.
pub(crate) fn same_connection_version(a: &ProviderConnection, b: &ProviderConnection) -> bool {
    connection_fingerprint(a) == connection_fingerprint(b)
}

/// Any edit to the connection changes this, invalidating old evidence.
fn connection_fingerprint(connection: &ProviderConnection) -> String {
    format!(
        "{}\u{0}{}\u{0}{}\u{0}{}\u{0}{}",
        connection.id,
        connection.updated_at,
        connection.protocol_id,
        connection.base_url.as_deref().unwrap_or_default(),
        connection.model_id.trim()
    )
}

/// Last usable window per session, in memory only: a restart forgets it.
type CodexWindows = HashMap<(String, String), (String, usize)>;
static CODEX_WINDOWS: LazyLock<Mutex<CodexWindows>> = LazyLock::new(Default::default);

fn windows() -> std::sync::MutexGuard<'static, CodexWindows> {
    CODEX_WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A positive, plausible window from `thread/tokenUsage/updated`, if
/// `notification` belongs to `thread_id`'s active `turn_id`. Replays of
/// earlier turns, missing ids and invalid numbers yield `None`.
pub(crate) fn codex_usable_window(
    params: &serde_json::Value,
    thread_id: &str,
    active_turn_id: Option<&str>,
) -> Option<usize> {
    let active_turn_id = active_turn_id?;
    if params.get("threadId")?.as_str()? != thread_id
        || params.get("turnId")?.as_str()? != active_turn_id
    {
        return None;
    }
    let window = params
        .get("tokenUsage")?
        .get("modelContextWindow")?
        .as_u64()?;
    if window == 0 || window > MAX_PLAUSIBLE_WINDOW {
        return None;
    }
    usize::try_from(window).ok()
}

/// Record the window the active turn reported; a later report replaces it.
/// `resolved_model` is what Codex said the thread runs. The window counts
/// only when that is the model the connection asks for: a model Codex chose
/// from its own config can differ on the next turn, so the session's
/// evidence is dropped instead.
pub(crate) fn record_codex_window(
    scope: CodexWindowScope,
    resolved_model: Option<&str>,
    window: usize,
) {
    let verified = !scope.requested_model.is_empty()
        && resolved_model.map(str::trim) == Some(scope.requested_model.as_str());
    if verified {
        windows().insert(scope.session, (scope.evidence, window));
    } else {
        windows().remove(&scope.session);
    }
}

/// Consume the session's evidence: it applies to the next check only when
/// it came from the immediately preceding turn of the same scope. Taking it
/// means a run that reports nothing leaves no stale window behind.
pub(crate) fn take_codex_window(scope: &CodexWindowScope) -> Option<usize> {
    let (evidence, window) = windows().remove(&scope.session)?;
    (evidence == scope.evidence).then_some(window)
}

/// Forget the session's evidence, e.g. after rotation or a lost thread.
pub(crate) fn forget_codex_window(workspace_id: &str, session_id: &str) {
    windows().remove(&(workspace_id.to_string(), session_id.to_string()));
}

/// Called as each turn starts: evidence describes the turn right before
/// the next Codex turn, so a turn on any other route makes it stale.
pub(crate) fn note_turn_route(workspace_id: &str, session_id: &str, protocol_id: &str) {
    if protocol_id != crate::assistant::providers::cli::CODEX_PROVIDER_ID {
        forget_codex_window(workspace_id, session_id);
    }
}

/// Capacity a Codex usable window gives the turn. Codex already reports the
/// usable share, so it is not reduced again.
pub(crate) fn codex_window_capacity(window: usize) -> RouteCapacity {
    RouteCapacity {
        total: Some(window),
        max_input: None,
        max_output: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn capacity(total: usize, input: Option<usize>, output: Option<usize>) -> RouteCapacity {
        RouteCapacity {
            total: Some(total),
            max_input: input,
            max_output: output,
        }
    }

    /// The illustrative table of the approved design, row by row.
    #[test]
    fn allowances_match_the_design_table() {
        /// Capacity, output cap, A, history trigger, S.
        type Row = (
            Option<RouteCapacity>,
            Option<usize>,
            usize,
            usize,
            Option<usize>,
        );
        let rows: [Row; 6] = [
            (None, None, 200_000, 160_000, Some(183_616)),
            (
                Some(codex_window_capacity(258_400)),
                None,
                242_016,
                193_612,
                None,
            ),
            (
                Some(codex_window_capacity(828_400)),
                None,
                812_016,
                649_612,
                None,
            ),
            (
                Some(capacity(64_000, Some(64_000), None)),
                Some(16_384),
                47_616,
                38_092,
                Some(42_854),
            ),
            (
                Some(capacity(1_000_000, Some(1_000_000), None)),
                Some(131_072),
                868_928,
                695_140,
                Some(885_254),
            ),
            (
                Some(capacity(1_050_000, Some(922_000), Some(128_000))),
                None,
                922_000,
                737_600,
                Some(829_800),
            ),
        ];
        for (capacity, output, a, trigger, s) in rows {
            assert_eq!(turn_allowance(capacity, output), a, "{capacity:?}");
            let budget = CompactionBudget::new(a, standalone_allowance(capacity), "", &[]);
            assert_eq!(budget.turn_trigger(), Some(trigger), "{capacity:?}");
            if let Some(s) = s {
                assert_eq!(standalone_allowance(capacity), Some(s), "{capacity:?}");
            }
        }
    }

    #[test]
    fn rendered_trigger_is_the_first_whole_token_at_ninety_percent() {
        let at = |s| CompactionBudget::new(200_000, Some(s), "", &[]).rendered_trigger();
        assert_eq!(at(FALLBACK_STANDALONE_ALLOWANCE), Some(165_255));
        assert_eq!(at(79_616), Some(71_655));
        assert_eq!(at(885_254), Some(796_729));
        assert_eq!(at(10), Some(9));
    }

    /// The fallback applies only where nothing is verified; a verified
    /// limit wins even when smaller, each budget on its own.
    #[test]
    fn fallback_values_and_smaller_verified_limits() {
        assert_eq!(FALLBACK_TURN_ALLOWANCE, 200_000);
        assert_eq!(FALLBACK_STANDALONE_ALLOWANCE, 183_616);
        let fallback = CompactionBudget::new(
            turn_allowance(None, None),
            standalone_allowance(None),
            "",
            &[],
        );
        assert_eq!(fallback.turn_trigger(), Some(160_000));
        assert_eq!(fallback.rendered_trigger(), Some(165_255));
        assert_eq!(fallback.verbatim_tail(), VERBATIM_TAIL_MAX_TOKENS);

        // A verified 64,000-token route: both budgets shrink below the
        // fallback, each from its own reserve.
        let small = Some(capacity(64_000, Some(64_000), None));
        assert_eq!(turn_allowance(small, Some(16_384)), 47_616);
        assert_eq!(standalone_allowance(small), Some(42_854));
        // A verified Codex window below the fallback shrinks the turn only;
        // the separate summary exec keeps the fallback allowance.
        assert_eq!(
            turn_allowance(Some(codex_window_capacity(128_000)), None),
            111_616
        );
    }

    #[test]
    fn verbatim_tail_and_trigger_at_their_boundaries() {
        let budget = CompactionBudget::new(80_000, Some(1), "", &[]);
        assert_eq!(budget.verbatim_tail(), 20_000);
        let budget = CompactionBudget::new(79_999, Some(1), "", &[]);
        assert_eq!(budget.verbatim_tail(), 19_999);
        assert_eq!(budget.turn_trigger(), Some(63_996));
    }

    #[test]
    fn no_room_for_messages_has_no_trigger_and_no_tail() {
        let fixed = "word ".repeat(200);
        let room = text_tokens(&fixed);
        let budget = CompactionBudget::new(room, Some(1), &fixed, &[]);
        assert_eq!(budget.message_budget, None);
        assert_eq!(budget.turn_trigger(), None);
        assert_eq!(budget.verbatim_tail(), 0);
        let budget = CompactionBudget::new(room + 1, Some(1), &fixed, &[]);
        assert_eq!(budget.message_budget, Some(1));
        assert_eq!(budget.turn_trigger(), Some(0));
    }

    #[test]
    fn a_route_without_output_room_cannot_summarize() {
        assert_eq!(
            standalone_allowance(Some(capacity(10, None, Some(0)))),
            None
        );
        assert_eq!(
            standalone_allowance(Some(capacity(16_384, None, None))),
            None
        );
        assert_eq!(
            standalone_allowance(Some(capacity(16_394, None, None))),
            Some(9)
        );
        assert_eq!(
            summary_output_cap(Some(capacity(1, None, Some(4_096)))),
            4_096
        );
        assert_eq!(summary_output_cap(None), SUMMARY_MAX_OUTPUT_TOKENS);
    }

    fn connection(
        protocol: &str,
        provider: &str,
        base: Option<&str>,
        model: &str,
    ) -> ProviderConnection {
        ProviderConnection {
            id: "c".into(),
            name: "c".into(),
            protocol_id: protocol.into(),
            provider_id: provider.into(),
            auth_mode: crate::assistant::types::AuthMode::DeveloperApiKey,
            base_url: base.map(str::to_string),
            secret_ref: "s".into(),
            model_id: model.into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: vec![],
        }
    }

    #[test]
    fn capacity_needs_the_exact_endpoint_protocol_and_model() {
        let astra = Some(capacity(1_050_000, Some(922_000), Some(128_000)));
        for base in [
            None,
            Some("https://api.openai.com/v1"),
            Some("https://api.openai.com/v1/"),
        ] {
            assert_eq!(
                route_capacity(&connection("openai", "openai", base, "gpt-6.3-astra")),
                astra,
                "{base:?}"
            );
        }
        // A proxy, a look-alike host, another model or protocol: unknown.
        for unknown in [
            connection(
                "openai",
                "litellm",
                Some("http://localhost:4000"),
                "gpt-6.3-astra",
            ),
            connection(
                "openai",
                "openai",
                Some("https://api.openai.com.evil.test/v1"),
                "gpt-6.3-astra",
            ),
            connection("openai", "openai", None, "gpt-6.3-astra-mini"),
            connection(
                "anthropic",
                "openai",
                Some("https://api.openai.com/v1"),
                "gpt-6.3-astra",
            ),
            connection("codex", "codex", None, "gpt-6.3-astra"),
        ] {
            assert_eq!(route_capacity(&unknown), None, "{unknown:?}");
        }
        let minimax = connection("anthropic", "minimax", None, "MiniMax-M3");
        assert_eq!(route_capacity(&minimax), None);
        assert_eq!(configured_turn_output(&minimax), Some(131_072));
        assert_eq!(
            CompactionBudget::for_connection(&minimax, "", &[]).message_budget,
            Some(FALLBACK_TURN_ALLOWANCE)
        );
    }

    #[test]
    fn codex_window_accepts_only_the_active_turn_of_the_thread() {
        let note = |thread: &str, turn: &str, window: serde_json::Value| {
            json!({"threadId": thread, "turnId": turn,
                   "tokenUsage": {"total": {}, "last": {}, "modelContextWindow": window}})
        };
        assert_eq!(
            codex_usable_window(&note("t", "u", json!(258_400)), "t", Some("u")),
            Some(258_400)
        );
        for (params, active) in [
            (note("t", "old", json!(258_400)), Some("u")),
            (note("other", "u", json!(258_400)), Some("u")),
            (note("t", "u", json!(258_400)), None),
            (note("t", "u", json!(0)), Some("u")),
            (note("t", "u", json!(-5)), Some("u")),
            (note("t", "u", json!(1.5)), Some("u")),
            (note("t", "u", json!(u64::MAX)), Some("u")),
            (note("t", "u", json!(null)), Some("u")),
            (json!({"threadId": "t", "turnId": "u"}), Some("u")),
        ] {
            assert_eq!(codex_usable_window(&params, "t", active), None, "{params}");
        }
    }

    #[test]
    fn codex_window_applies_once_and_only_to_its_own_scope() {
        let conn = connection("codex", "codex", None, "gpt-6.3-astra");
        let scope = CodexWindowScope::new("w-window-test", "s1", &conn, "thread");
        record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
        assert_eq!(take_codex_window(&scope), Some(258_400));
        // Consumed: the next check without a fresh report uses the fallback.
        assert_eq!(take_codex_window(&scope), None);

        // Unknown model: not recorded.
        record_codex_window(scope.clone(), None, 258_400);
        assert_eq!(take_codex_window(&scope), None);

        // A rotated thread, an edited connection or another session: ignored.
        let mut edited = conn.clone();
        edited.updated_at = 1;
        for other in [
            CodexWindowScope::new("w-window-test", "s1", &conn, "rotated"),
            CodexWindowScope::new("w-window-test", "s1", &edited, "thread"),
        ] {
            record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
            assert_eq!(take_codex_window(&other), None);
            assert_eq!(take_codex_window(&scope), None, "taking invalidates");
        }
        record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
        assert_eq!(
            take_codex_window(&CodexWindowScope::new(
                "w-window-test",
                "s2",
                &conn,
                "thread"
            )),
            None
        );
        forget_codex_window("w-window-test", "s1");
        assert_eq!(take_codex_window(&scope), None);
    }

    /// Codex may run another model than the connection names (its own
    /// config decides for `default`); such a window is not this route's.
    #[test]
    fn codex_window_counts_only_for_the_model_the_connection_asks_for() {
        let conn = connection("codex", "codex", None, "gpt-6.3-astra");
        let scope = CodexWindowScope::new("w-model-test", "s1", &conn, "thread");
        record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
        // A later turn resolved another model: the earlier evidence goes too.
        record_codex_window(scope.clone(), Some("gpt-6.2-sol"), 828_400);
        assert_eq!(take_codex_window(&scope), None);

        let default = connection("codex", "codex", None, "default");
        let scope = CodexWindowScope::new("w-model-test", "s2", &default, "thread");
        record_codex_window(scope.clone(), Some("default"), 258_400);
        record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
        assert_eq!(take_codex_window(&scope), None);
    }

    #[test]
    fn a_turn_on_another_route_drops_the_codex_window() {
        let conn = connection("codex", "codex", None, "gpt-6.3-astra");
        let scope = CodexWindowScope::new("w-route-test", "s1", &conn, "thread");
        record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
        note_turn_route("w-route-test", "s1", "codex");
        assert_eq!(take_codex_window(&scope), Some(258_400));

        for protocol in ["openai", "anthropic", "claude-code", "opencode"] {
            record_codex_window(scope.clone(), Some("gpt-6.3-astra"), 258_400);
            note_turn_route("w-route-test", "s1", protocol);
            assert_eq!(take_codex_window(&scope), None, "{protocol}");
        }
    }

    #[test]
    fn same_connection_version_sees_every_edit() {
        let conn = connection("openai", "openai", None, "m");
        assert!(same_connection_version(&conn, &conn.clone()));
        let mut edited = conn.clone();
        edited.updated_at += 1;
        assert!(!same_connection_version(&conn, &edited));
        let mut other_model = conn.clone();
        other_model.model_id = "n".into();
        assert!(!same_connection_version(&conn, &other_model));
    }
}
