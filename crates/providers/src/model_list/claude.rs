//! Claude Code's list: two control requests on the line a session starts with, `initialize` for
//! the models and `get_settings` for the one a session runs, and no turn after them.
//!
//! It names a model by its ID or by an alias of its family, and says which ID an alias leads to
//! today. The rejected alternative, reading the session's first message, costs a turn.

use std::path::Path;

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use yunta_domain::config::KnownCli;
use yunta_domain::model::ListedModel;

use super::{
    failure, filled, join_default, readable, NoList, Offer, Question, Silence, UNREADABLE,
};
use crate::claude::pin_claude_tmpdir;
use crate::transport::bounded_line_reader;

/// The request that asks for the models, by its ID.
const MODELS: &str = "0";

/// The request that asks what a session runs, by its ID.
const SETTINGS: &str = "1";

/// The entry that stands for whatever a session runs, which is no model of its own.
const DEFAULT: &str = "default";

pub(super) async fn ask(question: &Question<'_>) -> Result<Offer, NoList> {
    // A model list needs no server, so none of the person's own MCP servers start.
    let flags = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--strict-mcp-config",
    ];
    let args = question.launch.args(flags.map(str::to_owned));
    let mut confinement = question.launch.confinement.clone();
    if let Some(scratch) = confinement.env.get("TMPDIR").cloned() {
        pin_claude_tmpdir(Path::new(&scratch), &mut confinement.env)
            .await
            .map_err(|err| failure(&format!("its scratch directory: {err}"), question.redactor))?;
    }
    let answers = question.converse(&confinement, &args, |stdin, stdout| async move {
        for (id, subtype) in [(MODELS, "initialize"), (SETTINGS, "get_settings")] {
            let request = json!({
                "type": "control_request",
                "request_id": id,
                "request": { "subtype": subtype },
            });
            // A CLI that ended first is read to the end of its output below.
            if stdin.write_json(&request).await.is_err() {
                break;
            }
        }
        stdin.close().await;
        let mut answers = Answers::default();
        let mut lines = bounded_line_reader(stdout);
        while !answers.complete() {
            let Some(Ok(line)) = lines.next().await else {
                break;
            };
            answers.take(&line);
        }
        answers.offer()
    });
    answers.await
}

/// The two answers, whichever comes first.
#[derive(Default)]
struct Answers {
    models: Option<Result<Vec<Entry>, String>>,
    settings: Option<Applied>,
}

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    kind: String,
    response: Option<Reply>,
}

#[derive(Deserialize)]
struct Reply {
    request_id: Option<String>,
    error: Option<String>,
    /// The answer itself. What is read of it is in [`Listed`] and [`Settings`]; the rest names
    /// the account and goes with this value.
    response: Option<Value>,
}

#[derive(Deserialize)]
struct Listed {
    models: Vec<Value>,
}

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

impl Answers {
    fn complete(&self) -> bool {
        self.models.is_some() && self.settings.is_some()
    }

    /// Takes one line of the CLI's output. One that answers neither request changes nothing.
    fn take(&mut self, line: &str) {
        let Ok(frame) = serde_json::from_str::<Frame>(line) else {
            return;
        };
        let Some(reply) = frame.response.filter(|_| frame.kind == "control_response") else {
            return;
        };
        let answer = reply.response.unwrap_or_default();
        match reply.request_id.as_deref() {
            Some(MODELS) => {
                self.models = Some(match (reply.error, Listed::deserialize(answer)) {
                    (Some(why), _) => Err(why),
                    (None, Ok(listed)) => Ok(readable(listed.models)),
                    (None, Err(_)) => Err(UNREADABLE.to_owned()),
                });
            }
            Some(SETTINGS) => {
                let settings = Settings::deserialize(answer);
                self.settings = Some(settings.map(|read| read.applied).unwrap_or_default());
            }
            _ => {}
        }
    }

    fn offer(self) -> Result<Offer, Silence> {
        let entries = self.models.ok_or(Silence::Ended)?.map_err(Silence::Said)?;
        let settings = self.settings.unwrap_or_default();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(lines: &[Value]) -> Result<Offer, Option<String>> {
        let mut answers = Answers::default();
        for line in lines {
            answers.take(&line.to_string());
        }
        answers.offer().map_err(|silence| match silence {
            Silence::Ended => None,
            Silence::Said(why) => Some(why),
        })
    }

    fn reply(id: &str, answer: Value) -> Value {
        json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": id, "response": answer },
        })
    }

    fn refusal(id: &str, why: &str) -> Value {
        json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": id, "error": why },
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
        let offer = answered(&[
            json!({ "type": "system", "subtype": "init", "model": "claude-opus-9-6" }),
            reply("1", applied("claude-opus-9-6", "high")),
            reply("0", listing()),
        ])
        .unwrap();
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
        let offer = answered(&[
            reply("0", listing()),
            reply("1", applied("claude-opus-9-5[1m]", "max")),
        ])
        .unwrap();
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
        for silence in [
            vec![refusal("1", "Unsupported control request subtype")],
            Vec::new(),
        ] {
            let mut lines = vec![reply("0", listing())];
            lines.extend(silence);
            let offer = answered(&lines).unwrap();
            assert_eq!(offer.default.as_deref(), Some("claude-opus-9-6"));
            assert_eq!(offer.models[0].default_effort, None);
        }
    }

    /// A model that takes no level has none by default either, whatever the settings say.
    #[test]
    fn a_level_the_model_lacks_is_not_its_default() {
        let offer = answered(&[
            reply("0", listing()),
            reply("1", applied("claude-haiku-9-1-20300101", "high")),
        ])
        .unwrap();
        assert_eq!(offer.models[2].default_effort, None);
    }

    /// No answer, a refusal and an answer of another shape are three things, and none of them is
    /// a list.
    #[test]
    fn an_answer_with_no_list_says_why() {
        assert_eq!(answered(&[]), Err(None));
        assert_eq!(
            answered(&[refusal("0", "Not logged in")]),
            Err(Some("Not logged in".to_owned()))
        );
        let unreadable = answered(&[reply("0", json!({ "models": "ada@example.com" }))]);
        assert_eq!(unreadable, Err(Some(UNREADABLE.to_owned())));
    }
}
