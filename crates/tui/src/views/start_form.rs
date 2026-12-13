//! Interactive Start Run form renderer with grouped project/pack workflows,
//! gate selectors, custom inputs, and live canonical workflow DAG preview.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_protocol::views::WorkflowPlace;

use crate::geometry::{hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::{StartField, TuiApp};
use crate::theme::TuiTheme;
use crate::views::{render_canonical_dag_lines, render_status_bar};

/// Minimum terminal columns required to show the side-by-side live DAG preview.
const START_PREVIEW_MIN_COLS: u16 = 100;

/// Percentage of width allocated to the form pane when split side-by-side.
const START_FORM_PERCENT: u16 = 54;

/// Renders the Start Run form screen.
pub(crate) fn render_start_form(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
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
    } else if let Some(notice) = &app.notice {
        (notice.clone(), theme.tone(Tone::Success))
    } else {
        (
            "Pick a workflow, set gates or inputs, and press Enter to launch.".to_string(),
            theme.muted(),
        )
    };
    let header_lines = vec![
        Line::from(Span::styled(
            truncate_to_width("Start a run", w, theme.ellipsis()),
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

    let mode = if app.start_form.typing {
        "INSERT"
    } else {
        "START"
    };
    let hints = if app.start_form.typing {
        "Type text | Enter/Esc finish field"
    } else {
        "Tab field | j/k cycle | i request | g gate | e $EDITOR | Enter start | Esc back"
    };
    render_status_bar(frame, status_area, mode, "Start a run", hints, theme);
}

fn render_form_fields(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let block = Block::default()
        .title(" Configuration ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);
    let active = app.start_form.active_field();

    let mut lines: Vec<Line<'static>> = Vec::new();
    let wf_focused = active == StartField::Workflow;
    lines.push(Line::from(Span::styled(
        "Workflow",
        if wf_focused {
            theme.tone(Tone::Accent)
        } else {
            theme.primary()
        },
    )));

    if app.workflows.is_empty() {
        lines.push(Line::from(Span::styled(
            "No workflows loaded.",
            theme.muted(),
        )));
    } else {
        let mut printed_project = false;
        let mut printed_pack = false;
        for (idx, wf) in app.workflows.iter().enumerate() {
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
            let is_sel = idx == app.start_form.selected_workflow;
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

    lines.push(Line::default());
    let req_focused = active == StartField::Request;
    lines.push(Line::from(Span::styled(
        "Request",
        if req_focused {
            theme.tone(Tone::Accent)
        } else {
            theme.primary()
        },
    )));
    let req_display = if req_focused && app.start_form.typing {
        let (before, after) = app.start_form.request.split_at_cursor();
        format!("> {before}|{after}")
    } else if app.start_form.request.is_empty() {
        "(optional; press i to type)".to_string()
    } else {
        app.start_form.request.as_str().to_string()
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

    let gate_names = app.start_form.gate_names();
    if !gate_names.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Gates", theme.primary())));
        for (idx, name) in gate_names.iter().enumerate() {
            let focused = active == StartField::Gate(idx);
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

    let input_names = app.start_form.custom_input_names();
    if !input_names.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Inputs", theme.primary())));
        for (idx, name) in input_names.iter().enumerate() {
            let focused = active == StartField::Input(idx);
            let val = app.start_form.inputs.get(name).map_or("", |b| b.as_str());
            let cursor = if focused { theme.cursor_glyph() } else { " " };
            let shown = if focused && app.start_form.typing {
                if let Some(buf) = app.start_form.inputs.get(name) {
                    let (b, a) = buf.split_at_cursor();
                    format!("{b}|{a}")
                } else {
                    "|".to_string()
                }
            } else if val.is_empty() {
                "(empty)".to_string()
            } else {
                val.to_string()
            };
            let row = format!("{cursor} {name}: {shown}");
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

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_workflow_preview(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let wf_name = app
        .workflows
        .get(app.start_form.selected_workflow)
        .map_or("Workflow", |w| w.name.as_str());
    let block = Block::default()
        .title(format!(" Topology: {wf_name} "))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    let inner = block.inner(area);
    let inner_w = usize::from(inner.width).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(summary) = app.workflows.get(app.start_form.selected_workflow) {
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
