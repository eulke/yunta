//! What Codex says its turns use.
//!
//! It says it once for each request a thread makes: what that one used (`last`) and what the
//! thread did until then (`total`), which tells a notification sent twice. An agent the thread
//! starts has a thread of its own on the same connection, with its own model and its own totals,
//! and what it uses is part of the turn that runs.
//!
//! A thread that is resumed says its last notification again before its first turn, so what a
//! thread says before it starts one was counted by the process that ran it.

use std::collections::HashMap;

use serde_json::Value;
use yunta_domain::prices::Speed;
use yunta_domain::spend::TokenTotals;

use crate::port::{name_at, RequestUsage, TurnUsage};
use crate::tally::Tally;

/// The tier of OpenAI's API that answers faster and has prices of its own, by the name it has and
/// by the one older settings hold.
const FAST_TIERS: [&str; 2] = ["priority", "fast"];

#[derive(Default)]
pub(super) struct CodexUsage {
    threads: HashMap<String, Thread>,
    turn: OpenTurn,
}

#[derive(Default)]
struct Thread {
    model: Option<String>,
    /// The model Codex moved its turn to.
    rerouted_to: Option<String>,
    speed: Speed,
    /// Whether it started a turn on this connection.
    has_started: bool,
    total: Option<Counters>,
}

/// What was said since the last turn ended.
#[derive(Default)]
struct OpenTurn {
    tally: Tally,
    reasoning: u64,
    /// Whether anything was said.
    is_heard: bool,
    /// Whether something said could not be read.
    has_unread: bool,
}

/// One `last` or `total`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Counters {
    tokens: TokenTotals,
    reasoning: u64,
}

impl Counters {
    /// Codex counts in the input what the cache held and what it took in.
    fn read(counters: &Value) -> Option<Self> {
        let count = |key: &str| counters.get(key).and_then(Value::as_u64);
        let cache_read = count("cachedInputTokens")?;
        let cache_write = count("cacheWriteInputTokens").unwrap_or(0);
        let input = count("inputTokens")?;
        let output = count("outputTokens")?;
        Some(Self {
            tokens: TokenTotals {
                uncached_input: input.saturating_sub(cache_read).saturating_sub(cache_write),
                cache_write,
                cache_read,
                output,
                ..TokenTotals::default()
            },
            reasoning: count("reasoningOutputTokens").unwrap_or(0).min(output),
        })
    }
}

impl CodexUsage {
    /// Takes in the answer to `thread/start` or `thread/resume` for `thread`.
    pub(super) fn opened(&mut self, thread: &str, answer: &Value) {
        let thread = self.thread(thread);
        // What it says later may be read first.
        if thread.model.is_none() {
            thread.model = name_at(answer, "/model").or_else(|| name_at(answer, "/thread/model"));
            thread.speed = speed(answer);
        }
    }

    /// What the notification `method` says a request used.
    pub(super) fn hears(&mut self, method: &str, params: &Value) -> Option<RequestUsage> {
        let id = params.get("threadId").and_then(Value::as_str);
        match method {
            "turn/started" => {
                let thread = self.thread(id?);
                thread.has_started = true;
                thread.rerouted_to = None;
            }
            "model/rerouted" => self.thread(id?).rerouted_to = name_at(params, "/toModel"),
            "thread/settings/updated" => {
                let settings = params.get("threadSettings")?;
                let thread = self.thread(id?);
                thread.model = name_at(settings, "/model").or(thread.model.take());
                thread.speed = speed(settings);
            }
            "item/started" | "item/completed" => self.starts_agent(id?, params.get("item")?),
            "thread/tokenUsage/updated" => {
                let said = id.zip(params.get("tokenUsage")).and_then(|(id, usage)| {
                    let read = |key: &str| usage.get(key).and_then(Counters::read);
                    Some((id, read("last")?, read("total")?))
                });
                let Some((id, last, total)) = said else {
                    self.turn.is_heard = true;
                    self.turn.has_unread = true;
                    return None;
                };
                return self.used(id, last, total);
            }
            _ => {}
        }
        None
    }

    fn used(&mut self, id: &str, last: Counters, total: Counters) -> Option<RequestUsage> {
        let thread = self.thread(id);
        let is_repeated = thread.total.replace(total) == Some(total);
        if is_repeated || !thread.has_started {
            return None;
        }
        let model = thread.rerouted_to.clone().or_else(|| thread.model.clone());
        let used = RequestUsage {
            model: model.clone(),
            tokens: last.tokens,
            context: last.tokens.input(),
            speed: thread.speed,
        };
        self.turn.is_heard = true;
        self.turn.reasoning = self.turn.reasoning.saturating_add(last.reasoning);
        self.turn.tally.add(model, last.tokens);
        (!last.tokens.is_zero()).then_some(used)
    }

    /// Learns the model of an agent that `parent` started. It runs in the tier of its parent, whose
    /// settings it takes.
    fn starts_agent(&mut self, parent: &str, item: &Value) {
        let Some(model) = name_at(item, "/model") else {
            return;
        };
        let speed = self.thread(parent).speed;
        let agents = match item.get("type").and_then(Value::as_str) {
            Some("subAgentActivity") => item.get("agentThreadId").and_then(Value::as_str),
            // The first is the only one: it is the thread that this call started.
            Some("collabAgentToolCall") => {
                item.pointer("/receiverThreadIds/0").and_then(Value::as_str)
            }
            _ => None,
        };
        if let Some(agent) = agents {
            let agent = self.thread(agent);
            agent.model = Some(model);
            agent.speed = speed;
        }
    }

    /// What the turn that ends used.
    pub(super) fn ends(&mut self) -> Option<TurnUsage> {
        let turn = std::mem::take(&mut self.turn);
        turn.is_heard.then(|| TurnUsage {
            models: turn.tally.into_models(),
            reasoning: Some(turn.reasoning),
            uncertain: turn.has_unread,
        })
    }

    fn thread(&mut self, id: &str) -> &mut Thread {
        self.threads.entry(id.to_owned()).or_default()
    }
}

/// The speed that the settings of a thread ask for.
fn speed(settings: &Value) -> Speed {
    let tier = settings.get("serviceTier").and_then(Value::as_str);
    if tier.is_some_and(|tier| FAST_TIERS.contains(&tier)) {
        Speed::Fast
    } else {
        Speed::Standard
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::port::ModelUsage;

    const SOL: &str = "gpt-6.2-sol";
    const LUNA: &str = "gpt-6-luna";

    /// Input with the cached ones in it, cached, written to the cache, output and reasoning, as
    /// Codex lists them.
    fn counters([input, cached, written, output, reasoning]: [u64; 5]) -> Value {
        json!({
            "inputTokens": input,
            "cachedInputTokens": cached,
            "cacheWriteInputTokens": written,
            "outputTokens": output,
            "reasoningOutputTokens": reasoning,
            "totalTokens": input + output,
        })
    }

    fn says(
        usage: &mut CodexUsage,
        thread: &str,
        last: [u64; 5],
        total: [u64; 5],
    ) -> Option<TokenTotals> {
        let params = json!({
            "threadId": thread,
            "turnId": "t",
            "tokenUsage": {"last": counters(last), "total": counters(total)},
        });
        let used = usage.hears("thread/tokenUsage/updated", &params)?;
        assert_eq!(used.context, last[0], "it sent the whole input");
        Some(used.tokens)
    }

    fn starts_turn(usage: &mut CodexUsage, thread: &str) {
        usage.hears(
            "turn/started",
            &json!({"threadId": thread, "turn": {"id": "t"}}),
        );
    }

    fn on(thread: &str, model: &str) -> CodexUsage {
        let mut usage = CodexUsage::default();
        usage.opened(thread, &json!({"model": model, "serviceTier": null}));
        usage
    }

    fn tokens_of([uncached_input, cache_write, cache_read, output]: [u64; 4]) -> TokenTotals {
        TokenTotals {
            uncached_input,
            cache_write,
            cache_read,
            output,
            ..TokenTotals::default()
        }
    }

    fn used_by(model: &str, tokens: [u64; 4]) -> ModelUsage {
        ModelUsage {
            model: Some(model.to_owned()),
            tokens: tokens_of(tokens),
            reported: None,
        }
    }

    /// A turn of Codex 0.180.0 that started an agent, which ended while the turn went on.
    #[test]
    fn each_request_is_counted_once_and_for_the_model_of_its_thread() {
        let mut usage = on("own", SOL);
        starts_turn(&mut usage, "own");
        let first = says(
            &mut usage,
            "own",
            [16676, 6144, 0, 54, 9],
            [16676, 6144, 0, 54, 9],
        );
        assert_eq!(first, Some(tokens_of([10532, 0, 6144, 54])));

        let agent = json!({"threadId": "own", "item": {"type": "subAgentActivity",
            "kind": "started", "agentThreadId": "agent", "model": LUNA}});
        usage.hears("item/started", &agent);
        starts_turn(&mut usage, "agent");
        says(
            &mut usage,
            "agent",
            [19978, 16673, 0, 5, 0],
            [19978, 16673, 0, 5, 0],
        )
        .unwrap();

        let second = [33428, 22817, 0, 69, 9];
        says(&mut usage, "own", [16752, 16673, 0, 15, 0], second).unwrap();
        assert_eq!(
            says(&mut usage, "own", [16752, 16673, 0, 15, 0], second),
            None
        );
        says(
            &mut usage,
            "own",
            [16830, 16749, 0, 5, 0],
            [50258, 39566, 0, 74, 9],
        )
        .unwrap();

        assert_eq!(
            usage.ends(),
            Some(TurnUsage {
                models: vec![
                    used_by(SOL, [50258 - 39566, 0, 39566, 74]),
                    used_by(LUNA, [19978 - 16673, 0, 16673, 5]),
                ],
                reasoning: Some(9),
                uncertain: false,
            })
        );
        assert_eq!(usage.ends(), None, "nothing was said since");
    }

    /// Codex 0.180.0 sends the last notification of a resumed thread again, with the totals of its
    /// older turns.
    #[test]
    fn a_resumed_thread_is_not_charged_for_what_it_says_again() {
        let mut usage = on("own", SOL);
        let old = [35742, 31172, 0, 13, 0];
        assert_eq!(says(&mut usage, "own", [17879, 17860, 0, 7, 0], old), None);
        assert_eq!(usage.ends(), None);

        starts_turn(&mut usage, "own");
        assert_eq!(says(&mut usage, "own", [17879, 17860, 0, 7, 0], old), None);
        says(
            &mut usage,
            "own",
            [17900, 17870, 0, 8, 2],
            [53642, 49042, 0, 21, 2],
        )
        .unwrap();
        let turn = usage.ends().unwrap();
        assert_eq!(turn.models, [used_by(SOL, [30, 0, 17870, 8])]);
        assert_eq!(turn.reasoning, Some(2));
    }

    #[test]
    fn what_a_request_writes_to_the_cache_is_no_plain_input() {
        let mut usage = on("own", SOL);
        starts_turn(&mut usage, "own");
        assert_eq!(
            says(
                &mut usage,
                "own",
                [1000, 600, 300, 10, 0],
                [1000, 600, 300, 10, 0]
            ),
            Some(tokens_of([100, 300, 600, 10]))
        );
    }

    /// A thread that was made shorter says so with a `last` that no request used.
    #[test]
    fn a_notification_whose_total_did_not_move_is_no_request() {
        let mut usage = on("own", SOL);
        starts_turn(&mut usage, "own");
        let total = [1000, 0, 0, 10, 0];
        says(&mut usage, "own", total, total).unwrap();
        assert_eq!(says(&mut usage, "own", [0, 0, 0, 0, 0], total), None);
        assert_eq!(
            usage.ends().unwrap().models,
            [used_by(SOL, [1000, 0, 0, 10])]
        );
    }

    #[test]
    fn a_turn_with_counts_nobody_can_read_is_uncertain() {
        for params in [
            json!({"threadId": "own", "tokenUsage": {"total": {"inputTokens": 35}}}),
            json!({"threadId": "own"}),
            json!({"tokenUsage": {"last": counters([1; 5]), "total": counters([1; 5])}}),
        ] {
            let mut usage = on("own", SOL);
            starts_turn(&mut usage, "own");
            assert_eq!(usage.hears("thread/tokenUsage/updated", &params), None);
            let turn = usage.ends().unwrap();
            assert!(turn.uncertain && turn.models.is_empty(), "{params}");
        }
    }

    #[test]
    fn a_request_says_the_model_and_the_speed_it_ran_at() {
        let mut usage = CodexUsage::default();
        usage.opened(
            "own",
            &json!({"thread": {"model": SOL}, "serviceTier": "priority"}),
        );
        let mut total = 0;
        let mut next = |usage: &mut CodexUsage| {
            total += 10;
            let params = json!({"threadId": "own", "tokenUsage": {
                "last": counters([10, 0, 0, 0, 0]), "total": counters([total, 0, 0, 0, 0])}});
            let used = usage.hears("thread/tokenUsage/updated", &params).unwrap();
            (used.model.unwrap(), used.speed)
        };
        starts_turn(&mut usage, "own");
        assert_eq!(next(&mut usage), (SOL.to_owned(), Speed::Fast));
        let moved = json!({"threadId": "own", "fromModel": SOL, "toModel": LUNA});
        usage.hears("model/rerouted", &moved);
        assert_eq!(next(&mut usage), (LUNA.to_owned(), Speed::Fast));
        let settings = json!({"threadId": "own",
            "threadSettings": {"model": SOL, "serviceTier": null}});
        usage.hears("thread/settings/updated", &settings);
        // Codex moves one turn, and the next one is its own again.
        starts_turn(&mut usage, "own");
        assert_eq!(next(&mut usage), (SOL.to_owned(), Speed::Standard));
    }
}
