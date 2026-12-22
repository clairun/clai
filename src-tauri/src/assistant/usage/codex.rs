//! Token usage reported by the Codex app server.
use super::{now_ms, token_count, valid, Attempt, Counts, Scope};
use crate::assistant::codex_app_server::{IsolatingCodex, TOKEN_USAGE_UPDATED};
use serde_json::Value;

/// The only Codex release whose app-server usage has been verified.
const CODEX_VERSION: semver::Version = semver::Version::new(0, 179, 0);
/// What `config/read` reports when no ChatGPT URL is configured.
const DEFAULT_CHATGPT_URL: &str = "https://chatgpt.com/backend-api/";
/// Input with its cache reads and writes, then output with its reasoning.
type Totals = [i64; 5];
const FIELDS: [&str; 5] = [
    "inputTokens",
    "cachedInputTokens",
    "cacheWriteInputTokens",
    "outputTokens",
    "reasoningOutputTokens",
];

/// The running totals of the thread that the attempt's turn adds to.
pub(super) struct Thread {
    /// The last totals read, unknown until a resumed thread reports them.
    totals: Option<Totals>,
    /// The earlier turn that a resumed thread's first totals belong to.
    baseline_turn: Option<String>,
}

impl Scope {
    /// Arms an app-server turn. It counts only if the answers to `initialize`,
    /// `config/read` and `thread/start` or `thread/resume` show a verified
    /// setup.
    pub(in crate::assistant) fn codex_turn(
        &self,
        codex: &IsolatingCodex,
        config_read_result: &Value,
        thread_result: &Value,
        resumed: bool,
    ) -> Option<Attempt> {
        let mut attempt = self.cli()?;
        attempt.codex_thread(codex, config_read_result, thread_result, resumed);
        Some(attempt)
    }
}

impl Attempt {
    fn codex_thread(
        &mut self,
        codex: &IsolatingCodex,
        config_read_result: &Value,
        thread_result: &Value,
        resumed: bool,
    ) {
        let Some(row) = self.row.as_mut() else { return };
        // Codex reserves the provider id `openai` and ignores an empty base URL.
        // With a ChatGPT login, the ChatGPT URL can also redirect requests.
        let config = &config_read_result["config"];
        let base_url = &config["openai_base_url"];
        let chatgpt_url = &config["chatgpt_base_url"];
        let redirected = !(base_url.is_null() || base_url == "")
            || !(chatgpt_url.is_null() || chatgpt_url == DEFAULT_CHATGPT_URL);
        if *codex.version() != CODEX_VERSION
            || thread_result["modelProvider"] != "openai"
            || redirected
        {
            return;
        }
        row.gap = Some("interrupted");
        row.reported = thread_result["model"]
            .as_str()
            .filter(|id| valid(id))
            .map(str::to_owned);
        self.codex = Some(Thread {
            totals: (!resumed).then_some([0; 5]),
            baseline_turn: None,
        });
    }

    /// One notification. `turn` is the attempt's turn, once Codex named it.
    pub(in crate::assistant) fn codex_notification(
        &mut self,
        message: &Value,
        thread_id: &str,
        turn: Option<&str>,
    ) {
        let (Some(row), Some(thread)) = (self.row.as_mut(), self.codex.as_mut()) else {
            return;
        };
        let params = &message["params"];
        if !matches!(row.gap, None | Some("interrupted")) || params["threadId"] != thread_id {
            return;
        }
        let method = message["method"].as_str();
        let Some(turn) = turn else {
            // A resumed thread repeats its totals before the new turn starts.
            // Without the turn they belong to, they may include the new one.
            if method == Some(TOKEN_USAGE_UPDATED) {
                let earlier = params["turnId"].as_str().filter(|id| valid(id));
                thread.baseline_turn = earlier.map(str::to_owned);
                thread.totals = earlier.and_then(|_| totals(params).ok());
            }
            return;
        };
        if params["turnId"] != turn {
            return;
        }
        match method {
            Some(TOKEN_USAGE_UPDATED) => {
                let added = thread
                    .increase(params, turn)
                    .and_then(|more| row.counts.add(more).map_err(|()| "invalid").map(|()| more));
                match added {
                    Ok(more) if more != [0; 5] => {
                        row.gap = None;
                        row.received = now_ms();
                    }
                    Ok(_) => {}
                    Err(gap) => row.reject(gap),
                }
            }
            // The totals leave out what remote compaction uses.
            Some("item/started" | "item/completed")
                if params["item"]["type"] == "contextCompaction" =>
            {
                self.unfinished.get_or_insert_with(|| ("absent", now_ms()));
            }
            Some("model/rerouted") => {
                row.reported = None;
                row.mixed = true;
            }
            _ => {}
        }
    }
}

impl Thread {
    /// What `turn` added since the last totals.
    fn increase(&mut self, params: &Value, turn: &str) -> Result<Totals, &'static str> {
        let mut more = totals(params).map_err(|()| "invalid")?;
        let before = self.totals.replace(more).ok_or("ambiguous")?;
        if self.baseline_turn.as_deref() == Some(turn) {
            // The baseline already included part of this turn.
            return Err("ambiguous");
        }
        // Codex restarts from zero when a request exceeds the context window.
        if more != [0; 5] {
            for (count, before) in more.iter_mut().zip(before) {
                *count -= before;
            }
        }
        if more.iter().any(|count| *count < 0) {
            return Err("ambiguous");
        }
        Ok(more)
    }
}

/// `totalTokens` is left out: a full context sets it to the window's size.
fn totals(params: &Value) -> Result<Totals, ()> {
    let mut totals = [0; 5];
    for (count, field) in totals.iter_mut().zip(FIELDS) {
        *count = token_count(params["tokenUsage"]["total"].get(field))?.ok_or(())?;
    }
    Ok(totals)
}

impl Counts {
    fn add(&mut self, [input, read, write, output, reasoning]: Totals) -> Result<(), ()> {
        if read.checked_add(write).is_none_or(|cache| cache > input) || reasoning > output {
            return Err(());
        }
        let sum = |count: Option<i64>, more: i64| count.unwrap_or(0).checked_add(more).ok_or(());
        // Codex also writes 0 for a detail the provider left out.
        let detail = |count, more| sum(count, more).map(|sum| Some(sum).filter(|sum| *sum > 0));
        let (input, output) = (sum(self.input, input)?, sum(self.output, output)?);
        input.checked_add(output).ok_or(())?;
        *self = Self {
            input: Some(input),
            output: Some(output),
            read: detail(self.read, read)?,
            write: detail(self.write, write)?,
            reasoning: detail(self.reasoning, reasoning)?,
            ..Self::default()
        };
        Ok(())
    }
}
