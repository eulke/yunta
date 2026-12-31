//! Field commands preview a single layer and save against exactly the revision read.
//! A resolved value is display-only. It never becomes the source for a write.

use serde_json::{json, Value};
use yunta_domain::config::ConfigScope;
use yunta_domain::model::{adapts, effort_name, ADAPTIVE};
use yunta_domain::settings::{
    form as local_form, ConfigEdit, ConfigForm, LeewaySetting, SettingsOwner,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    ConfigEditParams, ConfigGetParams, ConfigSaveParams, Method, Refresh,
};
use yunta_protocol::settings::{
    EditSettingsParams, SaveSettingsParams, SettingsParams, SharedSettingsSource,
};
use yunta_protocol::views::{ConfigSourceView, ExpectedRevision, ProviderModelsView};
use yunta_render::method_views::{settings_owner, settings_projects};
use yunta_render::role_assignments;
use yunta_tui::geometry::sanitize_terminal_text as clean;
use yunta_tui::settings::{
    display_value, field_choices, local_value, readable, rule_hints, Choices,
};

use super::{models, tsv_line, CliOutput, CommandCtx};
use crate::cli::{ConfigKey, ConfigScopeArg, SettingsAction, SettingsTarget};

pub(super) fn setting_value(value: String, literal: bool) -> Value {
    if literal {
        Value::String(value)
    } else {
        serde_json::from_str(&value).unwrap_or(Value::String(value))
    }
}

fn field_path(ctx: &CommandCtx<'_>, key: &str) -> Result<Vec<String>, CliOutput> {
    let path: Vec<_> = key.split('.').map(str::to_owned).collect();
    if path
        .iter()
        .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
    {
        return Err(ctx.render_usage_error(
            "config_key",
            "Use a dotted key such as agent_profiles.builder.model.\n",
            2,
        ));
    }
    Ok(path)
}

async fn review_draft(
    ctx: &CommandCtx<'_>,
    scope: ConfigScope,
    source: &str,
    form: &ConfigForm,
) -> Result<Vec<String>, CliOutput> {
    if form.source == source {
        return Ok(Vec::new());
    }
    let original = local_form(source, scope, &[], None).ok();
    let before = original.as_ref().map_or(&Value::Null, |form| &form.values);
    let lists = if yunta_mcp::touches_agent_profiles(form, before) {
        models::lists(ctx, Refresh::Never).await
    } else {
        Vec::new()
    };
    yunta_mcp::review_settings(form, before, &lists).map_err(|reason| {
        ctx.render_usage_error("config_choice", &format!("{}\n", clean(&reason)), 2)
    })
}

impl SettingsTarget {
    fn owner(self) -> SettingsOwner {
        self.organization.map_or_else(
            || SettingsOwner::standalone(self.server_defaults),
            |id| SettingsOwner::Organization { id },
        )
    }
}

pub(super) async fn handle_settings(ctx: &CommandCtx<'_>, action: SettingsAction) -> CliOutput {
    let (owner, key, value, dry_run) = match action {
        SettingsAction::List => return ctx.exec(Method::SettingsList, json!({})).await,
        SettingsAction::Show(target) => {
            return ctx
                .exec(
                    Method::SettingsGet,
                    json!(SettingsParams {
                        owner: target.owner()
                    }),
                )
                .await;
        }
        SettingsAction::Set {
            target,
            key,
            value,
            literal,
            dry_run,
        } => (
            target.owner(),
            key,
            Some(setting_value(value, literal)),
            dry_run,
        ),
        SettingsAction::Unset {
            target,
            key,
            dry_run,
        } => (target.owner(), key, None, dry_run),
    };
    let path = match field_path(ctx, &key) {
        Ok(path) => path,
        Err(error) => return error,
    };
    let edit = match value {
        Some(value) => ConfigEdit::Set {
            path: path.clone(),
            value,
        },
        None => ConfigEdit::Unset { path: path.clone() },
    };
    let (current, draft, warnings) = match shared_draft(ctx, owner, edit).await {
        Ok(result) => result,
        Err(error) => return error,
    };
    if !dry_run && current.source != draft.source {
        let save = SaveSettingsParams {
            owner: current.owner,
            source: draft.source,
            expected: current.revision,
        };
        let mut output = ctx.exec(Method::SettingsSave, json!(save)).await;
        if output.exit_code == 0 {
            for warning in warnings {
                output.stderr.push_str(&format!("{}\n", clean(&warning)));
            }
        }
        return output;
    }
    let value = local_value(&draft, &path).map(|v| display_value(&path, v));
    let status = if dry_run { "preview" } else { "unchanged" };
    if ctx.flags.json {
        let result = json!({
            "owner":current.owner, "projects":current.projects, "revision":current.revision,
            "key":key, "value":value, "inherited":value.is_none(), "status":status,
            "warnings":warnings,
        });
        return CliOutput::ok(format!("{result}\n"));
    }
    let owner = settings_owner(&current.owner);
    let value = value.map_or_else(|| "inherited".into(), |v| v.to_string());
    if ctx.flags.tsv {
        return CliOutput::ok(tsv_line(&[
            owner,
            key,
            value,
            status.into(),
            current.projects.join(", "),
            current.revision.to_string(),
        ]));
    }
    let mut output = format!(
        "{} · {key} = {}\n{}\n",
        clean(&owner),
        clean(&value),
        clean(&settings_projects(&current.projects))
    );
    for warning in warnings {
        output.push_str(&format!("{}\n", clean(&warning)));
    }
    if dry_run {
        output.push_str(
            "Preview only. Repeat without --dry-run to apply to new and existing projects.\n",
        );
    } else {
        output.push_str("Already set that way. Nothing written.\n");
    }
    CliOutput::ok(output)
}

/// The revision covers the shared document and the projects affected by it.
async fn shared_draft(
    ctx: &CommandCtx<'_>,
    owner: SettingsOwner,
    edit: ConfigEdit,
) -> Result<(SharedSettingsSource, ConfigForm, Vec<String>), CliOutput> {
    let read = SettingsParams { owner };
    let result = ctx
        .invoke(Method::SettingsGet, json!(read))
        .await
        .map_err(|error| ctx.render_error(&error))?;
    let current = serde_json::from_value::<SharedSettingsSource>(result)
        .ok()
        .filter(|layer| layer.owner == read.owner)
        .ok_or_else(|| {
            ctx.render_error(&ProtocolError::internal(
                "Cannot verify the settings owner. Nothing saved.",
            ))
        })?;
    let request = EditSettingsParams {
        owner: read.owner,
        source: current.source.clone(),
        edits: vec![edit],
    };
    let result = ctx
        .invoke(Method::SettingsEdit, json!(request))
        .await
        .map_err(|error| ctx.render_error(&error))?;
    let draft = serde_json::from_value::<ConfigForm>(result).map_err(|_| {
        ctx.render_error(&ProtocolError::internal(
            "Cannot verify the settings preview. Nothing saved.",
        ))
    })?;
    let warnings = review_draft(ctx, ConfigScope::Shared, &current.source, &draft).await?;
    Ok((current, draft, warnings))
}

pub(super) enum FieldAction {
    Get,
    Options,
    Set { value: Value, dry_run: bool },
    Unset { dry_run: bool },
}

enum Change {
    File(String),
    Fields(Vec<ConfigEdit>),
}

struct Preview {
    form: ConfigForm,
    revision: Option<String>,
    changed: bool,
    warnings: Vec<String>,
}

async fn preview(
    ctx: &CommandCtx<'_>,
    scope: ConfigScopeArg,
    project: Option<&str>,
    change: Change,
) -> Result<Preview, CliOutput> {
    let request = ConfigGetParams {
        scope: Some(scope.as_str().into()),
        project: project.map(str::to_owned),
    };
    let value = ctx
        .invoke(Method::ConfigGet, json!(request))
        .await
        .map_err(|e| ctx.render_error(&e))?;
    let layer = serde_json::from_value::<ConfigSourceView>(value)
        .ok()
        .filter(|layer| layer.scope == scope.as_str())
        .ok_or_else(|| {
            ctx.render_error(&ProtocolError::internal(
                "Cannot identify the requested settings layer.",
            ))
        })?;
    let (source, edits) = match change {
        Change::File(source) => (source, Vec::new()),
        Change::Fields(edits) => (layer.source.clone(), edits),
    };
    let params = ConfigEditParams {
        scope: scope.as_str().into(),
        project: request.project,
        source,
        edits,
    };
    let response = ctx
        .invoke(Method::ConfigEdit, json!(params))
        .await
        .map_err(|e| ctx.render_error(&e))?;
    let form = serde_json::from_value::<ConfigForm>(response)
        .ok()
        .filter(|form| !params.edits.is_empty() || form.source == params.source)
        .ok_or_else(|| {
            ctx.render_error(&ProtocolError::internal(
                "Cannot verify the settings preview. Nothing saved.",
            ))
        })?;
    let changed = form.source != layer.source;
    let layer_scope = match scope {
        ConfigScopeArg::Person => ConfigScope::Person,
        ConfigScopeArg::Project => ConfigScope::Project,
    };
    let warnings = review_draft(ctx, layer_scope, &layer.source, &form).await?;
    Ok(Preview {
        form,
        revision: layer.revision,
        changed,
        warnings,
    })
}

async fn save(
    ctx: &CommandCtx<'_>,
    scope: ConfigScopeArg,
    project: Option<String>,
    preview: Preview,
    revision: Option<String>,
) -> CliOutput {
    let expected = match revision {
        Some(sha256) => ExpectedRevision::Revision { sha256 },
        None => ExpectedRevision::Absent,
    };
    let request = ConfigSaveParams {
        scope: scope.as_str().into(),
        project,
        source: preview.form.source,
        expected,
    };
    let mut output = ctx.exec(Method::ConfigSave, json!(request)).await;
    if output.exit_code == 0 && !preview.warnings.is_empty() {
        output
            .stderr
            .push_str(&format!("{}\n", preview.warnings.join("\n")));
    }
    output
}

pub(super) async fn save_file(
    ctx: &CommandCtx<'_>,
    scope: ConfigScopeArg,
    source: String,
    expected: Option<String>,
    force: bool,
) -> CliOutput {
    let draft = match preview(ctx, scope, None, Change::File(source)).await {
        Ok(draft) => draft,
        Err(output) => return output,
    };
    let revision = if force {
        draft.revision.clone()
    } else {
        expected
    };
    save(ctx, scope, None, draft, revision).await
}

pub(super) async fn handle_field(
    ctx: &CommandCtx<'_>,
    field: ConfigKey,
    action: FieldAction,
) -> CliOutput {
    let scope = field.scope.as_str();
    let path = match field_path(ctx, &field.key) {
        Ok(path) => path,
        Err(error) => return error,
    };
    if let Some(name) = &field.project {
        if matches!(field.scope, ConfigScopeArg::Person) || name.trim().is_empty() {
            return ctx.render_usage_error(
                "config_scope",
                "Use --project NAME with --scope project.\n",
                2,
            );
        }
    }
    let discover = matches!(action, FieldAction::Options);
    let (edits, dry_run) = match action {
        FieldAction::Get | FieldAction::Options => (Vec::new(), false),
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
    let mut draft = match preview(
        ctx,
        field.scope,
        field.project.as_deref(),
        Change::Fields(edits),
    )
    .await
    {
        Ok(draft) => draft,
        Err(output) => return output,
    };
    if changing && !dry_run && draft.changed {
        let revision = draft.revision.clone();
        return save(ctx, field.scope, field.project, draft, revision).await;
    }
    if matches!(path.as_slice(), [group, _] if group == role_assignments::KEY) {
        let roles = role_assignments::fields(&draft.form);
        draft.form.fields.extend(roles);
    }
    if discover {
        return options(ctx, &field, &path, &draft.form).await;
    }
    let Preview { form, warnings, .. } = draft;
    let value = local_value(&form, &path).map(|v| display_value(&path, v));
    let metadata = form.fields.iter().find(|f| f.path == path);
    let effective = metadata.and_then(|f| f.effective.as_deref());
    let status = if !changing {
        "current"
    } else if dry_run {
        "preview"
    } else {
        "unchanged"
    };
    if ctx.flags.json {
        let mut out = json!({"scope":scope, "key":field.key, "value":value, "inherited":value.is_none(), "effective":effective, "status":status});
        if !warnings.is_empty() {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("warnings".into(), json!(warnings));
            }
        }
        return CliOutput::ok(format!("{out}\n"));
    }
    let local = value
        .as_ref()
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
    if let Some(meta) = metadata {
        if let Some(value) = effective {
            out.push_str(&format!(
                "Effective: {}\n",
                readable(meta, value).escape_debug()
            ));
        }
        for hint in rule_hints(meta) {
            out.push_str(&format!("{}\n", clean(&hint)));
        }
    }
    for warning in warnings {
        out.push_str(&format!("{warning}\n"));
    }
    if dry_run {
        out.push_str("Preview only. Repeat without --dry-run to save.\n");
    } else if changing {
        out.push_str("Already set that way. Nothing written.\n");
    }
    CliOutput::ok(out)
}

/// Leaves in `choices` the levels of the model the agent profile `name` stands for today. Without a list
/// that says it, they stay the ones its CLI takes.
fn of_the_model(
    choices: &mut Choices,
    form: &ConfigForm,
    name: &str,
    lists: &[ProviderModelsView],
) {
    let agent_profiles = form
        .catalog
        .iter()
        .flat_map(|catalog| &catalog.agent_profiles);
    let Some(agent_profile) = agent_profiles
        .into_iter()
        .find(|agent_profile| agent_profile.name == name)
    else {
        return;
    };
    let mut lists = lists.iter();
    let Some(list) = lists.find(|list| list.answers_to(&agent_profile.provider)) else {
        return;
    };
    let Some((rule, model)) = models::stands_for(list, agent_profile.model.as_deref()) else {
        return;
    };
    let Some(levels) = &model.efforts else {
        return;
    };
    choices.values.clone_from(levels);
    choices.details = levels
        .iter()
        .map(|level| (level.clone(), effort_name(level)))
        .collect();
    if adapts(levels) {
        choices.values.push(ADAPTIVE.to_owned());
        let each = "Low, medium or high, depending on each task".to_owned();
        choices.details.insert(ADAPTIVE.to_owned(), each);
    }
    let label = rule.label(&list.provider_name);
    let model_of_rule = if label == model.name {
        label
    } else {
        format!("{label} ({})", model.name)
    };
    let own = model.default_effort.as_deref().map(effort_name);
    let own = own.map_or_else(
        || "its own level".to_owned(),
        |own| format!("its own, {own}"),
    );
    choices.hint = if levels.is_empty() {
        format!("{model_of_rule} has no effort levels.")
    } else {
        format!("{name} runs {model_of_rule}. Unset it for {own}.")
    };
}

/// Every way to go on outside a plan this layer can pick, as a value to type with its name and what
/// it does. The hint says whom the layer is for, what stays closed, who is stricter and where the
/// one that holds comes from.
fn ways_outside_the_plan(leeway: &LeewaySetting) -> Choices {
    let mut choices = Choices::default();
    for way in leeway.options.iter().filter(|way| way.blocked.is_none()) {
        // One that means nothing without a case is written with the place its list shows.
        let bare = || {
            let places = way.places.as_ref();
            places.map(|list| format!("{{ {}: [{}] }}", list.key, list.example))
        };
        let Some(value) = way.value.as_ref().map(ToString::to_string).or_else(bare) else {
            continue;
        };
        let tag = way.tag.iter().map(|tag| format!(" ({tag})"));
        let now = if way.picked { " (now)" } else { "" };
        let name: String = std::iter::once(way.name.clone()).chain(tag).collect();
        let detail = format!("{name}{now} · {}", way.says);
        choices.details.insert(value.clone(), detail);
        choices.values.push(value);
    }
    let about = [&leeway.whom, &leeway.locked].into_iter();
    let about = about.chain(&leeway.note).chain([&leeway.status]);
    choices.hint = about.cloned().collect::<Vec<_>>().join("\n");
    choices
}

async fn options(
    ctx: &CommandCtx<'_>,
    field: &ConfigKey,
    path: &[String],
    form: &ConfigForm,
) -> CliOutput {
    let of_a_model = matches!(path, [group, _, key]
        if group == "agent_profiles" && matches!(key.as_str(), "model" | "effort" | "fallback"));
    let lists = if of_a_model {
        models::lists(ctx, Refresh::WhenOld).await
    } else {
        Vec::new()
    };
    let Some(mut choices) = field_choices(form, path, &lists) else {
        return ctx.render_usage_error(
            "config_options",
            "No choices for this path. Check the key and scope.\n",
            2,
        );
    };
    if let [_, name, key] = path {
        if of_a_model && key == "effort" {
            of_the_model(&mut choices, form, name, &lists);
        }
    }
    let metadata = form.fields.iter().find(|f| f.path == path);
    let leeway = metadata.and_then(|f| f.leeway.as_ref());
    if let Some(leeway) = leeway {
        choices = ways_outside_the_plan(leeway);
    }
    let rules = metadata.and_then(|f| f.rules.as_ref());
    if let Some(rules) = rules {
        choices.values.retain(|v| !rules.blocked.contains_key(v));
    }
    if ctx.flags.json {
        let out = json!({
            "scope":field.scope.as_str(),"key":field.key,"kind":metadata.map(|m|&m.kind),
            "options":choices.values,"details":choices.details,"closed":choices.closed,
            "description":choices.hint,"rules":rules,"catalog_available":form.catalog.is_some()
        });
        return CliOutput::ok(format!("{out}\n"));
    }
    if ctx.flags.tsv {
        return CliOutput::ok(
            choices
                .values
                .iter()
                .map(|v| tsv_line(std::slice::from_ref(v)))
                .collect(),
        );
    }
    let mut out = format!(
        "{} · {}\n{}\n",
        field.scope.as_str(),
        field.key,
        clean(&choices.hint)
    );
    // Outside-plan choices carry their own mark and can include paths or a file count.
    let current = metadata
        .filter(|meta| meta.leeway.is_none())
        .and_then(|meta| meta.effective.as_deref());
    let mark = |value: &str| {
        if current == Some(value) {
            " (current)"
        } else {
            ""
        }
    };
    for value in &choices.values {
        let detail = choices
            .details
            .get(value)
            .map(|s| format!(" · {s}"))
            .unwrap_or_default();
        let label = metadata
            .map(|f| readable(f, value))
            .filter(|label| label != value)
            .map(|s| format!(" · {s}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}{}{}{}\n",
            value.escape_debug(),
            label.escape_debug(),
            mark(value),
            clean(&detail)
        ));
    }
    if let Some(rules) = rules {
        for (value, reason) in &rules.blocked {
            let mut ways = leeway.iter().flat_map(|leeway| &leeway.options);
            let way = ways.find(|way| way.key == *value);
            let value = way.map_or(value, |way| &way.name);
            out.push_str(&format!(
                "  {}{} · Blocked · {}\n",
                value.escape_debug(),
                mark(value),
                clean(reason)
            ));
        }
    }
    if let Some(meta) = metadata {
        for hint in rule_hints(meta) {
            out.push_str(&format!("{}\n", clean(&hint)));
        }
    }
    if form.catalog.is_none() && metadata.is_none() {
        out.push_str("Reference catalog unavailable.\n");
    }
    CliOutput::ok(out)
}
