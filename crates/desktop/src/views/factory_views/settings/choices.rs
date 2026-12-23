//! Choices come from the preview of this draft. A missing catalog permits
//! manual references and local suggestions. A resolved empty catalog stays empty.

use super::*;
use yunta_domain::id::{ByteSize, CommandName, DurationSpec, RunnerName, SecretName};
use yunta_domain::settings::{ConfigProviderChoice, ConfigQuantity};

pub(super) fn provider<'a>(form: &'a ConfigForm, id: &str) -> Option<&'a ConfigProviderChoice> {
    form.catalog.as_ref()?.providers.iter().find(|p| p.id == id)
}

pub(super) fn providers(form: &ConfigForm) -> Vec<String> {
    if let Some(catalog) = &form.catalog {
        return catalog.providers.iter().map(|p| p.id.clone()).collect();
    }
    let mut ids: BTreeSet<_> = KnownCli::ALL
        .iter()
        .map(|cli| cli.profile().id.to_owned())
        .collect();
    if let Some(profiles) = form.values.get("providers").and_then(Value::as_object) {
        ids.extend(profiles.keys().cloned());
    }
    ids.into_iter().collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reference {
    Fallback,
    Guard,
    Secret,
}

impl Reference {
    pub(super) fn choices(self, form: &ConfigForm) -> BTreeMap<String, String> {
        let mut choices = BTreeMap::new();
        match self {
            Self::Fallback => {
                for id in providers(form) {
                    choices.insert(id, "Provider · Automatic".into());
                }
                if let Some(catalog) = &form.catalog {
                    for r in &catalog.runners {
                        choices.insert(
                            r.name.clone(),
                            format!(
                                "{} · {}",
                                r.provider,
                                r.model.as_deref().unwrap_or("Automatic")
                            ),
                        );
                    }
                } else if let Some(runners) = form.values.get("runners").and_then(Value::as_object)
                {
                    for (name, r) in runners {
                        choices.insert(
                            name.clone(),
                            format!(
                                "{} · {}",
                                r["provider"].as_str().unwrap_or_default(),
                                r["model"].as_str().unwrap_or("Automatic")
                            ),
                        );
                    }
                }
            }
            Self::Guard => {
                if let Some(catalog) = &form.catalog {
                    for command in &catalog.commands {
                        choices.insert(command.clone(), String::new());
                    }
                } else if let Some(commands) =
                    form.values.get("commands").and_then(Value::as_object)
                {
                    for name in commands.keys() {
                        choices.insert(name.clone(), String::new());
                    }
                }
            }
            Self::Secret => {
                if let Some(catalog) = &form.catalog {
                    for name in &catalog.secrets {
                        choices.insert(name.clone(), String::new());
                    }
                }
            }
        }
        choices
    }

    pub(super) fn validate(
        self,
        name: &str,
        owner: &str,
        preceding: &[String],
    ) -> Result<(), &'static str> {
        if self == Self::Fallback && name == owner {
            return Err("A runner cannot fall back to itself.");
        }
        if preceding.iter().any(|item| item == name) {
            return Err("This name is already in the list.");
        }
        match self {
            Self::Fallback => RunnerName::parse(name)
                .map(|_| ())
                .map_err(|_| "Enter a runner or provider name such as review-agent."),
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
    }
}

pub(super) fn units(quantity: ConfigQuantity) -> &'static [&'static str] {
    match quantity {
        ConfigQuantity::Duration => &["s", "m", "h", "d"],
        ConfigQuantity::Bytes => &["B", "KiB", "MiB", "GiB"],
    }
}

pub(super) fn single_amount(raw: &str) -> Option<&str> {
    let text = raw.trim();
    let number = text.trim_end_matches(char::is_alphabetic).trim_end();
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(number)
}

pub(super) fn format_choice(field: &ConfigField, value: &str) -> String {
    if field.path == ["adoption", "level"] {
        return match value {
            "0" => "0 · Edit tests only",
            "1" => "1 · Review tasks and changes",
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
        lines.extend(rules.impact.iter().cloned());
        for (option, reason) in &rules.blocked {
            lines.push(format!("{} · {reason}", format_choice(field, option)));
        }
    }
    lines
}
