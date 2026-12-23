//! Field commands preview a single layer and save against exactly the revision read.
//! A resolved value is display-only. It never becomes the source for a write.

use serde_json::{json, Value};
use yunta_domain::settings::{ConfigEdit, ConfigForm};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{ConfigEditParams, ConfigGetParams, ConfigSaveParams, Method};
use yunta_protocol::views::{ConfigSourceView, ExpectedRevision};

use super::{tsv_line, CliOutput, CommandCtx};
use crate::cli::{ConfigKey, ConfigScopeArg};

pub(super) enum FieldAction {
    Get,
    Set { value: Value, dry_run: bool },
    Unset { dry_run: bool },
}

pub(super) async fn handle_field(
    ctx: &CommandCtx<'_>,
    field: ConfigKey,
    action: FieldAction,
) -> CliOutput {
    let scope = field.scope.as_str();
    let path: Vec<_> = field.key.split('.').map(str::to_owned).collect();
    if path
        .iter()
        .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
    {
        return ctx.render_usage_error(
            "config_key",
            "Use a dotted key such as runners.builder.model.\n",
            2,
        );
    }
    if let Some(name) = &field.project {
        if matches!(field.scope, ConfigScopeArg::Person) || name.trim().is_empty() {
            return ctx.render_usage_error(
                "config_scope",
                "Use --project NAME with --scope project.\n",
                2,
            );
        }
    }
    let request = ConfigGetParams {
        scope: Some(scope.to_owned()),
        project: field.project.clone(),
    };
    let layer = match ctx.invoke(Method::ConfigGet, json!(request)).await {
        Err(e) => return ctx.render_error(&e),
        Ok(value) => match serde_json::from_value::<ConfigSourceView>(value) {
            Ok(layer) if layer.scope == scope => layer,
            _ => {
                return ctx.render_error(&ProtocolError::internal(
                    "Cannot identify the requested settings layer.",
                ))
            }
        },
    };
    let (edits, dry_run) = match action {
        FieldAction::Get => (Vec::new(), false),
        FieldAction::Set { value, dry_run } => (
            vec![ConfigEdit::Set {
                path: path.clone(),
                value,
            }],
            dry_run,
        ),
        FieldAction::Unset { dry_run } => (vec![ConfigEdit::Unset { path: path.clone() }], dry_run),
    };
    let changing = !edits.is_empty();
    let preview = ConfigEditParams {
        scope: scope.to_owned(),
        project: field.project.clone(),
        source: layer.source,
        edits,
    };
    let form = match ctx.invoke(Method::ConfigEdit, json!(preview)).await {
        Err(e) => return ctx.render_error(&e),
        Ok(value) => match serde_json::from_value::<ConfigForm>(value) {
            Ok(form) => form,
            Err(_) => {
                return ctx.render_error(&ProtocolError::internal(
                    "Cannot read the settings preview. Nothing saved.",
                ))
            }
        },
    };
    if changing && !dry_run && form.source != preview.source {
        let expected = match layer.revision {
            Some(sha256) => ExpectedRevision::Revision { sha256 },
            None => ExpectedRevision::Absent,
        };
        let save = ConfigSaveParams {
            scope: scope.to_owned(),
            project: field.project,
            source: form.source,
            expected,
        };
        return ctx.exec(Method::ConfigSave, json!(save)).await;
    }
    let value = path
        .iter()
        .try_fold(&form.values, |parent, k| parent.get(k));
    let effective = form
        .fields
        .iter()
        .find(|f| f.path == path)
        .and_then(|f| f.effective.as_deref());
    let status = if !changing {
        "current"
    } else if dry_run {
        "preview"
    } else {
        "unchanged"
    };
    if ctx.flags.json {
        let out = json!({"scope":scope, "key":field.key, "value":value, "inherited":value.is_none(), "effective":effective, "status":status});
        return CliOutput::ok(format!("{out}\n"));
    }
    let local = value
        .map(Value::to_string)
        .unwrap_or_else(|| "inherited".into());
    if ctx.flags.tsv {
        return CliOutput::ok(tsv_line(&[
            scope.into(),
            field.key,
            local,
            effective.unwrap_or_default().into(),
            status.into(),
        ]));
    }
    let mut out = format!("{scope} · {} = {local}\n", field.key);
    if let Some(value) = effective {
        out.push_str(&format!("Effective: {}\n", value.escape_debug()));
    }
    if dry_run {
        out.push_str("Preview only. Repeat without --dry-run to save.\n");
    } else if changing {
        out.push_str("Already set that way. Nothing written.\n");
    }
    CliOutput::ok(out)
}
