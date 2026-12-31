//! CLI and TUI choices for one field. Named entries use the draft catalog, even
//! when it is empty. The lists of the providers supply suggestions, never a closed list.
//! The terminal gives an agent profile its own table instead, so its keys are here for the CLI.

use std::collections::BTreeMap;

use serde_json::Value;
use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::id::{ByteSize, DurationSpec, ProviderId};
use yunta_domain::model::{ExactModel, Model, ModelRule, ProviderModels};
use yunta_domain::settings::{ConfigAgentProfileChoice, ConfigField, ConfigForm, ConfigQuantity};
use yunta_domain::spend::{parse_tokens, write_tokens, Usd};
use yunta_protocol::views::{AgentProfileModelView, ProviderModelsView};
use yunta_render::views::agent_profile_model_words;

#[derive(Default)]
pub struct Choices {
    pub values: Vec<String>,
    pub details: BTreeMap<String, String>,
    pub hint: String,
    pub closed: bool,
}

impl Choices {
    fn add(&mut self, value: &str, detail: String) {
        if !self.values.iter().any(|v| v == value) {
            self.values.push(value.to_owned());
            if !detail.is_empty() {
                self.details.insert(value.to_owned(), detail);
            }
        }
    }

    pub fn blocked<'a>(field: &'a ConfigField, value: &str) -> Option<&'a str> {
        field.rules.as_ref()?.blocked.get(value).map(String::as_str)
    }
}

/// An agent profile that follows the family of `newest`, the model that rule runs, at `effort`.
fn follows_latest(
    list: &ProviderModelsView,
    newest: &Model,
    effort: Option<String>,
) -> AgentProfileModelView {
    let rule = ModelRule::Latest {
        family: newest.family.clone(),
    };
    AgentProfileModelView {
        icon: None,
        label: rule.label(&list.provider_name),
        rule,
        today: Some(ExactModel {
            provider: list.provider.clone(),
            cli: list.cli,
            id: newest.id.clone(),
            name: newest.name.clone(),
            effort,
        }),
        newer: None,
        from_starter: false,
    }
}

/// `words` of something a list can hold, which the organization may refuse.
fn as_allowed(allowed: bool, words: String) -> String {
    if allowed {
        words
    } else {
        format!("{words} (not allowed)")
    }
}

/// Whether the organization refuses what the bare name of a provider runs: its default, or any
/// model it has while nobody says which one that is.
fn refuses_the_default(list: &ProviderModelsView) -> bool {
    match &list.default_model {
        Some(id) => list.refused.contains(id),
        None => {
            let mut models = list.models.iter();
            !list.models.is_empty() && models.all(|model| list.refused.contains(&model.id))
        }
    }
}

/// What an agent profile can write to run a model of `list`, each with its words: a family for its newest
/// version, then every ID. A family says its level when it runs at its `own_level`, and not in
/// the list of an agent profile, whose level it takes.
fn offered(list: &ProviderModelsView, own_level: bool) -> impl Iterator<Item = (&str, String)> {
    let as_allowed =
        |model: &Model, words: String| as_allowed(!list.refused.contains(&model.id), words);
    // An agent Yunta knows nothing about names no families.
    let newest = (list.models.iter())
        .filter(|model| list.cli.is_some() && model.latest && model.version.is_some());
    let families = newest.map(move |model| {
        let level = model.default_effort.clone().filter(|_| own_level);
        let follows = agent_profile_model_words(&follows_latest(list, model, level));
        (model.family.id.as_str(), as_allowed(model, follows))
    });
    let every = list.models.iter();
    families
        .chain(every.map(move |model| (model.id.as_str(), as_allowed(model, model.name.clone()))))
}

pub fn local_value<'a>(form: &'a ConfigForm, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(&form.values, |v, k| v.get(k))
}

/// What the agent profile writes about its model, in the words every screen uses: `Latest Opus`.
fn agent_profile_rule(agent_profile: &ConfigAgentProfileChoice, form: &ConfigForm) -> String {
    let catalog = form.catalog.as_ref();
    let provider = catalog.and_then(|catalog| catalog.provider(&agent_profile.provider));
    let cli = provider.and_then(|provider| KnownCli::lookup(provider.cli.as_deref()?));
    let unlisted = ProviderModels {
        cli,
        ..ProviderModels::default()
    };
    let provider = match agent_profile.provider.parse::<ProviderId>() {
        Ok(id) => provider_name(&id, cli),
        Err(_) => agent_profile.provider.clone(),
    };
    ModelRule::read(agent_profile.model.as_deref(), &unlisted).label(&provider)
}

pub fn field_choices(
    form: &ConfigForm,
    path: &[String],
    models: &[ProviderModelsView],
) -> Option<Choices> {
    let mut choices = Choices::default();
    let catalog = form.catalog.as_ref();
    match path {
        [group, _] if group == yunta_render::role_assignments::KEY => {
            choices.values = yunta_render::role_assignments::profiles(form);
            if let Some(catalog) = catalog {
                choices.closed = true;
                for profile in &catalog.agent_profiles {
                    choices
                        .details
                        .insert(profile.name.clone(), agent_profile_rule(profile, form));
                }
            }
            choices.hint = if choices.closed && choices.values.is_empty() {
                "Add an agent profile before assigning a role."
            } else {
                "Choose the agent profile that fills this workflow role."
            }
            .into();
        }
        [group, name, key] if group == "agent_profiles" => {
            let agent_profile =
                catalog.and_then(|c| c.agent_profiles.iter().find(|r| r.name == *name));
            let id = agent_profile
                .map(|r| r.provider.as_str())
                .or_else(|| form.values.get(group)?.get(name)?.get("provider")?.as_str());
            let provider = catalog
                .zip(id)
                .and_then(|(catalog, id)| catalog.provider(id));
            match key.as_str() {
                "provider" | "fallback" => {
                    let fallback = key == "fallback";
                    if let Some(catalog) = catalog {
                        if fallback {
                            for agent_profile in &catalog.agent_profiles {
                                if agent_profile.name != *name {
                                    choices.add(
                                        &agent_profile.name,
                                        agent_profile_rule(agent_profile, form),
                                    );
                                }
                            }
                        }
                        for p in &catalog.providers {
                            if !fallback || p.id != *name {
                                let cli = p.cli.as_deref().unwrap_or("Custom ACP");
                                let words = format!("Provider · {cli}");
                                let mut lists = models.iter().filter(|_| fallback);
                                let list = lists.find(|list| list.answers_to(&p.id));
                                let refused = list.is_some_and(refuses_the_default);
                                choices.add(&p.id, as_allowed(!refused, words));
                            }
                        }
                    } else {
                        // Only local entries are known until a matching preview arrives.
                        for group in ["agent_profiles", "providers"] {
                            if group == "agent_profiles" && !fallback {
                                continue;
                            }
                            if let Some(entries) = form.values.get(group).and_then(Value::as_object)
                            {
                                for k in entries.keys() {
                                    if !fallback || k != name {
                                        choices.add(k, "Local".into());
                                    }
                                }
                            }
                        }
                    }
                    for list in models.iter().filter(|_| fallback) {
                        for (id, words) in offered(list, false) {
                            choices.add(&format!("{}/{id}", list.provider), words);
                        }
                    }
                    choices.hint = if fallback {
                        "Try in order. Use agent profile names, provider IDs or models, as codex/gpt-6.3-astra:high. A model without a level takes the one of this agent profile."
                    } else {
                        "Choose a provider or enter its ID."
                    }
                    .into();
                }
                "model" => {
                    let mut lists = models.iter();
                    if let Some(list) = lists.find(|list| id.is_some_and(|id| list.answers_to(id)))
                    {
                        for (id, words) in offered(list, true) {
                            choices.add(id, words);
                        }
                    }
                    choices.hint = if choices.values.is_empty() {
                        "No list of its models. Enter an ID, or unset it for the provider's default."
                    } else {
                        "A family moves to its new versions by itself, an ID stays. Unset it for the provider's default."
                    }
                    .into();
                }
                "effort" => {
                    if let Some(p) = provider.filter(|p| p.cli.is_some()) {
                        choices.values.clone_from(&p.efforts);
                        choices.closed = true;
                        let cli = p.cli.as_deref().unwrap_or_default();
                        let name = KnownCli::from_id(cli).map_or(cli, |cli| cli.profile().name);
                        choices.hint = if p.id == cli {
                            format!(
                                "Reasoning levels for {name}. Unset to use the provider default."
                            )
                        } else {
                            format!("{} uses {name}. Unset to use the provider default.", p.id)
                        };
                    } else {
                        choices.hint = if provider.is_some() {
                            "Custom ACP effort. Omit for the default."
                        } else {
                            "Effort choices unavailable. Check the provider."
                        }
                        .into();
                    }
                }
                _ => return None,
            }
        }
        [group, _, key] if group == "providers" && key == "cli" => {
            choices.values = KnownCli::ALL
                .iter()
                .map(|cli| cli.profile().id.into())
                .collect();
            choices.closed = true;
            choices.hint = "Choose the CLI that runs this profile.".into();
        }
        [group, _, key] if group == "providers" && key == "loads" => {
            choices.values = vec!["run".into(), "person".into()];
            choices.closed = true;
            choices.hint = "Run isolates CLI settings. Person uses your settings.".into();
        }
        [group, _, gateway, key]
            if group == "providers" && gateway == "gateway" && key == "access" =>
        {
            choices.values = vec!["public".into(), "private".into()];
            choices.closed = true;
            choices.hint = "Choose public Internet or a private network endpoint.".into();
        }
        [group, _, key] if group == "commands" && key == "report" => {
            choices.values = vec!["none".into(), "junit_xml".into()];
            choices.closed = true;
            choices.hint = "Choose the report the command produces.".into();
        }
        [group, _, key]
            if group == "commands" && matches!(key.as_str(), "repeatable" | "flake_sensitive") =>
        {
            choices.values = vec!["false".into(), "true".into()];
            choices.closed = true;
        }
        [group, _, key] if group == "commands" && key == "environment" => {
            if let Some(catalog) = catalog {
                choices.values.clone_from(&catalog.environments);
            }
            choices.hint = "Choose an environment or type its name.".into();
        }
        [group, _, key] | [group, _, key, _]
            if key == "secrets" && (group == "commands" || group == "providers") =>
        {
            if let Some(catalog) = catalog {
                choices.values.clone_from(&catalog.secrets);
            }
            choices.hint = "Enter a secret name only, never the value.".into();
        }
        [key] if key == "guards" => {
            if let Some(catalog) = catalog {
                choices.values.clone_from(&catalog.commands);
            }
            choices.hint = "Choose a command or type its name.".into();
        }
        _ => {
            let field = form.fields.iter().find(|f| f.path == path)?;
            choices.values = if field.kind == "toggle" {
                vec!["false".into(), "true".into()]
            } else {
                field.options.clone()
            };
            choices.closed = !choices.values.is_empty();
            choices.hint.clone_from(&field.description);
        }
    }
    Some(choices)
}

pub fn readable(field: &ConfigField, value: &str) -> String {
    if let Some(quantity) = field.rules.as_ref().and_then(|r| r.quantity) {
        match quantity {
            ConfigQuantity::Duration => {
                if let Ok(seconds) = DurationSpec::parse(value) {
                    let seconds = seconds.as_secs();
                    for (factor, unit) in [(86400, "d"), (3600, "h"), (60, "m")] {
                        if seconds != 0 && seconds.is_multiple_of(factor) {
                            return format!("{}{} ({seconds}s)", seconds / factor, unit);
                        }
                    }
                }
            }
            ConfigQuantity::Bytes => {
                if let Ok(size) = ByteSize::parse(value) {
                    let bytes = size.as_bytes();
                    for (factor, unit) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
                        if bytes != 0 && bytes.is_multiple_of(factor) {
                            return format!("{} {unit} ({bytes} bytes)", bytes / factor);
                        }
                    }
                    return format!("{bytes} bytes");
                }
            }
            ConfigQuantity::Money => {
                if let Ok(cost) = Usd::parse(value) {
                    return cost.write();
                }
            }
            ConfigQuantity::Tokens => {
                if let Ok(tokens) = parse_tokens(value) {
                    return write_tokens(tokens);
                }
            }
        }
    }
    if field.path == ["adoption", "level"] {
        return match value {
            "0" => "0 · Test paths only",
            "1" => "1 · Guarded edits with human review",
            "2" => "2 · Require failing and passing tests",
            "3" => "3 · Allow selective auto-merge",
            other => other,
        }
        .into();
    }
    match (field.kind.as_str(), value) {
        ("toggle", "true") => "On",
        ("toggle", "false") => "Off",
        ("list", "" | "[]") => "None",
        ("select", "when_needed") => "When needed",
        ("select", "always") => "Always",
        ("select", "pr_api_strict") => "Yunta merges through the PR API",
        ("select", "external") => "External service merges",
        ("select", "manual_pr_merge") => "A person merges the PR",
        ("select", "sync_before_approval") => "Sync the base before approval",
        ("select", "require_reapproval") => "Ask again when the base changes",
        _ => value,
    }
    .into()
}

/// The name of `field` where nothing around it says what it is part of: `Each run · Cost`.
pub fn full_label(field: &ConfigField) -> String {
    match &field.row {
        Some(row) => format!("{row} · {}", field.label),
        None => field.label.clone(),
    }
}

pub fn rule_hints(field: &ConfigField) -> Vec<String> {
    let mut hints = Vec::new();
    let Some(rules) = &field.rules else {
        return hints;
    };
    // An amount says it is more than nothing by itself.
    let is_amount = matches!(
        rules.quantity,
        Some(ConfigQuantity::Money | ConfigQuantity::Tokens)
    );
    if let Some(min) = rules.min.filter(|_| !is_amount) {
        hints.push(format!("Minimum {min}"));
    }
    if let Some(max) = rules.max {
        hints.push(format!("Maximum {max}"));
    }
    if let Some(zero) = &rules.zero {
        hints.push(format!("0 · {zero}"));
    }
    if let Some(inherited) = &rules.inherited {
        let origin = rules
            .origin
            .as_ref()
            .map(|s| format!(" from {s}"))
            .unwrap_or_default();
        if field.effective.as_ref() != Some(inherited) {
            hints.push(format!("Default{origin} · {}", readable(field, inherited)));
        } else if !origin.is_empty() {
            hints.push(format!("Default{origin}"));
        }
    } else if let Some(origin) = &rules.origin {
        hints.push(format!("Source · {origin}"));
    }
    if let Some(impact) = &rules.impact {
        hints.insert(0, impact.clone());
    }
    hints
}

/// Keep credentials out of summaries, including when a CLI query asks for
/// an entire parent mapping. Only explicit source editing sees the raw text.
pub fn display_value(path: &[String], value: &Value) -> Value {
    let hidden = match path {
        [root, ..] if root == "secrets" => true,
        [root, k, ..]
            if (root == "forge" && k == "token")
                || (root == "network" && k == "upstream_proxy") =>
        {
            true
        }
        [root, _, key, rest @ ..] if root == "providers" => {
            key == "env"
                || (key == "gateway"
                    && rest.first().is_none_or(|k| k != "access")
                    && !value.is_object())
        }
        _ => false,
    };
    if hidden {
        return Value::String("<redacted>".into());
    }
    if let Some(values) = value.as_object() {
        let mut nested = path.to_vec();
        let mut safe = serde_json::Map::new();
        for (key, v) in values {
            nested.push(key.clone());
            safe.insert(key.clone(), display_value(&nested, v));
            nested.pop();
        }
        return Value::Object(safe);
    }
    value.clone()
}
