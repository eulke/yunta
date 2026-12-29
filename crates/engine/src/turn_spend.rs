//! What a turn uses, by model and price, from what its CLI says of it.
//!
//! A CLI says what each request used while the turn runs, and most count the whole turn again as
//! it ends, with its subagents and the requests the CLI makes on its own. Until that count comes,
//! the turn is its requests, each at the price of the context it sent. Once it comes, it holds in
//! their place and its tokens are the turn's. Its cost is what the CLI says it was, or else the
//! requests keep the prices they had, and the tokens no request explains cost what a request of no
//! known context does.
//!
//! The rejected alternative prices the whole count once. A provider charges a long request more
//! than a short one, so that gives a turn that had both a cost its bill does not have.

use yunta_domain::prices::Speed;
use yunta_domain::spend::{ModelSpend, Spend, TokenTotals};
use yunta_providers::port::{ModelUsage, RequestUsage, TurnUsage};

use crate::prices::Pricing;

/// How much its CLI said of what a turn used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Told {
    /// No count of tokens.
    #[default]
    Nothing,
    /// Its requests, or a count of the turn that the CLI does not vouch for.
    Part,
    /// All of it.
    Whole,
}

/// What a turn used so far.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnSpend {
    /// By the model its CLI named, in the order they first answered.
    used: Vec<(Option<String>, Spend)>,
    told: Told,
    uncertain: bool,
    reasoning: Option<u64>,
}

impl TurnSpend {
    /// Adds a request and reports whether the turn's usage grew. `runs` supplies the model
    /// when the CLI names none.
    pub(crate) fn hears(
        &mut self,
        request: RequestUsage,
        runs: Option<&str>,
        pricing: &Pricing,
    ) -> bool {
        if request.tokens.is_zero() {
            return false;
        }
        let model = request.model.as_deref().or(runs);
        let cost = pricing.cost(model, None, request.context, request.speed);
        let spent = ModelSpend {
            model: model.map(str::to_owned),
            tokens: request.tokens,
            cost,
        };
        match self.used.iter_mut().find(|(it, _)| *it == request.model) {
            Some((_, known)) => known.add(spent),
            None => self
                .used
                .push((request.model, std::iter::once(spent).collect())),
        }
        self.told = Told::Part;
        true
    }

    /// Takes in what the CLI counted as the turn ended. A count with no tokens in it that the CLI
    /// does not vouch for, or that says they cost something, leaves the ones of the requests.
    pub(crate) fn ends(&mut self, usage: TurnUsage, runs: Option<&str>, pricing: &Pricing) {
        let has_tokens = usage.models.iter().any(|it| !it.tokens.is_zero());
        let has_cost = usage.models.iter().any(costs_something);
        self.uncertain |= usage.uncertain;
        self.reasoning = usage.reasoning;
        if !(has_tokens || has_cost) && usage.uncertain {
            return;
        }
        let mut requests = std::mem::take(&mut self.used);
        for used in usage.models {
            let known = requests.iter().position(|(model, _)| *model == used.model);
            let known = known.map(|at| requests.remove(at).1).unwrap_or_default();
            let named = used.model.clone();
            self.used
                .push((named, settled(used, &known, runs, pricing)));
        }
        if has_tokens || !has_cost {
            self.told = if usage.uncertain {
                Told::Part
            } else {
                Told::Whole
            };
        } else {
            self.used.append(&mut requests);
        }
    }

    pub(crate) fn spent(&self) -> Spend {
        let mut spent = Spend::default();
        for (_, of_model) in &self.used {
            spent.merge(of_model);
        }
        spent
    }

    pub(crate) const fn told(&self) -> Told {
        self.told
    }

    /// Whether the turn may have used more, or something else, than [`Self::spent`].
    pub(crate) fn is_uncertain(&self) -> bool {
        self.uncertain || self.told == Told::Nothing
    }

    /// The part of the output the model reasoned with, when the CLI said it.
    pub(crate) fn reasoning(&self) -> Option<u64> {
        let output = self.spent().tokens().output;
        self.reasoning.map(|reasoning| reasoning.min(output))
    }
}

fn costs_something(used: &ModelUsage) -> bool {
    used.reported.is_some_and(|amount| !amount.is_zero())
}

/// What a model used in a turn whose CLI counted `used`, once its `requests` were priced.
fn settled(used: ModelUsage, requests: &Spend, runs: Option<&str>, pricing: &Pricing) -> Spend {
    let model = used.model.as_deref().or(runs);
    let entry = |tokens, cost| ModelSpend {
        model: model.map(str::to_owned),
        tokens,
        cost,
    };
    let of_no_context = |reported| pricing.cost(model, reported, 0, Speed::Standard);
    if let Some(amount) = used.reported {
        let tokens = if used.tokens.is_zero() {
            requests.tokens()
        } else {
            used.tokens
        };
        return std::iter::once(entry(tokens, of_no_context(Some(amount)))).collect();
    }
    let mut left = used.tokens;
    let mut spent = Spend::default();
    for request in requests {
        let counted = in_both(request.tokens, left);
        left = left.since(counted);
        spent.add(entry(counted, request.cost));
    }
    if !left.is_zero() {
        spent.add(entry(left, of_no_context(None)));
    }
    spent
}

/// The tokens `one` and `other` both have. What the cache keeps for an hour is a kind of its own,
/// so one of them never stands for the other.
fn in_both(one: TokenTotals, other: TokenTotals) -> TokenTotals {
    let brief = |it: TokenTotals| it.cache_write.saturating_sub(it.cache_write_1h);
    let cache_write_1h = one.cache_write_1h.min(other.cache_write_1h);
    TokenTotals {
        uncached_input: one.uncached_input.min(other.uncached_input),
        cache_write: brief(one).min(brief(other)).saturating_add(cache_write_1h),
        cache_write_1h,
        cache_read: one.cache_read.min(other.cache_read),
        output: one.output.min(other.output),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::prices::PriceFeed;
    use yunta_domain::config::PricesConfig;
    use yunta_domain::prices::PriceList;
    use yunta_domain::spend::{Cost, CostSource, Rate, Usd, Used};

    const FABLE: &str = "claude-fable-5-2";
    const HAIKU: &str = "claude-haiku-5-5";
    /// Nobody publishes a price for it.
    const HOUSE: &str = "house-model-1";

    fn usd(text: &str) -> Usd {
        Usd::parse(text).unwrap()
    }

    fn rate([input, cache_read, cache_write, cache_write_1h, output]: [&str; 5]) -> Rate {
        Rate {
            input: usd(input),
            cache_read: usd(cache_read),
            cache_write: usd(cache_write),
            cache_write_1h: usd(cache_write_1h),
            output: usd(output),
        }
    }

    /// Fable at $8 and $40 for a million tokens sent and written. Haiku at $0.10 and $0.50, and
    /// five times that in a request of more than 100K.
    fn pricing(yours: &[(&str, Rate)]) -> Pricing {
        let listed = serde_json::json!({
            FABLE: {
                "litellm_provider": "anthropic", "mode": "chat",
                "input_cost_per_token": 8e-6, "output_cost_per_token": 4e-5,
                "cache_read_input_token_cost": 2e-7,
                "cache_creation_input_token_cost": 1e-5,
                "cache_creation_input_token_cost_above_1hr": 1.6e-5,
            },
            HAIKU: {
                "litellm_provider": "anthropic", "mode": "chat",
                "input_cost_per_token": 1e-7, "output_cost_per_token": 5e-7,
                "cache_read_input_token_cost": 1e-8,
                "cache_creation_input_token_cost": 1.25e-7,
                "cache_creation_input_token_cost_above_1hr": 2e-7,
                "input_cost_per_token_above_100k_tokens": 5e-7,
                "output_cost_per_token_above_100k_tokens": 2.5e-6,
                "cache_read_input_token_cost_above_100k_tokens": 5e-8,
                "cache_creation_input_token_cost_above_100k_tokens": 6.25e-7,
            },
        });
        let listed = PriceList::read(listed.to_string().as_bytes()).unwrap();
        let config = PricesConfig {
            models: yours
                .iter()
                .map(|(model, rate)| ((*model).to_owned(), *rate))
                .collect::<BTreeMap<_, _>>(),
            ..PricesConfig::default()
        };
        Pricing::of(PriceFeed::fixed(listed), &config)
    }

    fn tokens(uncached_input: u64, output: u64) -> TokenTotals {
        TokenTotals {
            uncached_input,
            output,
            ..TokenTotals::default()
        }
    }

    /// A request of `model` that sent `context` tokens in all.
    fn request(model: &str, tokens: TokenTotals, context: u64) -> RequestUsage {
        RequestUsage {
            model: Some(model.to_owned()),
            tokens,
            context,
            speed: Speed::Standard,
        }
    }

    fn counts(model: &str, tokens: TokenTotals, reported: Option<&str>) -> ModelUsage {
        ModelUsage {
            model: Some(model.to_owned()),
            tokens,
            reported: reported.map(usd),
        }
    }

    fn whole(models: Vec<ModelUsage>) -> TurnUsage {
        TurnUsage {
            models,
            ..TurnUsage::default()
        }
    }

    fn used(cost: &str, tokens: u64) -> Used {
        Used {
            cost: usd(cost),
            tokens,
            unpriced_tokens: 0,
        }
    }

    /// A turn under way is its requests, each at the price of its own model and context, and stays
    /// so when its CLI says nothing as it ends.
    #[test]
    fn a_turn_is_its_requests_until_its_cli_counts_it() {
        let pricing = pricing(&[]);
        let mut turn = TurnSpend::default();
        assert_eq!(turn.told(), Told::Nothing);
        assert!(turn.is_uncertain());
        assert!(turn.spent().is_empty());

        for (model, sent, context, so_far) in [
            (
                FABLE,
                tokens(100_000, 10_000),
                100_000,
                used("1.20", 110_000),
            ),
            // Below its long context, at $0.10 and $0.50.
            (HAIKU, tokens(50_000, 10_000), 90_000, used("1.21", 170_000)),
            // Above it, at $0.50 and $2.50: the whole request, whatever the cache had of it.
            (HAIKU, tokens(20_000, 4_000), 150_000, used("1.23", 194_000)),
        ] {
            turn.hears(request(model, sent, context), None, &pricing);
            assert_eq!(turn.spent().used(), so_far, "after {model} at {context}");
        }
        assert_eq!(turn.told(), Told::Part);
        assert!(!turn.is_uncertain());
        let entries = turn.spent();
        let models: Vec<_> = entries.iter().map(|it| it.model.as_deref()).collect();
        assert_eq!(models, [Some(FABLE), Some(HAIKU), Some(HAIKU)]);
    }

    /// The count of the CLI holds in place of the requests, whether they said less than it, more,
    /// or nothing, and its tokens are what the log gets.
    #[test]
    fn the_count_of_the_cli_holds_in_place_of_the_requests() {
        let pricing = pricing(&[]);
        let long = |sent| request(HAIKU, sent, 150_000);
        let short = |sent| request(HAIKU, sent, 50_000);
        for (says, requests, counted, cost) in [
            (
                "as much as the requests, which keep their two prices",
                vec![short(tokens(40_000, 0)), long(tokens(100_000, 0))],
                tokens(140_000, 0),
                "0.054",
            ),
            (
                "more, and what is beyond them is of no known context",
                vec![long(tokens(100_000, 0))],
                tokens(200_000, 20_000),
                "0.07",
            ),
            (
                "less, so the last ones lose what is not there",
                vec![short(tokens(40_000, 0)), long(tokens(100_000, 0))],
                tokens(60_000, 0),
                "0.014",
            ),
            (
                "all of it, after no request said anything",
                vec![],
                tokens(100_000, 0),
                "0.01",
            ),
        ] {
            let mut turn = TurnSpend::default();
            for used in requests {
                turn.hears(used, None, &pricing);
            }
            turn.ends(whole(vec![counts(HAIKU, counted, None)]), None, &pricing);
            assert_eq!(turn.spent().tokens(), counted, "{says}");
            assert_eq!(turn.spent().used().cost, usd(cost), "{says}");
            assert_eq!(turn.told(), Told::Whole, "{says}");
            assert!(!turn.is_uncertain(), "{says}");
        }
    }

    /// What the cache keeps for an hour costs more than what it keeps for minutes, so the count
    /// decides how much of each there was.
    #[test]
    fn a_count_that_tells_the_two_cache_writes_apart_prices_each() {
        let pricing = pricing(&[]);
        let write = |cache_write, cache_write_1h| TokenTotals {
            cache_write,
            cache_write_1h,
            ..TokenTotals::default()
        };
        let mut turn = TurnSpend::default();
        turn.hears(request(FABLE, write(100_000, 0), 100_000), None, &pricing);
        assert_eq!(turn.spent().used().cost, usd("1"));
        let counted = write(100_000, 50_000);
        turn.ends(whole(vec![counts(FABLE, counted, None)]), None, &pricing);
        assert_eq!(turn.spent().tokens(), counted);
        assert_eq!(turn.spent().used().cost, usd("1.30"));
    }

    /// Two models in one count, one of them with what its CLI says it cost, which holds over what
    /// its requests were estimated at. A model the count leaves out did not answer.
    #[test]
    fn a_reported_cost_replaces_the_estimate_of_its_model() {
        let pricing = pricing(&[]);
        let mut turn = TurnSpend::default();
        turn.hears(request(FABLE, tokens(100_000, 0), 100_000), None, &pricing);
        turn.hears(request(HAIKU, tokens(50_000, 0), 50_000), None, &pricing);
        turn.hears(request("claude-opus-5-6", tokens(9, 0), 9), None, &pricing);
        assert_eq!(turn.spent().used().cost, usd("0.805"));
        turn.ends(
            whole(vec![
                counts(FABLE, tokens(110_000, 0), Some("0.75")),
                counts(HAIKU, tokens(50_000, 0), None),
            ]),
            None,
            &pricing,
        );
        let spent = turn.spent();
        assert_eq!(spent.used(), used("0.755", 160_000));
        let from: Vec<_> = spent
            .iter()
            .map(|it| (it.model.as_deref(), it.cost.source()))
            .collect();
        assert_eq!(
            from,
            [
                (Some(FABLE), CostSource::Reported),
                (Some(HAIKU), CostSource::Published),
            ]
        );
    }

    /// The person's own rate holds over what the CLI says and what is published, in a long
    /// context too.
    #[test]
    fn the_rate_of_the_person_holds_over_a_reported_cost() {
        let pricing = pricing(&[(HAIKU, rate(["2", "2", "2", "2", "2"]))]);
        let mut turn = TurnSpend::default();
        turn.hears(request(HAIKU, tokens(500_000, 0), 500_000), None, &pricing);
        assert_eq!(turn.spent().used().cost, usd("1"));
        let counted = counts(HAIKU, tokens(600_000, 0), Some("99"));
        turn.ends(whole(vec![counted]), None, &pricing);
        assert_eq!(turn.spent().used(), used("1.20", 600_000));
    }

    /// Tokens of a model with no price count as tokens and cost no dollars.
    #[test]
    fn a_model_with_no_price_counts_its_tokens_and_no_dollars() {
        let pricing = pricing(&[]);
        let mut turn = TurnSpend::default();
        turn.hears(request(HOUSE, tokens(1_000, 0), 1_000), None, &pricing);
        turn.ends(
            whole(vec![counts(HOUSE, tokens(1_500, 500), None)]),
            None,
            &pricing,
        );
        let unpriced = Used {
            cost: Usd::ZERO,
            tokens: 2_000,
            unpriced_tokens: 2_000,
        };
        assert_eq!(turn.spent().used(), unpriced);
        assert_eq!(turn.spent().iter().count(), 1, "one price, one entry");
        assert!(turn.spent().iter().all(|it| it.cost == Cost::Unpriced));
    }

    /// A CLI that names no model ran the one of its session.
    #[test]
    fn a_model_nobody_names_is_the_one_the_session_runs() {
        let pricing = pricing(&[]);
        let unnamed = RequestUsage {
            model: None,
            ..request(FABLE, tokens(100_000, 0), 100_000)
        };
        let counted = ModelUsage {
            model: None,
            ..counts(FABLE, tokens(125_000, 0), None)
        };
        let mut turn = TurnSpend::default();
        turn.hears(unnamed.clone(), Some(FABLE), &pricing);
        assert_eq!(turn.spent().used(), used("0.80", 100_000));
        turn.ends(whole(vec![counted]), Some(FABLE), &pricing);
        assert_eq!(turn.spent().used(), used("1", 125_000));

        let mut turn = TurnSpend::default();
        turn.hears(unnamed, None, &pricing);
        assert_eq!(turn.spent().used().cost, Usd::ZERO);
        assert!(turn.spent().iter().all(|it| it.model.is_none()));
    }

    /// A CLI can end a turn with a count it does not vouch for, or with a price and no tokens. It
    /// never takes away what its requests said.
    #[test]
    fn a_count_that_says_nothing_leaves_what_the_requests_said() {
        let pricing = pricing(&[]);
        let nothing = |uncertain| TurnUsage {
            uncertain,
            ..TurnUsage::default()
        };
        let heard = || {
            let mut turn = TurnSpend::default();
            turn.hears(request(FABLE, tokens(100_000, 0), 100_000), None, &pricing);
            turn
        };

        let mut turn = heard();
        turn.ends(nothing(true), None, &pricing);
        assert_eq!(turn.spent().used(), used("0.80", 100_000));
        assert_eq!((turn.told(), turn.is_uncertain()), (Told::Part, true));

        let mut turn = heard();
        let only_a_cost = whole(vec![counts(FABLE, tokens(0, 0), Some("0.90"))]);
        turn.ends(only_a_cost.clone(), None, &pricing);
        assert_eq!(turn.spent().used(), used("0.90", 100_000));
        assert_eq!(turn.told(), Told::Part);

        let mut turn = TurnSpend::default();
        turn.ends(only_a_cost, None, &pricing);
        assert_eq!(turn.spent().used(), used("0.90", 0));
        assert_eq!((turn.told(), turn.is_uncertain()), (Told::Nothing, true));

        let mut turn = TurnSpend::default();
        turn.ends(nothing(false), None, &pricing);
        assert!(turn.spent().is_empty());
        assert_eq!((turn.told(), turn.is_uncertain()), (Told::Whole, false));
    }

    #[test]
    fn reasoning_is_a_part_of_the_output() {
        let pricing = pricing(&[]);
        for (says, reads) in [(Some(300), Some(300)), (Some(900), Some(500)), (None, None)] {
            let mut turn = TurnSpend::default();
            let counted = TurnUsage {
                reasoning: says,
                ..whole(vec![counts(FABLE, tokens(10, 500), None)])
            };
            turn.ends(counted, None, &pricing);
            assert_eq!(turn.reasoning(), reads);
        }
    }
}
