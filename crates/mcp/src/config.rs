//! Guard writes and paid checks separately from decision confirmations. The
//! session keeps a digest of the exact request so it retains no settings source.
//! Only config.save owns the final compare-and-swap, including after a preview.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use yunta_domain::config::ConfigScope;
use yunta_domain::id::Digest;
use yunta_domain::settings::form;
use yunta_protocol::methods::{ConfigSaveParams, Method, ProviderProbeParams};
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
    let draft = form(&save.source, scope, &[], None).map_err(|_| {
        McpError::invalid_params("Review the draft with config_edit before saving.", None)
    })?;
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
    let target = if matches!(scope, ConfigScope::Person) {
        "personal settings"
    } else {
        save.project.as_deref().unwrap_or("the current project")
    };
    let summary = match form(&layer.source, scope, &[], None) {
        Err(_) => "replace unreadable settings".to_owned(),
        Ok(original) => {
            let mut fields = Vec::new();
            changed_keys("", &original.values, &draft.values, &mut fields);
            if fields.is_empty() {
                "no field changes".into()
            } else {
                fields.join(", ")
            }
        }
    };
    Ok(format!(
        "Save {} settings for {target} · {summary}. Nothing saved.",
        save.scope
    ))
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
