//! Token usage reported by the Claude Code CLI.
use super::{now_ms, token_count, valid, Attempt, Counts};
use serde_json::Value;

/// The only Claude Code release whose per-turn usage has been verified.
const CLAUDE_CODE_VERSION: &str = "2.1.355";
/// Base input, cache writes, cache reads and output, in that order: the
/// fields of a `result`'s per-model usage and of its main-loop `usage`.
const CLAUDE_MODEL_FIELDS: [&str; 4] = [
    "inputTokens",
    "cacheCreationInputTokens",
    "cacheReadInputTokens",
    "outputTokens",
];
const CLAUDE_MAIN_LOOP_FIELDS: [&str; 4] = [
    "input_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "output_tokens",
];
/// The longest summary line inspected for usage, without its newline.
const MAX_LINE: usize = 1 << 20;

impl Attempt {
    pub(in crate::assistant) fn claude_init(&mut self, json: &Value) {
        // An init that follows the result does not verify it.
        if let Some(row) = self.row.as_mut().filter(|row| row.received == 0) {
            let verified = json["claude_code_version"] == CLAUDE_CODE_VERSION;
            row.gap = Some(if verified {
                "interrupted"
            } else {
                "unsupported"
            });
        }
    }

    /// The `result` that ends this attempt's turn. The CLI numbers the results
    /// of a process from 0, and the first one with an index is final.
    /// `expected` tells whether this one has the index the turn must have.
    pub(in crate::assistant) fn claude_result(&mut self, json: &Value, expected: bool) {
        let Some(row) = self.row.as_mut() else { return };
        if row.gap == Some("unsupported") {
            self.claude_gap("unsupported");
            return;
        }
        if !expected {
            self.claude_gap("ambiguous");
            return;
        }
        if row.received != 0 {
            return;
        }
        // This field alone covers just this turn and also the CLI's own
        // compaction: `modelUsage` includes earlier turns of a resumed
        // session, `usage` only the main loop.
        let usage = &json["model_usage_since_last_result"];
        let Ok(counts) = Counts::claude(usage) else {
            self.claude_gap("invalid");
            return;
        };
        // A result without tokens says nothing about what failed requests used.
        row.gap = match (counts.input, counts.output) {
            (Some(0), Some(0)) | (None, None) => Some("absent"),
            (Some(input), Some(output)) => input.checked_add(output).is_none().then_some("invalid"),
            _ => Some("partial"),
        };
        // Counts date from their receipt, a turn without any from its error.
        row.received = match (row.gap, self.failed) {
            (Some("absent" | "invalid"), Some(time)) => time,
            _ => now_ms(),
        };
        // The main loop is part of the per-model usage. It exceeds it when a
        // stream broke and its retry alone was counted.
        self.unfinished = CLAUDE_MAIN_LOOP_FIELDS
            .into_iter()
            .zip([counts.base, counts.write, counts.read, counts.output])
            .any(|(field, counted)| json["usage"][field].as_i64() > counted)
            .then_some(("interrupted", row.received));
        let mut used = usage
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, usage)| CLAUDE_MODEL_FIELDS.iter().any(|field| usage[*field] != 0))
            .map(|(model, _)| model);
        (row.reported, row.mixed) = match (used.next(), used.next()) {
            (Some(model), None) => (valid(model).then(|| model.clone()), false),
            (first, _) => (None, first.is_some()),
        };
        // The CLI also writes 0 for a cache count the provider left out.
        row.counts = Counts {
            read: counts.read.filter(|count| *count > 0),
            write: counts.write.filter(|count| *count > 0),
            ..counts
        };
    }

    /// Notes output whose tokens cannot be counted. An accepted result keeps
    /// its counts; without one, none that follows can be trusted. The gap then
    /// dates from the turn's first sign of trouble, an error included.
    fn claude_gap(&mut self, gap: &'static str) {
        let Some(row) = self.row.as_mut() else { return };
        if row.received == 0 {
            row.gap = Some(gap);
            row.received = self.failed.unwrap_or_else(now_ms);
        } else {
            self.unfinished.get_or_insert((gap, now_ms()));
        }
    }

    /// The length so far of a summary line still being read.
    pub(in crate::assistant) fn claude_partial_line(&mut self, length: usize) {
        if length > MAX_LINE {
            // It may be a result.
            self.claude_gap("ambiguous");
        }
    }

    /// One stdout line of a Claude Code summary, whose only turn has result 0.
    pub(in crate::assistant) fn claude_line(&mut self, line: &[u8]) {
        if line.len() > MAX_LINE {
            self.claude_gap("ambiguous");
            return;
        }
        let Ok(json) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if json["type"] == "result" {
            self.claude_result(&json, json["result_index"] == 0);
        } else if json["type"] == "system" && json["subtype"] == "init" {
            self.claude_init(&json);
        }
    }
}

impl Counts {
    /// Adds up the models of a Claude Code turn. A count that any of them
    /// lacks is unknown for the turn.
    fn claude(usage: &Value) -> Result<Self, ()> {
        let models = match usage {
            Value::Object(models) => models,
            Value::Null => return Ok(Self::default()),
            _ => return Err(()),
        };
        let mut totals = [Some(0_i64); 4];
        for model in models.values() {
            for (total, field) in totals.iter_mut().zip(CLAUDE_MODEL_FIELDS) {
                *total = match (*total, token_count(model.get(field))?) {
                    (Some(total), Some(count)) => Some(total.checked_add(count).ok_or(())?),
                    _ => None,
                };
            }
        }
        let [base, write, read, output] = totals;
        let input = match (base, write, read) {
            (Some(base), Some(write), Some(read)) => Some(
                base.checked_add(write)
                    .and_then(|sum| sum.checked_add(read))
                    .ok_or(())?,
            ),
            _ => None,
        };
        Ok(Self {
            base,
            input,
            output,
            read,
            write,
            ..Self::default()
        })
    }
}
