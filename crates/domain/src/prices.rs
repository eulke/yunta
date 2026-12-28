//! What providers charge for each model, and who puts a price on what a model used.
//!
//! The prices are the ones LiteLLM publishes for every provider in one JSON document, by model
//! ID. [`PriceList::read_public`] keeps the models Yunta runs, with the prices a request of a
//! session can pay, and leaves the rest: batches, images, the resellers. [`PriceList::read`] does
//! the same with a list of one's own. [`PriceListCopy`] is the list in Yunta's own compact form,
//! which the engine has built in and keeps on disk.
//!
//! A [`Price`] is more than a [`Rate`]. A provider charges more for the whole of a request that
//! sends more than some context, and more for one it serves faster, so [`Price::rate`] answers
//! for one request.
//!
//! A model is found by its ID and never by likeness: the price of a similar model is a wrong
//! amount that looks right, and a model without a price is read in tokens. Only the rates a
//! person sets reach further, to a prefix or a family, because that person says so. [`cost`] is
//! the one place that decides between that person, the tool that ran the model and the list.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::config::KnownCli;
use crate::id::Timestamp;
use crate::model::is_of_family;
use crate::spend::{Cost, Rate, Usd};

/// The list publishes dollars for one token, and a [`Rate`] holds dollars for this many.
const TOKENS_A_RATE_IS_FOR: f64 = 1_000_000.0;
/// A dollar for each token, which no model comes near. What a slip of the list above it would
/// price adds up to more than a database can hold.
const HIGHEST_RATE: Usd = Usd::from_micros(1_000_000_000_000);
/// The list names a context in thousands of tokens: `above_272k_tokens`.
const TOKENS_IN_A_K: u64 = 1_000;
/// A model ID that ends in a date ends in the digits of `YYYYMMDD`.
const DATE_DIGITS: usize = 8;

/// How fast a provider serves a request, which some charge for.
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
pub enum Speed {
    #[default]
    Standard,
    Fast,
}

/// The rates of requests up to one size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Rates {
    standard: Rate,
    /// Absent when its provider serves such requests at one speed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fast: Option<Rate>,
}

/// What a provider charges for one model.
/// Not a [`Rate`], which is what one request pays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    rates: Rates,
    /// By the tokens a request has to send more of for them to hold.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    above: BTreeMap<u64, Rates>,
}

impl Price {
    /// What a request pays that sent `context` tokens, the ones read from the cache included, and
    /// was served at `speed`. All of it pays the same: a request above a context does not pay the
    /// lower rate for its first tokens.
    #[must_use]
    pub fn rate(&self, context: u64, speed: Speed) -> Rate {
        let larger = self.above.range(..context).next_back();
        let rates = larger.map_or(&self.rates, |(_, rates)| rates);
        match speed {
            Speed::Standard => rates.standard,
            Speed::Fast => rates.fast.unwrap_or(rates.standard),
        }
    }

    /// Each rate a request at the standard speed can pay, with the tokens it has to send more of
    /// for it to hold: the one of any request first, which has none, and then the ones that
    /// differ from the one before.
    #[must_use]
    pub fn by_context(&self) -> Vec<(Option<u64>, Rate)> {
        let mut rates = vec![(None, self.rates.standard)];
        for (above, larger) in &self.above {
            if rates
                .last()
                .is_none_or(|(_, rate)| *rate != larger.standard)
            {
                rates.push((Some(*above), larger.standard));
            }
        }
        rates
    }

    /// The prices among the `fields` of an entry of LiteLLM's list. `None` when one of them is no
    /// amount: read without it, the entry would say another one that looks right.
    fn listed(fields: &Map<String, Value>) -> Option<Self> {
        let mut published: BTreeMap<(u64, Speed), PerToken> = BTreeMap::new();
        for (name, dollars) in fields.iter().filter(|(_, dollars)| !dollars.is_null()) {
            if let Some(field) = Field::read(name) {
                let dollars = dollars.as_f64().filter(|it| for_a_rate(*it).is_some())?;
                let prices = published.entry((field.above, field.speed)).or_default();
                *prices.of(field.kind) = Some(dollars);
            }
        }
        // Anthropic publishes how many times the standard price a fast request pays.
        let times_when_fast = fields
            .get("provider_specific_entry")
            .and_then(|entry| entry.get("fast"))
            .and_then(Value::as_f64);
        let rates = |above: u64| {
            let standard = published.get(&(above, Speed::Standard))?;
            let fast = published
                .get(&(above, Speed::Fast))
                .and_then(PerToken::rate)
                .or_else(|| standard.times(times_when_fast?).rate());
            Some(Rates {
                standard: standard.rate()?,
                fast,
            })
        };
        let contexts = published.keys().map(|(above, _)| *above);
        Some(Self {
            rates: rates(0)?,
            above: contexts
                .filter(|above| *above > 0)
                .filter_map(|above| Some((above, rates(above)?)))
                .collect(),
        })
    }
}

/// What a price of LiteLLM's list is for.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Input,
    CacheRead,
    CacheWrite,
    CacheWrite1h,
    Output,
}

/// The name of a price in LiteLLM's list: what it is for, then the context and the speed it
/// holds for, when it is not for every request.
struct Field {
    kind: Kind,
    above: u64,
    speed: Speed,
}

impl Field {
    /// `None` for a price no request of a session pays, such as the one of a batch.
    fn read(name: &str) -> Option<Self> {
        // The first that fits is the longest.
        let kinds = [
            ("input_cost_per_token", Kind::Input),
            ("output_cost_per_token", Kind::Output),
            ("cache_read_input_token_cost", Kind::CacheRead),
            (
                "cache_creation_input_token_cost_above_1hr",
                Kind::CacheWrite1h,
            ),
            ("cache_creation_input_token_cost", Kind::CacheWrite),
        ];
        let (kind, holds_for) = kinds
            .into_iter()
            .find_map(|(named, kind)| Some((kind, name.strip_prefix(named)?)))?;
        let (speed, context) = match holds_for.strip_suffix("_priority") {
            Some(context) => (Speed::Fast, context),
            None => (Speed::Standard, holds_for),
        };
        let above = if context.is_empty() {
            0
        } else {
            let thousands = context.strip_prefix("_above_")?.strip_suffix("k_tokens")?;
            let thousands: u64 = thousands.parse().ok()?;
            thousands.checked_mul(TOKENS_IN_A_K)?
        };
        Some(Self { kind, above, speed })
    }
}

/// What `dollars` for one token are as a rate. `None` for what no model costs: less than nothing,
/// or more than [`HIGHEST_RATE`].
fn for_a_rate(dollars: f64) -> Option<Usd> {
    Usd::from_dollars(dollars * TOKENS_A_RATE_IS_FOR).filter(|rate| *rate <= HIGHEST_RATE)
}

/// Dollars for one token of each kind, where the list has them.
#[derive(Debug, Clone, Copy, Default)]
struct PerToken {
    input: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    cache_write_1h: Option<f64>,
    output: Option<f64>,
}

impl PerToken {
    const fn of(&mut self, kind: Kind) -> &mut Option<f64> {
        match kind {
            Kind::Input => &mut self.input,
            Kind::CacheRead => &mut self.cache_read,
            Kind::CacheWrite => &mut self.cache_write,
            Kind::CacheWrite1h => &mut self.cache_write_1h,
            Kind::Output => &mut self.output,
        }
    }

    fn times(self, times: f64) -> Self {
        let more = |dollars: Option<f64>| Some(dollars? * times);
        Self {
            input: more(self.input),
            cache_read: more(self.cache_read),
            cache_write: more(self.cache_write),
            cache_write_1h: more(self.cache_write_1h),
            output: more(self.output),
        }
    }

    /// `None` without a price for what is sent and one for what is written. The list says zero of
    /// a model whose price nobody published, so all zeros are no price either.
    ///
    /// Tokens of the cache with no price of their own are input like any other, and an hour in
    /// the cache with none is a write like any other.
    fn rate(&self) -> Option<Rate> {
        let of = |dollars: Option<f64>| for_a_rate(dollars?);
        let (input, output) = (of(self.input)?, of(self.output)?);
        if input.is_zero() && output.is_zero() {
            return None;
        }
        let cache_write = of(self.cache_write).unwrap_or(input);
        Some(Rate {
            input,
            cache_read: of(self.cache_read).unwrap_or(input),
            cache_write,
            cache_write_1h: of(self.cache_write_1h).unwrap_or(cache_write),
            output,
        })
    }
}

/// Whose models Yunta runs through a CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Vendor {
    Anthropic,
    OpenAi,
    Gemini,
}

impl Vendor {
    const ALL: [Self; 3] = [Self::Anthropic, Self::OpenAi, Self::Gemini];

    const fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI",
            Self::Gemini => "Gemini",
        }
    }

    /// As LiteLLM's list names it.
    const fn listed_as(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
        }
    }
}

/// An entry of LiteLLM's list, or nothing when it is of a model Yunta does not price. An entry of
/// a shape nobody expects is nothing too: one of thousands does not take the others away.
struct Listed(Option<(Vendor, Price)>);

impl Listed {
    fn of(entry: &Value) -> Option<(Vendor, Price)> {
        let named = entry.get("litellm_provider")?.as_str()?;
        let vendor = Vendor::ALL
            .into_iter()
            .find(|vendor| vendor.listed_as() == named)?;
        // The models OpenAI offers through its Responses API alone, Codex's among them, are not
        // under `chat`.
        let answers_in_text = matches!(entry.get("mode")?.as_str()?, "chat" | "responses");
        if !answers_in_text {
            return None;
        }
        Some((vendor, Price::listed(entry.as_object()?)?))
    }
}

impl<'de> Deserialize<'de> for Listed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(Self::of(&Value::deserialize(deserializer)?)))
    }
}

/// Why a document is not the list of prices.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnreadableList {
    #[error("it is not a list of prices: {0}")]
    NotAList(String),
    #[error("it has no price for any model Yunta runs")]
    Empty,
    #[error("it has no price for any {0} model")]
    Without(&'static str),
}

/// What providers publish for their models, by model ID.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PriceList(BTreeMap<String, Price>);

impl PriceList {
    /// Reads a list of one's own, in LiteLLM's JSON. It can have only the models its owner uses.
    pub fn read(json: &[u8]) -> Result<Self, UnreadableList> {
        let (list, _) = Self::with_vendors(json)?;
        if list.is_empty() {
            return Err(UnreadableList::Empty);
        }
        Ok(list)
    }

    /// Reads the list LiteLLM publishes. A document with no model of Anthropic, of OpenAI or of
    /// Gemini is refused: it is cut short, or of another shape, and what is known is better.
    pub fn read_public(json: &[u8]) -> Result<Self, UnreadableList> {
        let (list, vendors) = Self::with_vendors(json)?;
        match Vendor::ALL.into_iter().find(|it| !vendors.contains(it)) {
            Some(vendor) => Err(UnreadableList::Without(vendor.name())),
            None => Ok(list),
        }
    }

    fn with_vendors(json: &[u8]) -> Result<(Self, BTreeSet<Vendor>), UnreadableList> {
        let entries: BTreeMap<String, Listed> = serde_json::from_slice(json)
            .map_err(|err| UnreadableList::NotAList(err.to_string()))?;
        let mut vendors = BTreeSet::new();
        let mut prices = BTreeMap::new();
        for (id, Listed(entry)) in entries {
            if let Some((vendor, price)) = entry {
                vendors.insert(vendor);
                prices.insert(id, price);
            }
        }
        Ok((Self(prices), vendors))
    }

    /// The price of the model `id`, as its CLI writes the ID: with `[1m]` for its long context, or
    /// with the date of its version, when the list has neither. `None` for one the list lacks and
    /// for what is no model, such as `opus` or `auto`.
    #[must_use]
    pub fn price(&self, id: &str) -> Option<&Price> {
        let plain = id.strip_suffix("[1m]").unwrap_or(id);
        let spellings = [id, plain, undated(plain)];
        spellings
            .into_iter()
            .find_map(|spelling| self.0.get(spelling))
            .or_else(|| {
                // The list has the models of the Gemini API under this name, which Antigravity
                // leaves out.
                spellings
                    .into_iter()
                    .find_map(|spelling| self.0.get(&format!("gemini/{spelling}")))
            })
    }

    /// How many models it prices.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// `id` without the date at its end: `claude-opus-5-6` of `claude-opus-5-6-20260115`.
fn undated(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((model, date))
            if date.len() == DATE_DIGITS && date.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            model
        }
        Some(_) | None => id,
    }
}

/// A [`PriceList`] in Yunta's own form, with the moment it was what providers published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceListCopy {
    pub checked_at: Timestamp,
    pub prices: PriceList,
}

impl PriceListCopy {
    /// Its JSON, with each model on a line of its own and in order, so a change of one price is a
    /// change of one line.
    pub fn write(&self) -> serde_json::Result<String> {
        let models = self.prices.0.iter().map(|(id, price)| {
            let (id, price) = (serde_json::to_string(id)?, serde_json::to_string(price)?);
            Ok(format!("    {id}: {price}"))
        });
        let models: Vec<String> = models.collect::<serde_json::Result<_>>()?;
        let checked_at = serde_json::to_string(&self.checked_at)?;
        Ok(format!(
            "{{\n  \"checked_at\": {checked_at},\n  \"prices\": {{\n{}\n  }}\n}}\n",
            models.join(",\n")
        ))
    }
}

/// The rate a person set for `model` among `rates`: the one of its ID, or of the longest key the
/// ID begins with, or of its family.
pub(crate) fn own_rate(rates: &BTreeMap<String, Rate>, model: &str) -> Option<Rate> {
    let of_prefix = || {
        rates
            .iter()
            .filter(|(key, _)| !key.is_empty() && model.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
    };
    let of_family = || {
        rates.iter().find(|(key, _)| {
            KnownCli::ALL
                .iter()
                .any(|cli| is_of_family(Some(*cli), model, key))
        })
    };
    of_prefix().or_else(of_family).map(|(_, rate)| *rate)
}

/// Who prices what `model` used in requests that sent `context` tokens at `speed`: the person,
/// with the rates of `yours`, then the tool that ran it, when it `reported` an amount, then its
/// provider, through the `published` list. Nobody, when none of the three does.
#[must_use]
pub fn cost(
    yours: &BTreeMap<String, Rate>,
    published: &PriceList,
    model: Option<&str>,
    reported: Option<Usd>,
    context: u64,
    speed: Speed,
) -> Cost {
    if let Some(rate) = model.and_then(|model| own_rate(yours, model)) {
        return Cost::Yours { rate };
    }
    let rate = model
        .and_then(|model| published.price(model))
        .map(|price| price.rate(context, speed));
    match (reported, rate) {
        (Some(amount), rate) => Cost::Reported { amount, rate },
        (None, Some(rate)) => Cost::Published { rate },
        (None, None) => Cost::Unpriced,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::TokenTotals;

    /// Entries of the public list as it publishes them, without the fields that say no price.
    const LISTED: &str = include_str!("../tests/fixtures/litellm-prices.json");

    fn listed() -> PriceList {
        PriceList::read_public(LISTED.as_bytes()).unwrap()
    }

    fn rate(dollars: [&str; 5]) -> Rate {
        let [input, cache_read, cache_write, cache_write_1h, output] =
            dollars.map(|amount| Usd::parse(amount).unwrap());
        Rate {
            input,
            cache_read,
            cache_write,
            cache_write_1h,
            output,
        }
    }

    fn at(id: &str, context: u64, speed: Speed) -> Rate {
        listed().price(id).unwrap().rate(context, speed)
    }

    #[test]
    fn a_model_has_the_price_its_provider_publishes() {
        for (id, dollars) in [
            ("claude-fable-5-2", ["8", "0.20", "10", "16", "40"]),
            (
                "claude-haiku-5-5",
                ["0.10", "0.01", "0.125", "0.20", "0.50"],
            ),
            ("gpt-6.2-sol", ["2", "0.10", "2.50", "2.50", "10"]),
            ("gpt-6.3-astra", ["8", "0.40", "10", "10", "40"]),
            ("gemini-4-neon", ["3", "0.15", "3", "3", "15"]),
            ("gemini-4-carbon", ["4", "0.20", "4", "4", "20"]),
        ] {
            assert_eq!(at(id, 1, Speed::Standard), rate(dollars), "{id}");
        }
    }

    #[test]
    fn a_request_above_a_context_pays_the_higher_rate_for_all_of_it() {
        for (id, context, below, above) in [
            (
                "claude-haiku-5-5",
                100_000,
                ["0.10", "0.01", "0.125", "0.20", "0.50"],
                ["0.50", "0.05", "0.625", "1", "2.50"],
            ),
            (
                "gpt-6.2-sol",
                272_000,
                ["2", "0.10", "2.50", "2.50", "10"],
                ["4", "0.20", "5", "5", "15"],
            ),
            (
                "gpt-6.3-astra",
                272_000,
                ["8", "0.40", "10", "10", "40"],
                ["16", "0.80", "20", "20", "60"],
            ),
        ] {
            assert_eq!(at(id, context, Speed::Standard), rate(below), "{id}");
            assert_eq!(at(id, context + 1, Speed::Standard), rate(above), "{id}");
        }
    }

    /// Whoever lists what a model costs has a rate for each context, and none that says the same
    /// as the one before.
    #[test]
    fn a_price_has_a_rate_for_each_context_that_changes_it() {
        let by_context = |id: &str| listed().price(id).unwrap().by_context();
        assert_eq!(
            by_context("gpt-6.2-sol"),
            [
                (None, rate(["2", "0.10", "2.50", "2.50", "10"])),
                (Some(272_000), rate(["4", "0.20", "5", "5", "15"])),
            ]
        );
        let flat = rate(["8", "0.20", "10", "16", "40"]);
        assert_eq!(by_context("claude-fable-5-2"), [(None, flat)]);
    }

    /// A model can have several, and the closest below what was sent holds.
    #[test]
    fn any_context_the_list_names_is_one() {
        let json = LISTED.replacen(
            "\"claude-opus-5-6\": {",
            r#""claude-opus-5-6": {
                "input_cost_per_token_above_64k_tokens": 5e-06,
                "output_cost_per_token_above_64k_tokens": 25e-06,
                "input_cost_per_token_above_512k_tokens": 6e-06,
                "output_cost_per_token_above_512k_tokens": 30e-06,"#,
            1,
        );
        let list = PriceList::read(json.as_bytes()).unwrap();
        let price = list.price("claude-opus-5-6").unwrap();
        let input = |context| price.rate(context, Speed::Standard).input.write();
        assert_eq!(
            [0, 64_000, 64_001, 512_000, 512_001].map(input),
            ["$4", "$4", "$5", "$5", "$6"]
        );
    }

    #[test]
    fn a_fast_request_pays_for_its_speed_where_the_provider_charges_for_it() {
        // Anthropic publishes a factor, and OpenAI and Google the prices.
        let fable = rate(["16", "0.40", "20", "32", "80"]);
        assert_eq!(at("claude-fable-5-2", 1, Speed::Fast), fable);
        let sol = rate(["4", "0.20", "5", "5", "20"]);
        assert_eq!(at("gpt-6.2-sol", 272_000, Speed::Fast), sol);
        let long_sol = rate(["8", "0.40", "10", "10", "30"]);
        assert_eq!(at("gpt-6.2-sol", 272_001, Speed::Fast), long_sol);
        let neon = rate(["5.40", "0.27", "5.40", "5.40", "27"]);
        assert_eq!(at("gemini-4-neon", 1, Speed::Fast), neon);

        for (id, context) in [("claude-opus-5-6", 1), ("gpt-5.5", 272_001)] {
            let standard = at(id, context, Speed::Standard);
            assert_eq!(at(id, context, Speed::Fast), standard, "{id} at {context}");
        }
    }

    #[test]
    fn a_model_is_found_however_its_cli_writes_the_id() {
        let list = listed();
        for (written, listed_as) in [
            ("claude-haiku-5-5[1m]", "claude-haiku-5-5"),
            ("claude-haiku-5-5-20261104", "claude-haiku-5-5"),
            ("claude-haiku-5-5-20261104[1m]", "claude-haiku-5-5"),
            ("claude-haiku-4-5-20251001", "claude-haiku-4-5-20251001"),
            ("gemini-4-neon", "gemini/gemini-4-neon"),
            ("gemini/gemini-4-neon", "gemini/gemini-4-neon"),
        ] {
            assert!(list.price(written).is_some(), "{written}");
            assert_eq!(list.price(written), list.0.get(listed_as), "{written}");
        }
    }

    #[test]
    fn what_the_list_does_not_name_has_no_price() {
        let list = listed();
        for id in [
            "",
            "auto",
            "opus",
            "haiku",
            "gpt",
            "claude",
            "claude-haiku",
            "claude-haiku-5-5-turbo",
            "claude-haiku-5-5-2026",
            "claude-haiku-4-5",
            "CLAUDE-HAIKU-5-5",
            "gemini/claude-haiku-5-5",
        ] {
            assert_eq!(list.price(id), None, "{id}");
        }
    }

    /// Codex runs models the list has under `responses`. An embedding, a reseller, the example
    /// the list opens with and a model the list says costs nothing are no price.
    #[test]
    fn the_list_keeps_the_models_a_session_can_run() {
        let list = listed();
        let codex = rate(["1.75", "0.175", "1.75", "1.75", "14"]);
        let price = list.price("gpt-5.3-codex").unwrap();
        assert_eq!(price.rate(1, Speed::Standard), codex);
        for id in [
            "text-embedding-3-small",
            "vertex_ai/claude-opus-5-6",
            "sample_spec",
            "gemini/gemma-4-31b-it",
        ] {
            assert!(LISTED.contains(&format!("\"{id}\"")), "{id} is listed");
            assert_eq!(list.price(id), None, "{id}");
        }
    }

    #[test]
    fn a_document_that_is_not_the_whole_list_is_refused() {
        for json in ["", "[]", "<html>", &LISTED[..LISTED.len() / 2]] {
            let refused = PriceList::read(json.as_bytes()).unwrap_err();
            assert!(matches!(refused, UnreadableList::NotAList(_)), "{refused}");
        }
        for (listed_as, vendor) in [
            ("\"anthropic\"", "Anthropic"),
            ("\"openai\"", "OpenAI"),
            ("\"gemini\"", "Gemini"),
        ] {
            let json = LISTED.replace(listed_as, "\"another\"");
            let refused = PriceList::read_public(json.as_bytes()).unwrap_err();
            assert_eq!(refused, UnreadableList::Without(vendor));
        }
    }

    #[test]
    fn a_list_of_ones_own_can_have_the_models_of_one_vendor() {
        let mut json = LISTED.to_owned();
        for listed_as in ["\"openai\"", "\"gemini\""] {
            json = json.replace(listed_as, "\"another\"");
        }
        let own = PriceList::read(json.as_bytes()).unwrap();
        assert_eq!(
            own.price("claude-haiku-5-5"),
            listed().price("claude-haiku-5-5")
        );
        assert_eq!(own.price("gpt-6.2-sol"), None);

        let nothing = json.replace("\"anthropic\"", "\"another\"");
        let refused = PriceList::read(nothing.as_bytes()).unwrap_err();
        assert_eq!(refused, UnreadableList::Empty);
    }

    /// An entry of another shape is left out, and takes no other with it.
    #[test]
    fn an_entry_nobody_expects_leaves_the_rest() {
        let json = LISTED.replacen(
            '{',
            r#"{ "a note": "text", "nothing": null,
                "priced in words": {
                    "litellm_provider": "openai", "mode": "chat",
                    "input_cost_per_token": "cheap", "output_cost_per_token": -1
                },"#,
            1,
        );
        assert_eq!(PriceList::read(json.as_bytes()).unwrap(), listed());
    }

    #[test]
    fn an_entry_with_a_price_that_is_no_amount_has_none() {
        let entry = |price: &str| {
            let json = LISTED.replacen(
                "\"claude-opus-5-6\": {",
                &format!("\"claude-opus-5-6\": {{ {price},"),
                1,
            );
            let list = PriceList::read_public(json.as_bytes()).unwrap();
            list.price("claude-opus-5-6").cloned()
        };
        let known = listed().price("claude-opus-5-6").cloned();
        for of_no_request in [
            r#""cache_read_input_token_cost_above_9k_tokens": null"#,
            r#""input_cost_per_token_flex": -1"#,
        ] {
            assert_eq!(entry(of_no_request), known, "{of_no_request}");
        }
        for no_amount in [
            r#""cache_read_input_token_cost_above_9k_tokens": -1e-07"#,
            r#""cache_creation_input_token_cost_above_1hr_above_9k_tokens": "3""#,
            r#""output_cost_per_token_priority": 1.01"#,
        ] {
            assert_eq!(entry(no_amount), None, "{no_amount}");
        }
    }

    #[test]
    fn the_copy_reads_back_and_has_each_model_on_its_line() {
        let copy = PriceListCopy {
            checked_at: Timestamp::example(),
            prices: listed(),
        };
        let written = copy.write().unwrap();
        let read: PriceListCopy = serde_json::from_str(&written).unwrap();
        assert_eq!(read, copy);

        let lines = written.lines().filter(|line| line.contains("standard"));
        let ids: Vec<&str> = lines.map(|line| line.split('"').nth(1).unwrap()).collect();
        assert_eq!(ids.len(), copy.prices.len());
        assert!(ids.is_sorted(), "{ids:?}");
    }

    fn yours(rates: &[(&str, &str)]) -> BTreeMap<String, Rate> {
        let rates = rates.iter().map(|(key, input)| {
            let rate = rate([input, "0", "0", "0", "0"]);
            ((*key).to_owned(), rate)
        });
        rates.collect()
    }

    #[test]
    fn a_rate_of_yours_holds_for_an_id_then_the_longest_prefix_then_a_family() {
        let rates = [
            ("claude-opus-5-6", "1"),
            ("claude-opus-5", "2"),
            ("claude-", "3"),
            ("opus", "4"),
            ("haiku", "5"),
            ("", "9"),
        ];
        let of = |rates: &[(&str, &str)], model: &str| {
            own_rate(&yours(rates), model).map(|rate| rate.input.write())
        };
        for (model, input) in [
            ("claude-opus-5-6", Some("$1")),
            ("claude-opus-5-6-20260115", Some("$1")),
            ("claude-opus-5-5", Some("$2")),
            ("claude-haiku-5-5", Some("$3")),
            ("gpt-6.2-sol", None),
        ] {
            assert_eq!(of(&rates, model).as_deref(), input, "{model}");
        }
        let families = rates.get(3..).unwrap();
        assert_eq!(of(families, "claude-opus-5-6").as_deref(), Some("$4"));
        assert_eq!(of(families, "claude-haiku-5-5").as_deref(), Some("$5"));
        assert_eq!(of(families, "claude-sonnet-5-6"), None);
    }

    #[test]
    fn yours_comes_first_then_what_was_reported_then_what_is_published() {
        let list = listed();
        let mine = yours(&[("haiku", "7"), ("internal-coder-2", "1")]);
        let none = BTreeMap::new();
        let amount = Usd::CENT;
        let haiku = Some("claude-haiku-5-5");
        let published = at("claude-haiku-5-5", 1, Speed::Standard);
        let long = at("claude-haiku-5-5", 100_001, Speed::Standard);
        let of = |yours, model, reported, context| {
            cost(yours, &list, model, reported, context, Speed::Standard)
        };

        let own = rate(["7", "0", "0", "0", "0"]);
        assert_eq!(of(&mine, haiku, Some(amount), 1), Cost::Yours { rate: own });
        assert_eq!(
            of(&none, haiku, Some(amount), 1),
            Cost::Reported {
                amount,
                rate: Some(published)
            }
        );
        assert_eq!(
            of(&none, haiku, None, 100_001),
            Cost::Published { rate: long }
        );
        for model in [None, Some("internal-coder-2"), Some("haiku"), Some("auto")] {
            assert_eq!(of(&none, model, None, 1), Cost::Unpriced, "{model:?}");
            let reported = Cost::Reported { amount, rate: None };
            assert_eq!(of(&none, model, Some(amount), 1), reported, "{model:?}");
        }
        let own = rate(["1", "0", "0", "0", "0"]);
        let internal = of(&mine, Some("internal-coder-2"), None, 1);
        assert_eq!(internal, Cost::Yours { rate: own });
    }

    /// One real turn of Claude Code, which said this same amount.
    #[test]
    fn a_turn_costs_what_its_cli_says() {
        let tokens = TokenTotals {
            uncached_input: 4,
            cache_write: 3_608,
            cache_write_1h: 3_608,
            cache_read: 8_032,
            output: 169,
        };
        let rate = at("claude-haiku-5-5", tokens.input(), Speed::Standard);
        assert_eq!(rate.cost(&tokens), Usd::from_dollars(0.000_886_82).unwrap());
    }
}
