use serde::Serialize;
use serde_json::Value;

use super::Protocol;

#[derive(Clone, Copy, Default)]
pub(crate) struct TokenUsage {
    input: Option<i64>,
    output: Option<i64>,
    total: Option<i64>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tokens {
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) total_tokens: i64,
}

impl Tokens {
    pub(crate) fn add(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

impl TokenUsage {
    pub(crate) fn reported(self) -> bool {
        self.input.is_some() || self.output.is_some() || self.total.is_some()
    }

    pub(crate) fn budget_tokens(self) -> Option<i64> {
        if self.total.is_none() && (self.input.is_none() || self.output.is_none()) {
            return None;
        }
        let tokens = self.tokens();
        Some(
            tokens
                .total_tokens
                .max(tokens.input_tokens.saturating_add(tokens.output_tokens)),
        )
    }

    pub(crate) fn tokens(self) -> Tokens {
        let input = self.input.unwrap_or(0);
        let output = self.output.unwrap_or(0);
        Tokens {
            input_tokens: input,
            output_tokens: output,
            total_tokens: self.total.unwrap_or_else(|| input.saturating_add(output)),
        }
    }

    pub(super) fn observe(&mut self, protocol: Protocol, event: &Value) {
        let (input, output, total) = match protocol {
            Protocol::ChatCompletions => counts(
                &event["usage"],
                "prompt_tokens",
                "completion_tokens",
                "total_tokens",
            ),
            Protocol::Responses => counts(
                &event["response"]["usage"],
                "input_tokens",
                "output_tokens",
                "total_tokens",
            ),
            Protocol::Anthropic => {
                let usage = match event["type"].as_str() {
                    Some("message_start") => &event["message"]["usage"],
                    Some("message_delta") => &event["usage"],
                    _ => return,
                };
                let input = count(&usage["input_tokens"]).map(|input| {
                    input
                        + count(&usage["cache_read_input_tokens"]).unwrap_or(0)
                        + count(&usage["cache_creation_input_tokens"]).unwrap_or(0)
                });
                (input, count(&usage["output_tokens"]), None)
            }
            Protocol::Gemini => {
                let usage = &event["usageMetadata"];
                let (input, candidates, total) = counts(
                    usage,
                    "promptTokenCount",
                    "candidatesTokenCount",
                    "totalTokenCount",
                );
                let thoughts = count(&usage["thoughtsTokenCount"]);
                let output = (candidates.is_some() || thoughts.is_some())
                    .then(|| candidates.unwrap_or(0) + thoughts.unwrap_or(0));
                (input, output, total)
            }
        };
        self.input = input.or(self.input);
        self.output = output.or(self.output);
        self.total = total.or(self.total);
    }
}

fn counts(
    value: &Value,
    input: &str,
    output: &str,
    total: &str,
) -> (Option<i64>, Option<i64>, Option<i64>) {
    (
        count(&value[input]),
        count(&value[output]),
        count(&value[total]),
    )
}

fn count(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|value| (0..=i64::from(i32::MAX)).contains(value))
}
