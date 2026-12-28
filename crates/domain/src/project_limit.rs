//! What the organization lets a project use in a day or a month, once the project used it all.
//!
//! Not a limit of a run, which a grant raises: this one holds for every run of the project, and
//! only the organization raises it. One value ([`ProjectLimit`]) refuses a start, stops a run
//! between two turns and closes a side chat, so each says who reached what in the same words, and
//! when there is room again. Telling it as the run's own limit sends a person to raise one that
//! changes nothing.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::grant::against_limit;
use crate::id::Timestamp;
use crate::meter::{Meter, Metered};
use crate::spend::{Measure, Prices, SpendLimit, Used};

/// How long what a project may use holds before it starts again, in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitPeriod {
    Day,
    Month,
}

impl LimitPeriod {
    /// `day`, `month`.
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Month => "month",
        }
    }

    const fn adjective(self) -> &'static str {
        match self {
            Self::Day => "daily",
            Self::Month => "monthly",
        }
    }
}

/// A limit of the organization that a project reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectLimit {
    pub period: LimitPeriod,
    /// What every run of the project used in the period.
    pub used: Used,
    pub limit: SpendLimit,
    /// When the next period starts, and with it the count.
    pub starts_again_at: Timestamp,
}

impl ProjectLimit {
    /// The limit of `period`, when `used` reached it. `None` while the project has room.
    #[must_use]
    pub fn reached(
        period: LimitPeriod,
        used: Used,
        limit: SpendLimit,
        starts_again_at: Timestamp,
    ) -> Option<Self> {
        limit.reached(&used).map(|_| Self {
            period,
            used,
            limit,
            starts_again_at,
        })
    }

    /// Who reached it: `The project reached its daily limit`.
    #[must_use]
    pub fn title(&self) -> String {
        format!("The project reached its {} limit", self.period.adjective())
    }

    /// How far it got: `$50.20, over the project's limit of $50 a day`.
    #[must_use]
    pub fn says(&self, prices: Prices) -> String {
        let a_period = self.period.noun();
        let Some(reached) = self.limit.reached(&self.used) else {
            return format!("All of the project's limit for a {a_period}");
        };
        if prices == Prices::Hidden && reached.measure == Measure::Cost {
            let percent = self.limit.percent(&self.used).unwrap_or(100);
            return format!("{percent}% of the project's limit for a {a_period}");
        }
        let (shown, relation) = against_limit(reached.measure, reached.used, reached.allowed);
        let limit = reached.measure.write(reached.allowed);
        format!("{shown}, {relation} the project's limit of {limit} a {a_period}")
    }

    /// What the project used of it.
    #[must_use]
    pub fn meter(&self) -> Option<Meter> {
        Meter::read(Metered {
            spent: self.used,
            limit: self.limit,
            ..Metered::default()
        })
    }

    /// The same for who may not see prices.
    #[must_use]
    pub const fn without_prices(self) -> Self {
        Self {
            used: self.used.without_prices(),
            limit: self.limit.without_prices(),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::Usd;

    fn used(cost: &str, tokens: u64) -> Used {
        Used {
            cost: Usd::parse(cost).unwrap(),
            tokens,
            unpriced_tokens: 0,
        }
    }

    fn reached(period: LimitPeriod, used: Used, limit: SpendLimit) -> Option<ProjectLimit> {
        ProjectLimit::reached(period, used, limit, Timestamp::example())
    }

    #[test]
    fn a_project_at_its_limit_says_so_and_never_blames_a_run() {
        let dollars = SpendLimit {
            cost: Usd::parse("$50").ok(),
            tokens: None,
        };
        let both = SpendLimit {
            tokens: Some(80_000_000),
            ..dollars
        };
        assert_eq!(
            reached(LimitPeriod::Day, used("49.99", 9_000_000), both),
            None
        );

        let day = reached(LimitPeriod::Day, used("50.20", 9_000_000), both).unwrap();
        assert_eq!(day.title(), "The project reached its daily limit");
        assert_eq!(
            day.says(Prices::Shown),
            "$50.20, over the project's limit of $50 a day"
        );
        assert_eq!(
            day.says(Prices::Hidden),
            "100% of the project's limit for a day"
        );
        assert_eq!(day.meter().unwrap().amount, "$50.20 of $50");

        let month = reached(LimitPeriod::Month, used("12", 80_000_000), both).unwrap();
        assert_eq!(month.title(), "The project reached its monthly limit");
        let says = "80.0M tokens, at the project's limit of 80M a month";
        assert_eq!(month.says(Prices::Shown), says);
        assert_eq!(month.says(Prices::Hidden), says);
    }

    #[test]
    fn who_may_not_see_prices_gets_no_dollars() {
        let limit = SpendLimit::only(Measure::Cost, Usd::parse("$50").unwrap().micros());
        let day = reached(LimitPeriod::Day, used("50.20", 9_000_000), limit).unwrap();
        let hidden = day.without_prices();
        assert_eq!((hidden.used.cost, hidden.limit.cost), (Usd::ZERO, None));
        assert!(!hidden.says(Prices::Hidden).contains('$'));
    }
}
