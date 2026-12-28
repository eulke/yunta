//! How a file says how much may be used.
//!
//! A limit is two keys, one for its cost and one for its tokens ([`LimitKeys`]), and a file writes
//! either, both or none of them. Leaving both out is the only way to say no limit, so an amount
//! of zero is refused: it can be meant as "nothing" as much as "no limit".
//!
//! The configuration, a workflow and the policy of an organization give the two keys names of
//! their own, and all of them read the amount here. `$25`, `0.50`, `40M` and `600,000` therefore
//! mean the same in each, and so does a bare number, which YAML and JSON hand over as a number
//! and not as text. An amount that cannot be read is refused with its key and one that can.
//!
//! A key with another name in files written before is in `RENAMED`, so whoever has one reads
//! what to write in its place. To rename a key, add it there with entries that parse: the test of
//! the table writes each of them. A policy is signed, so nobody can write it again: its old keys
//! are read as what they said.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serializer};
use serde_json::Value;

use crate::id::IdError;
use crate::spend::{parse_tokens, Measure, SpendLimit, Usd};
use crate::yaml::{SourceSpan, YamlError, YamlNode, YamlValue};

/// The entries of one mapping of a YAML file.
type Entries = IndexMap<String, (SourceSpan, YamlNode)>;

/// The two keys a file writes one [`SpendLimit`] with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitKeys {
    pub cost: &'static str,
    pub tokens: &'static str,
}

impl LimitKeys {
    /// In `limits`: what one run may use.
    pub const RUN: Self = Self::named("cost_per_run", "tokens_per_run");
    /// In `limits`: what one session may use.
    pub const SESSION: Self = Self::named("cost_per_session", "tokens_per_session");
    /// In `limits`: what the tasks leave for the steps after them.
    pub const DOWNSTREAM: Self = Self::named("downstream_cost", "downstream_tokens");
    /// In `side_chat`: what one person may use over a day.
    pub const SIDE_CHAT_DAY: Self = Self::named("cost_per_day", "tokens_per_day");
    /// In a workflow: what one run of it may use, and on a step, what each of its sessions may.
    pub const WORKFLOW: Self = Self::named("max_cost", "max_tokens");
    /// In a policy: what one run may use, at most.
    pub const POLICY_RUN: Self = Self::named("max_cost_per_run", "max_tokens_per_run");
    /// In a policy: what a project may use in a day.
    pub const POLICY_DAY: Self = Self::named("max_cost_per_day", "max_tokens_per_day");
    /// In a policy: what a project may use in a month.
    pub const POLICY_MONTH: Self = Self::named("max_cost_per_month", "max_tokens_per_month");

    const fn named(cost: &'static str, tokens: &'static str) -> Self {
        Self { cost, tokens }
    }

    #[must_use]
    pub const fn of(self, measure: Measure) -> &'static str {
        match measure {
            Measure::Cost => self.cost,
            Measure::Tokens => self.tokens,
        }
    }

    /// Reads the limit that `entries` write. `within` is what leads to them in the file, such as
    /// `limits.`, for the words of a refusal.
    pub(crate) fn read(self, entries: &Entries, within: &str) -> Result<SpendLimit, YamlError> {
        let read = |measure: Measure| {
            let key = self.of(measure);
            let Some((_, node)) = entries.get(key) else {
                return Ok(None);
            };
            limit_amount(measure, &format!("{within}{key}"), text_of(node).as_deref())
                .map(Some)
                .map_err(|refused| refuse_amount(node, refused, measure, key))
        };
        Ok(SpendLimit {
            cost: read(Measure::Cost)?.map(Usd::from_micros),
            tokens: read(Measure::Tokens)?,
        })
    }

    /// Reads the limit of a policy from the entries of its JSON object. A key with no value sets
    /// nothing, as every other key of a policy.
    ///
    /// `in_cents` is the key that a policy signed before has for its cost, in cents. A signature
    /// covers the text it was given, so nobody can write that policy again with the key of today,
    /// and one that cannot be read keeps the daemon that holds it from starting.
    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        self,
        in_cents: Option<&str>,
        policy: D,
    ) -> Result<SpendLimit, D::Error> {
        use serde::de::Error;
        let mut entries = BTreeMap::<String, Value>::deserialize(policy)?;
        entries.retain(|_, value| !value.is_null());
        let signed_before = match in_cents.and_then(|key| Some((key, entries.get(key)?))) {
            Some((key, cents)) => limit_of_cents(key, cents).map_err(D::Error::custom)?,
            None => SpendLimit::NONE,
        };
        let read = |measure: Measure| {
            let key = self.of(measure);
            let text = match entries.get(key) {
                None => return Ok(None),
                Some(Value::String(text)) => Some(text.clone()),
                // A decimal of JSON writes itself with an exponent when it is small.
                Some(Value::Number(number)) => Some(match number.as_f64() {
                    Some(decimal) if number.is_f64() => decimal.to_string(),
                    Some(_) | None => number.to_string(),
                }),
                Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) => None,
            };
            limit_amount(measure, key, text.as_deref())
                .map(Some)
                .map_err(D::Error::custom)
        };
        let written = SpendLimit {
            cost: read(Measure::Cost)?.map(Usd::from_micros),
            tokens: read(Measure::Tokens)?,
        };
        Ok(written.tighter(signed_before))
    }

    /// Writes what `limit` sets as entries of a policy.
    pub(crate) fn serialize<S: Serializer>(
        self,
        limit: &SpendLimit,
        policy: S,
    ) -> Result<S::Ok, S::Error> {
        let mut entries = policy.serialize_map(None)?;
        if let Some(cost) = &limit.cost {
            entries.serialize_entry(self.cost, cost)?;
        }
        if let Some(tokens) = &limit.tokens {
            entries.serialize_entry(self.tokens, tokens)?;
        }
        entries.end()
    }
}

/// The millionths of a dollar in a cent.
const MICROS_IN_A_CENT: u64 = 10_000;

/// The limit that a policy signed before wrote as `cents` under `key`. No cents let nothing be
/// used, and the smallest limit there is does the same.
fn limit_of_cents(key: &str, cents: &Value) -> Result<SpendLimit, String> {
    let Some(cents) = cents.as_u64() else {
        return Err(format!(
            "`{key}` cannot be `{cents}`: it is a number of cents"
        ));
    };
    let cost = Usd::from_micros(cents.saturating_mul(MICROS_IN_A_CENT).max(1));
    Ok(SpendLimit {
        cost: Some(cost),
        ..SpendLimit::NONE
    })
}

/// Reads the price `node` writes under `key`, in dollars. Unlike a limit it can be zero: a model
/// that runs on the person's own machine costs nothing.
pub(crate) fn read_price(node: &YamlNode, key: &str) -> Result<Usd, YamlError> {
    let last = key.rsplit('.').next().unwrap_or(key);
    amount(Measure::Cost, key, text_of(node).as_deref())
        .map(Usd::from_micros)
        .map_err(|refused| refuse_amount(node, refused, Measure::Cost, last))
}

fn limit_amount(measure: Measure, key: &str, written: Option<&str>) -> Result<u64, String> {
    match amount(measure, key, written)? {
        0 => Err(format!(
            "`{key}` must be above zero; leave it out for no limit, or write {}",
            such_as(measure)
        )),
        amount => Ok(amount),
    }
}

/// Reads what a person wrote under `key`, in the unit of `measure`. Nothing `written` is a value
/// that is no text and no number.
fn amount(measure: Measure, key: &str, written: Option<&str>) -> Result<u64, String> {
    let such_as = such_as(measure);
    let Some(written) = written else {
        return Err(format!("`{key}` needs an amount: write {such_as}"));
    };
    let read = match measure {
        Measure::Cost => Usd::parse(written).map(Usd::micros),
        Measure::Tokens => parse_tokens(written),
    };
    read.map_err(|refused| match refused {
        IdError::Invalid { value, .. } => {
            format!("`{key}` cannot be `{value}`: write {such_as}")
        }
        IdError::TooLarge { value, .. } => {
            format!("`{key}` cannot be as large as `{value}`: write {such_as}")
        }
    })
}

const fn such_as(measure: Measure) -> &'static str {
    match measure {
        Measure::Cost => "dollars, such as $25 or 0.50",
        Measure::Tokens => "tokens, such as 40M or 600,000",
    }
}

fn refuse_amount(node: &YamlNode, refused: String, measure: Measure, key: &str) -> YamlError {
    let example = match measure {
        Measure::Cost => "$25",
        Measure::Tokens => "40M",
    };
    let fix = format!("write `{key}: {example}`, or remove `{key}`");
    YamlError::at("invalid-amount", node.span, refused, Some(fix))
}

/// What a person wrote for an amount. `None` for a value that cannot be one.
fn text_of(node: &YamlNode) -> Option<String> {
    match &node.value {
        YamlValue::String(text) => Some(text.clone()),
        YamlValue::Int(number) => Some(number.to_string()),
        YamlValue::Null | YamlValue::Bool(_) | YamlValue::Sequence(_) | YamlValue::Mapping(_) => {
            None
        }
    }
}

/// The part of a file a key belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The top level of a configuration.
    Config,
    /// `limits` of a configuration.
    Limits,
    /// `side_chat` of a configuration.
    SideChat,
    /// A step of a workflow that runs sessions.
    Step,
}

/// A key that files written before have, and what says the same.
struct RenamedKey {
    place: Place,
    old: &'static str,
    /// Entries to write in its place, any or all of them.
    write: &'static [&'static str],
}

const RENAMED: &[RenamedKey] = &[
    RenamedKey {
        place: Place::Config,
        old: "pricing",
        write: &["prices: { models: { my-model: { input: $1, output: $4 } } }"],
    },
    RenamedKey {
        place: Place::Limits,
        old: "weighted_tokens_per_run",
        write: &["cost_per_run: $25", "tokens_per_run: 40M"],
    },
    RenamedKey {
        place: Place::Limits,
        old: "weighted_tokens_per_session",
        write: &["cost_per_session: $5", "tokens_per_session: 8M"],
    },
    RenamedKey {
        place: Place::Limits,
        old: "strict_token_budget",
        write: &["strict_budget: true"],
    },
    RenamedKey {
        place: Place::SideChat,
        old: "weighted_tokens_per_day",
        write: &["cost_per_day: $1", "tokens_per_day: 2M"],
    },
    RenamedKey {
        place: Place::Step,
        old: "max_weighted_tokens",
        write: &["max_cost: $0.50", "max_tokens: 2M"],
    },
];

impl RenamedKey {
    fn words(&self) -> String {
        format!("`{}` is not read: {}", self.old, self.instead())
    }

    fn instead(&self) -> String {
        let entries: Vec<String> = self.write.iter().map(|each| format!("`{each}`")).collect();
        let both = if entries.len() > 1 { ", or both" } else { "" };
        format!("write {}{both} in its place", entries.join(", "))
    }
}

/// Refuses a key of `entries` that has another name, with what to write in its place.
pub(crate) fn refuse_renamed(place: Place, entries: &Entries) -> Result<(), YamlError> {
    let mut here = RENAMED.iter().filter(|renamed| renamed.place == place);
    let Some(renamed) = here.find(|renamed| entries.contains_key(renamed.old)) else {
        return Ok(());
    };
    let span = entries
        .get(renamed.old)
        .map_or_else(SourceSpan::default, |(span, _)| *span);
    Err(YamlError::at(
        "renamed-key",
        span,
        renamed.words(),
        Some(renamed.instead()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse_config, ConfigScope};
    use crate::id::NodeId;
    use crate::policy::OrgPolicy;
    use crate::workflow::{parse_workflow, NodeKind};

    /// Every place that takes a limit, with what it reads of one written as `cost` and `tokens`
    /// or why it refuses it.
    fn read_everywhere(
        cost: &str,
        tokens: &str,
    ) -> Vec<(&'static str, Result<SpendLimit, String>)> {
        let config = |section: &str, keys: LimitKeys| {
            let entries = format!("{}: {cost}\n  {}: {tokens}", keys.cost, keys.tokens);
            parse_config(&format!("{section}:\n  {entries}\n"), ConfigScope::Person)
                .map(|layer| layer.config)
                .map_err(|refused| refused.message)
        };
        let limits = |keys| config("limits", keys).map(|config| config.run.limits);
        let workflow = |root: &str, step: &str| {
            parse_workflow(&format!(
                "version: 1\n{root}nodes:\n  sort:\n    kind: agent\n{step}\
                 \x20 build:\n    kind: tasks\n    plan: inputs.plan\n{step}"
            ))
            .map_err(|refused| refused.message)
        };
        let at = |indent: &str| format!("{indent}max_cost: {cost}\n{indent}max_tokens: {tokens}\n");
        let of_step = |id: &str| {
            workflow("", &at("    ")).map(|workflow| {
                match &workflow.nodes[&NodeId::parse(id).unwrap()].kind {
                    NodeKind::Agent(agent) => agent.limit,
                    NodeKind::Tasks(tasks) => tasks.limit,
                    other => panic!("{other:?}"),
                }
            })
        };
        let policy = |keys: LimitKeys| {
            let text = |written: &str| match serde_json::from_str::<Value>(written) {
                Ok(_) => written.to_string(),
                Err(_) => serde_json::to_string(written).unwrap(),
            };
            let (cost, tokens) = (text(cost), text(tokens));
            serde_json::from_str::<OrgPolicy>(&format!(
                r#"{{"{}": {cost}, "{}": {tokens}}}"#,
                keys.cost, keys.tokens
            ))
            .map_err(|refused| refused.to_string())
        };
        vec![
            (
                "limits.cost_per_run",
                limits(LimitKeys::RUN).map(|limits| limits.run),
            ),
            (
                "limits.cost_per_session",
                limits(LimitKeys::SESSION).map(|limits| limits.session),
            ),
            (
                "limits.downstream_cost",
                limits(LimitKeys::DOWNSTREAM).map(|limits| limits.downstream),
            ),
            (
                "side_chat.cost_per_day",
                config("side_chat", LimitKeys::SIDE_CHAT_DAY)
                    .map(|config| config.host.side_chat.per_day),
            ),
            ("max_cost", workflow(&at(""), "").map(|read| read.limit)),
            ("max_cost", of_step("sort")),
            ("max_cost", of_step("build")),
            (
                "max_cost_per_run",
                policy(LimitKeys::POLICY_RUN).map(|policy| policy.per_run),
            ),
            (
                "max_cost_per_day",
                policy(LimitKeys::POLICY_DAY).map(|policy| policy.per_day),
            ),
            (
                "max_cost_per_month",
                policy(LimitKeys::POLICY_MONTH).map(|policy| policy.per_month),
            ),
        ]
    }

    #[test]
    fn an_amount_is_written_the_same_way_in_every_file() {
        for (cost, tokens, micros, count) in [
            ("$25", "40M", 25_000_000, 40_000_000),
            ("25", "600000", 25_000_000, 600_000),
            ("0.50", "600,000", 500_000, 600_000),
            ("$0.50", "600K", 500_000, 600_000),
            ("\"$1,500\"", "1.5B", 1_500_000_000, 1_500_000_000),
            ("\"25\"", "\"8m\"", 25_000_000, 8_000_000),
            ("0.000001", "1", 1, 1),
        ] {
            for (key, read) in read_everywhere(cost, tokens) {
                let expected = SpendLimit {
                    cost: Some(Usd::from_micros(micros)),
                    tokens: Some(count),
                };
                assert_eq!(read, Ok(expected), "{key}: {cost}, {tokens}");
            }
        }
    }

    #[test]
    fn a_limit_can_be_in_one_measure() {
        let of = |entry: &str| {
            let file = format!("limits: {{ {entry} }}");
            let config = parse_config(&file, ConfigScope::Project).unwrap().config;
            config.run.limits.run
        };
        assert_eq!(of(""), SpendLimit::NONE);
        assert_eq!(
            of("cost_per_run: $25"),
            SpendLimit {
                cost: Some(Usd::from_micros(25_000_000)),
                tokens: None
            }
        );
        assert_eq!(
            of("tokens_per_run: 40M"),
            SpendLimit {
                cost: None,
                tokens: Some(40_000_000)
            }
        );
    }

    #[test]
    fn a_refused_amount_names_its_key_and_shows_one_that_is_read() {
        let zero = "must be above zero; leave it out for no limit";
        for (cost, why) in [
            ("0", zero),
            ("$0.00", zero),
            ("cheap", "cannot be `cheap`"),
            ("-5", "cannot be `-5`"),
            ("0.1234567", "cannot be `0.1234567`"),
            ("\"25,00\"", "cannot be `25,00`"),
            ("99999999999999999999", "cannot be as large as"),
            ("[25]", "needs an amount"),
        ] {
            for (key, read) in read_everywhere(cost, "40M") {
                let refused = read.unwrap_err();
                assert!(refused.contains(&format!("`{key}` ")), "{refused}");
                assert!(refused.contains(why), "{key}: {refused}");
                assert!(refused.contains("such as $25 or 0.50"), "{refused}");
            }
        }
        for (tokens, why) in [
            ("0", zero),
            ("0K", zero),
            ("many", "cannot be `many`"),
            ("1.2345K", "cannot be `1.2345K`"),
            ("0.5", "cannot be `0.5`"),
            ("\"600,00\"", "cannot be `600,00`"),
        ] {
            for (key, read) in read_everywhere("$25", tokens) {
                let refused = read.unwrap_err();
                let key = key.replace("cost", "tokens");
                assert!(refused.contains(&format!("`{key}` ")), "{refused}");
                assert!(refused.contains(why), "{key}: {refused}");
                assert!(refused.contains("such as 40M or 600,000"), "{refused}");
            }
        }
        // A key with nothing after it is a slip in YAML, and what an absent limit is in JSON.
        let empty = parse_config("limits:\n  cost_per_run:\n", ConfigScope::Person).unwrap_err();
        assert!(empty.message.contains("needs an amount"), "{empty}");
        assert_eq!(empty.line, 2);
        assert_eq!(
            empty.fix.as_deref(),
            Some("write `cost_per_run: $25`, or remove `cost_per_run`")
        );
        let policy: OrgPolicy = serde_json::from_str(r#"{"max_cost_per_run": null}"#).unwrap();
        assert_eq!(policy, OrgPolicy::default());
    }

    #[test]
    fn a_renamed_key_says_what_to_write_in_its_place() {
        let read = |place: Place, entry: &str| {
            let config = |file: String| {
                let read = parse_config(&file, ConfigScope::Person);
                read.map(|_| ()).map_err(|refused| {
                    assert_eq!(refused.rule, "renamed-key");
                    assert!(refused.fix.is_some());
                    refused.message
                })
            };
            match place {
                Place::Config => config(format!("{entry}\n")),
                Place::Limits => config(format!("limits:\n  {entry}\n")),
                Place::SideChat => config(format!("side_chat:\n  {entry}\n")),
                Place::Step => ["agent", "tasks\n    plan: inputs.plan"]
                    .into_iter()
                    .try_for_each(|kind| {
                        parse_workflow(&format!(
                            "version: 1\nnodes:\n  sort:\n    kind: {kind}\n    {entry}\n"
                        ))
                        .map(|_| ())
                        .map_err(|refused| refused.message)
                    }),
            }
        };
        // The names are the ones files have, so the table cannot hold a misspelled one.
        let old = [
            (Place::Config, "pricing"),
            (Place::Limits, "weighted_tokens_per_run"),
            (Place::Limits, "weighted_tokens_per_session"),
            (Place::Limits, "strict_token_budget"),
            (Place::SideChat, "weighted_tokens_per_day"),
            (Place::Step, "max_weighted_tokens"),
        ];
        assert_eq!(old.len(), RENAMED.len());
        for (place, key) in old {
            let refused = read(place, &format!("{key}: 80000")).unwrap_err();
            let says = format!("`{key}` is not read: write `");
            assert!(refused.starts_with(&says), "{refused}");
        }
        for renamed in RENAMED {
            let refused = read(renamed.place, &format!("{}: 80000", renamed.old)).unwrap_err();
            for write in renamed.write {
                assert!(refused.contains(&format!("`{write}`")), "{refused}");
                assert_eq!(read(renamed.place, write), Ok(()), "{write}");
            }
        }
        assert_eq!(
            read(Place::Step, "max_weighted_tokens: 80000").unwrap_err(),
            "`max_weighted_tokens` is not read: write `max_cost: $0.50`, `max_tokens: 2M`, or both \
             in its place"
        );
    }

    /// Nobody can write a signed policy again with other keys.
    #[test]
    fn a_ceiling_in_cents_that_was_signed_is_the_same_limit_in_dollars() {
        let read = |policy: &str| serde_json::from_str::<OrgPolicy>(policy);
        let dollars = |micros| SpendLimit::only(Measure::Cost, micros);
        for (policy, day, month) in [
            (
                r#"{"daily_spend_ceiling_cents": 5000, "monthly_spend_ceiling_cents": 90050}"#,
                dollars(50_000_000),
                dollars(900_500_000),
            ),
            (
                r#"{"daily_spend_ceiling_cents": 1, "monthly_spend_ceiling_cents": null}"#,
                dollars(10_000),
                SpendLimit::NONE,
            ),
            // No cents let nothing be used, so it is no way to say that there is no limit.
            (
                r#"{"daily_spend_ceiling_cents": 0}"#,
                dollars(1),
                SpendLimit::NONE,
            ),
            (
                r#"{"daily_spend_ceiling_cents": 5000, "max_cost_per_day": "$20"}"#,
                dollars(20_000_000),
                SpendLimit::NONE,
            ),
        ] {
            let policy = read(policy).unwrap();
            assert_eq!((policy.per_day, policy.per_month), (day, month));
            assert_eq!(policy.per_run, SpendLimit::NONE);
            let written = serde_json::to_string(&policy).unwrap();
            assert!(!written.contains("_cents"), "{written}");
            assert_eq!(read(&written).unwrap(), policy);
        }
        let refused = read(r#"{"daily_spend_ceiling_cents": "$50"}"#).unwrap_err();
        assert!(
            (refused.to_string()).contains("`daily_spend_ceiling_cents` cannot be"),
            "{refused}"
        );
    }
}
