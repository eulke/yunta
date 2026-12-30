//! Guard writes and paid checks separately from decision confirmations. The
//! session keeps a digest of the exact request so it retains no settings source.
//! The daemon checks the reviewed revision at save time, including any change
//! to the projects that inherit an owner's defaults.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use yunta_domain::config::ConfigScope;
use yunta_domain::id::Digest;
use yunta_domain::model::{Fallback, Model, ModelRule, ProviderModels};
use yunta_domain::settings::{form, ConfigAgentProfileChoice, ConfigForm, ConfigProviderChoice};
use yunta_protocol::methods::{
    ConfigEditParams, ConfigSaveParams, Method, ProviderModelsParams, ProviderProbeParams, Refresh,
};
use yunta_protocol::settings::{
    EditSettingsParams, SaveSettingsParams, SettingsParams, SharedSettingsSource,
};
use yunta_protocol::views::{ConfigSourceView, ExpectedRevision, ProviderModelsView};
use yunta_render::method_views::{settings_owner, settings_projects};

use super::{
    map_protocol_error, reject_unknown_keys, JsonRpcErrorCode, McpError, McpTransport,
    JSONRPC_CONFIRMATION_REQUIRED, MAX_PENDING_MCP_CONFIRMS,
};

/// How a list writes a model, with an example.
const FALLBACK_MODEL: &str = "<provider>/<model>[:<effort>], as codex/gpt-6.3-astra:high";

#[derive(Default)]
pub(super) struct ActionConfirmations(Mutex<BTreeMap<String, Digest>>);

impl ActionConfirmations {
    pub(super) async fn prepare<T: McpTransport>(
        &self,
        transport: &T,
        method: Method,
        mut args: Map<String, Value>,
    ) -> Result<Value, McpError> {
        let token = args.remove("confirmation_token");
        let mut request = Value::Object(args);
        let paid = match method {
            Method::ProviderProbe => {
                let probe: ProviderProbeParams =
                    serde_json::from_value(request.clone()).map_err(|_| {
                        McpError::invalid_params("Choose a provider and a boolean turn flag.", None)
                    })?;
                if !probe.turn && token.is_none() {
                    return Ok(request);
                }
                Some(probe)
            }
            Method::ConfigSave | Method::SettingsSave => None,
            _ => return Err(McpError::internal_error("Unknown guarded action.", None)),
        };
        request.sort_all_objects();
        let binding = Digest::of_bytes(json!([method.name(), &request]).to_string().as_bytes());
        let code = JsonRpcErrorCode(JSONRPC_CONFIRMATION_REQUIRED);
        if let Some(token) = token {
            let mut pending = self.0.lock().await;
            if token.as_str().and_then(|s| pending.remove(s)) == Some(binding) {
                return Ok(request);
            }
            return Err(McpError::new(
                code,
                "Confirmation is invalid or used. Request a fresh preview and wait for approval.",
                Some(json!({"code":"invalid_confirmation_token"})),
            ));
        }
        let summary = if let Some(probe) = paid {
            format!("Send one turn to {} in {}. This spends tokens and does not establish the remaining balance. No turn sent.", probe.provider, probe.project.as_deref().unwrap_or("the current project"))
        } else if method == Method::SettingsSave {
            preview_shared(transport, &request).await?
        } else {
            preview_settings(transport, &request).await?
        };
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|_| McpError::internal_error("Cannot prepare a confirmation.", None))?;
        let token = format!("mcp-action-{:032x}", u128::from_be_bytes(bytes));
        let mut pending = self.0.lock().await;
        if pending.len() >= MAX_PENDING_MCP_CONFIRMS {
            pending.pop_first();
        }
        pending.insert(token.clone(), binding);
        Err(McpError::new(code, format!("{summary}\nWait for explicit approval. Repeat the same request with confirmation_token: {token}"), Some(json!({"code":"confirmation_required", "confirmation_token":token, "preview":summary}))))
    }
}

async fn preview_shared<T: McpTransport>(
    transport: &T,
    request: &Value,
) -> Result<String, McpError> {
    let save: SaveSettingsParams = serde_json::from_value(request.clone()).map_err(|_| {
        McpError::invalid_params(
            "Provide an owner, draft and revision from settings_get.",
            None,
        )
    })?;
    let read = SettingsParams {
        owner: save.owner.clone(),
    };
    let current = transport
        .invoke(Method::SettingsGet, json!(read))
        .await
        .map_err(|error| map_protocol_error(Method::SettingsGet, &error))?;
    let layer: SharedSettingsSource = serde_json::from_value(current)
        .map_err(|_| McpError::internal_error("Cannot verify the settings owner.", None))?;
    if layer.owner != save.owner || layer.revision != save.expected {
        return Err(McpError::new(
            JsonRpcErrorCode(super::JSONRPC_UNAVAILABLE_ACTION),
            "The owner, settings or affected projects changed. Reread settings_get before saving.",
            None,
        ));
    }
    let request = EditSettingsParams {
        owner: save.owner,
        source: save.source.clone(),
        edits: Vec::new(),
    };
    let preview = transport
        .invoke(Method::SettingsEdit, json!(request))
        .await
        .map_err(|_| {
            McpError::invalid_params("Review the draft with settings_edit before saving.", None)
        })?;
    let summary = format!(
        "Save {} defaults for all projects, including new ones. {}. Revision {}",
        settings_owner(&layer.owner),
        settings_projects(&layer.projects),
        save.expected
    );
    review_preview(
        transport,
        ConfigScope::Shared,
        &layer.source,
        &save.source,
        preview,
        summary,
    )
    .await
}

async fn preview_settings<T: McpTransport>(
    transport: &T,
    request: &Value,
) -> Result<String, McpError> {
    reject_unknown_keys(
        "config_save",
        request
            .as_object()
            .ok_or_else(|| McpError::invalid_params("Expected a settings object.", None))?,
        &["scope", "project", "source", "expected"],
    )?;
    let save: ConfigSaveParams = serde_json::from_value(request.clone()).map_err(|_| {
        McpError::invalid_params(
            "Provide scope, source and the expected revision from config_get.",
            None,
        )
    })?;
    let scope = match save.scope.as_str() {
        "project" => ConfigScope::Project,
        "person" if save.project.is_none() => ConfigScope::Person,
        _ => {
            return Err(McpError::invalid_params(
                "Choose project scope or person scope without a project.",
                None,
            ))
        }
    };
    let read = json!(yunta_protocol::methods::ConfigGetParams {
        scope: Some(save.scope.clone()),
        project: save.project.clone()
    });
    let current = transport
        .invoke(Method::ConfigGet, read)
        .await
        .map_err(|e| map_protocol_error(Method::ConfigGet, &e))?;
    let layer: ConfigSourceView = serde_json::from_value(current).map_err(|_| {
        McpError::internal_error("Cannot identify the current configuration layer.", None)
    })?;
    let expected = match layer.revision {
        Some(sha256) => ExpectedRevision::Revision { sha256 },
        None => ExpectedRevision::Absent,
    };
    if save.expected != expected || layer.scope != save.scope {
        return Err(McpError::new(
            JsonRpcErrorCode(super::JSONRPC_UNAVAILABLE_ACTION),
            "Configuration changed. Reread config_get and review the new changes before saving.",
            None,
        ));
    }
    let preview = transport
        .invoke(
            Method::ConfigEdit,
            json!(ConfigEditParams {
                scope: save.scope.clone(),
                project: save.project.clone(),
                source: save.source.clone(),
                edits: Vec::new()
            }),
        )
        .await
        .map_err(|_| {
            McpError::invalid_params("Review the draft with config_edit before saving.", None)
        })?;
    let target = if matches!(scope, ConfigScope::Person) {
        "personal settings"
    } else {
        save.project.as_deref().unwrap_or("the current project")
    };
    let summary = format!("Save {} settings for {target}", save.scope);
    review_preview(
        transport,
        scope,
        &layer.source,
        &save.source,
        preview,
        summary,
    )
    .await
}

async fn review_preview<T: McpTransport>(
    transport: &T,
    scope: ConfigScope,
    source: &str,
    expected_draft: &str,
    preview: Value,
    target: String,
) -> Result<String, McpError> {
    let draft = serde_json::from_value::<ConfigForm>(preview)
        .ok()
        .filter(|form| form.source == expected_draft)
        .ok_or_else(|| {
            McpError::internal_error("Cannot verify this exact draft. Nothing saved.", None)
        })?;
    let original = form(source, scope, &[], None).ok();
    let before = original.as_ref().map_or(&Value::Null, |form| &form.values);
    let lists = if touches_agent_profiles(&draft, before) {
        let known = json!(ProviderModelsParams {
            refresh: Refresh::Never
        });
        // Without the lists, an effort is checked against what its CLI takes.
        let lists = transport.invoke(Method::ProviderModels, known).await;
        lists
            .ok()
            .and_then(|lists| serde_json::from_value(lists).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // A model warning can quote a private field value. The owner can inspect
    // the complete rules and choices in the structured settings_edit response.
    let warnings = review_settings(&draft, before, &lists).map_err(|reason| {
        if scope == ConfigScope::Shared {
            McpError::invalid_params(
                "Review field rules and model choices privately with settings_edit.",
                None,
            )
        } else {
            McpError::invalid_params(reason, None)
        }
    })?;
    let summary = match original {
        None => "replace unreadable settings".to_owned(),
        Some(original) => {
            let mut fields = Vec::new();
            changed_keys("", &original.values, &draft.values, &mut fields);
            if fields.is_empty() {
                "no field changes".into()
            } else {
                fields.join(", ")
            }
        }
    };
    let mut message = format!("{target} · {summary}. Nothing saved.");
    if scope == ConfigScope::Shared && !warnings.is_empty() {
        message
            .push_str(" Review field constraints and agent profiles privately before confirming.");
    } else {
        for warning in warnings {
            message.push(' ');
            message.push_str(&warning);
        }
    }
    Ok(message)
}

/// List paths only. A changed value may include a secret.
fn changed_keys(prefix: &str, before: &Value, after: &Value, changes: &mut Vec<String>) {
    if before == after {
        return;
    }
    match (before.as_object(), after.as_object()) {
        (Some(old), Some(new)) => {
            for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
                let path = if prefix.is_empty() {
                    key.to_owned()
                } else {
                    format!("{prefix}.{key}")
                };
                match (old.get(key), new.get(key)) {
                    (Some(a), Some(b)) => changed_keys(&path, a, b, changes),
                    (Some(value), None) | (None, Some(value))
                        if value.as_object().is_some_and(|fields| !fields.is_empty()) =>
                    {
                        changed_keys(&path, &Value::Object(Map::new()), value, changes);
                    }
                    _ => changes.push(path),
                }
            }
        }
        _ => changes.push(prefix.to_owned()),
    }
}

fn nested<'a>(root: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(root, |v, k| v.get(k))
}

/// Whether an edit of `before` changes an agent profile, whose review reads the lists of the providers.
#[must_use]
pub fn touches_agent_profiles(draft: &ConfigForm, before: &Value) -> bool {
    draft.values.get("agent_profiles") != before.get("agent_profiles")
}

/// The model an agent profile stands for today, when `lists` say it: `agent_profile` is what the edited layer
/// writes, and `resolved` what every layer says together.
fn stands_for(
    agent_profile: &Value,
    resolved: Option<&ConfigAgentProfileChoice>,
    lists: &[ProviderModelsView],
) -> Option<Model> {
    let written = |key: &str| agent_profile.get(key).and_then(Value::as_str);
    let provider = written("provider").or(resolved.map(|it| it.provider.as_str()))?;
    let model = written("model").or(resolved.and_then(|it| it.model.as_deref()));
    today(provider, model, lists)
}

/// What `lists` say that `provider`, by the name an agent profile writes, offers.
fn offered_by(provider: &str, lists: &[ProviderModelsView]) -> Option<ProviderModels> {
    let list = lists.iter().find(|list| list.answers_to(provider));
    list.map(ProviderModelsView::offered)
}

/// The model that `text`, as an agent profile of `provider` writes it, is today, when `lists` say it.
fn today(provider: &str, text: Option<&str>, lists: &[ProviderModelsView]) -> Option<Model> {
    let offered = offered_by(provider, lists)?;
    offered.today(&ModelRule::read(text, &offered)).cloned()
}

/// Why `effort` cannot be the one of `whose`, an agent profile or a model in the list of one: the model
/// it stands for today says which levels it takes, and the CLI answers while nothing says the
/// model.
fn wrong_effort(
    whose: &str,
    effort: &str,
    model: Option<&Model>,
    provider: &ConfigProviderChoice,
) -> Option<String> {
    let effort = effort.trim().to_lowercase();
    if let Some((model, takes)) = model.and_then(|model| Some((model, model.takes(&effort)?))) {
        let levels = model.efforts.as_deref().unwrap_or_default();
        return (!takes).then(|| {
            if levels.is_empty() {
                format!(
                    "{} takes no effort level. Remove the effort of {whose}.",
                    model.name
                )
            } else {
                format!(
                    "{} does not have that effort. Choose {} for {whose}, or remove its effort.",
                    model.name,
                    levels.join(", ")
                )
            }
        });
    }
    let known = provider.cli.is_none()
        || provider
            .efforts
            .iter()
            .any(|level| level.eq_ignore_ascii_case(&effort));
    (!known).then(|| format!("Choose a supported effort for {whose} or remove its override."))
}

/// Check a non-interactive write against the daemon's preview and the `lists` of the providers
/// it has. Existing policy conflicts can stay while the user repairs a different setting. Never
/// return local values in a warning or in a request for confirmation.
pub fn review_settings(
    draft: &ConfigForm,
    before: &Value,
    lists: &[ProviderModelsView],
) -> Result<Vec<String>, String> {
    let mut warnings: BTreeSet<String> = BTreeSet::new();
    for field in &draft.fields {
        let Some(rules) = &field.rules else { continue };
        let Some(value) = nested(&draft.values, &field.path) else {
            continue;
        };
        if nested(before, &field.path) == Some(value) {
            continue;
        }
        if field.kind == "number" {
            let amount = value
                .as_u64()
                .ok_or_else(|| format!("{} needs a non-negative integer.", field.label))?;
            if rules.min.is_some_and(|min| amount < min)
                || rules.max.is_some_and(|max| amount > max)
            {
                return Err(format!("{} falls outside the allowed range.", field.label));
            }
        }
        if let Some(reason) = rules.blocked.get(&field.option_of(value)) {
            return Err(format!("{} is blocked. {reason}", field.label));
        }
        if rules.impact.is_some() {
            warnings
                .insert("A constraint changes the effective value. Review the field rules.".into());
        }
    }
    let catalog = draft.catalog.as_ref();
    if let Some(agent_profiles) = draft
        .values
        .get("agent_profiles")
        .and_then(Value::as_object)
    {
        for (name, agent_profile) in agent_profiles {
            let previous = before.get("agent_profiles").and_then(|r| r.get(name));
            let changed = |key: &str| previous.and_then(|r| r.get(key)) != agent_profile.get(key);
            if changed("provider") || changed("model") || changed("effort") {
                let id = agent_profile.get("provider").and_then(Value::as_str);
                let provider = catalog
                    .zip(id)
                    .and_then(|(catalog, id)| catalog.provider(id));
                if catalog.is_some() && provider.is_none() {
                    warnings.insert("The agent profile provider is unresolved.".into());
                }
                let effort = agent_profile.get("effort").and_then(Value::as_str);
                if let (Some(provider), Some(effort)) = (provider, effort) {
                    let mut resolved = catalog.iter().flat_map(|catalog| &catalog.agent_profiles);
                    let resolved = resolved.find(|choice| choice.name == *name);
                    let model = stands_for(agent_profile, resolved, lists);
                    let whose = format!("agent profile {name}");
                    let wrong = wrong_effort(&whose, effort, model.as_ref(), provider);
                    // Another model does not ask for the effort again: the run goes on at the
                    // model's own level, and the next edit can set one.
                    match wrong {
                        Some(why) if changed("provider") || changed("effort") => return Err(why),
                        Some(why) => {
                            warnings.insert(why);
                        }
                        None => {}
                    }
                }
                if changed("provider")
                    && previous.is_some()
                    && !changed("model")
                    && agent_profile.get("model").is_some()
                {
                    warnings.insert(
                        "The provider changes. Verify the existing model ID with the new provider."
                            .into(),
                    );
                }
            }
            if changed("fallback") {
                let list_of = |agent_profile: Option<&Value>| {
                    let list = agent_profile
                        .and_then(|agent_profile| agent_profile.get("fallback")?.as_array());
                    let entries = list.into_iter().flatten().filter_map(Value::as_str);
                    entries.map(str::parse::<Fallback>).collect::<Vec<_>>()
                };
                let had = list_of(previous);
                let mut seen = BTreeSet::new();
                for read in list_of(Some(agent_profile)) {
                    let no_form = format!(
                        "Write each fallback of agent profile {name} as an agent profile, a provider or {FALLBACK_MODEL}."
                    );
                    let Ok(entry) = read.clone() else {
                        return Err(no_form);
                    };
                    let is_itself = matches!(&entry, Fallback::AgentProfile(agent_profile) if agent_profile.as_str() == name);
                    if is_itself || !seen.insert(entry.clone()) {
                        return Err(format!(
                            "Remove self references and duplicate fallbacks from agent profile {name}."
                        ));
                    }
                    let Some(catalog) = catalog else {
                        continue;
                    };
                    let provider = match &entry {
                        Fallback::AgentProfile(agent_profile) => {
                            catalog.provider(agent_profile.as_str())
                        }
                        Fallback::Model(model) => catalog.provider(model.provider.as_str()),
                    };
                    let is_agent_profile = matches!(&entry, Fallback::AgentProfile(agent_profile)
                        if catalog.agent_profiles.iter().any(|known| known.name == agent_profile.as_str()));
                    if provider.is_none() && !is_agent_profile {
                        warnings.insert("A fallback is unresolved. Check before launch.".into());
                    }
                    // A level that was there stays while the user repairs another setting.
                    let Fallback::Model(model) = entry else {
                        continue;
                    };
                    let Some(provider) = provider.filter(|_| !had.contains(&read)) else {
                        continue;
                    };
                    let whose = format!("the fallback `{model}` of agent profile {name}");
                    let offered = offered_by(model.provider.as_str(), lists).unwrap_or_default();
                    if let Some(meant) = offered.meant_as_level(&model.model) {
                        let why = wrong_effort(&whose, &meant.level, Some(meant.model), provider);
                        return Err(why.unwrap_or(no_form));
                    }
                    let Some(effort) = model.level() else {
                        continue;
                    };
                    let runs = today(model.provider.as_str(), Some(&model.model), lists);
                    if let Some(why) = wrong_effort(&whose, effort, runs.as_ref(), provider) {
                        return Err(why);
                    }
                }
            }
        }
    }
    let Some(catalog) = catalog else {
        return Ok(warnings.into_iter().collect());
    };
    if let Some(commands) = draft.values.get("commands").and_then(Value::as_object) {
        for (name, command) in commands {
            let env = command.get("environment");
            if env
                != before
                    .get("commands")
                    .and_then(|c| c.get(name))
                    .and_then(|c| c.get("environment"))
                && env
                    .and_then(Value::as_str)
                    .is_some_and(|env| !catalog.environments.iter().any(|v| v == env))
            {
                warnings.insert("A command environment is unresolved. Check before launch.".into());
            }
        }
    }
    if draft.values.get("guards") != before.get("guards")
        && draft
            .values
            .get("guards")
            .and_then(Value::as_array)
            .is_some_and(|guards| {
                guards
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|g| !catalog.commands.iter().any(|v| v == g))
            })
    {
        warnings.insert("A guard command is unresolved. Check before launch.".into());
    }
    Ok(warnings.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "adaptive"];

    /// The effort a person writes is refused when the model the agent profile stands for lacks it, and
    /// a new model that lacks the effort of its agent profile is a warning: the run goes on at the
    /// model's own level. A model of another layer counts, and the levels of the CLI answer
    /// while nothing says the model. An agent profile can write any name its provider answers to.
    /// Reached by: `crates/domain/src/settings/controls.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn an_effort_is_reviewed_against_the_model_of_its_agent_profile() {
        for (written, choice, listed) in [
            ("claude", "claude", "claude"),
            ("claude", "claude", "claude-corp"),
            ("agy", "antigravity", "antigravity"),
        ] {
            review_efforts(written, choice, listed);
        }
    }

    fn review_efforts(written: &str, choice: &str, listed: &str) {
        let lists: Vec<ProviderModelsView> = serde_json::from_value(json!([{
            "provider": listed, "provider_name": listed, "aliases": [written], "cli": choice,
            "source": "live", "default_model": "claude-opus-5-6",
            "models": [
                {
                    "id": "claude-opus-5-6", "name": "Opus 5.6", "latest": true,
                    "family": { "id": "opus", "name": "Opus" }, "efforts": ["low", "high"],
                },
                {
                    "id": "claude-haiku-5-5", "name": "Haiku 5.5", "latest": true,
                    "family": { "id": "haiku", "name": "Haiku" }, "efforts": [],
                },
            ],
        }]))
        .unwrap();
        let lacks = "Opus 5.6 does not have that effort. Choose low, high for agent profile build, or remove its effort.";
        let none = "Haiku 5.5 takes no effort level. Remove the effort of agent profile build.";
        let unknown = "Choose a supported effort for agent profile build or remove its override.";
        let lacks_in_a_list = |level: &str| {
            format!("Opus 5.6 does not have that effort. Choose low, high for the fallback `{written}/opus:{level}` of agent profile build, or remove its effort.")
        };
        let (max, hgih) = (lacks_in_a_list("max"), lacks_in_a_list("hgih"));
        let unresolved = "A fallback is unresolved. Check before launch.";
        let twice = "Remove self references and duplicate fallbacks from agent profile build.";
        let no_model = "Write each fallback of agent profile build as an agent profile, a provider or <provider>/<model>[:<effort>], as codex/gpt-6.3-astra:high.";
        for (before, after, inherited, said) in [
            (json!({}), json!({ "fallback": [written] }), None, Ok(None)),
            (
                json!({}),
                json!({ "fallback": [
                    written,
                    format!("{written}/opus"),
                    format!("{written}/haiku:default"),
                    format!("{written}/claude-opus-5-6:high"),
                ] }),
                None,
                Ok(None),
            ),
            (
                json!({}),
                json!({ "fallback": ["codex/gpt-astra:hgih", format!("{written}/opus:hgih")] }),
                None,
                Err(hgih.as_str()),
            ),
            (
                json!({}),
                json!({ "fallback": [format!("{written}/opus:max")] }),
                None,
                Err(max.as_str()),
            ),
            (
                json!({}),
                json!({ "fallback": [format!("{written}/opus:high:low")] }),
                None,
                Err(no_model),
            ),
            (
                json!({ "fallback": [format!("{written}/opus:hgih")] }),
                json!({ "fallback": [format!("{written}/opus:hgih"), "nobody/large"] }),
                None,
                Ok(Some(unresolved)),
            ),
            (
                json!({ "fallback": [format!("{written}/opus:max")] }),
                json!({ "fallback": [format!("{written}/opus:max"), "nobody/large"] }),
                None,
                Ok(Some(unresolved)),
            ),
            (
                json!({}),
                json!({ "fallback": [format!("{written}/opus:HIGH"), format!("{written}/opus:high")] }),
                None,
                Err(twice),
            ),
            (
                json!({}),
                json!({ "fallback": [format!("{written}/")] }),
                None,
                Err(no_model),
            ),
            (json!({}), json!({ "effort": "high" }), None, Ok(None)),
            (json!({}), json!({ "effort": "max" }), None, Err(lacks)),
            (
                json!({}),
                json!({ "effort": "low" }),
                Some("haiku"),
                Err(none),
            ),
            (
                json!({ "model": "opus", "effort": "low" }),
                json!({ "model": "haiku", "effort": "low" }),
                None,
                Ok(Some(none)),
            ),
            (
                json!({}),
                json!({ "model": "claude-opus-9", "effort": "max" }),
                None,
                Ok(None),
            ),
            (
                json!({}),
                json!({ "model": "claude-opus-9", "effort": "huge" }),
                None,
                Err(unknown),
            ),
        ] {
            let layer = |mut agent_profile: Value| {
                agent_profile["provider"] = json!(written);
                json!({ "agent_profiles": { "build": agent_profile } })
            };
            let case = format!("{written} of {listed}, {before} to {after} over {inherited:?}");
            let resolved = after["model"].as_str().or(inherited);
            let draft: ConfigForm = serde_json::from_value(json!({
                "source": "", "fields": [],
                "catalog": {
                    "providers": [{ "id": choice, "cli": choice, "efforts": EFFORTS }],
                    "agent_profiles": [{
                        "name": "build", "provider": written, "model": resolved,
                        "effort": after["effort"], "fallback": [],
                    }],
                    "commands": [], "environments": [], "secrets": [],
                },
                "values": layer(after),
            }))
            .unwrap();
            let reviewed = review_settings(&draft, &layer(before), &lists);
            let said = said
                .map(|warning: Option<&str>| warning.map(str::to_owned).into_iter().collect())
                .map_err(str::to_owned);
            assert_eq!(reviewed, said, "{case}");
        }
    }
}
