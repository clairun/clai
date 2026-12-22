//! Token usage reported by the Claude Code CLI.
use super::{now_ms, valid, Attempt, Counts};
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

/// What one `result` says about its turn.
struct Report {
    gap: Option<&'static str>,
    counts: Counts,
    reported: Option<String>,
    mixed: bool,
    unfinished: bool,
}

impl Report {
    /// Of the usage in a `result`, `model_usage_since_last_result` alone
    /// covers just this turn and also the CLI's own compaction: `modelUsage`
    /// includes earlier turns of a resumed session, `usage` only the main loop.
    fn new(json: &Value) -> Self {
        let usage = &json["model_usage_since_last_result"];
        let Ok(counts) = Counts::claude(usage) else {
            return Self {
                gap: Some("invalid"),
                counts: Counts::default(),
                reported: None,
                mixed: false,
                unfinished: false,
            };
        };
        // A result without tokens says nothing about what failed requests used.
        let gap = match (counts.input, counts.output) {
            (Some(0), Some(0)) | (None, None) => Some("absent"),
            (Some(input), Some(output)) => input.checked_add(output).is_none().then_some("invalid"),
            _ => Some("partial"),
        };
        // The main loop is part of the per-model usage. It exceeds it when a
        // stream broke and its retry alone was counted.
        let unfinished = CLAUDE_MAIN_LOOP_FIELDS
            .into_iter()
            .zip([counts.base, counts.write, counts.read, counts.output])
            .any(|(field, counted)| json["usage"][field].as_i64() > counted);
        let mut used = usage
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, usage)| CLAUDE_MODEL_FIELDS.iter().any(|field| usage[*field] != 0))
            .map(|(model, _)| model);
        let (reported, mixed) = match (used.next(), used.next()) {
            (Some(model), None) => (valid(model).then(|| model.clone()), false),
            (first, _) => (None, first.is_some()),
        };
        Self {
            gap,
            // The CLI also writes 0 for a cache count the provider left out.
            counts: Counts {
                read: counts.read.filter(|count| *count > 0),
                write: counts.write.filter(|count| *count > 0),
                ..counts
            },
            reported,
            mixed,
            unfinished,
        }
    }
}

/// Tells a repeated `result` from another one.
fn result_id(json: &Value) -> Option<(String, i64)> {
    let uuid = json["uuid"].as_str().filter(|id| valid(id))?;
    Some((uuid.to_owned(), json["result_index"].as_i64()?))
}

impl Attempt {
    pub(in crate::assistant) fn claude_frame(&mut self, json: &Value) {
        let Some(row) = self.row.as_mut() else { return };
        if json["type"] == "system" && json["subtype"] == "init" {
            if row.received == 0 {
                let verified = json["claude_code_version"] == CLAUDE_CODE_VERSION;
                row.gap = Some(if verified {
                    "interrupted"
                } else {
                    "unsupported"
                });
            }
            return;
        }
        if json["type"] != "result" {
            return;
        }
        let id = result_id(json);
        let first = row.received == 0;
        if first {
            row.received = now_ms();
        }
        if row.gap == Some("unsupported") {
            self.result = self.result.take().or(id);
            return;
        }
        let report = Report::new(json);
        if first {
            self.result = id;
            self.unfinished = report.unfinished;
            row.gap = report.gap;
            row.counts = report.counts;
            row.reported = report.reported;
            row.mixed = report.mixed;
            return;
        }
        let repeated = id.is_some()
            && id == self.result
            && self.unfinished == report.unfinished
            && row.gap == report.gap
            && row.counts == report.counts
            && row.reported == report.reported
            && row.mixed == report.mixed;
        if !repeated {
            row.gap = Some("ambiguous");
        }
    }

    /// Whether `json` repeats the result that ended this attempt's turn.
    pub(in crate::assistant) fn has_claude_result(&self, json: &Value) -> bool {
        self.result.is_some() && self.result == result_id(json)
    }

    /// One stdout line of a Claude Code summary.
    pub(in crate::assistant) fn claude_line(&mut self, line: &[u8]) {
        const MAX_LINE: usize = 1 << 20;
        if line.len() <= MAX_LINE {
            if let Ok(json) = serde_json::from_slice::<Value>(line) {
                self.claude_frame(&json);
            }
        } else if let Some(row) = &mut self.row {
            // It may have been the result, so no other one can be trusted. The
            // receipt time keeps a later init from accepting one.
            row.gap = Some("ambiguous");
            row.received = now_ms();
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
                let count = match &model[field] {
                    Value::Null => None,
                    count => Some(count.as_i64().filter(|n| *n >= 0).ok_or(())?),
                };
                *total = match (*total, count) {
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
