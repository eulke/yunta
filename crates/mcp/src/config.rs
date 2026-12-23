//! Guard writes and paid checks separately from decision confirmations. The
//! session keeps a digest of the exact request so it retains no settings source.
//! Only config.save owns the final compare-and-swap, including after a preview.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use yunta_domain::config::ConfigScope;
use yunta_domain::id::Digest;
use yunta_domain::settings::{form, ConfigForm};
use yunta_protocol::methods::{ConfigEditParams, ConfigSaveParams, Method, ProviderProbeParams};
use yunta_protocol::views::{ConfigSourceView, ExpectedRevision};

use super::{
    map_protocol_error, reject_unknown_keys, JsonRpcErrorCode, McpError, McpTransport,
    JSONRPC_CONFIRMATION_REQUIRED, MAX_PENDING_MCP_CONFIRMS,
};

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
            Method::ConfigSave => None,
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
    let draft = serde_json::from_value::<ConfigForm>(preview)
        .ok()
        .filter(|form| form.source == save.source)
        .ok_or_else(|| {
            McpError::internal_error("Cannot verify this exact draft. Nothing saved.", None)
        })?;
    let original = form(&layer.source, scope, &[], None).ok();
    let warnings = review_settings(
        &draft,
        original.as_ref().map_or(&Value::Null, |f| &f.values),
    )
    .map_err(|reason| McpError::invalid_params(reason, None))?;
    let target = if matches!(scope, ConfigScope::Person) {
        "personal settings"
    } else {
        save.project.as_deref().unwrap_or("the current project")
    };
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
    let mut message = format!(
        "Save {} settings for {target} · {summary}. Nothing saved.",
        save.scope
    );
    for warning in warnings {
        message.push(' ');
        message.push_str(warning);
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

/// Check a non-interactive write against the daemon's preview. Existing policy
/// conflicts can stay while the user repairs a different setting. Never return
/// local values in a warning or in a request for confirmation.
pub fn review_settings(draft: &ConfigForm, before: &Value) -> Result<Vec<&'static str>, String> {
    let mut warnings = BTreeSet::new();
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
        let option = value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string());
        if let Some(reason) = rules.blocked.get(&option) {
            return Err(format!("{} is blocked. {reason}", field.label));
        }
        if rules.impact.is_some() {
            warnings.insert("A constraint changes the effective value. Review the field rules.");
        }
    }
    let catalog = draft.catalog.as_ref();
    if let Some(runners) = draft.values.get("runners").and_then(Value::as_object) {
        for (name, runner) in runners {
            let previous = before.get("runners").and_then(|r| r.get(name));
            let changed = |key: &str| previous.and_then(|r| r.get(key)) != runner.get(key);
            if changed("provider") || changed("effort") {
                let id = runner.get("provider").and_then(Value::as_str);
                let provider =
                    catalog.and_then(|c| c.providers.iter().find(|p| Some(p.id.as_str()) == id));
                if catalog.is_some() && provider.is_none() {
                    warnings.insert("The runner provider is unresolved.");
                }
                if let (Some(p), Some(effort)) =
                    (provider, runner.get("effort").and_then(Value::as_str))
                {
                    if p.cli.is_some()
                        && !p
                            .efforts
                            .iter()
                            .any(|v| v.eq_ignore_ascii_case(effort.trim()))
                    {
                        return Err(format!(
                            "Choose a supported effort for runner {name} or remove its override."
                        ));
                    }
                }
                if changed("provider")
                    && previous.is_some()
                    && !changed("model")
                    && runner.get("model").is_some()
                {
                    warnings.insert(
                        "The provider changes. Verify the existing model ID with the new provider.",
                    );
                }
            }
            if changed("fallback") {
                let mut seen = BTreeSet::new();
                for target in runner
                    .get("fallback")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if target == name || !seen.insert(target) {
                        return Err(format!(
                            "Remove self references and duplicate fallbacks from runner {name}."
                        ));
                    }
                    if catalog.is_some_and(|c| {
                        !c.runners.iter().any(|r| r.name == target)
                            && !c.providers.iter().any(|p| p.id == target)
                    }) {
                        warnings.insert("A fallback is unresolved. Check before launch.");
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
                warnings.insert("A command environment is unresolved. Check before launch.");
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
        warnings.insert("A guard command is unresolved. Check before launch.");
    }
    Ok(warnings.into_iter().collect())
}
