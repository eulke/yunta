//! Workflow and project registry CLI command handlers (`project`, `new`,
//! `show`, `check`, `graph`).

use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};
use yunta_domain::id::RunRef;
use yunta_domain::workflow::workflow_skeleton;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_protocol::views::{
    ExpectedRevision, VerifyReport, WorkflowCheckView, WorkflowPlace, WorkflowSourceView,
};

use super::{CliOutput, CommandCtx};
use crate::cli::{CheckArgs, ConfigScopeArg, GraphFormat, NewArgs, ProjectAction};

pub(super) async fn handle_project(ctx: &CommandCtx<'_>, action: ProjectAction) -> CliOutput {
    match action {
        ProjectAction::List => ctx.exec(Method::ProjectList, json!({})).await,
        ProjectAction::Add { name, path } => {
            let resolved = path.map(|raw| {
                let trimmed = raw.trim();
                if trimmed.contains("://") || trimmed.starts_with("git@") {
                    raw
                } else {
                    ctx.absolutize_local_path(Path::new(trimmed))
                        .to_string_lossy()
                        .into_owned()
                }
            });
            ctx.exec(
                Method::ProjectAdd,
                json!({ "name": name, "path": resolved }),
            )
            .await
        }
        ProjectAction::Remove { name } => {
            ctx.exec(Method::ProjectRemove, json!({ "name": name }))
                .await
        }
        ProjectAction::Show { name } => ctx.exec(Method::ProjectGet, json!({ "name": name })).await,
    }
}

pub(super) async fn handle_new(ctx: &CommandCtx<'_>, args: NewArgs) -> CliOutput {
    let name = args.workflow;
    let source = if let Some(run) = &args.from_run {
        match workflow_from_run(ctx, run, args.project.as_deref()).await {
            Ok(source) => source,
            Err(out) => return out,
        }
    } else {
        workflow_skeleton(&name, args.shape.as_str())
    };
    let place = if args.global {
        WorkflowPlace::Person
    } else if let Some(project) = args.project {
        WorkflowPlace::OtherProject { project }
    } else {
        WorkflowPlace::Project
    };
    let expected = if args.force && args.from_run.is_none() {
        match ctx
            .invoke(Method::WorkflowGet, json!({ "name": name, "place": place }))
            .await
        {
            Ok(val) => match serde_json::from_value::<WorkflowSourceView>(val) {
                Ok(view) => ExpectedRevision::Revision {
                    sha256: view.revision,
                },
                Err(_) => ExpectedRevision::Absent,
            },
            Err(_) => ExpectedRevision::Absent,
        }
    } else {
        ExpectedRevision::Absent
    };
    let params = json!({
        "name": name,
        "place": place,
        "source": source,
        "expected": expected,
    });
    match ctx.invoke(Method::WorkflowSave, params).await {
        Ok(saved) => ctx.show(Method::WorkflowSave, &saved, None).await,
        Err(mut err) => {
            if args.from_run.is_some() && err.rule.as_deref() == Some("already_exists") {
                err = err.with_fix("Choose another name.");
            }
            ctx.render_error(&err)
        }
    }
}

async fn workflow_from_run(
    ctx: &CommandCtx<'_>,
    run: &RunRef,
    project: Option<&str>,
) -> Result<String, CliOutput> {
    let value = ctx
        .invoke(Method::RunVerify, json!({ "run_id": run }))
        .await
        .map_err(|err| ctx.render_error(&err))?;
    let report = VerifyReport::deserialize(&value).map_err(|_| {
        ctx.render_error(&ProtocolError::internal(
            "Cannot read the verification report.",
        ))
    })?;
    if !report.ok {
        return Err(ctx.format_output(Method::RunVerify, &value, None));
    }
    let receipt = report
        .receipt
        .filter(|receipt| {
            report.reasons.is_empty()
                && report.receipt_digest.is_some()
                && run.matches(&report.run_id)
                && receipt.run == report.run_id
        })
        .ok_or_else(|| {
            ctx.render_error(&ProtocolError::internal(format!(
                "No verified receipt for run {run}."
            )))
        })?;
    let source = receipt
        .workflow_outputs
        .iter()
        .find(|(name, _)| name.as_str() == "workflow")
        .and_then(|(_, value)| value.as_str())
        .filter(|source| !source.trim().is_empty())
        .ok_or_else(|| {
            ctx.render_error(&ProtocolError::invalid(
                "missing_workflow_output",
                format!("Run {run} has no nonempty text output named `workflow`."),
            ))
        })?;
    let checked = ctx
        .invoke(
            Method::WorkflowCheck,
            json!({ "source": source, "project": project }),
        )
        .await
        .map_err(|err| ctx.render_error(&err))?;
    let report = WorkflowCheckView::deserialize(&checked).map_err(|_| {
        ctx.render_error(&ProtocolError::internal(
            "Cannot read the workflow check report.",
        ))
    })?;
    if !report.ok {
        return Err(failed_workflow_check(
            ctx,
            &format!("run {run}"),
            source,
            checked,
            report,
        ));
    }
    Ok(source.to_owned())
}

pub(super) async fn handle_show(
    ctx: &CommandCtx<'_>,
    workflow: String,
    global: bool,
    project: Option<String>,
) -> CliOutput {
    let place = if global {
        Some(WorkflowPlace::Person)
    } else {
        project.map(|p| WorkflowPlace::OtherProject { project: p })
    };
    ctx.exec(
        Method::WorkflowGet,
        json!({ "name": workflow, "place": place }),
    )
    .await
}

pub(super) async fn handle_check(ctx: &CommandCtx<'_>, args: CheckArgs) -> CliOutput {
    if let Some(maybe_path) = args.config {
        let scope_val = args.scope.map(ConfigScopeArg::as_str);
        let mut local_source: Option<(String, String)> = None;
        let params = match maybe_path {
            Some(path) => {
                if tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|meta| meta.is_file())
                {
                    match tokio::fs::read_to_string(&path).await {
                        Ok(source) => {
                            local_source = Some((path.display().to_string(), source.clone()));
                            json!({ "source": source, "scope": scope_val })
                        }
                        Err(err) => {
                            tracing::warn!(path = %path.display(), error = %err, "cannot read config file");
                            return ctx.render_error_with_code(
                                &ProtocolError::invalid(
                                    "unreadable_config_file",
                                    format!("Cannot read `{}`.", path.display()),
                                )
                                .with_fix("Verify the file path exists and is readable."),
                                2,
                            );
                        }
                    }
                } else {
                    let resolved = ctx.absolutize_local_path(&path);
                    json!({ "path": resolved.to_string_lossy(), "scope": scope_val })
                }
            }
            None => json!({ "path": null, "scope": scope_val }),
        };
        let mut val = match ctx.invoke(Method::ConfigCheck, params).await {
            Ok(v) => v,
            Err(err) => {
                let mut out = ctx.render_error(&err);
                if err.code == yunta_protocol::error::ErrorCode::NotFound {
                    out.exit_code = 2;
                }
                return out;
            }
        };
        if val.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
            if let (Some((label, source)), Ok(report)) = (
                local_source,
                serde_json::from_value::<yunta_protocol::views::WorkflowCheckView>(val.clone()),
            ) {
                let scope = match args.scope {
                    Some(ConfigScopeArg::Person) => yunta_tui::SettingsScope::Person,
                    _ => yunta_tui::SettingsScope::Project,
                };
                let enriched = yunta_tui::editor::enrich_config_daemon_diagnostics(
                    &source,
                    scope,
                    &report.diagnostics,
                );
                if ctx.flags.json {
                    merge_json_diagnostic_spans(&mut val, &enriched);
                } else if !enriched.is_empty() {
                    let mut rendered = String::new();
                    for d in &enriched {
                        for line in yunta_tui::editor::format_diagnostic_snippet(&label, &source, d)
                        {
                            rendered.push_str(&line);
                            rendered.push('\n');
                        }
                    }
                    return CliOutput::err(rendered, 2);
                }
            }
        }
        return ctx.format_output(Method::ConfigCheck, &val, None);
    }
    let Some(target) = args.workflow else {
        return ctx.render_usage_error(
            "missing_check_target",
            "yunta check: specify `<workflow>` or `--config [path]`\n",
            2,
        );
    };
    let profile = args.profile.unwrap_or_default().as_str();
    let is_file = tokio::fs::metadata(&target)
        .await
        .is_ok_and(|meta| meta.is_file());
    let mut local_source: Option<(String, String)> = None;
    let params = if is_file {
        match tokio::fs::read_to_string(&target).await {
            Ok(source) => {
                local_source = Some((target.clone(), source.clone()));
                json!({ "source": source, "profile": profile })
            }
            Err(err) => {
                tracing::warn!(target = %target, error = %err, "cannot read workflow file");
                return ctx.render_error_with_code(
                    &ProtocolError::invalid(
                        "unreadable_workflow_file",
                        format!("Cannot read `{target}`."),
                    )
                    .with_fix("Verify the file path exists and is readable."),
                    2,
                );
            }
        }
    } else if target.contains('/')
        || target.contains('\\')
        || target.ends_with(".yaml")
        || target.ends_with(".yml")
    {
        // Explicit path that does not exist on disk: fail closed with exit 2 unless it is a `publisher/workflow` ref.
        let is_pack_ref = target.split('/').count() == 2
            && !target.starts_with('.')
            && !target.starts_with('/')
            && !target.ends_with(".yaml")
            && !target.ends_with(".yml");
        if !is_pack_ref {
            return ctx.render_error_with_code(
                &ProtocolError::invalid(
                    "workflow_file_not_found",
                    format!("Workflow file `{target}` does not exist."),
                )
                .with_fix("Verify the file path and retry `yunta check <file>`."),
                2,
            );
        }
        json!({ "name": target, "profile": profile })
    } else {
        json!({ "name": target, "profile": profile })
    };
    let val = match ctx.invoke(Method::WorkflowCheck, params).await {
        Ok(v) => v,
        Err(err) => {
            let mut out = ctx.render_error(&err);
            if err.code == yunta_protocol::error::ErrorCode::NotFound {
                out.exit_code = 2;
                if ctx.human_terminal() && !is_file {
                    out.stderr
                        .push_str("Use yunta list to find workflows in this project.\n");
                }
            }
            return out;
        }
    };
    if val.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        if local_source.is_none() {
            if let Ok(wf_val) = ctx
                .invoke(Method::WorkflowGet, json!({ "name": target }))
                .await
            {
                if let Ok(wf_src) =
                    serde_json::from_value::<yunta_protocol::views::WorkflowSourceView>(wf_val)
                {
                    local_source = Some((format!("{}.yaml", wf_src.name), wf_src.source));
                }
            }
        }
        if let (Some((label, source)), Ok(report)) =
            (local_source, WorkflowCheckView::deserialize(&val))
        {
            return failed_workflow_check(ctx, &label, &source, val, report);
        }
    }
    if ctx.human_terminal()
        && val.get("ok").and_then(|v| v.as_bool()) == Some(true)
        && val
            .get("diagnostics")
            .and_then(|v| v.as_array())
            .is_some_and(Vec::is_empty)
    {
        let name = yunta_tui::geometry::sanitize_terminal_text(&target);
        let paint = ctx.stream.stream_paints(ctx.flags.color).0;
        let mut out = paint.word(
            surco_tokens::Tone::Success,
            &format!("Passed  {name}  0 diagnostics"),
        );
        out.push('\n');
        if !is_file
            && !target.starts_with('-')
            && target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_/.".contains(&b))
        {
            out.push_str(&paint.word(
                surco_tokens::Tone::Accent,
                &format!("  yunta run {target} --preflight"),
            ));
            out.push('\n');
        }
        return CliOutput::ok(out);
    }
    ctx.format_output(Method::WorkflowCheck, &val, None)
}

fn failed_workflow_check(
    ctx: &CommandCtx<'_>,
    label: &str,
    source: &str,
    mut val: Value,
    report: WorkflowCheckView,
) -> CliOutput {
    let enriched =
        yunta_tui::editor::enrich_workflow_daemon_diagnostics(source, &report.diagnostics);
    if ctx.flags.json {
        merge_json_diagnostic_spans(&mut val, &enriched);
    } else if !enriched.is_empty() {
        let mut rendered = String::new();
        for d in &enriched {
            for line in yunta_tui::editor::format_diagnostic_snippet(label, source, d) {
                rendered.push_str(&line);
                rendered.push('\n');
            }
        }
        return CliOutput::err(rendered, 2);
    }
    ctx.format_output(Method::WorkflowCheck, &val, None)
}

fn merge_json_diagnostic_spans(
    val: &mut serde_json::Value,
    enriched: &[yunta_tui::editor::EditorSpanDiagnostic],
) {
    let Some(arr) = val
        .get_mut("diagnostics")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let mut used = vec![false; enriched.len()];
    // Reserve spans already claimed by positioned daemon diagnostics so duplicate
    // rule/message entries do not reuse the first span.
    for slot in arr.iter() {
        let Some(obj) = slot.as_object() else {
            continue;
        };
        let (Some(line), Some(column)) = (
            obj.get("line").and_then(serde_json::Value::as_u64),
            obj.get("column").and_then(serde_json::Value::as_u64),
        ) else {
            continue;
        };
        let rule = obj
            .get("rule")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if let Some((idx, _)) = enriched.iter().enumerate().find(|(idx, d)| {
            !used.get(*idx).copied().unwrap_or(false)
                && d.rule == rule
                && d.line as u64 == line
                && d.column as u64 == column
        }) {
            if let Some(flag) = used.get_mut(idx) {
                *flag = true;
            }
        }
    }
    for slot in arr.iter_mut() {
        let Some(obj) = slot.as_object_mut() else {
            continue;
        };
        if obj.get("line").is_some_and(serde_json::Value::is_u64)
            && obj.get("column").is_some_and(serde_json::Value::is_u64)
        {
            continue;
        }
        let rule = obj
            .get("rule")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let message = obj
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let matched = enriched
            .iter()
            .enumerate()
            .find(|(idx, d)| {
                !used.get(*idx).copied().unwrap_or(false) && d.rule == rule && d.message == message
            })
            .or_else(|| {
                enriched
                    .iter()
                    .enumerate()
                    .find(|(idx, d)| !used.get(*idx).copied().unwrap_or(false) && d.rule == rule)
            });
        if let Some((idx, diag)) = matched {
            if let Some(flag) = used.get_mut(idx) {
                *flag = true;
            }
            obj.insert("line".to_string(), json!(diag.line));
            obj.insert("column".to_string(), json!(diag.column));
            obj.insert("length".to_string(), json!(diag.length));
        }
    }
}

pub(super) async fn handle_graph(
    ctx: &CommandCtx<'_>,
    workflow: Option<String>,
    run: Option<String>,
    format: GraphFormat,
) -> CliOutput {
    let fmt = match format {
        GraphFormat::Diagram => None,
        GraphFormat::Mermaid => Some("mermaid"),
        GraphFormat::Dot => Some("dot"),
        GraphFormat::Json => Some("json"),
    };
    if matches!(fmt, Some("mermaid" | "dot")) && (ctx.flags.json || ctx.flags.tsv) {
        return ctx.render_usage_error(
            "conflicting_output_format",
            "yunta graph: `--format mermaid|dot` cannot be combined with `--json` or `--tsv`\n",
            2,
        );
    }
    let val = match ctx
        .invoke(
            Method::WorkflowGraph,
            json!({ "workflow": workflow, "run_id": run }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            let mut out = ctx.render_error(&err);
            if err.code == yunta_protocol::error::ErrorCode::NotFound {
                out.exit_code = 2;
            }
            return out;
        }
    };
    ctx.format_output(Method::WorkflowGraph, &val, fmt)
}
