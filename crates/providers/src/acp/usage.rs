//! What an ACP agent says its turns use.
//!
//! The protocol has the totals of the session: `usage` in the answer to a prompt, and the cost in
//! the `usage_update`s while it runs. Antigravity has the totals of the turn, which start at zero
//! in each one, in that same `usage` and in a field of its own of every update. Which of the two
//! an agent speaks is known by what it is, or by that field ([`Scope`]).
//!
//! The protocol does not say whether the input holds the cached tokens, nor whether the output
//! holds the thoughts, and agents differ. The total they send beside them does, so the ways of
//! counting that do not add up to it are ruled out as messages come ([`Way`]).

use serde_json::Value;
use yunta_domain::prices::Speed;
use yunta_domain::spend::{TokenTotals, Usd};
use yunta_provider_catalog::KnownCli;

use crate::port::{ModelUsage, RequestUsage, TurnUsage};
use crate::tally::Tally;

/// Where Antigravity says what the turn used until then.
const OF_THE_TURN: &str = "/_meta/antigravity/turnUsage";

/// What the counts of an agent are the total of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Turn,
    Session,
}

/// A way of counting tokens.
#[derive(Clone, Copy)]
struct Way {
    /// Whether the input leaves the cached tokens out.
    cached_apart: bool,
    /// Whether the output leaves the thoughts out.
    thoughts_apart: bool,
}

impl Way {
    const OF_ANTIGRAVITY: Self = Self {
        cached_apart: true,
        thoughts_apart: false,
    };
    /// Every one there is. The first holds while nothing rules it out.
    const ALL: [Self; 4] = [
        Self {
            cached_apart: false,
            thoughts_apart: true,
        },
        Self {
            cached_apart: false,
            thoughts_apart: false,
        },
        Self {
            cached_apart: true,
            thoughts_apart: true,
        },
        Self::OF_ANTIGRAVITY,
    ];
}

/// What an agent counts, as it says it.
#[derive(Clone, Copy, Default)]
struct Counters {
    input: u64,
    output: u64,
    cached_read: u64,
    cached_write: u64,
    thoughts: Option<u64>,
}

impl Counters {
    /// Takes in what `message` says of them, which can be only some. `false` when it says none.
    fn take(&mut self, message: &Value) -> bool {
        let says = |key: &str| message.get(key).and_then(Value::as_u64);
        let mut says_any = false;
        for (key, count) in [
            ("inputTokens", &mut self.input),
            ("outputTokens", &mut self.output),
            ("cachedReadTokens", &mut self.cached_read),
            ("cachedWriteTokens", &mut self.cached_write),
        ] {
            if let Some(said) = says(key) {
                *count = said;
                says_any = true;
            }
        }
        if let Some(said) = says("thoughtTokens") {
            self.thoughts = Some(said);
            says_any = true;
        }
        says_any
    }

    /// The tokens they are when counted in `way`. `None` when they cannot be.
    fn tokens(&self, way: Way) -> Option<TokenTotals> {
        let cached = self.cached_read.saturating_add(self.cached_write);
        let thoughts = self.thoughts.unwrap_or(0);
        Some(TokenTotals {
            uncached_input: if way.cached_apart {
                self.input
            } else {
                self.input.checked_sub(cached)?
            },
            cache_write: self.cached_write,
            cache_read: self.cached_read,
            output: if way.thoughts_apart {
                self.output.checked_add(thoughts)?
            } else {
                (thoughts <= self.output).then_some(self.output)?
            },
            ..TokenTotals::default()
        })
    }
}

/// What the session used when the turn began, as its agent counts it.
struct Before {
    /// Zero for an agent that counts by turn.
    tokens: TokenTotals,
    /// `false` when a session is resumed and nobody counted it, so what its agent says can hold
    /// older turns.
    is_known: bool,
    /// `None` when nobody knows it.
    thoughts: Option<u64>,
    /// `None` when nobody knows it.
    cost: Option<Usd>,
}

pub(super) struct AcpUsage {
    scope: Scope,
    /// The ways of counting that nothing the agent said rules out. Never empty.
    ways: Vec<Way>,
    before: Before,
    said: Counters,
    /// What it said last, counted.
    now: TokenTotals,
    /// What it said the session cost, last by each model that answered in this turn, in order.
    costs: Vec<(Option<String>, Usd)>,
    /// What was heard since the last turn ended.
    turn: Tally,
    is_heard: bool,
}

/// What a turn used until some message.
struct UntilThere {
    tokens: TokenTotals,
    /// Whether the message can be read in only one way, and goes on from what the session used
    /// before.
    is_certain: bool,
}

impl AcpUsage {
    /// `already_counted` is what the log counted of the session, when this one resumes it.
    pub(super) fn new(
        cli: Option<KnownCli>,
        resumes: bool,
        already_counted: &[ModelUsage],
    ) -> Self {
        let tokens = already_counted
            .iter()
            .fold(TokenTotals::default(), |sum, used| sum.plus(used.tokens));
        let cost = already_counted.iter().try_fold(Usd::ZERO, |sum, used| {
            Some(sum.saturating_add(used.reported?))
        });
        let mut usage = Self {
            scope: Scope::Session,
            ways: Way::ALL.to_vec(),
            before: Before {
                tokens,
                is_known: !resumes || !already_counted.is_empty(),
                thoughts: (!resumes).then_some(0),
                cost,
            },
            said: Counters::default(),
            now: tokens,
            costs: Vec::new(),
            turn: Tally::default(),
            is_heard: false,
        };
        match cli {
            Some(KnownCli::Antigravity) => usage.counts_by_turn(),
            Some(KnownCli::Claude | KnownCli::Codex) | None => {}
        }
        usage
    }

    fn counts_by_turn(&mut self) {
        self.scope = Scope::Turn;
        self.ways = vec![Way::OF_ANTIGRAVITY];
        self.before.tokens = TokenTotals::default();
        self.before.is_known = true;
        self.before.thoughts = Some(0);
    }

    /// What a `usage_update` says was used and no message said before. `model` is the one that
    /// answers.
    pub(super) fn hears(&mut self, update: &Value, model: Option<String>) -> Option<RequestUsage> {
        let of_the_turn = update.pointer(OF_THE_TURN);
        if of_the_turn.is_some() && self.scope == Scope::Session {
            self.counts_by_turn();
        }
        let currency = update.pointer("/cost/currency").and_then(Value::as_str);
        let amount = update.pointer("/cost/amount").and_then(Value::as_f64);
        let dollars = amount.filter(|_| currency == Some("USD"));
        if let Some(cost) = dollars.and_then(Usd::from_dollars) {
            match self.costs.last_mut() {
                Some((answered, until_there)) if *answered == model => *until_there = cost,
                Some(_) | None => self.costs.push((model.clone(), cost)),
            }
            self.is_heard = true;
        }
        let (counters, context) = match self.scope {
            Scope::Turn => (of_the_turn?, None),
            Scope::Session => (update, update.get("used").and_then(Value::as_u64)),
        };
        let new = self.takes(counters)?.tokens.since(self.turn.tokens());
        self.turn.add(model.clone(), new);
        (!new.is_zero()).then(|| RequestUsage {
            model,
            tokens: new,
            context: context.unwrap_or_else(|| new.input()),
            speed: Speed::Standard,
        })
    }

    /// Takes in what `message` counts. `None` when it counts nothing.
    fn takes(&mut self, message: &Value) -> Option<UntilThere> {
        if !self.said.take(message) {
            return None;
        }
        self.is_heard = true;
        let said = self.said;
        let total = message.get("totalTokens").and_then(Value::as_u64);
        let mut fitting = self.ways.clone();
        fitting.retain(|way| {
            let tokens = said.tokens(*way);
            tokens.is_some_and(|tokens| total.is_none_or(|total| tokens.total() == total))
        });
        let has_a_way = !fitting.is_empty();
        if has_a_way {
            self.ways = fitting;
        }
        let mut counts = self.ways.iter().filter_map(|way| said.tokens(*way));
        self.now = counts.next().unwrap_or(TokenTotals {
            uncached_input: said.input,
            cache_write: said.cached_write,
            cache_read: said.cached_read,
            output: said.output,
            ..TokenTotals::default()
        });
        let is_the_only_one = counts.all(|other| other == self.now);
        // An agent that starts counting again says less than before, and that is all it used.
        let goes_on = self.now.goes_on_from(&self.before.tokens);
        Some(UntilThere {
            tokens: if goes_on {
                self.now.since(self.before.tokens)
            } else {
                self.now
            },
            is_certain: has_a_way && is_the_only_one && goes_on,
        })
    }

    /// What the turn that ends used. `answer` is the `usage` in the answer to its prompt. `None`
    /// when nothing was said of it.
    pub(super) fn ends(
        &mut self,
        answer: Option<&Value>,
        model: Option<String>,
    ) -> Option<TurnUsage> {
        let whole = answer.and_then(|answer| self.takes(answer));
        let mut turn = std::mem::take(&mut self.turn);
        if !std::mem::take(&mut self.is_heard) {
            return None;
        }
        if let Some(whole) = &whole {
            turn.settle(whole.tokens, model.clone());
        }
        let mut models = turn.into_models();
        let is_of_one_model = models.len() == 1;
        for (answered, cost) in self.costs_of_the_turn() {
            let of_it = models
                .iter_mut()
                .find(|used| is_of_one_model || used.model == answered);
            match of_it {
                Some(used) => {
                    used.reported = Some(used.reported.unwrap_or(Usd::ZERO).saturating_add(cost));
                }
                None => models.push(ModelUsage {
                    model: answered,
                    tokens: TokenTotals::default(),
                    reported: Some(cost),
                }),
            }
        }
        let thoughts = self.said.thoughts.zip(self.before.thoughts);
        let used = TurnUsage {
            models,
            reasoning: thoughts.map(|(now, before)| now.saturating_sub(before)),
            uncertain: !self.before.is_known || !whole.is_some_and(|whole| whole.is_certain),
        };
        self.next();
        Some(used)
    }

    /// What each model that answered cost: what the cost of the session grew by until another one
    /// answered. Nothing when nobody knows what the session had cost before.
    fn costs_of_the_turn(&mut self) -> Vec<(Option<String>, Usd)> {
        let said = std::mem::take(&mut self.costs);
        let before = self.before.cost;
        if let Some((_, until_there)) = said.last() {
            self.before.cost = Some(*until_there);
        }
        let Some(mut before) = before else {
            return Vec::new();
        };
        let mut costs = Vec::new();
        for (model, until_there) in said {
            // An agent that starts counting again says less than before.
            let cost = if until_there >= before {
                until_there.saturating_sub(before)
            } else {
                until_there
            };
            before = until_there;
            // One that knows no price says zero.
            if !cost.is_zero() {
                costs.push((model, cost));
            }
        }
        costs
    }

    /// The next turn goes on from here.
    fn next(&mut self) {
        match self.scope {
            Scope::Turn => self.said = Counters::default(),
            Scope::Session => {
                self.before.tokens = self.now;
                self.before.is_known = true;
                self.before.thoughts = Some(self.said.thoughts.unwrap_or(0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NEON: &str = "gemini-4-neon";

    fn tokens_of([uncached_input, cache_write, cache_read, output]: [u64; 4]) -> TokenTotals {
        TokenTotals {
            uncached_input,
            cache_write,
            cache_read,
            output,
            ..TokenTotals::default()
        }
    }

    fn model() -> Option<String> {
        Some(NEON.to_owned())
    }

    fn used_by_neon(tokens: [u64; 4], reported: Option<u64>) -> ModelUsage {
        ModelUsage {
            model: model(),
            tokens: tokens_of(tokens),
            reported: reported.map(Usd::from_micros),
        }
    }

    fn turn(tokens: [u64; 4], reasoning: Option<u64>, uncertain: bool) -> Option<TurnUsage> {
        Some(TurnUsage {
            models: vec![used_by_neon(tokens, None)],
            reasoning,
            uncertain,
        })
    }

    /// Input, read from the cache, output, thoughts and total, as an agent lists them.
    fn counts([input, read, output, thoughts, total]: [u64; 5]) -> Value {
        json!({
            "inputTokens": input,
            "cachedReadTokens": read,
            "cachedWriteTokens": 0,
            "outputTokens": output,
            "thoughtTokens": thoughts,
            "totalTokens": total,
        })
    }

    fn antigravity_says(counts: Value) -> Value {
        json!({"sessionUpdate": "usage_update", "used": 9, "size": 1_048_576,
            "_meta": {"antigravity": {"turnUsage": counts}}})
    }

    /// Two turns that Antigravity 1.6.4 reported in one session, of three and two file reads:
    /// every update, and then the answer.
    fn recorded() -> [(Vec<[u64; 5]>, [u64; 5]); 2] {
        [
            (
                vec![
                    [16979, 0, 349, 229, 17328],
                    [19761, 16980, 477, 237, 37218],
                    [22325, 36740, 605, 245, 59670],
                    [24889, 59062, 624, 262, 84575],
                ],
                [24889, 59062, 624, 262, 84575],
            ),
            (
                vec![
                    [2166, 22837, 165, 45, 25168],
                    [4862, 47743, 293, 53, 52898],
                    [7426, 75343, 304, 62, 83073],
                ],
                [7426, 75343, 304, 62, 83073],
            ),
        ]
    }

    #[test]
    fn each_turn_of_antigravity_is_counted_from_zero() {
        let mut usage = AcpUsage::new(Some(KnownCli::Antigravity), false, &[]);
        // It opens with how full the context is, which counts nothing.
        let opens = json!({"sessionUpdate": "usage_update", "used": 0, "size": 1_048_576});
        assert_eq!(usage.hears(&opens, model()), None);
        let mut turns = Vec::new();
        let mut requests = Vec::new();
        for (updates, answer) in recorded() {
            for update in updates {
                let used = usage.hears(&antigravity_says(counts(update)), model());
                let used = used.unwrap();
                assert_eq!(used.context, used.tokens.input());
                requests.push(used.tokens);
            }
            turns.push(usage.ends(Some(&counts(answer)), model()));
        }
        assert_eq!(
            turns,
            [
                turn([24889, 0, 59062, 624], Some(262), false),
                turn([7426, 0, 75343, 304], Some(62), false),
            ]
        );
        // Its input leaves the cached tokens out, so they are not taken off it.
        let expected = [
            [16979, 0, 0, 349],
            [2782, 0, 16980, 128],
            [2564, 0, 19760, 128],
            [2564, 0, 22322, 19],
            [2166, 0, 22837, 165],
            [2696, 0, 24906, 128],
            [2564, 0, 27600, 11],
        ];
        assert_eq!(requests, expected.map(tokens_of));
    }

    /// A person can declare Antigravity as a provider of their own, and then only its messages say
    /// what it is.
    #[test]
    fn an_agent_that_says_what_its_turn_used_is_counted_by_turn() {
        let counted = [used_by_neon([90_000, 0, 90_000, 900], None)];
        let mut usage = AcpUsage::new(None, true, &counted);
        for (updates, answer) in recorded() {
            for update in updates {
                usage.hears(&antigravity_says(counts(update)), model());
            }
            let [input, read, output, thoughts, _] = answer;
            assert_eq!(
                usage.ends(Some(&counts(answer)), model()),
                turn([input, 0, read, output], Some(thoughts), false)
            );
        }
    }

    #[test]
    fn a_turn_of_any_other_agent_is_what_the_totals_of_its_session_grew_by() {
        let first = counts([15506, 17235, 485, 336, 33226]);
        let second = counts([15509, 17242, 492, 337, 33243]);
        let mut usage = AcpUsage::new(None, false, &[]);
        assert_eq!(
            usage.ends(Some(&first), model()),
            turn([15506, 0, 17235, 485], Some(336), false)
        );
        assert_eq!(
            usage.ends(Some(&second), model()),
            turn([3, 0, 7, 7], Some(1), false)
        );

        // Resumed, they go on from what the log counted. Nobody counted the thoughts.
        let counted = [
            used_by_neon([15500, 0, 17000, 400], None),
            used_by_neon([6, 0, 235, 85], None),
        ];
        assert_eq!(
            AcpUsage::new(None, true, &counted).ends(Some(&second), model()),
            turn([3, 0, 7, 7], None, false)
        );
        // Nothing was counted of it, so all of it is counted here, and it can be too much.
        assert_eq!(
            AcpUsage::new(None, true, &[]).ends(Some(&second), model()),
            turn([15509, 0, 17242, 492], None, true)
        );
        // An agent that starts again says less than was counted.
        assert_eq!(
            AcpUsage::new(None, true, &counted).ends(Some(&counts([5, 0, 1, 0, 6])), model()),
            turn([5, 0, 0, 1], None, true)
        );
    }

    #[test]
    fn the_total_tells_whether_the_input_holds_the_cache_and_the_output_the_thoughts() {
        for (said, expected) in [
            // Neither, both, and one of each.
            ([100, 50, 10, 3, 163], Some([100, 0, 50, 13])),
            ([100, 50, 10, 3, 110], Some([50, 0, 50, 10])),
            ([100, 50, 10, 3, 113], Some([50, 0, 50, 13])),
            ([100, 50, 10, 3, 160], Some([100, 0, 50, 10])),
            // It adds up to none of them.
            ([100, 50, 10, 3, 999], None),
            // It adds up to two: the cache holds as much as the thoughts.
            ([100, 3, 10, 3, 113], None),
        ] {
            let mut usage = AcpUsage::new(None, false, &[]);
            let used = usage.ends(Some(&counts(said)), model()).unwrap();
            assert_eq!(used.uncertain, expected.is_none(), "{said:?}");
            if let Some(expected) = expected {
                assert_eq!(used.models[0].tokens, tokens_of(expected), "{said:?}");
            }
        }
        // What one message settles holds for the ones that say no total.
        let mut usage = AcpUsage::new(None, false, &[]);
        usage.ends(Some(&counts([100, 50, 10, 3, 163])), model());
        let next = json!({"inputTokens": 110, "cachedReadTokens": 80, "outputTokens": 15,
            "thoughtTokens": 4});
        let used = usage.hears(&next, model()).unwrap();
        assert_eq!(used.tokens, tokens_of([10, 0, 30, 6]));
    }

    #[test]
    fn an_update_says_only_what_none_said_before() {
        let mut usage = AcpUsage::new(None, false, &[]);
        let update = json!({"used": 230, "inputTokens": 200, "cachedReadTokens": 100,
            "outputTokens": 20, "thoughtTokens": 30});
        assert_eq!(
            usage.hears(&update, model()),
            Some(RequestUsage {
                model: model(),
                tokens: tokens_of([100, 0, 100, 50]),
                context: 230,
                speed: Speed::Standard,
            })
        );
        assert_eq!(usage.hears(&update, model()), None);
        let more = usage.hears(&json!({"thoughtTokens": 32}), model());
        assert_eq!(more.unwrap().tokens, tokens_of([0, 0, 0, 2]));
        assert_eq!(usage.hears(&json!({"used": 500}), model()), None);
    }

    #[test]
    fn a_turn_that_its_answer_does_not_count_is_uncertain() {
        let mut usage = AcpUsage::new(None, false, &[]);
        assert_eq!(usage.ends(None, model()), None, "nothing was said");
        usage.hears(&json!({"inputTokens": 35}), model()).unwrap();
        assert_eq!(usage.ends(None, model()), turn([35, 0, 0, 0], None, true));
        usage.hears(&json!({"inputTokens": 40, "outputTokens": 1}), model());
        let answer = json!({"inputTokens": 40, "outputTokens": 2, "totalTokens": 42});
        assert_eq!(
            usage.ends(Some(&answer), model()),
            turn([5, 0, 0, 2], None, false)
        );
    }

    #[test]
    fn a_turn_is_split_by_the_model_that_answered() {
        let mut usage = AcpUsage::new(None, false, &[]);
        usage.hears(&json!({"inputTokens": 30, "outputTokens": 5}), model());
        let answer = json!({"inputTokens": 70, "outputTokens": 9, "totalTokens": 79});
        let used = usage.ends(Some(&answer), Some("other".to_owned())).unwrap();
        let other = ModelUsage {
            model: Some("other".to_owned()),
            tokens: tokens_of([40, 0, 0, 4]),
            reported: None,
        };
        assert_eq!(used.models, [used_by_neon([30, 0, 0, 5], None), other]);
    }

    #[test]
    fn a_cost_in_dollars_is_what_the_cost_of_the_session_grew_by() {
        let costs = |amount: f64, currency: &str| json!({"used": 1, "cost": {"amount": amount, "currency": currency}});
        let answer =
            |input: u64| json!({"inputTokens": input, "outputTokens": 0, "totalTokens": input});
        let mut usage = AcpUsage::new(None, false, &[]);
        assert_eq!(usage.hears(&costs(0.25, "USD"), model()), None);
        usage.hears(&costs(0.4, "USD"), model());
        let first = usage.ends(Some(&answer(10)), model()).unwrap();
        assert_eq!(first.models, [used_by_neon([10, 0, 0, 0], Some(400_000))]);
        usage.hears(&costs(0.65, "USD"), model());
        let second = usage.ends(Some(&answer(12)), model()).unwrap();
        assert_eq!(second.models, [used_by_neon([2, 0, 0, 0], Some(250_000))]);

        // Resumed, it goes on from what the log has, when the log has all of it.
        for (reported, expected) in [(Some(400_000), Some(250_000)), (None, None)] {
            let counted = [used_by_neon([10, 0, 0, 0], reported)];
            let mut resumed = AcpUsage::new(None, true, &counted);
            resumed.hears(&costs(0.65, "USD"), model());
            let used = resumed.ends(Some(&answer(12)), model()).unwrap();
            assert_eq!(used.models, [used_by_neon([2, 0, 0, 0], expected)]);
        }

        // Another currency is no dollars, and zero is what an agent says when it knows no price.
        for (amount, currency) in [(0.3, "EUR"), (0.0, "USD")] {
            let mut usage = AcpUsage::new(None, false, &[]);
            usage.hears(&costs(amount, currency), model());
            let used = usage.ends(Some(&answer(10)), model()).unwrap();
            assert_eq!(used.models, [used_by_neon([10, 0, 0, 0], None)]);
        }

        // Each model has what the cost grew by while it answered.
        let mut usage = AcpUsage::new(None, false, &[]);
        let other = Some("other".to_owned());
        for (input, amount, model) in [
            (30, 0.25, model()),
            (70, 0.75, other.clone()),
            (90, 0.8, model()),
        ] {
            let said = json!({"inputTokens": input, "outputTokens": 0,
                "cost": {"amount": amount, "currency": "USD"}});
            usage.hears(&said, model);
        }
        let used = usage.ends(Some(&answer(90)), model()).unwrap();
        let by_other = ModelUsage {
            model: other,
            tokens: tokens_of([40, 0, 0, 0]),
            reported: Some(Usd::from_micros(500_000)),
        };
        assert_eq!(
            used.models,
            [used_by_neon([50, 0, 0, 0], Some(300_000)), by_other]
        );

        // An agent that counts no tokens still says what it cost.
        let mut usage = AcpUsage::new(None, false, &[]);
        usage.hears(&costs(0.5, "USD"), model());
        let used = usage.ends(None, model()).unwrap();
        assert_eq!(used.models, [used_by_neon([0; 4], Some(500_000))]);
        assert!(used.uncertain);
    }
}
