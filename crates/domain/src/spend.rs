//! What agents use, what it costs, and how much may be used.
//!
//! It starts in what a provider reports: the tokens one model used, by the kinds its provider
//! prices apart ([`TokenTotals`]). A [`Cost`] says who puts a price on them. A [`Spend`] keeps
//! them apart by model and by price and works the dollars out when somebody reads them, over all
//! the tokens of an entry, so no sum ever adds amounts already rounded and no stored amount can
//! disagree with its tokens. A [`SpendLimit`] is compared with the two figures of a spend
//! ([`Used`]), and holds in whichever of the two is reached first.
//!
//! The rejected alternative, one figure that weighs each kind of token by a table of its own,
//! matches no provider's bill and is a count nobody can check.
//!
//! An amount reads one way for a person and writes another way in a file, as an amount of a cap
//! does in `grant`: [`Usd::reading`] and [`tokens_reading`] round it, [`Usd::write`] and
//! [`write_tokens`] say it whole.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::grant::{count_digits, grouped};
use crate::id::IdError;

/// Millionths in a dollar: the finest price a provider publishes for a token, times the few
/// tokens of a small request, still leaves whole ones.
const MICROS: u64 = 1_000_000;
/// Decimals a dollar has when it is written in millionths.
const DECIMALS: usize = 6;
/// Millionths in a cent, the smallest amount a person reads.
const CENT: u64 = MICROS / 100;
/// From here on the cents of an amount tell a person nothing.
const WHOLE_DOLLARS_FROM: u64 = 1_000 * MICROS;
/// Providers publish a price for this many tokens.
const TOKENS_A_RATE_IS_FOR: u128 = 1_000_000;
/// Share of a limit from which it is near. Late enough that a run going well never says so, and
/// early enough for a person to raise the limit in time.
pub const NEAR_PERCENT: u32 = 80;

/// The units a person writes a count of tokens in, the largest first.
const TOKEN_UNITS: [(char, u64); 3] = [('B', 1_000_000_000), ('M', 1_000_000), ('K', 1_000)];

/// An amount of dollars, in millionths: whole numbers, so every replay adds up to the same.
/// Not cents, because one request to a small model costs less than one.
///
/// Written as the dollars it is, with every decimal it has and no more: `26.445347`, `32`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct Usd(u64);

impl Usd {
    pub const ZERO: Self = Self(0);
    /// One cent, the smallest amount a person reads.
    pub const CENT: Self = Self(CENT);

    #[must_use]
    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    #[must_use]
    pub const fn micros(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// The dollars a tool says as a JSON number, to the nearest millionth. `None` for a number
    /// that is no amount, or more than one can be.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    pub fn from_dollars(dollars: f64) -> Option<Self> {
        let micros = (dollars * MICROS as f64).round();
        // The cast saturates, so a number out of here would read as the largest amount there is.
        (0.0..u64::MAX as f64)
            .contains(&micros)
            .then_some(Self(micros as u64))
    }

    /// Reads what a person writes: `$25`, `25`, `$0.50`, `$1,500`. Refuses more decimals than a
    /// millionth has, since they would be dropped without a word.
    pub fn parse(raw: &str) -> Result<Self, IdError> {
        let refused = || IdError::Invalid {
            kind: "amount",
            value: raw.trim().to_string(),
            reason: "write dollars, such as $25 or 0.50",
        };
        let text = raw.trim();
        let text = text.strip_prefix('$').unwrap_or(text).trim_start();
        let (whole, decimals) = match text.split_once('.') {
            Some((whole, decimals)) => (whole, Some(decimals)),
            None => (text, None),
        };
        let whole = count_digits(whole).ok_or_else(refused)?;
        let millionths = match decimals {
            None => 0,
            Some(decimals) => {
                let digits = decimals.bytes().all(|byte| byte.is_ascii_digit());
                if decimals.is_empty() || decimals.len() > DECIMALS || !digits {
                    return Err(refused());
                }
                format!("{decimals:0<DECIMALS$}")
                    .parse::<u64>()
                    .map_err(|_| refused())?
            }
        };
        whole
            .parse::<u64>()
            .ok()
            .and_then(|dollars| dollars.checked_mul(MICROS))
            .and_then(|micros| micros.checked_add(millionths))
            .map(Self)
            .ok_or_else(|| IdError::TooLarge {
                kind: "amount",
                value: raw.trim().to_string(),
            })
    }

    /// As a person writes it, whole: `$25`, `$0.50`, `$1,500`, `$0.0375`. [`Usd::parse`] reads it
    /// back to the same amount.
    #[must_use]
    pub fn write(self) -> String {
        let dollars = grouped(self.0 / MICROS);
        let millionths = self.0 % MICROS;
        if millionths == 0 {
            return format!("${dollars}");
        }
        let decimals = format!("{millionths:0>DECIMALS$}");
        let decimals = decimals.trim_end_matches('0');
        format!("${dollars}.{decimals:0<2}")
    }

    /// As a person reads what was used: `$3.95`, `<$0.01`, `$1,244`.
    #[must_use]
    pub fn reading(self) -> String {
        let read = self.as_read();
        if self.0 > 0 && self.0 < CENT {
            return format!("<{}", read.write());
        }
        if read.0 >= WHOLE_DOLLARS_FROM {
            return read.write();
        }
        format!("${}.{:02}", read.0 / MICROS, read.0 % MICROS / CENT)
    }

    /// The amount [`Usd::reading`] says, so what is left beside it adds up to the limit.
    #[must_use]
    pub const fn as_read(self) -> Self {
        if self.0 == 0 {
            return self;
        }
        if self.0 < CENT {
            return Self(CENT);
        }
        let cents = nearest(self.0, CENT);
        if cents >= WHOLE_DOLLARS_FROM {
            Self(nearest(self.0, MICROS))
        } else {
            Self(cents)
        }
    }

    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }

    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

/// `amount` as the nearest whole number of `step`.
const fn nearest(amount: u64, step: u64) -> u64 {
    amount.saturating_add(step / 2) / step * step
}

impl fmt::Display for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (dollars, millionths) = (self.0 / MICROS, self.0 % MICROS);
        if millionths == 0 {
            return write!(f, "{dollars}");
        }
        let decimals = format!("{millionths:0>DECIMALS$}");
        write!(f, "{dollars}.{}", decimals.trim_end_matches('0'))
    }
}

impl FromStr for Usd {
    type Err = IdError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for Usd {
    type Error = IdError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl From<Usd> for String {
    fn from(amount: Usd) -> Self {
        amount.to_string()
    }
}

/// Reads a count of tokens as a person writes one: `600000`, `600,000`, `600K`, `1.5M`, `1B`.
pub fn parse_tokens(raw: &str) -> Result<u64, IdError> {
    let text = raw.trim();
    let refused = || IdError::Invalid {
        kind: "amount",
        value: text.to_string(),
        reason: "write tokens, such as 40M or 600,000",
    };
    let too_large = || IdError::TooLarge {
        kind: "amount",
        value: text.to_string(),
    };
    let with_unit = TOKEN_UNITS.into_iter().find_map(|(letter, size)| {
        let number = text.strip_suffix([letter, letter.to_ascii_lowercase()])?;
        Some((number.trim_end(), size))
    });
    let Some((number, size)) = with_unit else {
        let digits = count_digits(text).ok_or_else(refused)?;
        return digits.parse().map_err(|_| too_large());
    };
    let (whole, decimals) = number.split_once('.').unwrap_or((number, "0"));
    let whole = count_digits(whole).ok_or_else(refused)?;
    // The unit has as many zeros as the decimals it can take: `1.2345K` is no count of tokens.
    let zeros = size.ilog10() as usize;
    let digits = decimals.bytes().all(|byte| byte.is_ascii_digit());
    if decimals.is_empty() || decimals.len() > zeros || !digits {
        return Err(refused());
    }
    let rest = format!("{decimals:0<zeros$}")
        .parse::<u64>()
        .map_err(|_| refused())?;
    whole
        .parse::<u64>()
        .ok()
        .and_then(|whole| whole.checked_mul(size))
        .and_then(|whole| whole.checked_add(rest))
        .ok_or_else(too_large)
}

/// `tokens` as a person writes them, whole: `40M`, `1.5M`, `600K`, `8,679,906`. [`parse_tokens`]
/// reads it back to the same count.
#[must_use]
pub fn write_tokens(tokens: u64) -> String {
    TOKEN_UNITS
        .into_iter()
        // A unit serves when two decimals of it say the whole count.
        .find(|(_, size)| tokens >= *size && tokens.is_multiple_of(size / 100))
        .map_or_else(
            || grouped(tokens),
            |(letter, size)| {
                let decimals = format!("{:02}", tokens % size / (size / 100));
                let decimals = decimals.trim_end_matches('0');
                let point = if decimals.is_empty() { "" } else { "." };
                format!("{}{point}{decimals}{letter}", grouped(tokens / size))
            },
        )
}

/// `tokens` as a person reads them, in three figures: `950`, `35.2K`, `2.20M`, `18.4M`.
#[must_use]
pub fn tokens_reading(tokens: u64) -> String {
    three_figures(tokens, nearest)
}

/// As [`tokens_reading`], for a count that has not reached the `limit` written beside it: one
/// that would read as the limit is rounded down.
#[must_use]
pub(crate) fn tokens_reading_below(tokens: u64, limit: u64) -> String {
    three_figures(tokens, |amount, step| {
        let shown = nearest(amount, step);
        if shown < limit {
            shown
        } else {
            amount / step * step
        }
    })
}

fn three_figures(tokens: u64, to_step: impl Fn(u64, u64) -> u64) -> String {
    /// The smallest count with a unit: below it every figure fits.
    const FIRST_UNIT: u64 = 1_000;
    /// The largest count three figures say.
    const THREE_FIGURES: u64 = 999;
    if tokens < FIRST_UNIT {
        return tokens.to_string();
    }
    let step = 10_u64.pow(tokens.ilog10().saturating_sub(2));
    // Rounding can carry into the next unit: 999,500 is `1.00M`.
    let tokens = to_step(tokens, step);
    let (letter, size) = TOKEN_UNITS
        .into_iter()
        .find(|(_, size)| tokens >= *size)
        .unwrap_or(('K', FIRST_UNIT));
    let whole = tokens / size;
    if whole > THREE_FIGURES {
        return format!("{}{letter}", grouped(whole));
    }
    let decimals = 3_usize.saturating_sub(whole.to_string().len());
    if decimals == 0 {
        return format!("{whole}{letter}");
    }
    let rest = format!("{:0>3}", tokens % size / (size / FIRST_UNIT));
    let rest: String = rest.chars().take(decimals).collect();
    format!("{whole}.{rest}{letter}")
}

/// Tokens, by the kinds a provider prices apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct TokenTotals {
    /// Sent and not in the cache.
    pub uncached_input: u64,
    /// Sent and kept in the cache.
    pub cache_write: u64,
    /// The part of `cache_write` kept for an hour, which costs more.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h: u64,
    /// Sent and read from the cache.
    pub cache_read: u64,
    /// Written by the model, its reasoning included.
    pub output: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // The shape `skip_serializing_if` calls.
pub(crate) const fn is_zero(count: &u64) -> bool {
    *count == 0
}

impl TokenTotals {
    /// Every token, counted once.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.input().saturating_add(self.output)
    }

    /// Everything the model was sent.
    #[must_use]
    pub const fn input(&self) -> u64 {
        self.uncached_input
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_read)
    }

    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.total() == 0
    }

    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            uncached_input: self.uncached_input.saturating_add(other.uncached_input),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            cache_write_1h: self.cache_write_1h.saturating_add(other.cache_write_1h),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            output: self.output.saturating_add(other.output),
        }
    }

    /// What `self`, a running total, added since it was `earlier`.
    #[must_use]
    pub const fn since(self, earlier: Self) -> Self {
        Self {
            uncached_input: self.uncached_input.saturating_sub(earlier.uncached_input),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            cache_write_1h: self.cache_write_1h.saturating_sub(earlier.cache_write_1h),
            cache_read: self.cache_read.saturating_sub(earlier.cache_read),
            output: self.output.saturating_sub(earlier.output),
        }
    }

    /// Whether every count is at least the one of `earlier`. A running total that is not started
    /// again.
    #[must_use]
    pub const fn goes_on_from(&self, earlier: &Self) -> bool {
        self.uncached_input >= earlier.uncached_input
            && self.cache_write >= earlier.cache_write
            && self.cache_read >= earlier.cache_read
            && self.output >= earlier.output
    }
}

/// Dollars for a million tokens of each kind, as providers publish them.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub struct Rate {
    pub input: Usd,
    pub cache_read: Usd,
    pub cache_write: Usd,
    /// For what the cache keeps an hour.
    pub cache_write_1h: Usd,
    pub output: Usd,
}

impl Rate {
    /// `price`, one of its own, as a person reads it: `$3`. `None` for a kind of token that is
    /// free where another one is not. A model that costs nothing has a price for each, `$0`.
    #[must_use]
    pub fn in_words(&self, price: Usd) -> Option<String> {
        (!price.is_zero() || *self == Self::default()).then(|| price.write())
    }

    /// What `tokens` cost at this rate, rounded once.
    #[must_use]
    pub fn cost(&self, tokens: &TokenTotals) -> Usd {
        let total = self
            .weights(tokens)
            .into_iter()
            .fold(0_u128, u128::saturating_add);
        let micros = total.saturating_add(TOKENS_A_RATE_IS_FOR / 2) / TOKENS_A_RATE_IS_FOR;
        Usd(u64::try_from(micros).unwrap_or(u64::MAX))
    }

    /// `amount`, split into what each kind of `tokens` took of it at this rate. The four add up
    /// to it: what rounding leaves goes to the largest.
    #[must_use]
    pub fn split(&self, amount: Usd, tokens: &TokenTotals) -> CostByKind {
        let weights = self.weights(tokens);
        let total = weights.into_iter().fold(0_u128, u128::saturating_add);
        if total == 0 {
            return CostByKind {
                input: amount,
                ..CostByKind::default()
            };
        }
        let part = |weight: u128| {
            let micros = u128::from(amount.0).saturating_mul(weight) / total;
            Usd(u64::try_from(micros).unwrap_or(u64::MAX))
        };
        let [input, cache_read, cache_write, output] = weights;
        let mut kinds = CostByKind {
            input: part(input),
            cache_read: part(cache_read),
            cache_write: part(cache_write),
            output: part(output),
        };
        let left = amount.saturating_sub(kinds.total());
        let largest = weights.into_iter().max().unwrap_or(0);
        let takes = if input == largest {
            &mut kinds.input
        } else if cache_read == largest {
            &mut kinds.cache_read
        } else if cache_write == largest {
            &mut kinds.cache_write
        } else {
            &mut kinds.output
        };
        *takes = takes.saturating_add(left);
        kinds
    }

    /// Input, cache reads, cache writes and output, each count times its price.
    fn weights(&self, tokens: &TokenTotals) -> [u128; 4] {
        let at = |count: u64, price: Usd| u128::from(count) * u128::from(price.0);
        let long = tokens.cache_write_1h.min(tokens.cache_write);
        [
            at(tokens.uncached_input, self.input),
            at(tokens.cache_read, self.cache_read),
            at(tokens.cache_write - long, self.cache_write)
                .saturating_add(at(long, self.cache_write_1h)),
            at(tokens.output, self.output),
        ]
    }
}

/// What each kind of token took of an amount.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CostByKind {
    pub input: Usd,
    pub cache_read: Usd,
    pub cache_write: Usd,
    pub output: Usd,
}

impl CostByKind {
    #[must_use]
    pub const fn total(&self) -> Usd {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.output)
    }

    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            output: self.output.saturating_add(other.output),
        }
    }
}

/// Who puts a price on the tokens of a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum Cost {
    /// The tool that ran it said what it cost.
    Reported {
        amount: Usd,
        /// What its provider publishes for it, which only tells its kinds of token apart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate: Option<Rate>,
    },
    /// The person who configures this machine set the rate.
    Yours { rate: Rate },
    /// Its provider publishes the rate.
    Published { rate: Rate },
    /// Nobody publishes one, so it is never read in dollars.
    Unpriced,
}

/// [`Cost`] without its figures, for a screen that says where a price comes from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    Reported,
    Yours,
    Published,
    Unpriced,
}

impl Cost {
    #[must_use]
    pub const fn source(&self) -> CostSource {
        match self {
            Self::Reported { .. } => CostSource::Reported,
            Self::Yours { .. } => CostSource::Yours,
            Self::Published { .. } => CostSource::Published,
            Self::Unpriced => CostSource::Unpriced,
        }
    }

    /// Both as one, when they are of one source at one rate.
    fn with(&self, other: &Self) -> Option<Self> {
        match (self, other) {
            (
                Self::Reported { amount, rate },
                Self::Reported {
                    amount: more,
                    rate: same,
                },
            ) if rate == same => Some(Self::Reported {
                amount: amount.saturating_add(*more),
                rate: *rate,
            }),
            (Self::Yours { rate }, Self::Yours { rate: same })
            | (Self::Published { rate }, Self::Published { rate: same })
                if rate == same =>
            {
                Some(*self)
            }
            (Self::Unpriced, Self::Unpriced) => Some(Self::Unpriced),
            (
                Self::Reported { .. }
                | Self::Yours { .. }
                | Self::Published { .. }
                | Self::Unpriced,
                _,
            ) => None,
        }
    }
}

/// What one model used at one price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ModelSpend {
    /// The ID its provider gives it. Absent when nobody said which model it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub tokens: TokenTotals,
    pub cost: Cost,
}

impl ModelSpend {
    /// What it cost. `None` when nobody publishes a price for it.
    #[must_use]
    pub fn amount(&self) -> Option<Usd> {
        match &self.cost {
            Cost::Reported { amount, .. } => Some(*amount),
            Cost::Yours { rate } | Cost::Published { rate } => Some(rate.cost(&self.tokens)),
            Cost::Unpriced => None,
        }
    }

    /// What each kind of its tokens took of its cost. `None` when nobody publishes the rate that
    /// tells them apart.
    #[must_use]
    pub fn by_kind(&self) -> Option<CostByKind> {
        let rate = match &self.cost {
            Cost::Reported { rate, .. } => (*rate)?,
            Cost::Yours { rate } | Cost::Published { rate } => *rate,
            Cost::Unpriced => return None,
        };
        Some(rate.split(self.amount()?, &self.tokens))
    }

    #[must_use]
    pub fn used(&self) -> Used {
        let tokens = self.tokens.total();
        let cost = self.amount();
        Used {
            cost: cost.unwrap_or_default(),
            tokens,
            unpriced_tokens: if cost.is_some() { 0 } else { tokens },
        }
    }
}

/// What a turn, a session or a run used: one entry for each model at each price, in the order
/// they were first used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct Spend(Vec<ModelSpend>);

impl Spend {
    /// Adds what a model used to its entry at that price, or a new one. What used nothing and
    /// cost nothing is no entry.
    pub fn add(&mut self, more: ModelSpend) {
        if more.tokens.is_zero() && more.amount().unwrap_or_default().is_zero() {
            return;
        }
        let same = self.0.iter_mut().find_map(|entry| {
            let together = entry.cost.with(&more.cost)?;
            (entry.model == more.model).then_some((entry, together))
        });
        match same {
            Some((entry, together)) => {
                entry.tokens = entry.tokens.plus(more.tokens);
                entry.cost = together;
            }
            None => self.0.push(more),
        }
    }

    pub fn merge(&mut self, other: &Self) {
        for entry in &other.0 {
            self.add(entry.clone());
        }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, ModelSpend> {
        self.0.iter()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The same for who may not see prices: the tokens of each model, with none.
    #[must_use]
    pub fn without_prices(&self) -> Self {
        self.0
            .iter()
            .map(|entry| ModelSpend {
                cost: Cost::Unpriced,
                ..entry.clone()
            })
            .collect()
    }

    /// Every token of every model, by kind.
    #[must_use]
    pub fn tokens(&self) -> TokenTotals {
        self.0
            .iter()
            .fold(TokenTotals::default(), |sum, entry| sum.plus(entry.tokens))
    }

    #[must_use]
    pub fn used(&self) -> Used {
        self.0
            .iter()
            .fold(Used::default(), |sum, entry| sum.plus(entry.used()))
    }
}

impl<'a> IntoIterator for &'a Spend {
    type Item = &'a ModelSpend;
    type IntoIter = std::slice::Iter<'a, ModelSpend>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl FromIterator<ModelSpend> for Spend {
    fn from_iter<I: IntoIterator<Item = ModelSpend>>(entries: I) -> Self {
        let mut spend = Self::default();
        for entry in entries {
            spend.add(entry);
        }
        spend
    }
}

impl<'de> Deserialize<'de> for Spend {
    /// Reads its entries. An older log and an older receipt hold the counts of a whole turn or run
    /// in their place, which are read as tokens of a model nobody named, with no price. Where they
    /// say `null`, nothing was counted.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Entries(Vec<ModelSpend>),
            Counts(TokenTotals),
            Nothing,
        }
        Ok(match Written::deserialize(deserializer)? {
            Written::Entries(entries) => entries.into_iter().collect(),
            Written::Nothing => Self::default(),
            Written::Counts(tokens) => std::iter::once(ModelSpend {
                model: None,
                tokens,
                cost: Cost::Unpriced,
            })
            .collect(),
        })
    }
}

/// The figures of what was used that a limit is compared with and a meter draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Used {
    /// Of the tokens that have a price.
    pub cost: Usd,
    /// Every token, with a price or not.
    pub tokens: u64,
    /// The part of `tokens` nobody publishes a price for.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unpriced_tokens: u64,
}

impl Used {
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.cost.is_zero() && self.tokens == 0
    }

    /// Whether nobody puts a price on any of its tokens. Not whether it cost nothing: a model at
    /// `$0` has a price.
    #[must_use]
    pub const fn has_no_price(&self) -> bool {
        self.unpriced_tokens > 0 && self.unpriced_tokens >= self.tokens && self.cost.is_zero()
    }

    /// Its figure in `measure`, in millionths of a dollar or in tokens.
    #[must_use]
    pub const fn of(&self, measure: Measure) -> u64 {
        match measure {
            Measure::Cost => self.cost.0,
            Measure::Tokens => self.tokens,
        }
    }

    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            cost: self.cost.saturating_add(other.cost),
            tokens: self.tokens.saturating_add(other.tokens),
            unpriced_tokens: self.unpriced_tokens.saturating_add(other.unpriced_tokens),
        }
    }

    /// The larger of the two in each measure: two counts of the same work, one of them behind.
    #[must_use]
    pub fn larger(self, other: Self) -> Self {
        Self {
            cost: self.cost.max(other.cost),
            tokens: self.tokens.max(other.tokens),
            unpriced_tokens: self.unpriced_tokens.max(other.unpriced_tokens),
        }
    }

    /// The same for who may not see prices: every token of it has none.
    #[must_use]
    pub const fn without_prices(self) -> Self {
        Self {
            cost: Usd::ZERO,
            tokens: self.tokens,
            unpriced_tokens: self.tokens,
        }
    }

    /// What is in `self` and not in `other`.
    #[must_use]
    pub const fn beyond(self, other: Self) -> Self {
        Self {
            cost: self.cost.saturating_sub(other.cost),
            tokens: self.tokens.saturating_sub(other.tokens),
            unpriced_tokens: self.unpriced_tokens.saturating_sub(other.unpriced_tokens),
        }
    }
}

/// What a limit counts.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    Cost,
    Tokens,
}

impl Measure {
    pub const ALL: [Self; 2] = [Self::Cost, Self::Tokens];

    /// An amount of it as a person writes it: `$25`, `40M`.
    #[must_use]
    pub fn write(self, amount: u64) -> String {
        match self {
            Self::Cost => Usd(amount).write(),
            Self::Tokens => write_tokens(amount),
        }
    }

    /// An amount of it as a person reads it: `$3.95`, `8.68M`.
    #[must_use]
    pub fn reading(self, amount: u64) -> String {
        match self {
            Self::Cost => Usd(amount).reading(),
            Self::Tokens => tokens_reading(amount),
        }
    }

    /// An amount of it beside another one: rounded as it reads, and whole dollars with no
    /// decimals: `$2.69`, `$11`, `31.3M`.
    #[must_use]
    pub fn rounded(self, amount: u64) -> String {
        match self {
            Self::Cost if Usd(amount) < Usd::CENT => Usd(amount).reading(),
            Self::Cost => Usd(amount).as_read().write(),
            Self::Tokens => tokens_reading(amount),
        }
    }
}

/// What a person writes to limit one run, each measure by itself, in the notation of the
/// configuration: `$25`, `0.50`, `40M`, `600,000`, or `none`. A measure it leaves out keeps the
/// limit the run would have. Not a [`SpendLimit`], which has the figures: every screen sends the
/// text, and [`WrittenLimit::read`] is the one that reads it. A field it does not have is refused:
/// a limit under another name would start a run with none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WrittenLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<String>,
}

/// What a person decided of a run's limit, as [`WrittenLimit::read`] reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChosenLimit {
    pub cost: LimitChoice,
    pub tokens: LimitChoice,
}

/// What a person decided of one measure of a run's limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LimitChoice {
    /// Nothing, so what is configured holds.
    #[default]
    Kept,
    NoLimit,
    /// In millionths of a dollar, or in tokens.
    Allowed(u64),
}

/// Why an amount of a [`WrittenLimit`] is no limit, in the words a person reads at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitRefusal {
    pub measure: Measure,
    pub message: String,
    pub fix: String,
}

/// How a [`WrittenLimit`] says that nothing limits a measure.
pub const NO_LIMIT: &str = "none";

impl WrittenLimit {
    /// Whether it leaves both measures as they are.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.cost.is_none() && self.tokens.is_none()
    }

    /// What the person decided, or why each amount that cannot be read is no limit. Zero and a
    /// blank are refused, so an amount that got lost on its way never lifts a limit: only `none`
    /// does.
    pub fn read(&self) -> Result<ChosenLimit, Vec<LimitRefusal>> {
        let read = |measure: Measure, text: &Option<String>| match text {
            Some(text) => measure.read_choice(text),
            None => Ok(LimitChoice::Kept),
        };
        let cost = read(Measure::Cost, &self.cost);
        let tokens = read(Measure::Tokens, &self.tokens);
        match (cost, tokens) {
            (Ok(cost), Ok(tokens)) => Ok(ChosenLimit { cost, tokens }),
            (cost, tokens) => Err([cost.err(), tokens.err()].into_iter().flatten().collect()),
        }
    }
}

impl ChosenLimit {
    #[must_use]
    pub const fn of(&self, measure: Measure) -> LimitChoice {
        match measure {
            Measure::Cost => self.cost,
            Measure::Tokens => self.tokens,
        }
    }

    /// The limit of a run that would have `configured`, once the person had their say. An
    /// organization's holds over it.
    #[must_use]
    pub fn over(&self, configured: SpendLimit) -> SpendLimit {
        SpendLimit::each(|measure| match self.of(measure) {
            LimitChoice::Kept => configured.of(measure),
            LimitChoice::NoLimit => None,
            LimitChoice::Allowed(allowed) => Some(allowed),
        })
    }
}

impl Measure {
    fn read_choice(self, text: &str) -> Result<LimitChoice, LimitRefusal> {
        let text = text.trim();
        if text.eq_ignore_ascii_case(NO_LIMIT) {
            return Ok(LimitChoice::NoLimit);
        }
        let (limit, amount, example) = match self {
            Self::Cost => ("cost limit", "an amount of dollars", "$25 or 0.50"),
            Self::Tokens => ("token limit", "a number of tokens", "40M or 600,000"),
        };
        let read = match self {
            Self::Cost => Usd::parse(text).map(Usd::micros),
            Self::Tokens => parse_tokens(text),
        };
        let message = match read {
            Ok(allowed) if allowed > 0 => return Ok(LimitChoice::Allowed(allowed)),
            Ok(_) => format!("A {limit} of {text} lets a run use nothing."),
            Err(_) if text.is_empty() => format!("The {limit} is blank."),
            Err(IdError::TooLarge { .. }) => format!("`{text}` is more than a {limit} can be."),
            Err(IdError::Invalid { .. }) => format!("`{text}` is not {amount}."),
        };
        Err(LimitRefusal {
            measure: self,
            message,
            fix: format!("Write it as {example}, or `{NO_LIMIT}` for no limit."),
        })
    }
}

/// How much may be used: a cost, a number of tokens, or both, and then whichever is reached first
/// holds. One that names neither is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SpendLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Usd>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

/// The measure of a [`SpendLimit`] that is reached, with its figures in the measure's own unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReachedLimit {
    pub measure: Measure,
    pub used: u64,
    pub allowed: u64,
}

impl SpendLimit {
    pub const NONE: Self = Self {
        cost: None,
        tokens: None,
    };

    #[must_use]
    pub const fn is_none(&self) -> bool {
        self.cost.is_none() && self.tokens.is_none()
    }

    /// One in `measure` alone, in millionths of a dollar or in tokens.
    #[must_use]
    pub fn only(measure: Measure, allowed: u64) -> Self {
        Self::each(|each| (each == measure).then_some(allowed))
    }

    /// What it allows in `measure`, in millionths of a dollar or in tokens.
    #[must_use]
    pub const fn of(&self, measure: Measure) -> Option<u64> {
        match measure {
            Measure::Cost => match self.cost {
                Some(cost) => Some(cost.0),
                None => None,
            },
            Measure::Tokens => self.tokens,
        }
    }

    /// The limit that allows what `allowed` answers for each measure.
    #[must_use]
    pub fn each(mut allowed: impl FnMut(Measure) -> Option<u64>) -> Self {
        Self {
            cost: allowed(Measure::Cost).map(Usd),
            tokens: allowed(Measure::Tokens),
        }
    }

    /// The same for who may not see prices: what it allows in tokens.
    #[must_use]
    pub const fn without_prices(self) -> Self {
        Self {
            cost: None,
            tokens: self.tokens,
        }
    }

    /// The lower of the two in each measure: both hold.
    #[must_use]
    pub fn tighter(self, other: Self) -> Self {
        Self::each(|measure| {
            [self.of(measure), other.of(measure)]
                .into_iter()
                .flatten()
                .min()
        })
    }

    /// Raised by what people granted. A measure with no limit has nothing to raise.
    #[must_use]
    pub fn raised_by(self, granted: Self) -> Self {
        Self::each(|measure| {
            self.of(measure)
                .map(|allowed| allowed.saturating_add(granted.of(measure).unwrap_or(0)))
        })
    }

    /// The figures of using all it allows. Nothing in a measure it does not limit.
    #[must_use]
    pub fn as_used(&self) -> Used {
        Used {
            cost: self.cost.unwrap_or_default(),
            tokens: self.tokens.unwrap_or_default(),
            unpriced_tokens: 0,
        }
    }

    /// What is left of it once `used` is taken.
    #[must_use]
    pub fn left(&self, used: &Used) -> Self {
        Self::each(|measure| {
            self.of(measure)
                .map(|allowed| allowed.saturating_sub(used.of(measure)))
        })
    }

    /// The measure `used` is closest to the end of, or furthest past it. Their first, cost, when
    /// both are as close.
    #[must_use]
    pub fn closest(&self, used: &Used) -> Option<Measure> {
        // Both shares over one scale, so whole numbers compare them.
        let scale = u64::from(u32::MAX);
        let of = |measure| Some((measure, self.share(measure, used, scale)?));
        Measure::ALL
            .into_iter()
            .filter_map(of)
            .reduce(|first, other| if other.1 > first.1 { other } else { first })
            .map(|(measure, _)| measure)
    }

    /// How much of the closest measure is used, rounded down so it says a hundred only when the
    /// limit is reached.
    #[must_use]
    pub fn percent(&self, used: &Used) -> Option<u32> {
        let percent = self.share(self.closest(used)?, used, 100)?;
        Some(u32::try_from(percent).unwrap_or(u32::MAX))
    }

    /// How much of what `measure` allows is used, in `parts` of it and rounded down. All of it
    /// when it allows nothing, which is reached before anything is used.
    fn share(&self, measure: Measure, used: &Used, parts: u64) -> Option<u64> {
        let allowed = self.of(measure)?;
        Some(share(used.of(measure), allowed, parts).unwrap_or(parts))
    }

    #[must_use]
    pub fn level(&self, used: &Used) -> MeterLevel {
        self.percent(used).map_or(MeterLevel::Clear, MeterLevel::at)
    }

    /// The measure `used` reached. When both are, the one it is furthest past.
    #[must_use]
    pub fn reached(&self, used: &Used) -> Option<ReachedLimit> {
        let measure = self.closest(used)?;
        let (used, allowed) = (used.of(measure), self.of(measure)?);
        (used >= allowed).then_some(ReachedLimit {
            measure,
            used,
            allowed,
        })
    }
}

/// How many `parts` of `whole` an `amount` is, rounded down. `None` when `whole` is nothing.
pub(crate) fn share(amount: u64, whole: u64, parts: u64) -> Option<u64> {
    let share = u128::from(amount) * u128::from(parts);
    let share = share.checked_div(u128::from(whole))?;
    Some(u64::try_from(share).unwrap_or(u64::MAX))
}

/// Whether who reads may see what things cost: an organization can keep prices from people.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Prices {
    #[default]
    Shown,
    Hidden,
}

/// How close what was used is to its limit.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MeterLevel {
    /// Nothing to say: far from the limit, or there is none.
    #[default]
    Clear,
    /// [`NEAR_PERCENT`] of it is used.
    Near,
    /// All of it is.
    Reached,
}

impl MeterLevel {
    /// The level of something of which `percent` is used.
    #[must_use]
    pub const fn at(percent: u32) -> Self {
        match percent {
            100.. => Self::Reached,
            NEAR_PERCENT.. => Self::Near,
            _ => Self::Clear,
        }
    }
}

/// Who a turn is billed to.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    /// The person's plan with the provider: the amounts say what the API would charge.
    Plan,
    /// The person's API key, which pays them.
    ApiKey,
}

#[cfg(test)]
mod tests {
    use super::*;

    const HAIKU: Rate = Rate {
        input: Usd(100_000),
        cache_read: Usd(10_000),
        cache_write: Usd(125_000),
        cache_write_1h: Usd(200_000),
        output: Usd(500_000),
    };

    fn dollars(text: &str) -> Usd {
        Usd::parse(text).unwrap()
    }

    fn used(cost: &str, tokens: u64) -> Used {
        Used {
            cost: dollars(cost),
            tokens,
            unpriced_tokens: 0,
        }
    }

    #[test]
    fn an_amount_reads_and_writes_as_a_person_does() {
        // (millionths, on the wire, in a file, as it was used)
        for (micros, wire, written, reading) in [
            (0, "0", "$0", "$0.00"),
            (1, "0.000001", "$0.000001", "<$0.01"),
            (9_999, "0.009999", "$0.009999", "<$0.01"),
            (10_000, "0.01", "$0.01", "$0.01"),
            (500_000, "0.5", "$0.50", "$0.50"),
            (3_947_210, "3.94721", "$3.94721", "$3.95"),
            (25_000_000, "25", "$25", "$25.00"),
            (26_445_347, "26.445347", "$26.445347", "$26.45"),
            (999_994_000, "999.994", "$999.994", "$999.99"),
            (999_996_000, "999.996", "$999.996", "$1,000"),
            (1_244_370_000, "1244.37", "$1,244.37", "$1,244"),
            (1_500_000_000, "1500", "$1,500", "$1,500"),
        ] {
            let amount = Usd(micros);
            assert_eq!(amount.to_string(), wire);
            assert_eq!(amount.write(), written);
            assert_eq!(amount.reading(), reading);
            assert_eq!(dollars(wire), amount);
            assert_eq!(dollars(written), amount);
            assert_eq!(
                serde_json::to_value(amount).unwrap(),
                serde_json::json!(wire)
            );
        }
        for refused in [
            "",
            "$",
            "-1",
            "$-1",
            "1.",
            ".5",
            "1.2345678",
            "1,00",
            "abc",
            "1e3",
            "$ $1",
            "1.5.2",
        ] {
            assert!(Usd::parse(refused).is_err(), "`{refused}` is no amount");
        }
        assert!(matches!(
            Usd::parse("99999999999999999"),
            Err(IdError::TooLarge { .. })
        ));
    }

    /// The web rounds the same amounts by itself, for a figure it adds up on the screen.
    ///
    /// Reached by: `crates/testkit/data/usage_words.json`, `web/src/lib/format.ts`
    #[test]
    fn an_amount_reads_the_same_here_and_on_the_web() {
        #[derive(Deserialize)]
        struct Words {
            dollars: Vec<Dollars>,
            tokens: Vec<Tokens>,
        }
        #[derive(Deserialize)]
        struct Dollars {
            amount: Usd,
            reads: String,
            writes: String,
        }
        #[derive(Deserialize)]
        struct Tokens {
            count: u64,
            reads: String,
            whole: String,
            writes: String,
        }

        let words: Words =
            serde_json::from_str(include_str!("../../testkit/data/usage_words.json")).unwrap();
        assert!(!words.dollars.is_empty() && !words.tokens.is_empty());
        for Dollars {
            amount,
            reads,
            writes,
        } in words.dollars
        {
            assert_eq!(amount.reading(), reads, "{amount}");
            assert_eq!(amount.write(), writes, "{amount}");
        }
        for Tokens {
            count,
            reads,
            whole,
            writes,
        } in words.tokens
        {
            assert_eq!(tokens_reading(count), reads, "{count}");
            assert_eq!(grouped(count), whole, "{count}");
            assert_eq!(write_tokens(count), writes, "{count}");
        }
    }

    #[test]
    fn an_amount_a_tool_says_is_read_to_the_nearest_millionth() {
        assert_eq!(
            Usd::from_dollars(0.000_885_890_000_000_000_1),
            Some(Usd(886))
        );
        assert_eq!(Usd::from_dollars(-0.1), None);
        assert_eq!(Usd::from_dollars(f64::NAN), None);
        assert_eq!(Usd::from_dollars(f64::INFINITY), None);
        assert_eq!(Usd::from_dollars(1e14), None, "more than an amount can be");
    }

    #[test]
    fn a_count_of_tokens_reads_and_writes_as_a_person_does() {
        for (tokens, written, reading) in [
            (0, "0", "0"),
            (950, "950", "950"),
            (1_000, "1K", "1.00K"),
            (35_249, "35,249", "35.2K"),
            (600_000, "600K", "600K"),
            (999_499, "999,499", "999K"),
            (999_500, "999.5K", "1.00M"),
            (1_500_000, "1.5M", "1.50M"),
            (2_196_000, "2,196K", "2.20M"),
            (8_679_906, "8,679,906", "8.68M"),
            (40_000_000, "40M", "40.0M"),
            (1_000_000_000, "1B", "1.00B"),
            (1_500_000_000_000, "1,500B", "1,500B"),
        ] {
            assert_eq!(write_tokens(tokens), written);
            assert_eq!(tokens_reading(tokens), reading);
            assert_eq!(parse_tokens(written).unwrap(), tokens);
        }
        assert_eq!(tokens_reading_below(39_999_999, 40_000_000), "39.9M");
        assert_eq!(tokens_reading_below(8_679_906, 40_000_000), "8.68M");
        assert_eq!(parse_tokens(" 1.5m ").unwrap(), 1_500_000);
        for refused in ["", "M", "-1", "1.5", "1.2345K", "1,00K", "K1", "1.K", "ten"] {
            assert!(parse_tokens(refused).is_err(), "`{refused}` is no count");
        }
    }

    #[test]
    fn a_turn_costs_what_its_tool_said_it_did() {
        // One recorded turn of Claude Code on Haiku 5.5, which said `0.00088682`.
        let tokens = TokenTotals {
            uncached_input: 4,
            cache_write: 3_608,
            cache_write_1h: 3_608,
            cache_read: 8_032,
            output: 169,
        };
        assert_eq!(HAIKU.cost(&tokens), Usd(887));
        assert_eq!(Usd::from_dollars(0.000_886_82), Some(Usd(887)));
    }

    #[test]
    fn a_split_adds_up_to_its_amount() {
        let tokens = TokenTotals {
            uncached_input: 1_214,
            cache_write: 4_467,
            cache_write_1h: 0,
            cache_read: 10_757,
            output: 25,
        };
        for amount in [Usd(1), Usd(1_135), dollars("26.445347")] {
            assert_eq!(HAIKU.split(amount, &tokens).total(), amount);
        }
        assert_eq!(HAIKU.split(Usd(7), &TokenTotals::default()).total(), Usd(7));
    }

    #[test]
    fn a_sum_is_priced_over_all_its_tokens() {
        let one = ModelSpend {
            model: Some("claude-haiku-5-5".to_string()),
            tokens: TokenTotals {
                cache_read: 40,
                ..TokenTotals::default()
            },
            cost: Cost::Published { rate: HAIKU },
        };
        // Alone it costs less than half a millionth, and ten of them do not cost nothing.
        assert_eq!(one.amount(), Some(Usd(0)));
        let ten: Spend = std::iter::repeat_n(one, 10).collect();
        assert_eq!(ten.iter().count(), 1);
        assert_eq!(ten.used().cost, Usd(4));
    }

    #[test]
    fn what_has_no_price_is_never_dollars() {
        let entry = |model: &str, cost| ModelSpend {
            model: Some(model.to_string()),
            tokens: TokenTotals {
                output: 1_000_000,
                ..TokenTotals::default()
            },
            cost,
        };
        let spend: Spend = [
            entry("claude-haiku-5-5", Cost::Published { rate: HAIKU }),
            entry("internal-coder-2", Cost::Unpriced),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            spend.used(),
            Used {
                cost: dollars("$0.50"),
                tokens: 2_000_000,
                unpriced_tokens: 1_000_000,
            }
        );
    }

    /// A model somebody runs on their own machine costs `$0`. It is not one nobody has a price for.
    #[test]
    fn a_price_of_nothing_is_a_price() {
        let used = |cost: &str, tokens, unpriced_tokens| Used {
            cost: dollars(cost),
            tokens,
            unpriced_tokens,
        };
        assert!(used("$0", 100, 100).has_no_price());
        for has_one in [
            used("$0", 100, 0),
            used("$0", 100, 40),
            used("$0.50", 100, 40),
            used("$0", 0, 0),
        ] {
            assert!(!has_one.has_no_price(), "{has_one:?}");
        }

        let says = |rate: Rate| {
            [rate.input, rate.cache_write]
                .map(|price| rate.in_words(price))
                .map(Option::unwrap_or_default)
        };
        assert_eq!(says(Rate::default()), ["$0", "$0"]);
        let writes_for_free = Rate {
            cache_write: Usd::ZERO,
            ..HAIKU
        };
        assert_eq!(says(writes_for_free), ["$0.10", ""]);
    }

    #[test]
    fn a_log_written_before_reads_as_tokens_with_no_price() {
        let read: Spend = serde_json::from_value(serde_json::json!({
            "uncached_input": 4, "cache_write": 3, "cache_read": 2, "output": 1,
            "weighted_tokens": 12,
        }))
        .unwrap();
        assert_eq!(read.used().tokens, 10);
        assert_eq!(read.used().unpriced_tokens, 10);
        let nothing: Spend = serde_json::from_value(serde_json::json!({
            "uncached_input": 0, "cache_write": 0, "cache_read": 0, "output": 0,
            "weighted_tokens": 0,
        }))
        .unwrap();
        assert!(nothing.is_empty());
    }

    #[test]
    fn a_spend_round_trips() {
        let spend: Spend = [ModelSpend {
            model: None,
            tokens: TokenTotals {
                output: 3,
                ..TokenTotals::default()
            },
            cost: Cost::Reported {
                amount: dollars("0.25"),
                rate: Some(HAIKU),
            },
        }]
        .into_iter()
        .collect();
        let json = serde_json::to_value(&spend).unwrap();
        assert_eq!(serde_json::from_value::<Spend>(json).unwrap(), spend);
    }

    #[test]
    fn the_first_limit_reached_holds() {
        let both = SpendLimit {
            cost: Some(dollars("$25")),
            tokens: Some(40_000_000),
        };
        let near = used("22.31", 10_000_000);
        assert_eq!(both.closest(&near), Some(Measure::Cost));
        assert_eq!(both.percent(&near), Some(89));
        assert_eq!(both.level(&near), MeterLevel::Near);
        assert_eq!(both.reached(&near), None);

        let tokens_first = used("3.95", 40_000_000);
        assert_eq!(
            both.reached(&tokens_first),
            Some(ReachedLimit {
                measure: Measure::Tokens,
                used: 40_000_000,
                allowed: 40_000_000,
            })
        );
        assert_eq!(SpendLimit::NONE.reached(&tokens_first), None);
        assert_eq!(SpendLimit::NONE.level(&tokens_first), MeterLevel::Clear);
    }

    #[test]
    fn a_limit_of_nothing_is_reached_before_anything_is_used() {
        let limit = |cost: u64, tokens: Option<u64>| SpendLimit {
            cost: Some(Usd::from_micros(cost)),
            tokens,
        };
        for (limit, used, measure, percent) in [
            (limit(0, None), used("0", 0), Measure::Cost, 100),
            (limit(0, None), used("5", 9), Measure::Cost, 100),
            (limit(0, Some(1000)), used("0", 999), Measure::Cost, 100),
            (limit(0, Some(1000)), used("0", 2000), Measure::Tokens, 200),
            (limit(50, Some(0)), used("0", 0), Measure::Tokens, 100),
        ] {
            let reached = limit.reached(&used).map(|reached| reached.measure);
            assert_eq!(reached, Some(measure), "{used:?} of {limit:?}");
            assert_eq!(limit.percent(&used), Some(percent), "{used:?} of {limit:?}");
            assert_eq!(limit.level(&used), MeterLevel::Reached);
        }
    }

    #[test]
    fn a_hundred_percent_is_only_a_limit_reached() {
        let limit = SpendLimit {
            cost: Some(dollars("$25")),
            tokens: None,
        };
        assert_eq!(limit.percent(&used("24.999999", 0)), Some(99));
        assert_eq!(limit.percent(&used("25", 0)), Some(100));
        assert_eq!(limit.level(&used("19.999999", 0)), MeterLevel::Clear);
        assert_eq!(limit.level(&used("20", 0)), MeterLevel::Near);
    }

    #[test]
    fn limits_that_hold_together_keep_the_lower_and_a_grant_raises_what_is_there() {
        let cost = |text: &str| SpendLimit {
            cost: Some(dollars(text)),
            tokens: None,
        };
        let tokens = SpendLimit {
            cost: None,
            tokens: Some(8),
        };
        assert_eq!(cost("$25").tighter(cost("$5")), cost("$5"));
        assert_eq!(cost("$25").tighter(SpendLimit::NONE), cost("$25"));
        assert_eq!(
            cost("$25").tighter(tokens),
            SpendLimit {
                cost: Some(dollars("$25")),
                tokens: Some(8),
            }
        );
        assert_eq!(cost("$25").raised_by(cost("$7")), cost("$32"));
        assert_eq!(tokens.raised_by(cost("$7")), tokens);
        assert_eq!(cost("$25").left(&used("26", 0)), cost("$0"));
    }

    #[test]
    fn a_person_limits_each_measure_of_a_run_by_itself() {
        let configured = SpendLimit {
            cost: Some(Usd(5_000_000)),
            tokens: Some(40_000_000),
        };
        for (cost, tokens, limit) in [
            (None, None, configured),
            (
                Some("$25"),
                None,
                SpendLimit {
                    cost: Some(Usd(25_000_000)),
                    ..configured
                },
            ),
            (
                Some(" None "),
                None,
                SpendLimit {
                    cost: None,
                    ..configured
                },
            ),
            (
                Some("0.50"),
                Some("600,000"),
                SpendLimit {
                    cost: Some(Usd(500_000)),
                    tokens: Some(600_000),
                },
            ),
            (Some("none"), Some("none"), SpendLimit::NONE),
        ] {
            let chosen = written(cost, tokens).read().unwrap();
            assert_eq!(chosen.over(configured), limit, "{cost:?} {tokens:?}");
        }
        let chosen = written(None, Some("40M")).read().unwrap();
        assert_eq!(chosen.over(SpendLimit::NONE).tokens, Some(40_000_000));
    }

    #[test]
    fn an_amount_that_is_no_limit_is_refused_at_its_measure() {
        let words = |cost, tokens| -> Vec<(Measure, String, String)> {
            let refusals = written(cost, tokens).read().unwrap_err();
            let words = refusals.into_iter();
            words.map(|it| (it.measure, it.message, it.fix)).collect()
        };
        assert_eq!(
            words(Some("25 dollars"), Some("lots")),
            [
                (
                    Measure::Cost,
                    "`25 dollars` is not an amount of dollars.".to_string(),
                    "Write it as $25 or 0.50, or `none` for no limit.".to_string(),
                ),
                (
                    Measure::Tokens,
                    "`lots` is not a number of tokens.".to_string(),
                    "Write it as 40M or 600,000, or `none` for no limit.".to_string(),
                ),
            ]
        );
        for (text, message) in [
            ("$0", "A cost limit of $0 lets a run use nothing."),
            ("", "The cost limit is blank."),
            (
                "$99,999,999,999,999,999",
                "`$99,999,999,999,999,999` is more than a cost limit can be.",
            ),
        ] {
            assert_eq!(words(Some(text), Some("40M"))[0].1, message);
        }
    }

    #[test]
    fn a_limit_under_a_name_nobody_reads_is_refused() {
        let read = |json: &str| serde_json::from_str::<WrittenLimit>(json);
        assert_eq!(
            read(r#"{"tokens":"40M"}"#).unwrap(),
            written(None, Some("40M"))
        );
        let refused = read(r#"{"max_tokens":"40M"}"#).unwrap_err().to_string();
        assert!(refused.contains("max_tokens"), "{refused}");
    }

    fn written(cost: Option<&str>, tokens: Option<&str>) -> WrittenLimit {
        WrittenLimit {
            cost: cost.map(str::to_string),
            tokens: tokens.map(str::to_string),
        }
    }
}
