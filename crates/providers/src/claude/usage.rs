//! What Claude Code says its turns use.
//!
//! It counts twice. Each request says what it used as it answers, and that is what a turn is known
//! by while it runs. The `result` that ends the turn holds, in `modelUsage`, what the whole
//! conversation used until then by model, with its subagents and the small requests the CLI makes
//! on its own. The turn is what those totals grew by. `usage`, beside them, is the turn of the main
//! agent alone, so it never stands for the turn while there are totals.
//!
//! A process that resumes a conversation goes on with its totals when the one before it ended on
//! its own, and starts from zero when that one was killed. Both happen in one conversation and no
//! message says which did, so the first totals of a process are held against two things: what the
//! log counted of the conversation, and what the requests of this turn used ([`ClaudeUsage::ends`]).
//!
//! The totals round each cost apart, so costs are compared once they are millionths of a dollar and
//! the turns of a conversation add up to what its CLI says of it.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use yunta_domain::prices::Speed;
use yunta_domain::spend::{TokenTotals, Usd};

use super::SYNTHETIC;
use crate::port::{ModelUsage, RequestUsage, TurnUsage};
use crate::tally::Tally;

/// What a conversation used, by model.
type Totals = BTreeMap<String, Total>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Total {
    tokens: TokenTotals,
    /// `None` when the CLI does not know it, or did not say it of all of these tokens.
    cost: Option<Usd>,
}

/// What the totals of the next `result` are compared with.
enum Before {
    /// What this process said last, or nothing in a conversation it began.
    Said(Totals),
    /// What the log counted of the conversation this process resumes: nothing, when no turn of it
    /// said what it used.
    Counted(Totals),
    /// Some of what was counted has no model, so nothing says which total holds it.
    Unknown,
}

pub(super) struct ClaudeUsage {
    before: Before,
    requests: Requests,
}

impl ClaudeUsage {
    pub(super) fn new(resumes: bool, already_counted: &[ModelUsage]) -> Self {
        let mut before = if resumes {
            Before::Counted(Totals::new())
        } else {
            Before::Said(Totals::new())
        };
        before.count(already_counted);
        Self {
            before,
            requests: Requests::default(),
        }
    }

    /// What `frame` says a request used and no frame said before.
    pub(super) fn hears(&mut self, frame: &Value) -> Option<RequestUsage> {
        self.requests.hears(frame)
    }

    /// What the turn that `result` ends used.
    ///
    /// The first totals of a resumed conversation go on from what the log counted only when they
    /// grew by at least what the requests of this turn used. When they did not, and they hold
    /// nothing of the cache beyond those requests, they started again and are the turn: every
    /// turn of the main agent goes through the cache, and the CLI's own requests do not. Otherwise
    /// they hold older turns that cannot be told apart, and the turn is what its requests used.
    pub(super) fn ends(&mut self, result: &Value) -> Option<TurnUsage> {
        let requests = std::mem::take(&mut self.requests).in_turn(result.get("usage"));
        let reasoning = result
            .pointer("/usage/output_tokens_details/thinking_tokens")
            .and_then(Value::as_u64);
        let Some(totals) = result.get("modelUsage").and_then(totals) else {
            let RequestsOfTurn {
                tally, is_complete, ..
            } = requests?;
            let models = tally.into_models();
            // The next totals hold this turn.
            self.before.count(&models);
            return Some(TurnUsage {
                models,
                reasoning,
                uncertain: !is_complete,
            });
        };
        let seen = requests.as_ref().map(|turn| turn.tally.tokens());
        let seen = seen.unwrap_or_default();
        let grew = match &self.before {
            Before::Said(before) => Some(grown(&totals, before).unwrap_or_else(|| whole(&totals))),
            Before::Counted(before) => Some(before)
                .filter(|before| !before.is_empty())
                .and_then(|before| grown(&totals, before))
                .filter(|grew| sum(grew).goes_on_from(&seen))
                .or_else(|| {
                    let all = whole(&totals);
                    let beyond = sum(&all).since(seen);
                    let is_this_turn = beyond.cache_read == 0 && beyond.cache_write == 0;
                    is_this_turn.then_some(all)
                }),
            Before::Unknown => None,
        };
        self.before = Before::Said(totals);
        let uncertain = grew.is_none();
        let models = grew.or_else(|| Some(requests?.tally.into_models()));
        Some(TurnUsage {
            models: models.unwrap_or_default(),
            reasoning,
            uncertain,
        })
    }
}

impl Before {
    /// Takes in what `turn` used and no totals said.
    fn count(&mut self, turn: &[ModelUsage]) {
        for used in turn {
            let (Self::Said(totals) | Self::Counted(totals), Some(model)) =
                (&mut *self, &used.model)
            else {
                *self = Self::Unknown;
                return;
            };
            add(totals, model.clone(), used.tokens, used.reported);
        }
    }
}

fn add(totals: &mut Totals, model: String, tokens: TokenTotals, cost: Option<Usd>) {
    match totals.get_mut(&model) {
        Some(known) => {
            known.tokens = known.tokens.plus(tokens);
            known.cost = known
                .cost
                .zip(cost)
                .map(|(sum, more)| sum.saturating_add(more));
        }
        None => {
            totals.insert(model, Total { tokens, cost });
        }
    }
}

/// Reads a `modelUsage`. One model has two keys when a session also ran it with a larger context,
/// and they are one here. `None` for one with no model, which counts nothing, and for one that
/// leaves a count out: a total that is not whole would take tokens from its turn.
fn totals(model_usage: &Value) -> Option<Totals> {
    let mut totals = Totals::new();
    for (key, used) in model_usage.as_object()? {
        let id = used.get("canonicalModel").and_then(Value::as_str);
        let id = id.unwrap_or_else(|| without_context(key));
        let count = |key| used.get(key).and_then(Value::as_u64);
        let tokens = TokenTotals {
            uncached_input: count("inputTokens")?,
            cache_write: count("cacheCreationInputTokens")?,
            // A part of the count before, which older versions do not say.
            cache_write_1h: count("cacheCreationEphemeral1hInputTokens").unwrap_or(0),
            cache_read: count("cacheReadInputTokens")?,
            output: count("outputTokens")?,
        };
        let basis = used.get("costBasis").and_then(Value::as_str);
        let cost = used
            .get("costUSD")
            .and_then(Value::as_f64)
            .filter(|_| matches!(basis, None | Some("list" | "managed")))
            .and_then(Usd::from_dollars);
        add(&mut totals, id.to_owned(), tokens, cost);
    }
    (!totals.is_empty()).then_some(totals)
}

/// `claude-opus-5-5` for `claude-opus-5-5[1m]`.
fn without_context(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

/// What `now` grew by since `before`. `None` when it is less than it was, so it started again.
fn grown(now: &Totals, before: &Totals) -> Option<Vec<ModelUsage>> {
    let goes_on = before.iter().all(|(model, was)| {
        now.get(model)
            .is_some_and(|is| is.tokens.goes_on_from(&was.tokens))
    });
    goes_on.then(|| {
        let nothing = Total {
            tokens: TokenTotals::default(),
            cost: Some(Usd::ZERO),
        };
        used(now.iter().map(|(model, is)| {
            let was = before.get(model).unwrap_or(&nothing);
            let cost = is.cost.zip(was.cost).filter(|(is, was)| is >= was);
            let grew = Total {
                tokens: is.tokens.since(was.tokens),
                cost: cost.map(|(is, was)| is.saturating_sub(was)),
            };
            (model.clone(), grew)
        }))
    })
}

fn whole(totals: &Totals) -> Vec<ModelUsage> {
    used(totals.clone())
}

fn used(totals: impl IntoIterator<Item = (String, Total)>) -> Vec<ModelUsage> {
    totals
        .into_iter()
        .filter(|(_, it)| !it.tokens.is_zero() || it.cost.is_some_and(|cost| !cost.is_zero()))
        .map(|(model, Total { tokens, cost })| ModelUsage {
            model: Some(model),
            tokens,
            reported: cost,
        })
        .collect()
}

fn sum(models: &[ModelUsage]) -> TokenTotals {
    models
        .iter()
        .fold(TokenTotals::default(), |sum, used| sum.plus(used.tokens))
}

/// The requests of one turn, as they answer.
///
/// A request says what it used when it starts, again with each block of its answer, and in full
/// when it ends. Each time holds the ones before. A request without an ID, as behind some gateways,
/// is the one its agent has open: a new one starts with the stream of its answer or after a tool.
#[derive(Default)]
struct Requests {
    by_id: HashMap<String, Request>,
    /// The request each agent has open, by the tool call the agent runs in. The main agent runs
    /// in none.
    open: HashMap<Option<String>, String>,
    /// How many had no ID, which names the next one.
    unnamed: u64,
    /// The last model the main agent was answered by.
    main_model: Option<String>,
}

#[derive(Default)]
struct Request {
    model: Option<String>,
    tokens: TokenTotals,
    speed: Speed,
    of_subagent: bool,
    has_id: bool,
}

/// What the requests of a turn used, with the main agent's settled to what `result` says of it.
struct RequestsOfTurn {
    tally: Tally,
    /// Whether that is all of the turn: `result` counted the main agent whole, and it had no
    /// subagent, whose requests can end without saying it.
    is_complete: bool,
}

impl Requests {
    fn hears(&mut self, frame: &Value) -> Option<RequestUsage> {
        let agent = frame.get("parent_tool_use_id").and_then(Value::as_str);
        let agent = agent.map(str::to_owned);
        let says = |pointer: &str| frame.pointer(pointer).and_then(Value::as_str);
        match (says("/type")?, says("/event/type")) {
            ("stream_event", Some("message_start")) => {
                self.open.remove(&agent);
                self.takes(agent, frame.pointer("/event/message")?)
            }
            ("stream_event", Some("message_delta")) => self.takes(agent, frame.get("event")?),
            ("assistant", _) => self.takes(agent, frame.get("message")?),
            ("user", _) => {
                let blocks = frame
                    .pointer("/message/content")
                    .and_then(Value::as_array)?;
                let ran_a_tool = blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"));
                if ran_a_tool {
                    self.open.remove(&agent);
                }
                None
            }
            _ => None,
        }
    }

    /// Takes in a message of the API, or the part of one that ends it, and says what is new.
    fn takes(&mut self, agent: Option<String>, message: &Value) -> Option<RequestUsage> {
        let says = |key: &str| message.get(key).and_then(Value::as_str).map(str::trim);
        let model = says("model").filter(|model| !model.is_empty());
        if model == Some(SYNTHETIC) {
            return None;
        }
        let of_subagent = agent.is_some();
        let request = self.request(agent, says("id").filter(|id| !id.is_empty()));
        request.of_subagent = of_subagent;
        if let Some(model) = model {
            request.model = Some(without_context(model).to_owned());
        }
        let model = request.model.clone();
        let usage = message.get("usage");
        if let Some(speed) = usage.and_then(|it| it.get("speed")).and_then(Value::as_str) {
            request.speed = if speed == "fast" {
                Speed::Fast
            } else {
                Speed::Standard
            };
        }
        let new = usage.map(tokens).unwrap_or_default().since(request.tokens);
        request.tokens = request.tokens.plus(new);
        let used = RequestUsage {
            model: model.clone(),
            tokens: new,
            context: request.tokens.input(),
            speed: request.speed,
        };
        if !of_subagent && model.is_some() {
            self.main_model = model;
        }
        (!new.is_zero()).then_some(used)
    }

    /// The request `id` names, or the one `agent` has open.
    fn request(&mut self, agent: Option<String>, id: Option<&str>) -> &mut Request {
        let open = self.open.get(&agent).cloned();
        let key = match (id, open) {
            (Some(id), Some(open)) => {
                // It says its ID later than what it used.
                let is_unnamed = self.by_id.get(&open).is_some_and(|known| !known.has_id);
                if is_unnamed && !self.by_id.contains_key(id) {
                    if let Some(request) = self.by_id.remove(&open) {
                        self.by_id.insert(id.to_owned(), request);
                    }
                }
                id.to_owned()
            }
            (Some(id), None) => id.to_owned(),
            (None, Some(open)) => open,
            (None, None) => {
                self.unnamed += 1;
                format!("unnamed {}", self.unnamed)
            }
        };
        self.open.insert(agent, key.clone());
        let request = self.by_id.entry(key).or_default();
        request.has_id |= id.is_some();
        request
    }

    /// What they used. `usage` is what the `result` of their turn says of the main agent. `None`
    /// when neither says anything.
    fn in_turn(self, usage: Option<&Value>) -> Option<RequestsOfTurn> {
        let usage = usage.filter(|usage| usage.is_object());
        if self.by_id.is_empty() && usage.is_none() {
            return None;
        }
        let mut main = Tally::default();
        let mut subagents = Tally::default();
        for request in self.by_id.into_values() {
            let of = if request.of_subagent {
                &mut subagents
            } else {
                &mut main
            };
            of.add(request.model, request.tokens);
        }
        let says = |key: &str| {
            usage
                .and_then(|usage| usage.get(key))
                .is_some_and(Value::is_u64)
        };
        let has_subagents = !subagents.tokens().is_zero();
        let is_complete = says("input_tokens") && says("output_tokens") && !has_subagents;
        if let Some(usage) = usage {
            let seen = main.tokens();
            let or_seen =
                |key: &str, seen: u64| usage.get(key).and_then(Value::as_u64).unwrap_or(seen);
            let whole = TokenTotals {
                uncached_input: or_seen("input_tokens", seen.uncached_input),
                cache_write: or_seen("cache_creation_input_tokens", seen.cache_write),
                cache_write_1h: usage
                    .pointer("/cache_creation/ephemeral_1h_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(seen.cache_write_1h),
                cache_read: or_seen("cache_read_input_tokens", seen.cache_read),
                output: or_seen("output_tokens", seen.output),
            };
            main.settle(whole, self.main_model);
        }
        for used in subagents.into_models() {
            main.add(used.model, used.tokens);
        }
        Some(RequestsOfTurn {
            tally: main,
            is_complete,
        })
    }
}

/// Reads a `usage` of the API.
fn tokens(usage: &Value) -> TokenTotals {
    let count = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    TokenTotals {
        uncached_input: count("input_tokens"),
        cache_write: count("cache_creation_input_tokens"),
        cache_write_1h: usage
            .pointer("/cache_creation/ephemeral_1h_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read: count("cache_read_input_tokens"),
        output: count("output_tokens"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const HAIKU: &str = "claude-haiku-5-5";
    const OPUS: &str = "claude-opus-5-6";

    /// Uncached input, written to the cache, read from it, and output, as Claude Code lists them.
    fn tokens_of([uncached_input, cache_write, cache_read, output]: [u64; 4]) -> TokenTotals {
        TokenTotals {
            uncached_input,
            cache_write,
            cache_read,
            output,
            ..TokenTotals::default()
        }
    }

    fn used_by(model: &str, tokens: [u64; 4], micros: Option<u64>) -> ModelUsage {
        ModelUsage {
            model: Some(model.to_owned()),
            tokens: tokens_of(tokens),
            reported: micros.map(Usd::from_micros),
        }
    }

    fn turn(models: Vec<ModelUsage>, uncertain: bool) -> Option<TurnUsage> {
        Some(TurnUsage {
            models,
            reasoning: None,
            uncertain,
        })
    }

    fn api_usage([input, write, read, output]: [u64; 4]) -> Value {
        json!({
            "input_tokens": input,
            "cache_creation_input_tokens": write,
            "cache_read_input_tokens": read,
            "output_tokens": output,
        })
    }

    /// What `modelUsage` holds of one model.
    fn total([input, write, read, output]: [u64; 4], dollars: f64) -> Value {
        json!({
            "inputTokens": input,
            "cacheCreationInputTokens": write,
            "cacheReadInputTokens": read,
            "outputTokens": output,
            "costUSD": dollars,
            "costBasis": "list",
        })
    }

    fn result(usage: [u64; 4], totals: Value) -> Value {
        json!({"type": "result", "usage": api_usage(usage), "modelUsage": totals})
    }

    fn answers(id: &str, model: &str, usage: [u64; 4]) -> Value {
        json!({"type": "assistant", "parent_tool_use_id": null,
            "message": {"id": id, "model": model, "usage": api_usage(usage)}})
    }

    fn of_subagent(mut frame: Value) -> Value {
        frame["parent_tool_use_id"] = json!("toolu_1");
        frame
    }

    /// Three turns Claude Code 2.1.358 reported, the last one after `--resume` in a new process.
    fn recorded() -> [Value; 3] {
        [
            (
                [2, 4386, 649, 4],
                [2, 4386, 649, 4],
                0.000_885_890_000_000_000_1,
            ),
            (
                [2, 41, 5034, 4],
                [1212, 4427, 5683, 22],
                0.001_074_430_000_000_000_1,
            ),
            ([2, 40, 5074, 3], [1214, 4467, 10757, 25], 0.001_134_87),
        ]
        .map(|(usage, totals, dollars)| result(usage, json!({HAIKU: total(totals, dollars)})))
    }

    #[test]
    fn each_turn_is_what_the_totals_of_the_conversation_grew_by() {
        let [first, second, resumed] = recorded();
        let mut process = ClaudeUsage::new(false, &[]);
        let turns = [process.ends(&first), process.ends(&second)];
        let turns = turns.map(Option::unwrap);
        assert_eq!(
            turns.each_ref().map(|turn| turn.models.clone()),
            [
                [used_by(HAIKU, [2, 4386, 649, 4], Some(886))],
                // The second one holds a request the CLI made on its own.
                [used_by(HAIKU, [1210, 41, 5034, 18], Some(188))],
            ]
        );

        let counted: Vec<ModelUsage> = turns.into_iter().flat_map(|turn| turn.models).collect();
        let last = ClaudeUsage::new(true, &counted).ends(&resumed).unwrap();
        assert!(!last.uncertain);
        assert_eq!(last.models, [used_by(HAIKU, [2, 40, 5074, 3], Some(61))]);
        // Together they cost what the CLI says of the conversation, to the millionth.
        let cost = counted.iter().chain(&last.models);
        let cost = cost.fold(Usd::ZERO, |sum, used| {
            sum.saturating_add(used.reported.unwrap())
        });
        assert_eq!(Some(cost), Usd::from_dollars(0.001_134_87));
    }

    #[test]
    fn a_resumed_conversation_nobody_counted_is_what_its_requests_used() {
        let [.., resumed] = recorded();
        let mut process = ClaudeUsage::new(true, &[]);
        process.hears(&answers("a", HAIKU, [2, 40, 5074, 1]));
        assert_eq!(
            process.ends(&resumed),
            turn(vec![used_by(HAIKU, [2, 40, 5074, 3], None)], true)
        );
        let next = result(
            [2, 5, 5114, 3],
            json!({HAIKU: total([1216, 4472, 15871, 28], 0.002)}),
        );
        assert_eq!(
            process.ends(&next),
            turn(vec![used_by(HAIKU, [2, 5, 5114, 3], Some(865))], false)
        );
    }

    #[test]
    fn what_was_counted_under_no_model_is_not_counted_again() {
        let counted = ModelUsage {
            tokens: tokens_of([1000, 0, 0, 10]),
            ..ModelUsage::default()
        };
        let resumed = ClaudeUsage::new(true, std::slice::from_ref(&counted));
        let mut went_on = ClaudeUsage::new(false, &[]);
        let nameless = json!({"type": "result", "usage": api_usage([1000, 0, 0, 10])});
        assert_eq!(went_on.ends(&nameless), turn(vec![counted], false));
        for mut process in [resumed, went_on] {
            process.hears(&answers("a", HAIKU, [2, 0, 0, 1]));
            assert_eq!(
                process.ends(&result(
                    [2, 0, 0, 4],
                    json!({HAIKU: total([1002, 0, 0, 14], 0.1)})
                )),
                turn(vec![used_by(HAIKU, [2, 0, 0, 4], None)], true)
            );
            assert_eq!(
                process.ends(&result(
                    [3, 0, 0, 5],
                    json!({HAIKU: total([1005, 0, 0, 19], 0.3)})
                )),
                turn(vec![used_by(HAIKU, [3, 0, 0, 5], Some(200_000))], false)
            );
        }
    }

    /// Two were reported by Claude Code 2.1.358 after its process was killed. The last is larger
    /// than what was counted, so its totals alone look as if they went on.
    #[test]
    fn totals_that_start_again_are_the_whole_turn() {
        for (counted, own) in [
            ([2, 824, 4170, 82], [2, 114, 4993, 14]),
            ([4, 938, 9163, 96], [2, 39, 5151, 43]),
            ([2, 824, 4170, 82], [2, 900, 5000, 100]),
        ] {
            let counted = [used_by(HAIKU, counted, Some(900))];
            let again = result(own, json!({HAIKU: total(own, 0.0005)}));
            let whole = turn(vec![used_by(HAIKU, own, Some(500))], false);
            assert_eq!(ClaudeUsage::new(true, &counted).ends(&again), whole);
            assert_eq!(ClaudeUsage::new(true, &[]).ends(&again), whole);
        }
        // In one process there is nothing to doubt: they went down.
        let mut process = ClaudeUsage::new(false, &[]);
        process.ends(&result(
            [9, 9, 9, 9],
            json!({HAIKU: total([9, 9, 9, 9], 0.2)}),
        ));
        assert_eq!(
            process.ends(&result(
                [1, 0, 9, 1],
                json!({HAIKU: total([1, 0, 9, 1], 0.1)})
            )),
            turn(vec![used_by(HAIKU, [1, 0, 9, 1], Some(100_000))], false)
        );
    }

    #[test]
    fn a_killed_turn_the_log_did_not_count_whole_is_counted_with_the_next() {
        let counted = [used_by(HAIKU, [2, 824, 4170, 8], None)];
        let next = result(
            [2, 114, 4993, 14],
            json!({HAIKU: total([4, 938, 9163, 96], 0.001)}),
        );
        assert_eq!(
            ClaudeUsage::new(true, &counted).ends(&next),
            turn(vec![used_by(HAIKU, [2, 114, 4993, 88], None)], false)
        );
    }

    #[test]
    fn subagents_and_requests_of_the_cli_are_counted_once_by_model() {
        let mut process = ClaudeUsage::new(false, &[]);
        process.hears(&answers("a", OPUS, [5, 100, 0, 10]));
        let subagent = process.hears(&of_subagent(answers("b", HAIKU, [7, 0, 50, 3])));
        assert_eq!(
            subagent,
            Some(RequestUsage {
                model: Some(HAIKU.to_owned()),
                tokens: tokens_of([7, 0, 50, 3]),
                context: 57,
                speed: Speed::Standard,
            })
        );
        let mut of_opus = total([5, 100, 0, 12], 0.003);
        of_opus["canonicalModel"] = json!(OPUS);
        of_opus["cacheCreationEphemeral1hInputTokens"] = json!(100);
        let mut end = result(
            [5, 100, 0, 12],
            json!({
                "claude-opus-5-6[1m]": of_opus,
                OPUS: total([1, 0, 0, 1], 0.001),
                HAIKU: total([907, 0, 50, 23], 0.000_2),
                "claude-sonnet-5-6": total([0, 0, 0, 0], 0.0),
            }),
        );
        end["usage"]["output_tokens_details"] = json!({"thinking_tokens": 6});
        let mut opus = used_by(OPUS, [6, 100, 0, 13], Some(4000));
        opus.tokens.cache_write_1h = 100;
        assert_eq!(
            process.ends(&end),
            Some(TurnUsage {
                models: vec![used_by(HAIKU, [907, 0, 50, 23], Some(200)), opus],
                reasoning: Some(6),
                uncertain: false,
            })
        );
    }

    #[test]
    fn a_cost_the_cli_does_not_know_is_not_reported() {
        for (basis, reported) in [
            (json!("list"), Some(500)),
            (json!("managed"), Some(500)),
            (json!(null), Some(500)),
            (json!("unknown"), None),
        ] {
            let mut of_haiku = total([2, 0, 0, 4], 0.000_5);
            of_haiku["costBasis"] = basis.clone();
            assert_eq!(
                ClaudeUsage::new(false, &[]).ends(&result([2, 0, 0, 4], json!({HAIKU: of_haiku}))),
                turn(vec![used_by(HAIKU, [2, 0, 0, 4], reported)], false),
                "{basis}"
            );
        }
    }

    #[test]
    fn without_totals_a_turn_is_what_its_result_says_of_it() {
        let end = |usage: Value| json!({"type": "result", "usage": usage});
        let mut process = ClaudeUsage::new(false, &[]);
        process.hears(&answers("a", HAIKU, [2, 10, 0, 1]));
        assert_eq!(
            process.ends(&end(api_usage([2, 10, 0, 9]))),
            turn(vec![used_by(HAIKU, [2, 10, 0, 9], None)], false)
        );
        // The totals that come later hold that turn, and it is not counted again.
        assert_eq!(
            process.ends(&result(
                [3, 0, 10, 4],
                json!({HAIKU: total([5, 10, 10, 13], 0.1)})
            )),
            turn(vec![used_by(HAIKU, [3, 0, 10, 4], None)], false)
        );

        // A turn with a subagent is not whole in it.
        process.hears(&answers("b", HAIKU, [2, 0, 0, 1]));
        process.hears(&of_subagent(answers("c", OPUS, [7, 0, 0, 3])));
        let with_subagent = process.ends(&end(api_usage([2, 0, 0, 5]))).unwrap();
        assert!(with_subagent.uncertain);
        assert_eq!(
            with_subagent.models,
            [
                used_by(HAIKU, [2, 0, 0, 5], None),
                used_by(OPUS, [7, 0, 0, 3], None)
            ]
        );
    }

    #[test]
    fn a_result_that_leaves_counters_out_does_not_confirm_its_turn() {
        for (usage, expected) in [
            (json!({"input_tokens": 35}), [35, 0, 0, 0]),
            (json!({"output_tokens": 3}), [0, 0, 0, 3]),
            (
                json!({"input_tokens": null, "output_tokens": 0}),
                [0, 0, 0, 0],
            ),
            (json!({"server_tool_use": {}}), [0, 0, 0, 0]),
        ] {
            let used = ClaudeUsage::new(false, &[])
                .ends(&json!({"type": "result", "usage": usage}))
                .unwrap();
            assert!(used.uncertain, "{usage}");
            assert_eq!(sum(&used.models), tokens_of(expected), "{usage}");
        }
        for usage in [json!(null), json!({}), json!({"output_tokens": 4})] {
            let mut process = ClaudeUsage::new(false, &[]);
            process.hears(&answers("a", HAIKU, [1000, 0, 0, 0]));
            let used = process
                .ends(&json!({"type": "result", "usage": usage}))
                .unwrap();
            assert!(used.uncertain, "{usage}");
            assert_eq!(sum(&used.models).uncached_input, 1000, "{usage}");
        }
        assert_eq!(
            ClaudeUsage::new(false, &[]).ends(&json!({"type": "result"})),
            None
        );
    }

    /// The result holds over what the requests said, up or down.
    #[test]
    fn a_result_corrects_requests_that_said_too_much() {
        let mut process = ClaudeUsage::new(false, &[]);
        process.hears(&answers("a", HAIKU, [500, 0, 0, 0]));
        assert_eq!(
            process.ends(&json!({"type": "result", "usage": api_usage([400, 0, 0, 1])})),
            turn(vec![used_by(HAIKU, [400, 0, 0, 1], None)], false)
        );
    }

    /// The order and the counts of Claude Code 2.1.358: only the end of a request says all its
    /// output.
    #[test]
    fn a_request_says_only_what_it_had_not_said() {
        let mut process = ClaudeUsage::new(false, &[]);
        let mut says = |frame: Value| process.hears(&frame);
        let mut usage = api_usage([2, 824, 4170, 8]);
        usage["cache_creation"] = json!({"ephemeral_1h_input_tokens": 824});
        usage["speed"] = json!("fast");
        let message = json!({"id": "a", "model": "claude-haiku-5-5[1m]", "usage": usage});
        let mut tokens = tokens_of([2, 824, 4170, 8]);
        tokens.cache_write_1h = 824;
        let first = RequestUsage {
            model: Some(HAIKU.to_owned()),
            tokens,
            context: 4996,
            speed: Speed::Fast,
        };
        let starts = json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": {"type": "message_start", "message": message}});
        assert_eq!(says(starts), Some(first.clone()));
        let block = json!({"type": "assistant", "parent_tool_use_id": null, "message": message});
        assert_eq!(says(block.clone()), None);
        let ends = json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": {"type": "message_delta", "usage": api_usage([2, 824, 4170, 79])}});
        assert_eq!(
            says(ends),
            Some(RequestUsage {
                tokens: tokens_of([0, 0, 0, 71]),
                ..first
            })
        );
        assert_eq!(says(block), None);
        // What the CLI writes itself is no request.
        assert_eq!(says(answers("b", SYNTHETIC, [0, 0, 0, 5])), None);
    }

    #[test]
    fn a_request_without_an_id_is_the_one_its_agent_has_open() {
        let mut process = ClaudeUsage::new(false, &[]);
        let block = json!({"type": "assistant", "message": {"usage": {"input_tokens": 100}}});
        let of_a_subagent = of_subagent(block.clone());
        let starts = |id: Value| {
            json!({"type": "stream_event",
            "event": {"type": "message_start", "message": {"id": id}}})
        };
        let tool_result =
            json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}});
        let named = json!({"type": "assistant",
            "message": {"id": "a", "usage": {"input_tokens": 100}}});
        for (step, (frame, new)) in [
            (&block, 100),
            (&block, 0),
            (&of_a_subagent, 100),
            (&block, 0),
            // It says its ID late.
            (&named, 0),
            (&starts(json!("b")), 0),
            (&block, 100),
            (&block, 0),
            (&starts(json!(null)), 0),
            (&block, 100),
            (&tool_result, 0),
            (&block, 100),
            (&of_a_subagent, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let said = process.hears(frame).unwrap_or_default();
            assert_eq!(said.tokens.uncached_input, new, "step {step}");
        }
        let used = process.ends(&json!({"type": "result"})).unwrap();
        assert!(used.uncertain);
        assert_eq!(sum(&used.models).uncached_input, 500);
    }

    #[test]
    fn totals_of_no_model_leave_the_turn_to_what_its_main_agent_used() {
        let mut usage = ClaudeUsage::new(false, &[]);
        let used = usage.ends(&json!({
            "usage": {"input_tokens": 51, "output_tokens": 2},
            "modelUsage": {},
        }));
        let used = used.unwrap();
        assert_eq!((sum(&used.models).total(), used.uncertain), (53, false));
    }

    #[test]
    fn totals_that_leave_a_count_out_do_not_take_it_from_the_turn() {
        for count in [
            "inputTokens",
            "cacheCreationInputTokens",
            "cacheReadInputTokens",
            "outputTokens",
        ] {
            let mut process = ClaudeUsage::new(false, &[]);
            process.hears(&answers("a", HAIKU, [2, 10, 5, 1]));
            let mut totals = total([2, 10, 5, 9], 0.1);
            totals[count] = json!(null);
            assert_eq!(
                process.ends(&result([2, 10, 5, 9], json!({HAIKU: totals}))),
                turn(vec![used_by(HAIKU, [2, 10, 5, 9], None)], false),
                "{count}"
            );
        }
    }
}
