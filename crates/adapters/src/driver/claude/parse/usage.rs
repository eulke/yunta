//! Per-turn Claude `stream-json` usage accounting and rate-limit tracking.

use std::collections::HashSet;

use jiff::Timestamp;
use serde_json::Value;
use yunta_core::events::{FailureCause, RefusalCause};
use yunta_core::port::{AgentError, AgentEvent, AgentOutcome};

use crate::failure;

#[derive(Debug, Default)]
pub(super) struct LimitReading {
    resets_at: Option<Timestamp>,
    assistant_limited: bool,
}

impl LimitReading {
    pub(super) fn rate_limit_event(&mut self, value: &Value) {
        let info = value.get("rate_limit_info");
        if info
            .and_then(|info| info.get("status"))
            .and_then(Value::as_str)
            == Some("rejected")
        {
            self.resets_at = info
                .and_then(|info| info.get("resetsAt"))
                .and_then(Value::as_i64)
                .and_then(|secs| Timestamp::from_second(secs).ok());
        }
    }

    pub(super) fn assistant(&mut self, value: &Value) {
        self.assistant_limited = value.get("error").and_then(Value::as_str) == Some("rate_limit");
    }

    fn ends_limited(&mut self, result: &Value) -> bool {
        let assistant = std::mem::take(&mut self.assistant_limited);
        assistant || result.get("api_error_status").and_then(Value::as_u64) == Some(429)
    }
}

#[derive(Debug, Default)]
pub(super) struct Reported {
    messages: HashSet<String>,
    spent: Spent,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Spent {
    input: Option<u64>,
    cached: Option<u64>,
    output: Option<u64>,
}

impl Spent {
    fn of(usage: &Value) -> Self {
        let count = |field: &str| usage.get(field).and_then(Value::as_u64);
        let read = [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .map(count);
        Spent {
            input: read
                .iter()
                .any(Option::is_some)
                .then(|| read.iter().flatten().sum()),
            cached: count("cache_read_input_tokens"),
            output: count("output_tokens"),
        }
    }

    fn plus(self, other: Spent) -> Spent {
        let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
        Spent {
            input: add(self.input, other.input),
            cached: add(self.cached, other.cached),
            output: add(self.output, other.output),
        }
    }

    fn beyond(self, said: Spent) -> Spent {
        let rest = |total: Option<u64>, said: Option<u64>| {
            total.map(|t| t.saturating_sub(said.unwrap_or(0)))
        };
        Spent {
            input: rest(self.input, said.input),
            cached: rest(self.cached, said.cached),
            output: rest(self.output, said.output),
        }
    }

    fn says_anything(self) -> bool {
        [self.input, self.cached, self.output]
            .into_iter()
            .flatten()
            .any(|count| count > 0)
    }

    fn as_usage(self) -> AgentEvent {
        AgentEvent::Usage {
            input_tokens: self.input,
            output_tokens: self.output,
            cached_input_tokens: self.cached,
        }
    }
}

pub(super) fn message_usage(value: &Value, reported: &mut Reported) -> Option<AgentEvent> {
    let message = value.get("message")?;
    let id = message.get("id")?.as_str()?;
    let usage = message.get("usage")?;
    if !reported.messages.insert(id.to_string()) {
        return None;
    }
    let spent = Spent::of(usage);
    reported.spent = reported.spent.plus(spent);
    Some(spent.as_usage())
}

pub(super) fn result_events(
    value: &Value,
    reported: &mut Reported,
    limit: &mut LimitReading,
) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    if let Some(usage) = value.get("usage") {
        let total = Spent::of(usage);
        let rest = total.beyond(reported.spent);
        reported.spent = total;
        if rest.says_anything() {
            events.push(rest.as_usage());
        }
    }

    let Some(is_error) = value.get("is_error").and_then(Value::as_bool) else {
        events.push(AgentEvent::Failed {
            error: AgentError::message("the CLI's result line has no `is_error`"),
            cause: FailureCause::Refused(RefusalCause::Final),
        });
        return events;
    };
    events.push(if is_error {
        let message = value
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("session ended with an error and no result text")
            .to_string();
        let cause = if limit.ends_limited(value) {
            FailureCause::Limit {
                resets_at: limit.resets_at,
            }
        } else {
            failure::classify(&message)
        };
        AgentEvent::Failed {
            error: AgentError::message(message),
            cause,
        }
    } else {
        AgentEvent::Completed {
            result: AgentOutcome {
                summary: value
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            },
        }
    });
    events
}
