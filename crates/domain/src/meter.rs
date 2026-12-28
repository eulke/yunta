//! One meter: what was used of a limit, in the words and at the scale every screen shows.
//!
//! A run, a session, a day of the side chat and a month of an organization are each a [`Metered`]:
//! the figures and nothing about how they read. [`Meter::read`] turns one into what a screen
//! needs to draw it: which measure it is in, how close it is to its end, the length of each part
//! of its bar, and its words. Every screen draws the same [`Meter`], so none decides a threshold,
//! a rounding or a phrase, and one that may not see prices gets a meter that has none
//! ([`Meter::without_prices`]).
//!
//! With two limits, the meter is in the one closest to its end: that is the one that will stop.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::spend::{
    share, tokens_reading, tokens_reading_below, write_tokens, Measure, MeterLevel, SpendLimit,
    Usd, Used,
};

/// The figures a meter is read from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Metered {
    /// By the turns that ended.
    pub spent: Used,
    /// By the turns that are open, so far.
    pub in_progress: Used,
    /// What the open turns set aside beyond what they used so far.
    pub reserved: Used,
    pub limit: SpendLimit,
    /// A turn ended without saying what it used, so the figures are the least it can be.
    pub at_least: bool,
    /// What used it ended, so how close it got to a limit says nothing.
    pub ended: bool,
}

/// What a screen draws of a [`Metered`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Meter {
    pub spent: Used,
    pub in_progress: Used,
    pub reserved: Used,
    pub limit: SpendLimit,
    /// A turn ended without saying what it used, so `spent` is the least it can be.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_least: bool,
    /// What `amount` and `bar` are in. For who may not see prices they are a share of a limit in
    /// dollars, and it says tokens, which is all the figures have.
    pub measure: Measure,
    pub level: MeterLevel,
    /// How much of the limit is used, rounded down. Absent with no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u32>,
    /// Absent when there is no limit to draw it against, and once what used it ended. One with no
    /// `left` beside it is a share of a limit in dollars, for who may not see prices: its parts
    /// are hundredths of the limit, and no count of tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar: Option<MeterBar>,
    /// What the limit has left, reservations taken: `$2.69 left`, `nothing left`, `$1.45 over`.
    /// Absent without a bar, and in dollars for who may not see prices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<String>,
    /// `$22.31 of $25`.
    pub amount: String,
    /// What reads beside it with less weight: `+ 2.10M tokens`, `no price`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aside: Option<String>,
    /// All of it as one sentence, for who hears it: `$22.31 of $25, $5.56 of it in progress,
    /// $2.69 left`.
    pub reader: String,
}

/// The parts of a bar, in the order they are drawn and in one unit of its own. They add up to
/// more than `limit` once what is used passes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MeterBar {
    pub spent: u64,
    pub in_progress: u64,
    pub reserved: u64,
    pub limit: u64,
}

impl MeterBar {
    fn left(&self, measure: Measure) -> String {
        let used = self.spent.saturating_add(self.in_progress);
        left(measure, used, self.reserved, self.limit)
    }
}

/// What a bar with no prices is a share of: it says as much as the percentage beside it.
const WHOLE_BAR: u64 = 100;

impl Metered {
    /// The same use, with `amount` more allowed in `measure`, as a grant leaves it. A measure with
    /// no limit has nothing to raise.
    #[must_use]
    pub fn raised(self, measure: Measure, amount: u64) -> Self {
        Self {
            limit: self.limit.raised_by(SpendLimit::only(measure, amount)),
            ..self
        }
    }

    /// What `measure` has left, as a meter says it: `$5.55 left`, `$1.45 over`. `None` when
    /// nothing limits it.
    #[must_use]
    pub fn left(&self, measure: Measure) -> Option<String> {
        let limit = self.limit.of(measure)?;
        let used = self.spent.plus(self.in_progress).of(measure);
        Some(left(measure, used, self.reserved.of(measure), limit))
    }
}

impl Meter {
    /// What a screen draws of `metered`. `None` when nothing was used and nothing limits it,
    /// which is nothing to say.
    #[must_use]
    pub fn read(metered: Metered) -> Option<Self> {
        let Metered {
            spent,
            in_progress,
            reserved,
            limit,
            at_least,
            ended,
        } = metered;
        let used = spent.plus(in_progress);
        if used.is_zero() && limit.is_none() {
            return None;
        }
        // A limit in dollars says nothing of what has no price.
        let unpriced = used.has_no_price();
        let closest = limit
            .closest(&used)
            .filter(|measure| !(unpriced && *measure == Measure::Cost));
        let measure = closest.unwrap_or(if unpriced {
            Measure::Tokens
        } else {
            Measure::Cost
        });
        let against = closest
            .filter(|_| !ended)
            .and_then(|measure| limit.of(measure));
        let bar = against.map(|limit| MeterBar {
            spent: spent.of(measure),
            in_progress: in_progress.of(measure),
            reserved: reserved.of(measure),
            limit,
        });
        let words = Words::of(&used, measure, bar.as_ref(), &limit, ended);
        let at = |text: String| {
            if at_least {
                format!("at least {text}")
            } else {
                text
            }
        };
        Some(Self {
            spent,
            in_progress,
            reserved,
            limit,
            at_least,
            measure,
            level: against.map_or(MeterLevel::Clear, |_| limit.level(&used)),
            percent: against.and_then(|_| limit.percent(&used)),
            bar,
            left: bar.map(|bar| bar.left(measure)),
            amount: at(words.amount),
            aside: words.aside,
            reader: at(words.reader),
        })
    }

    /// The same against its limit also once what used it ended, which is where something that
    /// stopped at that limit stands.
    #[must_use]
    pub fn against_its_limit(&self) -> Option<Self> {
        Self::read(Metered {
            spent: self.spent,
            in_progress: self.in_progress,
            reserved: self.reserved,
            limit: self.limit,
            at_least: self.at_least,
            ended: false,
        })
    }

    /// Whether its bar is a share of a limit in dollars, for who may not see prices. Its parts are
    /// no count of tokens.
    #[must_use]
    pub const fn is_a_share(&self) -> bool {
        self.bar.is_some() && self.left.is_none()
    }

    /// The meter for who may not see prices: no figure of it is in dollars, and how close it is
    /// to its limit stays.
    #[must_use]
    pub fn without_prices(self) -> Self {
        if self.is_a_share() {
            return self;
        }
        let used = self.spent.plus(self.in_progress);
        let (bar, amount) = match (self.measure, self.bar, self.percent) {
            (Measure::Cost, Some(bar), Some(percent)) => {
                let of_nothing = |part: u64| if part == 0 { 0 } else { WHOLE_BAR };
                let share = |part: u64| {
                    share(part, bar.limit, WHOLE_BAR).unwrap_or_else(|| of_nothing(part))
                };
                let spent = share(bar.spent);
                let bar = MeterBar {
                    spent,
                    in_progress: share(bar.spent.saturating_add(bar.in_progress)) - spent,
                    reserved: share(bar.reserved),
                    limit: WHOLE_BAR,
                };
                (Some(bar), format!("{percent}% of its limit"))
            }
            (Measure::Tokens, Some(bar), _) => {
                (Some(bar), Words::against(Measure::Tokens, &used, bar.limit))
            }
            (Measure::Cost | Measure::Tokens, _, _) => {
                (None, format!("{} tokens", tokens_reading(used.tokens)))
            }
        };
        let amount = if self.at_least {
            format!("at least {amount}")
        } else {
            amount
        };
        Self {
            spent: self.spent.without_prices(),
            in_progress: self.in_progress.without_prices(),
            reserved: self.reserved.without_prices(),
            limit: self.limit.without_prices(),
            at_least: self.at_least,
            measure: Measure::Tokens,
            level: self.level,
            percent: self.percent,
            bar,
            left: self.left.filter(|_| self.measure == Measure::Tokens),
            reader: amount.clone(),
            amount,
            aside: None,
        }
    }
}

struct Words {
    amount: String,
    aside: Option<String>,
    reader: String,
}

impl Words {
    fn of(
        used: &Used,
        measure: Measure,
        bar: Option<&MeterBar>,
        limit: &SpendLimit,
        ended: bool,
    ) -> Self {
        let amount = match (measure, bar) {
            (measure, Some(bar)) => Self::against(measure, used, bar.limit),
            (Measure::Cost, None) => used.cost.reading(),
            (Measure::Tokens, None) => format!("{} tokens", tokens_reading(used.tokens)),
        };
        let mut reader = vec![amount.clone()];
        if let Some(bar) = bar {
            reader.extend(Self::parts(measure, bar));
        }
        let unpriced = used.unpriced_tokens;
        let aside = match measure {
            Measure::Cost if unpriced > 0 => {
                let tokens = tokens_reading(unpriced);
                if bar.is_some() {
                    reader.push(format!("and {tokens} tokens with no price"));
                } else {
                    reader = vec![format!("{amount} and {tokens} tokens with no price")];
                }
                Some(format!("+ {tokens} tokens"))
            }
            Measure::Cost => None,
            Measure::Tokens if used.is_zero() => None,
            Measure::Tokens if used.has_no_price() => {
                let no_price = "no price".to_string();
                reader.push(no_price.clone());
                if let Some(cost) = limit.cost.filter(|_| !ended) {
                    reader.push(format!(
                        "so the limit of {} does not count them",
                        cost.write()
                    ));
                }
                Some(no_price)
            }
            Measure::Tokens => {
                let cost = used.cost.reading();
                reader.push(cost.clone());
                Some(cost)
            }
        };
        Self {
            amount,
            aside,
            reader: reader.join(", "),
        }
    }

    /// `$3.95 of $25`, `8.68M of 40M tokens`. What has not reached its limit never reads as the
    /// limit.
    fn against(measure: Measure, used: &Used, limit: u64) -> String {
        let shown = beside_limit(measure, used.of(measure), limit);
        match measure {
            Measure::Cost => format!("{shown} of {}", Usd::from_micros(limit).write()),
            Measure::Tokens => format!("{shown} of {} tokens", write_tokens(limit)),
        }
    }

    /// What the bar shows that `amount` does not say.
    fn parts(measure: Measure, bar: &MeterBar) -> Vec<String> {
        let mut parts = Vec::new();
        if bar.in_progress > 0 {
            parts.push(format!(
                "{} of it in progress",
                measure.reading(bar.in_progress)
            ));
        }
        if bar.reserved > 0 {
            parts.push(format!("{} reserved", measure.rounded(bar.reserved)));
        }
        parts.push(bar.left(measure));
        parts
    }
}

/// What `limit` has left once `used` and `reserved` are taken: `$2.69 left`, `nothing left`,
/// `$1.45 over`.
fn left(measure: Measure, used: u64, reserved: u64, limit: u64) -> String {
    // Taken from what the words beside it show, so the figures of one sentence add up.
    let shown = match measure {
        Measure::Cost => cost_shown(Usd::from_micros(used), limit).1.micros(),
        Measure::Tokens => used,
    };
    let beside = |used: u64| limit.saturating_sub(used).saturating_sub(reserved);
    let left = match beside(shown) {
        // What it shows was rounded up to the limit, and there is less left than it can say.
        0 => beside(used),
        left => left,
    };
    if used > limit {
        format!("{} over", measure.rounded(used - limit))
    } else if left == 0 {
        "nothing left".to_string()
    } else {
        format!("{} left", measure.rounded(left))
    }
}

/// What was used of `measure` as it reads beside its limit, with no unit after a count: `$24.99`,
/// `39.9M`. What has not reached the limit never reads as the limit.
pub(crate) fn beside_limit(measure: Measure, used: u64, limit: u64) -> String {
    match measure {
        Measure::Cost => cost_shown(Usd::from_micros(used), limit).0,
        Measure::Tokens if used < limit => tokens_reading_below(used, limit),
        Measure::Tokens => tokens_reading(used),
    }
}

/// What was used as it reads beside its limit, and the amount that reading is.
fn cost_shown(used: Usd, limit: u64) -> (String, Usd) {
    let limit = Usd::from_micros(limit);
    let shown = used.as_read();
    if used < limit && shown >= limit && used >= Usd::CENT {
        let cent = Usd::CENT.micros();
        let below = Usd::from_micros(used.micros() / cent * cent);
        // From a thousand dollars on `reading` drops the cents that tell it from its limit.
        return (below.write(), below);
    }
    (used.reading(), shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::parse_tokens;

    fn cost(text: &str) -> Usd {
        Usd::parse(text).unwrap()
    }

    fn priced(text: &str) -> Used {
        Used {
            cost: cost(text),
            tokens: 1_000_000,
            unpriced_tokens: 0,
        }
    }

    fn tokens(text: &str) -> Used {
        let tokens = parse_tokens(text).unwrap();
        Used {
            cost: Usd::ZERO,
            tokens,
            unpriced_tokens: tokens,
        }
    }

    /// Of a model whose price is `$0`.
    fn free(text: &str) -> Used {
        Used {
            unpriced_tokens: 0,
            ..tokens(text)
        }
    }

    fn limit(text: &str) -> SpendLimit {
        SpendLimit {
            cost: Some(cost(text)),
            tokens: None,
        }
    }

    fn read(metered: Metered) -> Meter {
        Meter::read(metered).unwrap()
    }

    #[test]
    fn a_meter_says_every_state_in_its_words() {
        let run = Metered {
            limit: limit("$25"),
            ..Metered::default()
        };
        let near = Metered {
            spent: priced("16.75"),
            in_progress: priced("5.56"),
            ..run
        };
        let in_tokens = SpendLimit {
            cost: None,
            tokens: Some(40_000_000),
        };
        for (metered, amount, aside, reader, level) in [
            (
                run,
                "$0.00 of $25",
                None,
                "$0.00 of $25, $25 left",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: priced("3.947"),
                    ..run
                },
                "$3.95 of $25",
                None,
                "$3.95 of $25, $21.05 left",
                MeterLevel::Clear,
            ),
            (
                near,
                "$22.31 of $25",
                None,
                "$22.31 of $25, $5.56 of it in progress, $2.69 left",
                MeterLevel::Near,
            ),
            (
                Metered {
                    spent: priced("11.14"),
                    reserved: priced("5"),
                    ..run
                },
                "$11.14 of $25",
                None,
                "$11.14 of $25, $5 reserved, $8.86 left",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: priced("26.445347"),
                    ..run
                },
                "$26.45 of $25",
                None,
                "$26.45 of $25, $1.45 over",
                MeterLevel::Reached,
            ),
            (
                Metered {
                    spent: priced("25"),
                    ..run
                },
                "$25.00 of $25",
                None,
                "$25.00 of $25, nothing left",
                MeterLevel::Reached,
            ),
            (
                Metered {
                    spent: priced("24.996"),
                    ..run
                },
                "$24.99 of $25",
                None,
                "$24.99 of $25, $0.01 left",
                MeterLevel::Near,
            ),
            (
                Metered {
                    spent: priced("0.0004"),
                    ..run
                },
                "<$0.01 of $25",
                None,
                "<$0.01 of $25, $24.99 left",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: priced("0.000001"),
                    limit: limit("$0.01"),
                    ..run
                },
                "<$0.01 of $0.01",
                None,
                "<$0.01 of $0.01, <$0.01 left",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    limit: limit("$0"),
                    ..run
                },
                "$0.00 of $0",
                None,
                "$0.00 of $0, nothing left",
                MeterLevel::Reached,
            ),
            (
                Metered {
                    spent: priced("3.95").plus(tokens("8.68M")),
                    limit: in_tokens,
                    ..run
                },
                "9.68M of 40M tokens",
                Some("$3.95"),
                "9.68M of 40M tokens, 30.3M left, $3.95",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: tokens("39,999,999"),
                    limit: in_tokens,
                    ..run
                },
                "39.9M of 40M tokens",
                Some("no price"),
                "39.9M of 40M tokens, 1 left, no price",
                MeterLevel::Near,
            ),
            (
                Metered {
                    spent: priced("3.95"),
                    ..Metered::default()
                },
                "$3.95",
                None,
                "$3.95",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    at_least: true,
                    limit: SpendLimit::NONE,
                    ..near
                },
                "at least $22.31",
                None,
                "at least $22.31",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: tokens("4.1M"),
                    ..Metered::default()
                },
                "4.10M tokens",
                Some("no price"),
                "4.10M tokens, no price",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: tokens("4.1M"),
                    ..run
                },
                "4.10M tokens",
                Some("no price"),
                "4.10M tokens, no price, so the limit of $25 does not count them",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: priced("16.75").plus(tokens("2.1M")),
                    ..Metered::default()
                },
                "$16.75",
                Some("+ 2.10M tokens"),
                "$16.75 and 2.10M tokens with no price",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: priced("16.75").plus(tokens("2.1M")),
                    ..run
                },
                "$16.75 of $25",
                Some("+ 2.10M tokens"),
                "$16.75 of $25, $8.25 left, and 2.10M tokens with no price",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: free("4.1M"),
                    ..Metered::default()
                },
                "$0.00",
                None,
                "$0.00",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: free("4.1M"),
                    ..run
                },
                "$0.00 of $25",
                None,
                "$0.00 of $25, $25 left",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: free("4.1M"),
                    limit: in_tokens,
                    ..run
                },
                "4.10M of 40M tokens",
                Some("$0.00"),
                "4.10M of 40M tokens, 35.9M left, $0.00",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    spent: free("4.1M").plus(tokens("2.1M")),
                    ..Metered::default()
                },
                "$0.00",
                Some("+ 2.10M tokens"),
                "$0.00 and 2.10M tokens with no price",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    limit: in_tokens,
                    ..run
                },
                "0 of 40M tokens",
                None,
                "0 of 40M tokens, 40.0M left",
                MeterLevel::Clear,
            ),
            (
                Metered {
                    ended: true,
                    ..near
                },
                "$22.31",
                None,
                "$22.31",
                MeterLevel::Clear,
            ),
        ] {
            let meter = read(metered);
            assert_eq!(meter.amount, amount);
            assert_eq!(meter.aside.as_deref(), aside, "{amount}");
            assert_eq!(meter.reader, reader);
            assert_eq!(meter.level, level, "{amount}");
            assert_eq!(meter.left.is_some(), meter.bar.is_some(), "{amount}");
            let left = meter.left.unwrap_or_default();
            assert!(reader.contains(&left), "{left} in {reader}");
        }
    }

    #[test]
    fn nothing_used_of_no_limit_is_nothing_to_draw() {
        assert_eq!(Meter::read(Metered::default()), None);
    }

    #[test]
    fn a_bar_is_drawn_against_the_limit_that_will_stop_first() {
        let both = Metered {
            spent: Used {
                cost: cost("$5"),
                tokens: 30_000_000,
                unpriced_tokens: 0,
            },
            limit: SpendLimit {
                cost: Some(cost("$25")),
                tokens: Some(40_000_000),
            },
            ..Metered::default()
        };
        let meter = read(both);
        assert_eq!(meter.measure, Measure::Tokens);
        assert_eq!(meter.percent, Some(75));
        assert_eq!(meter.amount, "30.0M of 40M tokens");
        assert_eq!(
            meter.bar,
            Some(MeterBar {
                spent: 30_000_000,
                in_progress: 0,
                reserved: 0,
                limit: 40_000_000,
            })
        );
        let ended = read(Metered {
            ended: true,
            ..both
        });
        assert_eq!((ended.bar, ended.percent), (None, None));
        assert_eq!(ended.against_its_limit(), Some(read(both)));
    }

    #[test]
    fn a_meter_without_prices_has_no_dollars_anywhere() {
        let used = Metered {
            spent: priced("16.75"),
            in_progress: priced("5.56"),
            limit: SpendLimit {
                cost: Some(cost("$25")),
                tokens: None,
            },
            ..Metered::default()
        };
        assert_eq!(read(used).left.as_deref(), Some("$2.69 left"));
        for (metered, amount, left, bar) in [
            (
                used,
                "89% of its limit",
                None,
                Some(MeterBar {
                    spent: 67,
                    in_progress: 22,
                    reserved: 0,
                    limit: 100,
                }),
            ),
            (
                Metered {
                    limit: SpendLimit {
                        tokens: Some(40_000_000),
                        ..used.limit
                    },
                    ..used
                },
                "89% of its limit",
                None,
                Some(MeterBar {
                    spent: 67,
                    in_progress: 22,
                    reserved: 0,
                    limit: 100,
                }),
            ),
            (
                // As many tokens allowed as a share has parts.
                Metered {
                    limit: SpendLimit {
                        tokens: Some(100),
                        ..used.limit
                    },
                    spent: Used {
                        tokens: 30,
                        ..used.spent
                    },
                    in_progress: Used {
                        tokens: 0,
                        ..used.in_progress
                    },
                    ..used
                },
                "89% of its limit",
                None,
                Some(MeterBar {
                    spent: 67,
                    in_progress: 22,
                    reserved: 0,
                    limit: 100,
                }),
            ),
            (
                Metered {
                    limit: limit("$0"),
                    ..used
                },
                "100% of its limit",
                None,
                Some(MeterBar {
                    spent: 100,
                    in_progress: 0,
                    reserved: 0,
                    limit: 100,
                }),
            ),
            (
                Metered {
                    limit: SpendLimit::NONE,
                    ..used
                },
                "2.00M tokens",
                None,
                None,
            ),
            (
                Metered {
                    limit: SpendLimit {
                        cost: None,
                        tokens: Some(40_000_000),
                    },
                    ..used
                },
                "2.00M of 40M tokens",
                Some("38.0M left"),
                Some(MeterBar {
                    spent: 1_000_000,
                    in_progress: 1_000_000,
                    reserved: 0,
                    limit: 40_000_000,
                }),
            ),
        ] {
            let meter = read(metered).without_prices();
            assert_eq!(meter.amount, amount);
            assert_eq!(meter.bar, bar, "{amount}");
            assert_eq!(meter.left.as_deref(), left, "{amount}");
            assert_eq!(meter.aside, None);
            assert_eq!(meter.clone().without_prices(), meter, "{amount}");
            let json = serde_json::to_string(&meter).unwrap();
            for dollars in ["16.75", "5.56", "25", "$"] {
                assert!(!json.contains(dollars), "{dollars} in {json}");
            }
        }
    }
}
