//! Claude Code's list: two control requests, `initialize` for the models and `get_settings` for the
//! one a session runs.
//!
//! It names a model by its ID or by an alias of its family, and says which ID an alias leads to
//! today. The rejected alternative, reading the session's first message, costs a turn.

use serde::Deserialize;
use serde_json::{json, Value};
use yunta_domain::config::KnownCli;
use yunta_domain::model::ListedModel;

use super::{filled, join_default, Offer};
use crate::question::claude::{ask as request, Reply};
use crate::question::{readable, NoAnswer, Question, Silence};

/// The entry that stands for whatever a session runs, which is no model of its own.
const DEFAULT: &str = "default";

pub(super) async fn ask(question: &Question<'_>) -> Result<Offer, NoAnswer> {
    let read = |[models, settings]: [Option<Reply>; 2]| offer(models, settings);
    let requests = ["initialize", "get_settings"].map(|subtype| json!({ "subtype": subtype }));
    request(question, requests, read).await
}

/// What is read of the first reply. The rest of it names the account.
#[derive(Deserialize)]
struct Listed {
    models: Vec<Value>,
}

/// What is read of the second one.
#[derive(Deserialize)]
struct Settings {
    applied: Applied,
}

/// What a session runs. Empty when the CLI refuses to say it.
#[derive(Default, Deserialize)]
struct Applied {
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    value: String,
    resolved_model: Option<String>,
    display_name: Option<String>,
    description: Option<String>,
    supported_effort_levels: Option<Vec<String>>,
}

impl Entry {
    /// The ID it leads to. `None` for an alias an older CLI does not resolve.
    fn id(&self) -> Option<&str> {
        let own = self.is_id().then_some(self.value.as_str());
        self.resolved_model.as_deref().or(own)
    }

    /// Whether it is called by an ID, not by the name of a family.
    fn is_id(&self) -> bool {
        let prefix = KnownCli::Claude.profile().model_prefix;
        self.value.starts_with(prefix)
    }
}

fn offer(models: Option<Reply>, settings: Option<Reply>) -> Result<Offer, Silence> {
    let listed = models.ok_or(Silence::Ended)?.map_err(Silence::Said)?;
    let listed = Listed::deserialize(listed).map_err(|_| Silence::unreadable())?;
    let entries: Vec<Entry> = readable(listed.models);
    // A CLI that does not say what it applies runs what its list recommends.
    let settings = settings
        .and_then(Result::ok)
        .and_then(|read| Settings::deserialize(read).ok())
        .map(|read| read.applied)
        .unwrap_or_default();
    let named = |value: &str| entries.iter().find(|entry| entry.value == value);
    let leads_to = |value: &str| named(value).and_then(Entry::id).map(str::to_owned);
    let default = filled(settings.model)
        .map(|model| leads_to(&model).unwrap_or(model))
        .or_else(|| leads_to(DEFAULT));

    let mut models: Vec<ListedModel> = Vec::new();
    for entry in entries.iter().filter(|entry| entry.value != DEFAULT) {
        let Some(id) = entry.id() else {
            continue;
        };
        let newest = !entry.is_id();
        if let Some(known) = models.iter_mut().find(|model| model.id == id) {
            known.newest |= newest;
            continue;
        }
        models.push(ListedModel {
            id: id.to_owned(),
            name: filled(entry.display_name.clone()),
            about: filled(entry.description.clone()),
            efforts: Some(entry.supported_effort_levels.clone().unwrap_or_default()),
            default_effort: None,
            newest,
        });
    }
    if let Some(default) = &default {
        join_default(&mut models, default);
        if let Some(model) = models.iter_mut().find(|model| model.id == *default) {
            let levels = model.efforts.as_ref();
            let taken = |level: &String| levels.is_none_or(|levels| levels.contains(level));
            model.default_effort = settings.effort.filter(taken);
        }
    }
    Ok(Offer { models, default })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::question::UNREADABLE;

    fn offered(models: Option<Reply>, settings: Option<Reply>) -> Result<Offer, Option<String>> {
        offer(models, settings).map_err(|silence| match silence {
            Silence::Ended => None,
            Silence::Said(why) => Some(why),
        })
    }

    fn entry(value: &str, resolved: &str, name: &str, efforts: &[&str]) -> Value {
        json!({
            "value": value,
            "resolvedModel": resolved,
            "displayName": name,
            "description": format!("{name} in its own words"),
            "supportsEffort": !efforts.is_empty(),
            "supportedEffortLevels": efforts,
        })
    }

    fn listing() -> Value {
        json!({
            "models": [
                entry("default", "claude-opus-9-6", "Default (recommended)", &["low", "high"]),
                entry("opus", "claude-opus-9-6", "Opus 9.6", &["low", "high"]),
                entry("claude-opus-9-6", "claude-opus-9-6", "Opus 9.6", &["low", "high"]),
                entry("claude-opus-9-5", "claude-opus-9-5", "Opus 9.5", &["low", "high", "max"]),
                { "value": "claude-haiku-9-1-20300101", "displayName": "Haiku 9.1", "overflow": true },
                { "value": "sonnet", "displayName": "Sonnet" },
                { "displayName": "an entry with no value" },
            ],
            "account": { "email": "ada@example.com", "organization": "Example" },
        })
    }

    fn applied(model: &str, effort: &str) -> Value {
        json!({ "applied": { "model": model, "effort": effort }, "effective": { "env": {} } })
    }

    /// An alias marks the newest of its family and is no model of its own, nor is the entry for
    /// the default. One the CLI does not resolve, or an entry of another shape, leaves the rest.
    #[test]
    fn an_alias_marks_the_model_it_leads_to() {
        let settings = applied("claude-opus-9-6", "high");
        let offer = offered(Some(Ok(listing())), Some(Ok(settings))).unwrap();
        let read: Vec<_> = offer
            .models
            .iter()
            .map(|model| {
                let levels = model.efforts.as_ref().map(Vec::len);
                (model.id.as_str(), model.newest, levels)
            })
            .collect();
        assert_eq!(
            read,
            [
                ("claude-opus-9-6", true, Some(2)),
                ("claude-opus-9-5", false, Some(3)),
                ("claude-haiku-9-1-20300101", false, Some(0)),
            ]
        );
        assert_eq!(offer.models[0].name.as_deref(), Some("Opus 9.6"));
        assert_eq!(offer.default.as_deref(), Some("claude-opus-9-6"));
        assert_eq!(offer.models[0].default_effort.as_deref(), Some("high"));
        assert_eq!(offer.models[1].default_effort, None);
        assert!(!format!("{offer:?}").contains("ada@"));
    }

    /// What a session runs comes from its settings, not from what the list recommends, and joins
    /// the list with the levels of the model it is a variant of.
    #[test]
    fn a_default_the_list_lacks_joins_it() {
        let settings = applied("claude-opus-9-5[1m]", "max");
        let offer = offered(Some(Ok(listing())), Some(Ok(settings))).unwrap();
        assert_eq!(offer.default.as_deref(), Some("claude-opus-9-5[1m]"));
        let joined = offer.models.last().unwrap();
        assert_eq!(joined.id, "claude-opus-9-5[1m]");
        assert_eq!(joined.efforts.as_deref().unwrap(), ["low", "high", "max"]);
        assert_eq!(joined.default_effort.as_deref(), Some("max"));
    }

    /// A CLI that does not say what it applies runs what its list recommends, at a level nobody
    /// says.
    #[test]
    fn a_cli_that_refuses_its_settings_runs_what_it_recommends() {
        for settings in [
            Some(Err("Unsupported control request subtype".to_owned())),
            None,
        ] {
            let offer = offered(Some(Ok(listing())), settings).unwrap();
            assert_eq!(offer.default.as_deref(), Some("claude-opus-9-6"));
            assert_eq!(offer.models[0].default_effort, None);
        }
    }

    /// A model that takes no level has none by default either, whatever the settings say.
    #[test]
    fn a_level_the_model_lacks_is_not_its_default() {
        let settings = applied("claude-haiku-9-1-20300101", "high");
        let offer = offered(Some(Ok(listing())), Some(Ok(settings))).unwrap();
        assert_eq!(offer.models[2].default_effort, None);
    }

    /// No answer, a refusal and an answer of another shape are three things, and none of them is
    /// a list.
    #[test]
    fn an_answer_with_no_list_says_why() {
        assert_eq!(offered(None, None), Err(None));
        let refused = "Not logged in".to_owned();
        assert_eq!(
            offered(Some(Err(refused.clone())), None),
            Err(Some(refused))
        );
        let unreadable = offered(Some(Ok(json!({ "models": "ada@example.com" }))), None);
        assert_eq!(unreadable, Err(Some(UNREADABLE.to_owned())));
    }
}
