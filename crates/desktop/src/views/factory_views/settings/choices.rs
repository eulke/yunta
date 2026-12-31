//! Choices come from the preview of this draft. A missing catalog permits
//! manual references and local suggestions. A resolved empty catalog stays empty.

use std::collections::BTreeSet;

use super::*;
use yunta_domain::id::{ByteSize, CommandName, DurationSpec, SecretName};
use yunta_domain::settings::ConfigQuantity;
use yunta_domain::spend::{parse_tokens, Usd};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reference {
    Guard,
    Secret,
}

impl Reference {
    pub(super) fn choices(self, form: &ConfigForm) -> BTreeSet<String> {
        match (self, &form.catalog) {
            (Self::Guard, Some(catalog)) => catalog.commands.iter().cloned().collect(),
            (Self::Guard, None) => {
                let commands = form.values.get("commands").and_then(Value::as_object);
                commands
                    .into_iter()
                    .flat_map(|all| all.keys().cloned())
                    .collect()
            }
            (Self::Secret, Some(catalog)) => catalog.secrets.iter().cloned().collect(),
            (Self::Secret, None) => BTreeSet::new(),
        }
    }

    pub(super) fn validate(self, name: &str, preceding: &[String]) -> Result<(), &'static str> {
        if preceding.iter().any(|item| item == name) {
            return Err("This name is already in the list.");
        }
        match self {
            Self::Guard => CommandName::parse(name)
                .map(|_| ())
                .map_err(|_| "Enter a command name such as check-tests."),
            Self::Secret => SecretName::parse(name)
                .map(|_| ())
                .map_err(|_| "Use a secret name such as CI_TOKEN. Never enter the value."),
        }
    }
}

pub(super) fn quantity(field: &ConfigField) -> Option<ConfigQuantity> {
    field.rules.as_ref()?.quantity
}

pub(super) fn magnitude(unit: ConfigQuantity, raw: &str) -> Result<u64, String> {
    match unit {
        ConfigQuantity::Duration => DurationSpec::parse(raw)
            .map(DurationSpec::as_secs)
            .map_err(|_| "Choose a unit or enter a duration such as 1h 30m.".into()),
        ConfigQuantity::Bytes => ByteSize::parse(raw)
            .map(ByteSize::as_bytes)
            .map_err(|_| "Enter a byte count or a size such as 16MiB.".into()),
        ConfigQuantity::Money => Usd::parse(raw)
            .map(Usd::micros)
            .map_err(|_| "Enter dollars such as $25 or 0.50.".into()),
        ConfigQuantity::Tokens => {
            parse_tokens(raw).map_err(|_| "Enter tokens such as 40M or 600,000.".into())
        }
    }
}

pub(super) fn units(quantity: ConfigQuantity) -> &'static [&'static str] {
    match quantity {
        ConfigQuantity::Duration => &["s", "m", "h", "d"],
        ConfigQuantity::Bytes => &["B", "KiB", "MiB", "GiB"],
        ConfigQuantity::Money | ConfigQuantity::Tokens => &[],
    }
}

pub(super) fn single_amount(raw: &str) -> Option<&str> {
    let text = raw.trim();
    let number = text.trim_end_matches(char::is_alphabetic).trim_end();
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(number)
}

pub(super) fn format_choice(field: &ConfigField, value: &str) -> String {
    if field.section == role_assignments::SECTION {
        return value.to_owned();
    }
    if field.path == ["adoption", "level"] {
        return match value {
            "0" => "0 · Edit tests only",
            "1" => "1 · Review steps and changes",
            "2" => "2 · Require proof for code",
            "3" => "3 · Allow selective auto-merge",
            _ => value,
        }
        .to_string();
    }
    if field.kind == "select" {
        return match value {
            "pr_api_strict" => "Yunta merges verified changes".into(),
            "external" => "Forge queue merges".into(),
            "manual_pr_merge" => "A person merges".into(),
            "sync_before_approval" => "Sync before review".into(),
            "require_reapproval" => "Ask again after sync".into(),
            "when_needed" => "When needed".into(),
            "" => "None".into(),
            _ => {
                let mut text = value.replace('_', " ");
                if let Some(first) = text.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                text
            }
        };
    }
    match value {
        "" => "None".into(),
        "true" if field.kind == "toggle" => "On".into(),
        "false" if field.kind == "toggle" => "Off".into(),
        _ => value.to_string(),
    }
}

/// The preview knows what policy allows. While it is pending, a local choice takes
/// precedence over the setting it replaces. An absent value stays unknown.
pub(super) fn current_choice(field: &ConfigField, local: Option<&Value>) -> Option<String> {
    field
        .effective
        .clone()
        .or_else(|| local.map(|value| field.option_of(value)))
        .or_else(|| field.rules.as_ref()?.inherited.clone())
}

/// Preserve the order of the offered choices, including names from a catalog.
pub(super) fn distinct(options: Vec<String>) -> impl Iterator<Item = String> {
    let mut seen = BTreeSet::new();
    options
        .into_iter()
        .filter(move |value| seen.insert(value.clone()))
}

/// A registered switch resets through its checkbox. A gateway needs its one
/// address source as long as the gateway itself is present.
pub(super) fn has_reset_button(field: &ConfigField) -> bool {
    if field.kind == "toggle" {
        return field.section == "Other";
    }
    !matches!(field.path.as_slice(), [group, _, gateway, source]
        if group == "providers" && gateway == "gateway"
            && matches!(source.as_str(), "url" | "env" | "file" | "exec"))
}

/// A numeric choice obeys the same range as a typed amount, even if the
/// daemon gives no separate explanation for that option.
pub(super) fn restriction<'a>(
    field: &'a ConfigField,
    value: &Value,
    amount: Option<u64>,
) -> Option<&'a str> {
    let rules = field.rules.as_ref()?;
    if let Some(reason) = rules.blocked.get(&field.option_of(value)) {
        return Some(reason);
    }
    let n = amount?;
    (rules.min.is_some_and(|min| n < min) || rules.max.is_some_and(|max| n > max))
        .then_some("Enter an amount within the allowed range.")
}

pub(super) fn matches_effective(field: &ConfigField, value: &Value, resolved: &str) -> bool {
    let raw = as_text(value);
    if let Some(q) = quantity(field) {
        if let (Ok(a), Ok(b)) = (magnitude(q, &raw), magnitude(q, resolved)) {
            return a == b;
        }
    }
    if value.is_array() {
        raw.replace('\n', ", ") == resolved
    } else {
        raw == resolved
    }
}

pub(super) fn guidance(field: &ConfigField) -> Vec<String> {
    let mut lines = Vec::new();
    if !field.description.is_empty() {
        lines.push(field.description.clone());
    }
    if let Some(rules) = &field.rules {
        let mut range = match (rules.min, rules.max) {
            (Some(a), Some(b)) => format!("Allowed range {a} to {b}."),
            (Some(a), None) => format!("Minimum {a}."),
            (None, Some(b)) => format!("Maximum {b}."),
            _ => String::new(),
        };
        if let Some(zero) = &rules.zero {
            if !range.is_empty() {
                range.push(' ');
            }
            range.push_str(zero);
        }
        if !range.is_empty() {
            lines.push(range);
        }
        if let Some(impact) = &rules.impact {
            if !field.description.contains(impact) {
                lines.push(impact.clone());
            }
        }
        for (option, reason) in &rules.blocked {
            lines.push(format!("{} · {reason}", format_choice(field, option)));
        }
    }
    lines
}
