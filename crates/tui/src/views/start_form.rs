//! Interactive Start Run form renderer with preflight readiness diagnostics,
//! inline project initialization preview, clamped vertical scrolling, grouped
//! project/pack workflows, gate selectors, custom inputs, and live DAG preview.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_protocol::views::{
    PreflightIssueKind, RemediationAction, WorkflowInputKind, WorkflowInputView, WorkflowPlace,
};

use crate::geometry::{hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::{StartField, TuiApp};
use crate::theme::TuiTheme;
use crate::views::{render_canonical_dag_lines, render_status_bar};

/// Minimum terminal columns required to show the side-by-side live DAG preview.
const START_PREVIEW_MIN_COLS: u16 = 100;

/// Percentage of width allocated to the form pane when split side-by-side.
const START_FORM_PERCENT: u16 = 54;

/// Renders the Start Run form screen.
pub(crate) fn render_start_form(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(area);
    let Some(&header_area) = vertical.first() else {
        return;
    };
    let Some(&body_area) = vertical.get(1) else {
        return;
    };
    let Some(&status_area) = vertical.get(2) else {
        return;
    };

    let w = usize::from(header_area.width);
    let (subtitle, sub_style) = if let Some(err) = &app.last_error {
        (format!("error: {}", err.fix), theme.tone(Tone::Danger))
    } else if let Some(reason) = app.maintenance_reason() {
        (
            format!("Maintenance Mode: {reason} (press M for Migrations)"),
            theme.tone(Tone::Warning),
        )
    } else if let Some(notice) = &app.notice {
        (notice.clone(), theme.tone(Tone::Success))
    } else if app.correction_source().is_some() {
        (
            "Commit the fix first. The original run stays stopped.".into(),
            theme.muted(),
        )
    } else {
        (
            "Choose a workflow and check its target before launch.".to_string(),
            theme.muted(),
        )
    };
    let title = app.correction_source().map_or_else(
        || "Start a run".to_string(),
        |id| {
            let base = app
                .start_form
                .preflight
                .as_ref()
                .map(|report| report.base_sha.as_str())
                .filter(|sha| !sha.is_empty())
                .unwrap_or("current");
            let short = base.get(..12).unwrap_or(base);
            format!("Correct {id}  ·  Base {short}")
        },
    );
    let header_lines = vec![
        Line::from(Span::styled(
            truncate_to_width(&title, w, theme.ellipsis()),
            theme.primary(),
        )),
        Line::from(Span::styled(
            truncate_to_width(&subtitle, w, theme.ellipsis()),
            sub_style,
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines).style(theme.subtle()),
        header_area,
    );

    if app.start_form.runner_picker.is_some() {
        render_runner_picker(frame, body_area, app, theme);
        render_status_bar(
            frame,
            status_area,
            "RUNNERS",
            "One run",
            "Enter apply  Esc cancel  x defaults",
            theme,
        );
        return;
    }
    if body_area.width >= START_PREVIEW_MIN_COLS {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(START_FORM_PERCENT),
                Constraint::Percentage(100 - START_FORM_PERCENT),
            ])
            .split(body_area);
        if let Some(&form_area) = split.first() {
            render_form_fields(frame, form_area, app, theme);
        }
        if let Some(&preview_area) = split.get(1) {
            render_workflow_preview(frame, preview_area, app, theme);
        }
    } else {
        render_form_fields(frame, body_area, app, theme);
    }

    let mode = if app.start_form.typing() {
        "INSERT"
    } else {
        "START"
    };
    let hints = build_start_hints(app, area.width);
    render_status_bar(frame, status_area, mode, "Start a run", &hints, theme);
}

fn build_start_hints(app: &TuiApp, width: u16) -> String {
    if app.correction_source().is_some() && app.start_offered() {
        return "Enter start correction  Esc cancel".into();
    }
    if app.start_form.typing() {
        return "Type text | Enter/Esc finish field".to_string();
    }
    if app.start_form.starting.is_some() {
        return "Starting...  Esc back keeps it running".to_string();
    }
    let rems = app.start_form_remediations();
    if rems.is_empty() {
        let keys = if width < 80 {
            "Tab next  i edit  Esc back"
        } else if width < 110 {
            "j/k pick  Tab next  i edit  r check  Esc back"
        } else {
            "j/k pick  Tab field  i edit  g gate  e $EDITOR  r recheck  ? keys  Esc back"
        };
        return if app.start_offered() {
            format!("Enter start  {keys}")
        } else {
            keys.to_string()
        };
    }
    let mut parts: Vec<&'static str> = Vec::new();
    let mut push_part = |part: &'static str| {
        if !parts.contains(&part) {
            parts.push(part);
        }
    };
    for rem in &rems {
        match rem {
            RemediationAction::InitProject => {
                if app.is_admin() {
                    push_part("I init project");
                    if app.init_preview.is_some() {
                        push_part("v yaml");
                    }
                } else {
                    push_part("C view settings");
                }
            }
            RemediationAction::EditConfig { .. } => push_part("C settings"),
            RemediationAction::RunMigrate => push_part("M migrations"),
            RemediationAction::CheckProviders => push_part("P providers"),
            RemediationAction::InspectWorkflow { workflow } if !workflow.is_empty() => {
                push_part("e $EDITOR");
            }
            RemediationAction::InspectWorkflow { .. } => {}
        }
    }
    push_part("r recheck");
    push_part("Esc back");
    if width >= 80 {
        push_part("i edit");
        push_part("J/K scroll");
    }
    parts.join("  ")
}

fn render_form_fields(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let active = app.start_form.active_field();

    let mut lines: Vec<Line<'static>> = Vec::new();
    append_preflight_lines(&mut lines, app, inner_w, theme);
    append_start_error_lines(&mut lines, app, inner_w, theme);

    let wf_start = lines.len();
    let wf_focused = active == StartField::Workflow;
    lines.push(Line::from(Span::styled(
        "Workflow",
        if wf_focused {
            theme.tone(Tone::Accent)
        } else {
            theme.primary()
        },
    )));

    let mut focus_range = (wf_start, wf_start);

    if app.workflows.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("No workflows loaded.", inner_w, theme.ellipsis()),
            theme.muted(),
        )));
    } else {
        let mut printed_project = false;
        let mut printed_pack = false;
        for wf in &app.workflows {
            let is_pack = wf.name.contains('/') || !matches!(wf.place, WorkflowPlace::Project);
            if !is_pack && !printed_project {
                printed_project = true;
                lines.push(Line::from(Span::styled("Project workflows", theme.muted())));
            } else if is_pack && !printed_pack {
                printed_pack = true;
                lines.push(Line::from(Span::styled(
                    "Pack & shared workflows",
                    theme.muted(),
                )));
            }
            let is_sel = Some(wf.name.as_str()) == app.start_workflow();
            if is_sel && wf_focused {
                focus_range = (lines.len(), lines.len());
            }
            let cursor = if is_sel { theme.cursor_glyph() } else { " " };
            let place_tag = match &wf.place {
                WorkflowPlace::Project => String::new(),
                WorkflowPlace::OtherProject { project } => format!(" [{project}]"),
                WorkflowPlace::Person => " [person]".to_string(),
            };
            let row = format!("{cursor} {}{place_tag}", wf.name);
            let style = if is_sel && wf_focused {
                theme.selected()
            } else if is_sel {
                theme.primary()
            } else {
                theme.body()
            };
            lines.push(Line::from(Span::styled(
                pad_to_width(&row, inner_w, theme.ellipsis()),
                style,
            )));
        }
    }

    let active_wf_name = app.start_workflow().unwrap_or_default();
    let req_required = app.start_form.is_request_required(active_wf_name);
    let req_desc = app.start_form.request_description(active_wf_name);
    lines.push(Line::default());
    let req_start = lines.len();
    let req_focused = active == StartField::Request;
    lines.push(Line::from(Span::styled(
        if req_required { "Request *" } else { "Request" },
        if req_focused {
            theme.tone(Tone::Accent)
        } else {
            theme.primary()
        },
    )));
    let req_display = match app.start_form.editing.as_ref().filter(|_| req_focused) {
        Some(edit) => {
            let (before, after) = edit.split_at_cursor();
            format!("> {before}|{after}")
        }
        None if app.start_form.request.is_empty() => {
            if req_required {
                match req_desc {
                    Some(desc) => format!("{desc} (required; press i to type)"),
                    None => "(required; press i to type)".to_string(),
                }
            } else {
                "(optional; press i to type)".to_string()
            }
        }
        None => app.start_form.request.clone(),
    };
    for chunk in hard_wrap_tokens(&req_display, inner_w) {
        lines.push(Line::from(Span::styled(
            chunk,
            if req_focused {
                theme.selected()
            } else {
                theme.body()
            },
        )));
    }
    if let Some(issue) = app
        .start_form
        .field_issue(active_wf_name, &StartField::Request)
    {
        append_field_issue_lines(&mut lines, &issue.message, inner_w, theme);
    }
    if req_focused {
        focus_range = (req_start, lines.len().saturating_sub(1));
    }

    let gate_names = app.start_form.gate_names();
    if !gate_names.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Gates", theme.primary())));
        for (idx, name) in gate_names.iter().enumerate() {
            let focused = active == StartField::Gate(idx);
            if focused {
                focus_range = (lines.len(), lines.len());
            }
            let val = app
                .start_form
                .selected_gates
                .get(name)
                .and_then(|v| v.as_deref())
                .unwrap_or("ask");
            let cursor = if focused { theme.cursor_glyph() } else { " " };
            let row = format!("{cursor} gate {name}: {val}");
            lines.push(Line::from(Span::styled(
                pad_to_width(&row, inner_w, theme.ellipsis()),
                if focused {
                    theme.selected()
                } else {
                    theme.body()
                },
            )));
        }
    }

    let inputs = app.start_form.custom_inputs(active_wf_name);
    if !inputs.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Inputs", theme.primary())));
        for decl in inputs {
            let name = &decl.name;
            let input_start = lines.len();
            let focused = active == StartField::Input(name.clone());
            let req_mark = if decl.needs_value() { " *" } else { "" };
            let shown = app.start_form.shown(active_wf_name, decl).unwrap_or("");
            let cursor = if focused { theme.cursor_glyph() } else { " " };
            let choices = choice_row(decl, shown);
            let value = match app.start_form.editing.as_ref().filter(|_| focused) {
                Some(edit) => {
                    let (before, after) = edit.split_at_cursor();
                    format!("{before}|{after}")
                }
                None if !choices.is_empty() => {
                    if focused {
                        format!("{choices}  Left/Right choose")
                    } else {
                        choices
                    }
                }
                None if shown.is_empty() => {
                    if decl.needs_value() {
                        "(required)".to_string()
                    } else {
                        "(empty)".to_string()
                    }
                }
                None => shown.to_string(),
            };
            let row = format!("{cursor} {name}{req_mark}: {value}");
            lines.push(Line::from(Span::styled(
                pad_to_width(&row, inner_w, theme.ellipsis()),
                if focused {
                    theme.selected()
                } else {
                    theme.body()
                },
            )));
            if let Some(issue) = app
                .start_form
                .field_issue(active_wf_name, &StartField::Input(name.clone()))
            {
                append_field_issue_lines(&mut lines, &issue.message, inner_w, theme);
            }
            if let Some(desc) = decl
                .description
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            {
                for chunk in hard_wrap_tokens(&format!(" {desc}"), inner_w) {
                    lines.push(Line::from(Span::styled(chunk, theme.muted())));
                }
            }
            if focused {
                focus_range = (input_start, lines.len().saturating_sub(1));
            }
        }
    }

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.start_form.follow_focus {
        let (f_start, f_end) = focus_range;
        if f_start < app.start_form.scroll {
            app.start_form.scroll = f_start;
        } else if f_end >= app.start_form.scroll.saturating_add(inner_h) {
            app.start_form.scroll = f_end.saturating_add(1).saturating_sub(inner_h);
        }
    }
    app.start_form.scroll = app.start_form.scroll.min(max_scroll);

    let title = if total > inner_h {
        let first_row = app.start_form.scroll + 1;
        let last_row = (app.start_form.scroll + inner_h).min(total);
        format!(" Configuration ({first_row}-{last_row}/{total}) ")
    } else {
        " Configuration ".to_string()
    };
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());

    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.start_form.scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible).block(block), area);
}

/// The values of a choice input side by side, the chosen one marked: `[x] true  [ ] false`.
/// Empty for an input that takes text.
fn choice_row(input: &WorkflowInputView, chosen: &str) -> String {
    let values: Vec<&str> = match input.kind {
        WorkflowInputKind::Bool => vec!["true", "false"],
        WorkflowInputKind::Enum => input.values.iter().map(String::as_str).collect(),
        WorkflowInputKind::Text | WorkflowInputKind::Int | WorkflowInputKind::Document { .. } => {
            Vec::new()
        }
    };
    values
        .into_iter()
        .map(|value| {
            let mark = if value == chosen { "x" } else { " " };
            format!("[{mark}] {value}")
        })
        .collect::<Vec<_>>()
        .join("  ")
}

/// The words of the issue a field names, under the field.
fn append_field_issue_lines(
    lines: &mut Vec<Line<'static>>,
    message: &str,
    inner_w: usize,
    theme: &TuiTheme,
) {
    for chunk in hard_wrap_tokens(&format!("    {message}"), inner_w) {
        lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
    }
}

fn append_preflight_lines(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    inner_w: usize,
    theme: &TuiTheme,
) {
    if let Some(reason) = app.maintenance_reason() {
        for chunk in hard_wrap_tokens(&format!("Maintenance Mode: {reason}"), inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "[M] Open Migrations to apply pending storage changes.",
                inner_w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Accent),
        )));
        lines.push(Line::default());
        return;
    }

    if app.start_form.preflight_loading {
        lines.push(Line::from(Span::styled(
            truncate_to_width("Status: checking", inner_w, theme.ellipsis()),
            theme.muted(),
        )));
        lines.push(Line::default());
        return;
    }

    if let Some(err) = &app.start_form.preflight_error {
        for chunk in hard_wrap_tokens(&format!("Preflight error: {}", err.fix), inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        let cta = if err.rule.as_deref() == Some("migration_required") {
            "[M] Open Migrations"
        } else {
            "[r] Retry preflight check"
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(cta, inner_w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
        lines.push(Line::default());
        return;
    }

    if let Some(report) = &app.start_form.preflight {
        if let Some(target) = &report.target {
            lines.extend(super::target_lines(target, inner_w, theme));
        }
        let tone = if report.ok() {
            Tone::Success
        } else {
            Tone::Danger
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!("Status: {}", report.status()),
                inner_w,
                theme.ellipsis(),
            ),
            theme.tone(tone),
        )));
        let plan = &report.execution;
        if !plan.steps.is_empty() {
            let mut names = std::collections::BTreeSet::new();
            for step in &plan.steps {
                names.extend(step.runners.iter().map(String::as_str));
            }
            let label = if app.start_form.runners.is_empty() {
                "Workflow defaults".to_string()
            } else {
                match app.start_form.runners.len() {
                    1 => "1 step override".into(),
                    n => format!("{n} step overrides"),
                }
            };
            lines.push(Line::styled(
                format!("[p] Runners · {label}"),
                theme.tone(Tone::Accent),
            ));
            for name in names.iter().take(3) {
                let Some(runner) = plan.choices.iter().find(|r| r.name == *name) else {
                    lines.push(Line::styled(
                        format!("{name} · unresolved"),
                        theme.tone(Tone::Warning),
                    ));
                    continue;
                };
                let mut text = format!(
                    "{} · {} / {}",
                    name,
                    runner.provider,
                    runner.model.as_deref().unwrap_or("Automatic")
                );
                if !runner.fallback.is_empty() {
                    text.push_str(&format!(" · fallback {}", runner.fallback.join(" → ")));
                }
                for chunk in hard_wrap_tokens(&text, inner_w) {
                    lines.push(Line::styled(chunk, theme.body()));
                }
                for reason in runner
                    .blocked
                    .iter()
                    .map(|issue| &issue.message)
                    .chain(&runner.warning)
                {
                    for chunk in hard_wrap_tokens(reason, inner_w) {
                        lines.push(Line::styled(chunk, theme.tone(Tone::Warning)));
                    }
                }
            }
            if names.len() > 3 || plan.truncated {
                lines.push(Line::styled(
                    "Partial list · p to inspect steps",
                    theme.tone(Tone::Warning),
                ));
            }
            lines.push(Line::styled(
                "Credits unknown · P providers · C settings",
                theme.muted(),
            ));
        } else if !app.start_form.runners.is_empty() {
            lines.push(Line::styled(
                "X restore workflow runners",
                theme.tone(Tone::Accent),
            ));
        }
        if report.ok() {
            for warn in &report.warnings {
                for chunk in hard_wrap_tokens(&format!("Warning: {warn}"), inner_w) {
                    lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
                }
            }
            lines.push(Line::default());
        } else {
            let workflow = app.start_workflow().unwrap_or_default();
            let blockers = report
                .issues
                .iter()
                .filter(|issue| app.start_form.issue_field(workflow, issue).is_none());
            for issue in blockers {
                match &issue.kind {
                    PreflightIssueKind::ProjectNotInitialized => {
                        for chunk in hard_wrap_tokens(&issue.message, inner_w) {
                            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
                        }
                        append_init_callout_lines(lines, app, inner_w, theme);
                    }
                    PreflightIssueKind::ConfigInvalid {
                        scope,
                        path,
                        line,
                        column,
                    } => {
                        let loc = match (line, column) {
                            (Some(l), Some(c)) => format!(":{l}:{c}"),
                            (Some(l), None) => format!(":{l}"),
                            _ => String::new(),
                        };
                        for chunk in hard_wrap_tokens(
                            &format!("Invalid {scope} config ({path}{loc}): {}", issue.message),
                            inner_w,
                        ) {
                            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
                        }
                        for chunk in hard_wrap_tokens(&issue.fix, inner_w) {
                            lines.push(Line::from(Span::styled(chunk, theme.muted())));
                        }
                        if let Some(RemediationAction::EditConfig { scope: target }) =
                            &issue.remediation
                        {
                            if TuiApp::editable_settings_scope(target).is_some() {
                                lines.push(Line::from(Span::styled(
                                    truncate_to_width(
                                        &format!("[C] Open {target} Settings"),
                                        inner_w,
                                        theme.ellipsis(),
                                    ),
                                    theme.tone(Tone::Accent),
                                )));
                            }
                        }
                    }
                    PreflightIssueKind::Provider { .. }
                    | PreflightIssueKind::GatewayUnavailable { .. } => {
                        for chunk in hard_wrap_tokens(&issue.message, inner_w) {
                            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
                        }
                        if !issue.fix.is_empty() {
                            for chunk in hard_wrap_tokens(&issue.fix, inner_w) {
                                lines.push(Line::from(Span::styled(chunk, theme.muted())));
                            }
                        }
                        lines.push(Line::from(Span::styled(
                            truncate_to_width("[P] Check Providers", inner_w, theme.ellipsis()),
                            theme.tone(Tone::Accent),
                        )));
                    }
                    _ => {
                        for chunk in hard_wrap_tokens(&issue.message, inner_w) {
                            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
                        }
                        if !issue.fix.is_empty() {
                            for chunk in hard_wrap_tokens(&issue.fix, inner_w) {
                                lines.push(Line::from(Span::styled(chunk, theme.muted())));
                            }
                        }
                        if let Some(rem) = &issue.remediation {
                            if let Some(label) = remediation_cta_label(rem, app.is_admin()) {
                                lines.push(Line::from(Span::styled(
                                    truncate_to_width(&label, inner_w, theme.ellipsis()),
                                    theme.tone(Tone::Accent),
                                )));
                            }
                        }
                    }
                }
            }
            lines.push(Line::default());
        }
    }
}

fn append_start_error_lines(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    inner_w: usize,
    theme: &TuiTheme,
) {
    if let Some(err) = &app.start_form.start_error {
        for chunk in hard_wrap_tokens(&format!("Start failed: {}", err.fix), inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
        match err.rule.as_deref() {
            Some("project_not_initialized") => {
                append_init_callout_lines(lines, app, inner_w, theme);
            }
            Some("config_invalid") => {
                lines.push(Line::from(Span::styled(
                    truncate_to_width("[C] Open Project Settings", inner_w, theme.ellipsis()),
                    theme.tone(Tone::Accent),
                )));
            }
            Some("migration_required") => {
                lines.push(Line::from(Span::styled(
                    truncate_to_width("[M] Open Migrations", inner_w, theme.ellipsis()),
                    theme.tone(Tone::Accent),
                )));
            }
            _ => {}
        }
        lines.push(Line::default());
    }
}

fn append_init_callout_lines(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    inner_w: usize,
    theme: &TuiTheme,
) {
    if !app.is_admin() {
        for chunk in hard_wrap_tokens(
            "Ask a project Admin to initialize .yunta/config.yaml.",
            inner_w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.muted())));
        }
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "[C] View Project Settings (read-only)",
                inner_w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Accent),
        )));
        return;
    }

    if let Some(preview) = &app.init_preview {
        let providers = if preview.detected_providers.is_empty() {
            preview.primary_provider.clone()
        } else {
            preview.detected_providers.join(", ")
        };
        for chunk in hard_wrap_tokens(
            &format!(
                "Detected providers: {providers} | Test: {}",
                preview.test_command
            ),
            inner_w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.body())));
        }
        let toggle_hint = if app.start_form.show_init_yaml {
            "[I] Initialize project config  [v] Hide YAML"
        } else {
            "[I] Initialize project config  [v] Preview YAML"
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(toggle_hint, inner_w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
        if app.start_form.show_init_yaml {
            for yaml_line in preview.config_yaml.lines() {
                lines.push(Line::from(Span::styled(
                    truncate_to_width(&format!("  {yaml_line}"), inner_w, theme.ellipsis()),
                    theme.muted(),
                )));
            }
        }
    } else if app.init_preview_loading {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "Loading starter config preview...",
                inner_w,
                theme.ellipsis(),
            ),
            theme.muted(),
        )));
        lines.push(Line::from(Span::styled(
            truncate_to_width("[I] Initialize project config", inner_w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            truncate_to_width("[I] Initialize project config", inner_w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
    }
}

fn remediation_cta_label(rem: &RemediationAction, is_admin: bool) -> Option<String> {
    match rem {
        RemediationAction::InitProject => Some(if is_admin {
            "[I] Initialize project config".to_string()
        } else {
            "[C] View Project Settings (read-only)".to_string()
        }),
        RemediationAction::EditConfig { scope } => {
            TuiApp::editable_settings_scope(scope).map(|_| format!("[C] Open {scope} Settings"))
        }
        RemediationAction::CheckProviders => Some("[P] Check Providers".to_string()),
        RemediationAction::RunMigrate => Some("[M] Open Migrations".to_string()),
        RemediationAction::InspectWorkflow { workflow } => {
            (!workflow.is_empty()).then(|| format!("[e] Edit {workflow}.yaml in $EDITOR"))
        }
    }
}

fn render_workflow_preview(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let wf_name = app.start_workflow().unwrap_or("Workflow");
    let block = Block::default()
        .title(format!(" Topology: {wf_name} "))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(summary) = app
        .workflows
        .iter()
        .find(|wf| Some(wf.name.as_str()) == app.start_workflow())
    {
        if !summary.description.is_empty() {
            for chunk in hard_wrap_tokens(&summary.description, inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.muted())));
            }
            lines.push(Line::default());
        }
    }

    if let Some(graph) = app.workflow_graphs.get(wf_name) {
        for dag_line in render_canonical_dag_lines(graph, inner.width, theme) {
            lines.push(Line::from(Span::styled(dag_line, theme.body())));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Loading workflow topology...",
            theme.muted(),
        )));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

// The script's kit, `yunta-testkit`, pulls in the sandbox, which the Windows client never builds.
fn render_runner_picker(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let (Some(picker), Some(report)) = (
        &app.start_form.runner_picker,
        app.start_form.settled_report(),
    ) else {
        return;
    };
    let plan = &report.execution;
    let width = usize::from(area.width.saturating_sub(2)).max(1);
    let height = usize::from(area.height.saturating_sub(2));
    let mut lines = vec![
        Line::styled(
            "↑ ↓ step   ← → runner   Enter apply   Esc cancel",
            theme.muted(),
        ),
        Line::styled("This run only · Credits unknown", theme.tone(Tone::Info)),
    ];
    let step = picker.target.checked_sub(1).and_then(|i| plan.steps.get(i));
    let choice = picker
        .choice
        .checked_sub(1)
        .and_then(|i| plan.choices.get(i));
    let title = match step {
        Some(step) => format!("{} · currently {}", step.path, step.runners.join(" + ")),
        None => format!(
            "All editable steps ({}) · fixed steps stay as written",
            plan.steps.iter().filter(|s| s.locked.is_none()).count()
        ),
    };
    for line in hard_wrap_tokens(&title, width) {
        lines.push(Line::styled(line, theme.primary()));
    }
    let details = if let Some(runner) = choice {
        let mut summary = format!(
            "{} · {} / {}",
            runner.name,
            runner.provider,
            runner.model.as_deref().unwrap_or("Automatic")
        );
        if let Some(effort) = &runner.effort {
            summary.push_str(&format!(" · {effort} effort"));
        }
        if !runner.fallback.is_empty() {
            summary.push_str(&format!(" · fallback {}", runner.fallback.join(" → ")));
        }
        summary
    } else {
        "Workflow defaults · remove overrides".to_owned()
    };
    for line in hard_wrap_tokens(
        &format!(
            "‹ {} ›  {}/{}",
            details,
            picker.choice + 1,
            plan.choices.len() + 1
        ),
        width,
    ) {
        lines.push(Line::styled(line, theme.tone(Tone::Accent)));
    }
    if let Some(reason) = picker.unavailable(plan) {
        for line in hard_wrap_tokens(&format!("Unavailable · {reason}"), width) {
            lines.push(Line::styled(line, theme.tone(Tone::Danger)));
        }
    }
    if let Some(warning) = choice.and_then(|r| r.warning.as_deref()) {
        for line in hard_wrap_tokens(&format!("Recent warning · {warning}"), width) {
            lines.push(Line::styled(line, theme.tone(Tone::Warning)));
        }
    }
    lines.push(Line::default());
    let visible = height.saturating_sub(lines.len());
    let from = picker.target.saturating_sub(visible.saturating_sub(1));
    for index in (from..=plan.steps.len()).take(visible) {
        let text = if index == 0 {
            "All editable steps".to_owned()
        } else {
            let Some(step) = plan.steps.get(index - 1) else {
                continue;
            };
            let tag = if step.locked.is_some() {
                " · fixed"
            } else if app.start_form.runners.contains_key(&step.path) {
                " · override"
            } else {
                ""
            };
            format!("{}   {}{tag}", step.path, step.runners.join(" + "))
        };
        let (prefix, style) = if index == picker.target {
            ("› ", theme.tone(Tone::Accent))
        } else {
            ("  ", theme.body())
        };
        lines.push(Line::styled(
            truncate_to_width(&format!("{prefix}{text}"), width, theme.ellipsis()),
            style,
        ));
    }
    let block = Block::default()
        .title(" Providers and models ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(unix)]
#[cfg(test)]
mod tests;
