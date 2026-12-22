//! `Inbox` and `Work` (`Runs`, `Queue`, `Initiatives`) Ratatui views.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::event::RunStatus;
use yunta_render::views::{run_status_label, run_status_tone};

use crate::geometry::{hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::{TuiApp, WorkTab};
use crate::theme::TuiTheme;
use crate::views::{
    compact_target, render_canonical_dag_lines, render_cockpit_header, render_status_bar,
};

/// Minimum terminal columns for side-by-side Runs list and preview (`>= 80`).
const SIDE_SPLIT_MIN_COLS: u16 = 80;

/// List pane width at wide `>= 120` column terminals.
const WIDE_LIST_COLS: u16 = 49;

/// List pane width at medium `80..119` column terminals.
const MEDIUM_LIST_COLS: u16 = 32;

/// Upper list rows when stacked vertically at `60..79` columns.
const STACKED_LIST_ROWS: u16 = 9;

/// Renders the action-first `Inbox` overview screen.
pub(crate) fn render_inbox(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(area);
    let Some(&header_area) = chunks.first() else {
        return;
    };
    let Some(&body_area) = chunks.get(1) else {
        return;
    };
    let Some(&status_area) = chunks.get(2) else {
        return;
    };

    render_cockpit_header(frame, header_area, app, theme);

    use crate::inbox::Section;
    let inbox = app.inbox();
    let inner_w = usize::from(body_area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(body_area.height.saturating_sub(2)).max(1);
    let mut summary = if inbox.needs_you == 0 {
        "Nothing needs your action".to_string()
    } else {
        format!("Needs you: {}", inbox.needs_you)
    };
    if inbox.stopped > 0 {
        summary.push_str(&format!(" {} {} stopped", theme.sep(), inbox.stopped));
    }
    if !app.connection.connected || app.connection.resyncing {
        summary.push_str(" (stale)");
    }
    let mut header_lines = vec![Line::from(Span::styled(
        truncate_to_width(&summary, inner_w, theme.ellipsis()),
        theme.primary(),
    ))];
    if app.filter_active || !app.run_filter.is_empty() {
        let filter = format!("/ {}", app.run_filter.as_str());
        header_lines.push(Line::from(Span::styled(
            truncate_to_width(&filter, inner_w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
    }
    let mut body_lines = Vec::new();
    let mut selected_body_row = None;
    let mut group = None;
    for (i, row) in inbox.rows.iter().enumerate() {
        if group != Some(row.section) {
            let (title, tone) = match row.section {
                Section::NeedsYou => ("Review or recover", Tone::Warning),
                Section::ReadOnly => ("Read only", Tone::Muted),
                Section::Active => ("In progress", Tone::Info),
                Section::Stopped => ("Paused or stopped", Tone::Muted),
                Section::Receipt => ("Verify receipts", Tone::Info),
            };
            body_lines.push(Line::from(Span::styled(title, theme.tone(tone))));
            group = Some(row.section);
        }
        let selected = inbox.selected == i;
        if selected {
            selected_body_row = Some(body_lines.len());
        }
        let cursor = if selected { theme.cursor_glyph() } else { " " };
        let run = row.run;
        let label = if let Some(d) = row.decision {
            format!(
                "{} {}",
                yunta_render::views::decision_kind_label(d.kind),
                d.node
            )
        } else {
            run_status_label(run.status).to_string()
        };
        let title = format!(
            "{cursor} {}  {label}  {}  {}",
            run.id.short_id(),
            run.workflow,
            run.target
                .as_ref()
                .map(compact_target)
                .unwrap_or_else(|| run.project.clone().unwrap_or_default())
        );
        body_lines.push(Line::from(Span::styled(
            pad_to_width(&title, inner_w, theme.ellipsis()),
            if selected {
                theme.selected()
            } else {
                theme.body()
            },
        )));
        let detail = if row.section == Section::Receipt {
            "v verify the receipt for this run".into()
        } else if let Some(failure) = run.failures.iter().rev().find(|failure| {
            row.decision.is_none_or(|d| {
                d.kind == yunta_domain::event::DecisionKind::Failure && d.node == failure.node
            })
        }) {
            if let Some(at) = failure.retry_at.filter(|_| row.section == Section::Active) {
                let delay = at.as_millis().saturating_sub(failure.at.as_millis()).max(0);
                format!(
                    "Attempt {} failed. Retry scheduled after {delay} ms.",
                    failure.visit
                )
            } else {
                crate::inbox::failure_summary(failure)
            }
        } else if let Some(d) = row.decision {
            format!("{}  {}", d.id, run.request.as_deref().unwrap_or(""))
        } else if let Some(reason) = run.stop_reason.as_ref() {
            yunta_render::views::stop_reason_label(reason).to_string()
        } else {
            run.request.clone().unwrap_or_default()
        };
        if !detail.is_empty() {
            body_lines.push(Line::from(Span::styled(
                truncate_to_width(&format!("  {detail}"), inner_w, theme.ellipsis()),
                theme.muted(),
            )));
        }
    }
    if inbox.rows.is_empty() {
        let hint = if !app.run_filter.is_empty() {
            "No matches. Press / to edit the filter or Ctrl+U in the filter to clear it."
        } else if cfg!(unix) && app.target_label == "local" {
            "Press s to choose a workflow or 1 to see all runs. For practice without an AI provider, quit with q and run yunta practice. For a team server, run yunta login --help."
        } else {
            "Press 1 to inspect runs or r to refresh."
        };
        for text in hard_wrap_tokens(hint, inner_w) {
            body_lines.push(Line::from(Span::styled(text, theme.muted())));
        }
    }

    let body_h = inner_h.saturating_sub(header_lines.len()).max(1);
    let offset = compute_cursor_window(body_lines.len(), selected_body_row, body_h);
    header_lines.extend(body_lines.into_iter().skip(offset).take(body_h));

    let block = Block::default()
        .title(" Inbox ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(header_lines).block(block), body_area);

    render_status_bar(
        frame,
        status_area,
        if app.filter_active {
            "FILTER"
        } else {
            "NORMAL"
        },
        "Inbox",
        if app.filter_active {
            "Enter apply  Esc undo  Ctrl+U clear"
        } else {
            "j/k move  / find  Enter open  ? help  q quit"
        },
        theme,
    );
}

/// Renders the `Work` cockpit (`Runs` / `Queue` / `Initiatives`).
pub(crate) fn render_work(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .split(area);
    let Some(&header_area) = chunks.first() else {
        return;
    };
    let Some(&body_area) = chunks.get(1) else {
        return;
    };
    let Some(&status_area) = chunks.get(2) else {
        return;
    };

    render_cockpit_header(frame, header_area, app, theme);

    match app.work_tab {
        WorkTab::Runs => {
            render_runs_split(frame, body_area, app, theme);
            let mode = if app.filter_active {
                "FILTER"
            } else {
                "NORMAL"
            };
            let hints = if app.filter_active {
                "Enter keep  Esc revert  Ctrl+U clear"
            } else if app.space_chord {
                "Space ...  Esc cancel"
            } else if app
                .selected_run()
                .is_some_and(|r| r.status == RunStatus::Waiting)
            {
                "j/k move  / filter  a all  d decide  s start  Enter open  Space cmds  q quit"
            } else {
                "j/k move  / filter  a all  s start  Enter open  Space cmds  q quit"
            };
            render_status_bar(frame, status_area, mode, "Runs", hints, theme);
        }
        WorkTab::Queue => {
            render_merge_queue(frame, body_area, app, theme);
            render_status_bar(
                frame,
                status_area,
                "NORMAL",
                "Queue",
                "j/k move  p pause  u resume  e evict  Enter open run  1 Runs  3 Packs  6 Initiatives  q quit",
                theme,
            );
        }
        WorkTab::Initiatives => {
            render_initiatives(frame, body_area, app, theme);
            render_status_bar(
                frame,
                status_area,
                "NORMAL",
                "Initiatives",
                "j/k move  p pause  u resume  r refresh  1 Runs  2 Queue  q quit",
                theme,
            );
        }
    }
}

fn render_runs_split(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let (list_area, preview_area) = if area.width >= SIDE_SPLIT_MIN_COLS {
        let list_w = if area.width >= 120 {
            WIDE_LIST_COLS
        } else {
            MEDIUM_LIST_COLS
        }
        .min(area.width.saturating_sub(24));
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(list_w), Constraint::Min(20)])
            .split(area);
        let Some(&l) = cols.first() else {
            return;
        };
        let Some(&p) = cols.get(1) else {
            return;
        };
        (l, p)
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(STACKED_LIST_ROWS), Constraint::Min(6)])
            .split(area);
        let Some(&l) = rows.first() else {
            return;
        };
        let Some(&p) = rows.get(1) else {
            return;
        };
        (l, p)
    };

    render_runs_list_pane(frame, list_area, app, theme);
    render_run_preview_pane(frame, preview_area, app, theme);
}

fn render_runs_list_pane(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let visible = app.visible_runs();
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let scope_label = if app.show_all_runs { "All" } else { "Active" };
    let filter_display = if app.filter_active {
        let (before, after) = app.run_filter.split_at_cursor();
        format!("/ {before}|{after}")
    } else if !app.run_filter.is_empty() {
        format!("/ {}", app.run_filter.as_str())
    } else {
        String::new()
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let header = format!(
        "{scope_label} {}/{}  {filter_display}",
        visible.len(),
        app.runs.len()
    );
    lines.push(Line::from(Span::styled(
        truncate_to_width(&header, inner_w, theme.ellipsis()),
        theme.muted(),
    )));

    let block = Block::default()
        .title(" Runs ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(!app.filter_active))
        .style(theme.surface());
    let inner_h = usize::from(block.inner(area).height).max(1);

    let mut body_lines: Vec<Line<'static>> = Vec::new();
    let mut selected_row_idx: Option<usize> = None;

    if visible.is_empty() {
        body_lines.push(Line::default());
        let empty_msg = if app.runs.is_empty() {
            "No runs yet. Press s to start a run."
        } else if !app.run_filter.is_empty() {
            "No runs match filter. Press / to edit or Ctrl+U in filter."
        } else {
            "No active runs. Press a to show finished and closed runs."
        };
        for l in hard_wrap_tokens(empty_msg, inner_w) {
            body_lines.push(Line::from(Span::styled(l, theme.muted())));
        }
    } else {
        let selected_id = app.selected_run().map(|r| &r.id);
        let mut last_group: Option<&'static str> = None;
        let can_resolve = app.can(yunta_protocol::methods::Method::DecisionResolve);
        for run in visible {
            let group = match run.status {
                RunStatus::Waiting
                    if !can_resolve || yunta_render::views::decisions_read_only(run) =>
                {
                    "Read only"
                }
                RunStatus::Waiting => "Needs you",
                RunStatus::Running => "Running",
                RunStatus::Stopped => "Stopped",
                RunStatus::Finished | RunStatus::Closed => "Finished / closed",
            };
            if last_group != Some(group) {
                body_lines.push(Line::from(Span::styled(
                    truncate_to_width(group, inner_w, theme.ellipsis()),
                    theme.tone(run_status_tone(run.status)),
                )));
                last_group = Some(group);
            }
            let is_selected = selected_id == Some(&run.id);
            if is_selected {
                selected_row_idx = Some(body_lines.len());
            }
            let cursor = if is_selected {
                theme.cursor_glyph()
            } else {
                " "
            };
            let row_text = if let Some(target) = &run.target {
                let dest = compact_target(target);
                format!("{cursor} {}  {}  {dest}", run.id.short_id(), run.workflow)
            } else if inner_w >= 40 {
                format!(
                    "{cursor} {}  {:13}  rev {}",
                    run.id.short_id(),
                    truncate_to_width(&run.workflow, 13, theme.ellipsis()),
                    run.revision
                )
            } else {
                format!("{cursor} {}  {}", run.id.short_id(), run.workflow)
            };
            let style = if is_selected {
                theme.selected()
            } else {
                theme.body()
            };
            body_lines.push(Line::from(Span::styled(
                pad_to_width(&row_text, inner_w, theme.ellipsis()),
                style,
            )));
        }
    }

    // Pin the scope/filter header on row 0 and window body_lines around the selected run.
    let body_h = inner_h.saturating_sub(1);
    let offset = compute_cursor_window(body_lines.len(), selected_row_idx, body_h);
    lines.extend(body_lines.into_iter().skip(offset).take(body_h));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_run_preview_pane(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let Some(run) = app.selected_run() else {
        let block = Block::default()
            .title(" Preview ")
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(false))
            .style(theme.surface());
        frame.render_widget(
            Paragraph::new("Select a run to inspect live status and workflow topology.")
                .style(theme.muted())
                .block(block),
            area,
        );
        return;
    };

    let title = format!(" Preview {} {} ", theme.sep(), run.id.short_id());
    let mut lines: Vec<Line<'static>> = Vec::new();
    let head = format!(
        "{} {} {} {} rev {}",
        run.workflow,
        theme.sep(),
        run_status_label(run.status),
        theme.sep(),
        run.revision
    );
    lines.push(Line::from(Span::styled(
        truncate_to_width(&head, inner_w, theme.ellipsis()),
        theme.primary(),
    )));

    if let Some(target) = &run.target {
        lines.extend(super::target_lines(target, inner_w, theme));
        if !target.changed_paths.is_empty() || !target.rejected_paths.is_empty() {
            let delivered = run.outcome == Some(yunta_domain::event::RunOutcome::Delivered);
            let mut summary = format!(
                "Audited paths ({}): {}",
                if delivered {
                    "observed"
                } else {
                    "not delivered"
                },
                target.changed_paths.len()
            );
            if !target.rejected_paths.is_empty() {
                summary.push_str(&format!(", {} rejected", target.rejected_paths.len()));
            }
            for wrapped in hard_wrap_tokens(&summary, inner_w) {
                lines.push(Line::from(Span::styled(
                    wrapped,
                    if target.rejected_paths.is_empty() {
                        theme.muted()
                    } else {
                        theme.tone(Tone::Warning)
                    },
                )));
            }
        }
    }
    if let Some(req) = &run.request {
        for wrapped in hard_wrap_tokens(req, inner_w) {
            lines.push(Line::from(Span::styled(wrapped, theme.body())));
        }
    }
    lines.push(Line::default());

    let (done, required) = run.review_progress();
    if required > 0 {
        lines.push(Line::from(Span::styled(
            format!("Reviews {done}/{required}"),
            theme.body(),
        )));
    }
    if let Some(graph) = app
        .run_graphs
        .get(&run.id)
        .or_else(|| app.workflow_graphs.get(&run.workflow))
    {
        let dag_lines = render_canonical_dag_lines(graph, area.width.saturating_sub(2), theme);
        for l in dag_lines {
            lines.push(Line::from(Span::styled(l, theme.body())));
        }
        lines.push(Line::default());
    } else if !run.route.nodes.is_empty() {
        let strip: String = run
            .route
            .nodes
            .iter()
            .map(|n| format!("{} {}", theme.node_glyph(&n.status), n.path.as_str()))
            .collect::<Vec<_>>()
            .join(" -> ");
        for wrapped in hard_wrap_tokens(&strip, inner_w) {
            lines.push(Line::from(Span::styled(wrapped, theme.body())));
        }
        lines.push(Line::default());
    }

    let open_dec = run.decisions.iter().find(|d| d.open);
    if let Some(dec) = open_dec {
        let dec_line = format!(
            "Decision {} {} {} notes",
            dec.id.as_str(),
            theme.sep(),
            dec.note_count
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&dec_line, inner_w, theme.ellipsis()),
            theme.tone(Tone::Warning),
        )));
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "Press d to open the Plan Review Desk.",
                inner_w,
                theme.ellipsis(),
            ),
            theme.muted(),
        )));
    } else if let Some(reason) = &run.stop_reason {
        let stop_line = format!(
            "Stopped ({}). Press u to resume or c to close.",
            yunta_render::views::stop_reason_label(reason)
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&stop_line, inner_w, theme.ellipsis()),
            theme.tone(Tone::Warning),
        )));
    } else {
        let tok_line = format!(
            "Tokens {} weighted, {} live, {} reserved, {} available",
            run.usage.weighted_tokens,
            run.pending_tokens().0,
            run.pending_tokens().1,
            run.available_tokens()
                .map_or_else(|| "unlimited".into(), |n| n.to_string())
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&tok_line, inner_w, theme.ellipsis()),
            theme.muted(),
        )));
    }

    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_merge_queue(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let block = Block::default()
        .title(" Merge Queue ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner_h = usize::from(block.inner(area).height).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match &app.merge_queue {
        None => {
            lines.push(Line::from(Span::styled(
                "Loading merge queue...",
                theme.muted(),
            )));
        }
        Some(mq) if mq.items.is_empty() => {
            lines.push(Line::from(Span::styled(
                format!(
                    "Merge queue is empty (paused: {}).",
                    if mq.paused { "yes" } else { "no" }
                ),
                theme.muted(),
            )));
        }
        Some(mq) => {
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    &format!(
                        "Items: {}   Paused: {}",
                        mq.items.len(),
                        if mq.paused { "yes" } else { "no" }
                    ),
                    inner_w,
                    theme.ellipsis(),
                ),
                theme.muted(),
            )));
            let mut body_lines: Vec<Line<'static>> = Vec::with_capacity(mq.items.len());
            for (idx, item) in mq.items.iter().enumerate() {
                let selected = idx == app.selected_queue_item;
                let cursor = if selected { theme.cursor_glyph() } else { " " };
                let row = format!(
                    "{cursor} #{}  {}  {} -> {}  [{}]",
                    item.pr_number,
                    item.item_id,
                    item.branch_name,
                    item.target_branch,
                    item.state.as_str()
                );
                let style = if selected {
                    theme.selected()
                } else {
                    theme.body()
                };
                body_lines.push(Line::from(Span::styled(
                    pad_to_width(&row, inner_w, theme.ellipsis()),
                    style,
                )));
            }
            let body_h = inner_h.saturating_sub(1);
            let sel = (!mq.items.is_empty()).then_some(app.selected_queue_item);
            let offset = compute_cursor_window(body_lines.len(), sel, body_h);
            lines.extend(body_lines.into_iter().skip(offset).take(body_h));
        }
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_initiatives(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let block = Block::default()
        .title(" Initiatives ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner_h = usize::from(block.inner(area).height).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if app.initiatives.is_empty() {
        lines.push(Line::from(Span::styled(
            "No initiatives defined.",
            theme.muted(),
        )));
    } else {
        for (idx, init) in app.initiatives.iter().enumerate() {
            let selected = idx == app.selected_initiative;
            let cursor = if selected { theme.cursor_glyph() } else { " " };
            let row = format!(
                "{cursor} {}  stages: {}  {}",
                init.id,
                init.stages.len(),
                init.description
            );
            let style = if selected {
                theme.selected()
            } else {
                theme.body()
            };
            lines.push(Line::from(Span::styled(
                pad_to_width(&row, inner_w, theme.ellipsis()),
                style,
            )));
        }
        let sel = Some(app.selected_initiative);
        let offset = compute_cursor_window(lines.len(), sel, inner_h);
        lines = lines.into_iter().skip(offset).take(inner_h).collect();
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

pub(crate) fn compute_cursor_window(total: usize, selected: Option<usize>, height: usize) -> usize {
    if height == 0 || total <= height {
        return 0;
    }
    let Some(sel) = selected else {
        return 0;
    };
    let clamped = sel.min(total.saturating_sub(1));
    clamped
        .saturating_sub(height / 2)
        .min(total.saturating_sub(height))
}

pub(crate) fn compute_cursor_span(total: usize, selected: usize, height: usize) -> (usize, usize) {
    let start = compute_cursor_window(total, Some(selected), height);
    (start, start.saturating_add(height).min(total))
}
