//! Codex's list: `model/list` on the app server a session talks to, then `config/read` for the
//! model and the level the person configured, which a session runs before the ones the list
//! recommends. An older CLI refuses `config/read`, and then the list's own default counts.

use std::future;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use yunta_domain::model::ListedModel;

use super::{filled, join_default, readable, NoList, Offer, Question, Silence, UNREADABLE};
use crate::port::ProviderError;
use crate::transport::{bounded_line_reader, parse_jsonrpc_line, IncomingJsonRpc, JsonRpcClient};

pub(super) async fn ask(question: &Question<'_>) -> Result<Offer, NoList> {
    let args = question
        .launch
        .args(["app-server".to_owned(), "--stdio".to_owned()]);
    let confinement = &question.launch.confinement;
    // The question's own bound ends the talk before any call reaches this one.
    let unreached = question.bound.saturating_mul(2);
    let answers = question.converse(confinement, &args, |stdin, stdout| async move {
        let rpc = JsonRpcClient::new(stdin, "codex");
        let ended = AtomicBool::new(false);
        let call = |method: &'static str, params: Value| {
            let (rpc, ended) = (&rpc, &ended);
            async move {
                let answer = rpc.call(method, params, unreached).await;
                answer.map_err(|err| match err {
                    ProviderError::Protocol(why) if !ended.load(Ordering::Acquire) => {
                        Silence::Said(why)
                    }
                    _ => Silence::Ended,
                })
            }
        };
        let talk = async {
            let client = json!({ "name": "yunta", "version": env!("CARGO_PKG_VERSION") });
            call("initialize", json!({ "clientInfo": client })).await?;
            let told = rpc.notify("initialized", json!({})).await;
            told.map_err(|_| Silence::Ended)?;
            let mut entries = Vec::new();
            let mut cursor = None;
            loop {
                let params = cursor.map_or_else(|| json!({}), |at| json!({ "cursor": at }));
                let page = call("model/list", params).await?;
                let page =
                    Page::deserialize(page).map_err(|_| Silence::Said(UNREADABLE.to_owned()))?;
                let more = !page.data.is_empty();
                entries.extend(readable(page.data));
                cursor = filled(page.next_cursor).filter(|_| more);
                if cursor.is_none() {
                    break;
                }
            }
            let settings = call("config/read", json!({ "includeLayers": false })).await;
            let settings = settings
                .ok()
                .and_then(|read| Settings::deserialize(read).ok());
            Ok(offer(entries, settings.unwrap_or_default().config))
        };
        let read = async {
            let mut lines = bounded_line_reader(stdout);
            while let Some(Ok(line)) = lines.next().await {
                if let Some(IncomingJsonRpc::Response { id, outcome }) = parse_jsonrpc_line(&line) {
                    rpc.resolve_response(&id, outcome);
                }
            }
            ended.store(true, Ordering::Release);
            rpc.fail_all_pending("its output closed");
            future::pending::<()>().await;
        };
        tokio::select! {
            told = talk => told,
            () = read => Err(Silence::Ended),
        }
    });
    answers.await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<Value>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    display_name: Option<String>,
    description: Option<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    is_default: bool,
    default_reasoning_effort: Option<String>,
    #[serde(default)]
    supported_reasoning_efforts: Vec<Level>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Level {
    reasoning_effort: String,
}

#[derive(Default, Deserialize)]
struct Settings {
    config: Configured,
}

/// What the person's configuration asks for. The rest of it is not read.
#[derive(Default, Deserialize)]
struct Configured {
    model: Option<String>,
    model_reasoning_effort: Option<String>,
}

/// What a session can run: a configured model and level win over the ones the CLI recommends,
/// each where the CLI takes it.
fn offer(entries: Vec<Entry>, configured: Configured) -> Offer {
    let recommended = entries.iter().find(|entry| entry.is_default);
    let default = filled(configured.model).or_else(|| Some(recommended?.id.clone()));
    let level = filled(configured.model_reasoning_effort);
    // The CLI hides a model it does not offer to everyone, and still runs it for who asks.
    let shown = |entry: &Entry| !entry.hidden || default.as_ref() == Some(&entry.id);
    let models = entries.into_iter().filter(shown).map(|entry| {
        let levels = entry.supported_reasoning_efforts.into_iter();
        let efforts: Vec<String> = levels.map(|level| level.reasoning_effort).collect();
        let asked = level.clone().filter(|level| efforts.contains(level));
        ListedModel {
            id: entry.id,
            name: filled(entry.display_name),
            about: filled(entry.description),
            default_effort: asked.or_else(|| filled(entry.default_reasoning_effort)),
            efforts: Some(efforts),
            newest: false,
        }
    });
    let mut models = models.collect();
    if let Some(default) = &default {
        join_default(&mut models, default);
    }
    Offer { models, default }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, own: &str, levels: &[&str]) -> Value {
        let levels = levels.iter().map(|level| {
            json!({ "reasoningEffort": level, "description": format!("{level} in its own words") })
        });
        json!({
            "id": id,
            "model": id,
            "displayName": id.to_uppercase(),
            "description": "What it is for.",
            "hidden": id.ends_with("secret"),
            "isDefault": id == "gpt-9-astra",
            "defaultReasoningEffort": own,
            "supportedReasoningEfforts": levels.collect::<Vec<_>>(),
            "upgrade": null,
        })
    }

    fn offered(model: Option<&str>, level: Option<&str>) -> Offer {
        let entries = readable(vec![
            entry("gpt-9-astra", "medium", &["low", "medium", "high", "ultra"]),
            entry("gpt-9-luna", "low", &["low", "medium"]),
            entry("gpt-9-secret", "low", &["low", "high"]),
            json!({ "displayName": "an entry with no ID" }),
        ]);
        let config = json!({
            "config": { "model": model, "model_reasoning_effort": level, "model_provider": null },
            "origins": {},
        });
        offer(entries, Settings::deserialize(config).unwrap().config)
    }

    fn levels(offer: &Offer) -> Vec<(&str, Option<&str>)> {
        let models = offer.models.iter();
        models
            .map(|model| (model.id.as_str(), model.default_effort.as_deref()))
            .collect()
    }

    /// A model the CLI hides is not offered, and an entry of another shape leaves the rest.
    /// Without a configured model the default is the one the list recommends.
    #[test]
    fn the_list_says_the_default_when_nothing_is_configured() {
        let offer = offered(None, None);
        assert_eq!(offer.default.as_deref(), Some("gpt-9-astra"));
        assert_eq!(
            levels(&offer),
            [("gpt-9-astra", Some("medium")), ("gpt-9-luna", Some("low")),]
        );
        assert_eq!(
            offer.models[0].efforts.as_deref().unwrap(),
            ["low", "medium", "high", "ultra"]
        );
        assert_eq!(offer.models[0].name.as_deref(), Some("GPT-9-ASTRA"));
    }

    /// The person's configuration is what a session runs. Its level is the default of every model
    /// that has it, and the others keep their own.
    #[test]
    fn the_configured_model_and_level_win_over_the_recommended_ones() {
        let offer = offered(Some("gpt-9-luna"), Some("high"));
        assert_eq!(offer.default.as_deref(), Some("gpt-9-luna"));
        assert_eq!(
            levels(&offer),
            [("gpt-9-astra", Some("high")), ("gpt-9-luna", Some("low"))]
        );
    }

    /// A configured model is offered whether the CLI hides it or does not list it at all, and
    /// then nobody says its levels.
    #[test]
    fn a_configured_model_is_always_offered() {
        let hidden = offered(Some("gpt-9-secret"), None);
        let secret = hidden.models.last().unwrap();
        assert_eq!(secret.id, "gpt-9-secret");
        assert_eq!(secret.efforts.as_deref().unwrap(), ["low", "high"]);
        let unlisted = offered(Some("corp-model"), Some("high"));
        assert_eq!(unlisted.default.as_deref(), Some("corp-model"));
        assert_eq!(unlisted.models.last().unwrap().id, "corp-model");
        assert_eq!(unlisted.models.last().unwrap().efforts, None);
    }
}
