//! `RunDetail` (`DAG`, `Voice`, `Receipt`, `Events`) and fullscreen `LiveSession` views.
//!
//! Both screens carry the run's message line under the run header when there is something to
//! say about that run: a decision resolved from Plan Review lands here, and so do `g`, `u`, the
//! lifecycle keys and a refusal that arrives after the person left Plan Review, so what they did
//! (or the engine's refusal) reads where the person is. The line paints only a message about the
//! run on display; a notice about no run keeps its place in the cockpit header.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_protocol::views::RunView;
use yunta_render::views::{node_status_tone, run_status_label, run_status_tone, run_target_label};

use crate::geometry::{hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::{RunDetailTab, RunWords, TuiApp};
use crate::theme::TuiTheme;
use crate::views::{error_line, render_canonical_dag_lines, render_status_bar};

/// The fewest rows the message under a run header may take, whatever the screen's height: a
/// refusal's fix at 60 columns.
const MIN_MESSAGE_ROWS: usize = 3;

/// The share of the screen's rows the message under a run header may take, so the body keeps
/// most of them: one row in three.
const MESSAGE_SHARE_OF_SCREEN: u16 = 3;

/// The message about the run on display, each line wrapped to the width of `area`. A message
/// longer than its share of the screen ends with a row that says how many rows it leaves out.
fn message_rows(app: &TuiApp, area: Rect) -> (Vec<String>, Tone) {
    let on_display = app.run_message.as_ref().filter(|message| {
        app.active_run
            .as_ref()
            .is_some_and(|run| run.id == message.run)
    });
    let (lines, tone) = match on_display.map(|message| &message.words) {
        Some(RunWords::Said(lines)) => (lines.clone(), Tone::Muted),
        Some(RunWords::Refused(err)) => (vec![error_line(err)], Tone::Danger),
        None => return (Vec::new(), Tone::Muted),
    };
    let mut rows: Vec<String> = lines
        .iter()
        .flat_map(|line| hard_wrap_tokens(line, usize::from(area.width)))
        .collect();
    let room = usize::from(area.height / MESSAGE_SHARE_OF_SCREEN).max(MIN_MESSAGE_ROWS);
    if rows.len() > room {
        let shown = room - 1;
        let left_out = rows.len() - shown;
        rows.truncate(shown);
        rows.push(format!(
            "… {left_out} more rows (enlarge the terminal to read them)"
        ));
    }
    (rows, tone)
}

/// The run header's height: title, optional target, tabs, then the message rows.
fn header_height(has_target: bool, message: &[String]) -> u16 {
    2 + u16::from(has_target) + u16::try_from(message.len()).unwrap_or(0)
}

/// Renders the `RunDetail` / `RunMap` screen with DAG, Voice, Receipt, and Events tabs.
pub(crate) fn render_run_map(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let has_target = app.active_run.as_ref().is_some_and(|r| r.target.is_some());
    let message = message_rows(app, area);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height(has_target, &message.0)),
            Constraint::Min(5),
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

    let Some(run) = app.active_run.clone() else {
        let block = Block::default()
            .title(" Run Detail ")
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .style(theme.surface());
        frame.render_widget(Paragraph::new("Loading run...").block(block), body_area);
        render_status_bar(frame, status_area, "NORMAL", "Run", "Esc back", theme);
        return;
    };

    render_run_header(frame, header_area, &run, &message, app, theme);

    match app.run_detail_tab {
        RunDetailTab::Dag => render_dag_tab(frame, body_area, &run, app, theme),
        RunDetailTab::Voice => render_voice_pane(frame, body_area, app, theme),
        RunDetailTab::Receipt => render_receipt_tab(frame, body_area, &run, app, theme),
        RunDetailTab::Events => render_events_tab(frame, body_area, &run, app, theme),
    }

    let mode = if app.steering { "STEER" } else { "NORMAL" };
    let hints = if app.steering {
        "Enter send steering  Esc cancel"
    } else if run.status == yunta_domain::event::RunStatus::Stopped
        && app.can(yunta_protocol::methods::Method::RunStart)
    {
        "C correct in a new run  u resume  Esc back"
    } else if app.run_detail_tab == RunDetailTab::Receipt
        && run.receipt.is_some()
        && app.can(yunta_protocol::methods::Method::RunVerify)
    {
        "v verify receipt  j/k scroll  Esc back"
    } else if run.decisions.iter().any(|d| d.open) {
        "d review  4 events  Esc back  i Inbox"
    } else if run.receipt.is_some() {
        "3 receipt  4 events  Esc back  i Inbox"
    } else {
        "v live  4 events  ? keys  Esc back  i Inbox"
    };
    render_status_bar(frame, status_area, mode, "RunMap", hints, theme);
}

/// Renders the fullscreen `LiveSession` voice stream view.
pub(crate) fn render_live_session(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let has_target = app.active_run.as_ref().is_some_and(|r| r.target.is_some());
    let message = message_rows(app, area);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height(has_target, &message.0)),
            Constraint::Min(5),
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

    if let Some(run) = app.active_run.clone() {
        render_run_header(frame, header_area, &run, &message, app, theme);
    }
    render_voice_pane(frame, body_area, app, theme);

    let mode = if app.steering { "STEER" } else { "VOICE" };
    let hints = if app.steering {
        "Enter send  Esc cancel"
    } else if app.session_control(yunta_protocol::methods::Method::SessionSteer)
        && app
            .active_run
            .as_ref()
            .is_some_and(|run| app.run_row(run).has_session())
    {
        "m steer  ! interrupt  x stop  Esc back"
    } else if app
        .active_run
        .as_ref()
        .is_some_and(|run| run.status == yunta_domain::event::RunStatus::Stopped)
        && app.session_control(yunta_protocol::methods::Method::RunResume)
    {
        "u resume  Esc back  i Inbox"
    } else {
        "j/k scroll  End tail  Esc back  i Inbox"
    };
    render_status_bar(frame, status_area, mode, "LiveSession", hints, theme);
}

fn render_run_header(
    frame: &mut Frame<'_>,
    area: Rect,
    run: &RunView,
    message: &(Vec<String>, Tone),
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let w = usize::from(area.width);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(u16::from(run.target.is_some())),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(area);

    let title_str = if w < 85 {
        format!(
            "{}  {}  {}  {}",
            run_status_label(run.status),
            run.route
                .nodes
                .get(app.selected_node)
                .map_or("Run", |n| n.path.as_str()),
            run.id.short_id(),
            run.workflow
        )
    } else {
        format!(
            "Run {} {} {} {} {} {} rev {}",
            run.id.as_str(),
            theme.sep(),
            run.workflow,
            theme.sep(),
            run_status_label(run.status),
            theme.sep(),
            run.revision
        )
    };
    let tab_span = |key: &str, label: &str, active: bool| {
        let s = format!("[{key}] {label}  ");
        if active {
            Span::styled(s, theme.selected())
        } else {
            Span::styled(s, theme.muted())
        }
    };
    let tab_line = Line::from(vec![
        tab_span("1", "DAG", app.run_detail_tab == RunDetailTab::Dag),
        tab_span("2", "Voice", app.run_detail_tab == RunDetailTab::Voice),
        tab_span("3", "Receipt", app.run_detail_tab == RunDetailTab::Receipt),
        tab_span("4", "Events", app.run_detail_tab == RunDetailTab::Events),
        Span::styled(
            app.runner_override
                .as_deref()
                .map(|r| format!("runner:{r}"))
                .unwrap_or_default(),
            theme.tone(Tone::Accent),
        ),
    ]);

    if let Some(&r0) = rows.first() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                pad_to_width(&title_str, w, theme.ellipsis()),
                theme.tone(run_status_tone(run.status)),
            )))
            .style(theme.subtle()),
            r0,
        );
    }
    if let (Some(target), Some(&row)) = (&run.target, rows.get(1)) {
        let label = run_target_label(target);
        frame.render_widget(
            Paragraph::new(truncate_to_width(&label, w, theme.ellipsis()))
                .style(theme.tone(Tone::Accent)),
            row,
        );
    }
    if let Some(&row) = rows.get(2) {
        frame.render_widget(Paragraph::new(tab_line).style(theme.canvas()), row);
    }
    let (words, tone) = message;
    if let Some(&r3) = rows.get(3) {
        let lines: Vec<Line<'_>> = words
            .iter()
            .map(|row| Line::from(Span::styled(row.clone(), theme.tone(*tone))))
            .collect();
        frame.render_widget(Paragraph::new(lines).style(theme.canvas()), r3);
    }
}

fn render_dag_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    run: &RunView,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let mut constraints = Vec::new();
    let has_recovery = run.worker_recovery.is_some();
    if has_recovery {
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Min(6));
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let main_area = if has_recovery {
        if let (Some(&banner_area), Some(recovery)) = (vert.first(), run.worker_recovery.as_ref()) {
            let block = Block::default()
                .title(" Worker Recovery ")
                .borders(Borders::ALL)
                .border_set(theme.border_set())
                .border_style(theme.tone(Tone::Warning))
                .style(theme.overlay());
            let msg = format!(
                "Worker {} lost (resumed {}, checkpoint {}).",
                recovery.lost_worker, recovery.resumed_worker, recovery.checkpoint_digest
            );
            frame.render_widget(
                Paragraph::new(truncate_to_width(
                    &msg,
                    usize::from(banner_area.width.saturating_sub(2)),
                    theme.ellipsis(),
                ))
                .style(theme.tone(Tone::Warning))
                .block(block),
                banner_area,
            );
        }
        vert.get(1).copied().unwrap_or(area)
    } else {
        vert.first().copied().unwrap_or(area)
    };

    let (dag_area, nodes_area) = if main_area.width >= 96 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(main_area);
        (
            cols.first().copied().unwrap_or(main_area),
            cols.get(1).copied().unwrap_or(main_area),
        )
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(main_area);
        (
            rows.first().copied().unwrap_or(main_area),
            rows.get(1).copied().unwrap_or(main_area),
        )
    };

    let dag_inner_w = usize::from(dag_area.width.saturating_sub(2)).max(1);
    let mut dag_lines: Vec<Line<'static>> = Vec::new();
    if let Some(original) = &run.corrects {
        dag_lines.push(Line::from(Span::styled(
            format!("Corrects {original}"),
            theme.muted(),
        )));
    }
    if let Some(reason) = &run.stop_reason {
        dag_lines.push(Line::from(Span::styled(
            format!(
                "Stopped by {}",
                yunta_render::views::stop_reason_label(reason)
            ),
            theme.tone(Tone::Warning),
        )));
    }
    if let Some(failure) = run.failures.last() {
        let detail = if dag_inner_w < 65 {
            format!(
                "Failed{}  {}  attempt {}",
                failure
                    .exit_code
                    .map_or_else(String::new, |c| format!("  Exit {c}")),
                failure.node,
                failure.visit
            )
        } else {
            format!("Last failure  {}", crate::inbox::failure_summary(failure))
        };
        dag_lines.push(Line::from(Span::styled(
            truncate_to_width(&detail, dag_inner_w, theme.ellipsis()),
            theme.tone(Tone::Warning),
        )));
    }
    if let Some(graph) = app
        .run_graphs
        .get(&run.id)
        .or_else(|| app.workflow_graphs.get(&run.workflow))
    {
        for l in render_canonical_dag_lines(graph, dag_area.width.saturating_sub(2), theme) {
            dag_lines.push(Line::from(Span::styled(l, theme.body())));
        }
    } else {
        for n in &run.route.nodes {
            let line = format!(
                "{} {} [{}] {}",
                theme.node_glyph(&n.status),
                n.path.as_str(),
                n.kind,
                n.status
            );
            dag_lines.push(Line::from(Span::styled(
                truncate_to_width(&line, dag_inner_w, theme.ellipsis()),
                theme.tone(node_status_tone(&n.status)),
            )));
        }
    }
    if let Some(req) = &run.request {
        dag_lines.push(Line::default());
        for wline in hard_wrap_tokens(req, dag_inner_w) {
            dag_lines.push(Line::from(Span::styled(wline, theme.muted())));
        }
    }
    let dag_inner_h = usize::from(dag_area.height.saturating_sub(2)).max(1);
    let dag_total = dag_lines.len();
    let dag_max_scroll = dag_total.saturating_sub(dag_inner_h);
    app.dag_scroll = app.dag_scroll.min(dag_max_scroll);
    let dag_scroll_tag = if dag_total > dag_inner_h {
        let first_row = app.dag_scroll + 1;
        let last_row = (app.dag_scroll + dag_inner_h).min(dag_total);
        format!(" ({first_row}-{last_row}/{dag_total})")
    } else {
        String::new()
    };
    let dag_visible: Vec<Line<'static>> = dag_lines
        .into_iter()
        .skip(app.dag_scroll)
        .take(dag_inner_h)
        .collect();
    let dag_block = Block::default()
        .title(format!(" Workflow DAG{dag_scroll_tag} "))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(false))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(dag_visible).block(dag_block), dag_area);

    let node_inner_w = usize::from(nodes_area.width.saturating_sub(2)).max(1);
    let node_inner_h = usize::from(nodes_area.height.saturating_sub(2)).max(1);
    let mut node_lines: Vec<Line<'static>> = Vec::new();
    let mut selected_node_line: Option<usize> = None;
    for (idx, n) in run.route.nodes.iter().enumerate() {
        let selected = idx == app.selected_node;
        if selected {
            selected_node_line = Some(node_lines.len());
        }
        let cursor = if selected { theme.cursor_glyph() } else { " " };
        let state = if n.status != "failed"
            && (n.parked_by.is_some() || run.decisions.iter().any(|d| d.open && d.node == n.path))
        {
            "review"
        } else {
            n.status.as_str()
        };
        let row = format!(
            "{cursor} {} {}  {} (v{})",
            theme.node_glyph(&n.status),
            truncate_to_width(
                n.path.as_str(),
                node_inner_w.saturating_sub(state.len() + 13),
                theme.ellipsis()
            ),
            state,
            n.visits
        );
        let style = if selected {
            theme.selected()
        } else {
            theme.tone(node_status_tone(&n.status))
        };
        node_lines.push(Line::from(Span::styled(
            pad_to_width(&row, node_inner_w, theme.ellipsis()),
            style,
        )));
    }
    if node_lines.len() > node_inner_h {
        let sel = selected_node_line.unwrap_or(0);
        let start = sel
            .saturating_sub(node_inner_h / 2)
            .min(node_lines.len().saturating_sub(node_inner_h));
        node_lines = node_lines
            .into_iter()
            .skip(start)
            .take(node_inner_h)
            .collect();
    }
    if let Some(pr) = &run.pull_request {
        node_lines.push(Line::default());
        node_lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!("PR #{} ({})", pr.number, pr.state),
                node_inner_w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Accent),
        )));
    }
    let nodes_block = Block::default()
        .title(" Nodes ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(node_lines).block(nodes_block), nodes_area);
}

fn render_voice_pane(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    let (stream_area, steer_area) = if app.steering {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(3)])
            .split(area);
        (rows.first().copied().unwrap_or(area), rows.get(1).copied())
    } else {
        (area, None)
    };

    let inner_w = usize::from(stream_area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(stream_area.height.saturating_sub(2)).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if app.voice.is_empty() {
        app.voice_scroll = 0;
        lines.push(Line::from(Span::styled(
            "No live voice messages yet.",
            theme.muted(),
        )));
    } else {
        let wrapped = app.voice_lines(inner_w);
        let tail = wrapped.len().saturating_sub(inner_h);
        let start = if app.voice_tailing {
            app.voice_scroll = tail;
            tail
        } else {
            app.voice_scroll = app.voice_scroll.min(tail);
            app.voice_scroll
        };
        for line in wrapped.into_iter().skip(start).take(inner_h) {
            lines.push(Line::from(Span::styled(line, theme.body())));
        }
    }

    let title = if app.voice_tailing {
        format!(" Voice {} tailing ", theme.sep())
    } else if app.voice_unread_below > 0 {
        format!(
            " Voice {} +{} new (End to tail) ",
            theme.sep(),
            app.voice_unread_below
        )
    } else {
        format!(" Voice {} paused ", theme.sep())
    };
    let title = if app.voice.iter().any(|m| m.tool_call.is_some()) {
        format!(
            "{title}t {} tools ",
            if app.voice_tools_open {
                "fold"
            } else {
                "expand"
            }
        )
    } else {
        title
    };
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(stream_area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(!app.steering))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(lines).block(block), stream_area);

    if let Some(s_area) = steer_area {
        let s_inner = usize::from(s_area.width.saturating_sub(2)).max(1);
        let (before, after) = app.steer_input.split_at_cursor();
        let prompt = format!("Steer > {before}|{after}");
        let s_block = Block::default()
            .title(app.draft_agent().map_or_else(
                || " Visit ended  draft kept ".to_string(),
                |a| format!(" To {}  visit {} ", a.node, a.visit),
            ))
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .border_style(theme.border(true))
            .style(theme.overlay());
        frame.render_widget(
            Paragraph::new(truncate_to_width(&prompt, s_inner, theme.ellipsis()))
                .style(theme.primary())
                .block(s_block),
            s_area,
        );
    }
}

fn render_receipt_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    run: &RunView,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(report) = app.verification(run) {
        let (text, tone) = if report.ok {
            ("Receipt verified".to_string(), Tone::Success)
        } else {
            (
                format!("Verification failed. {}", report.reasons.join(" ")),
                Tone::Danger,
            )
        };
        for chunk in hard_wrap_tokens(&text, inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(tone))));
        }
    }
    if let Some(target) = &run.target {
        lines.extend(super::target_lines(target, inner_w, theme));
        let delivered = run.outcome == Some(yunta_domain::event::RunOutcome::Delivered)
            || app
                .active_receipt
                .as_ref()
                .is_some_and(|(rid, receipt)| rid == &run.id && receipt.delivered_commit.is_some());
        if !target.changed_paths.is_empty() {
            let heading = if delivered {
                "Audited changes (observed, not guaranteed delivered)"
            } else {
                "Audited changes (observed, not delivered)"
            };
            for chunk in hard_wrap_tokens(heading, inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.primary())));
            }
            for path in &target.changed_paths {
                for chunk in hard_wrap_tokens(path, inner_w) {
                    lines.push(Line::from(Span::styled(chunk, theme.body())));
                }
            }
        }
        if !target.rejected_paths.is_empty() {
            for chunk in hard_wrap_tokens("Rejected attempts (out of scope or protected)", inner_w)
            {
                lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
            }
            for path in &target.rejected_paths {
                for chunk in hard_wrap_tokens(path, inner_w) {
                    lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
                }
            }
        }
    }
    match &app.active_receipt {
        Some((rid, receipt)) if rid == &run.id => {
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    &format!(
                        "Run: {}   Through seq: {}",
                        receipt.run.as_str(),
                        receipt.through.get()
                    ),
                    inner_w,
                    theme.ellipsis(),
                ),
                theme.primary(),
            )));
            for fact in [
                format!(
                    "Delivered: {}",
                    receipt.delivered_commit.as_deref().unwrap_or("none")
                ),
                format!("Log digest: {}", receipt.log_digest.as_str()),
            ] {
                for chunk in hard_wrap_tokens(&fact, inner_w) {
                    lines.push(Line::styled(chunk, theme.body()));
                }
            }
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    &format!(
                        "Sessions: {}   Weighted tokens: {}",
                        receipt.sessions.len(),
                        receipt.tokens.weighted_tokens
                    ),
                    inner_w,
                    theme.ellipsis(),
                ),
                theme.muted(),
            )));
            if !receipt.sessions.is_empty() {
                lines.push(Line::default());
                for s in &receipt.sessions {
                    let row = format!("  {}  {}  sandbox: {}", s.provider, s.model, s.sandbox);
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(&row, inner_w, theme.ellipsis()),
                        theme.body(),
                    )));
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(
                            &format!("    launch: {}", s.launch.summary()),
                            inner_w,
                            theme.ellipsis(),
                        ),
                        theme.muted(),
                    )));
                }
            }
        }
        _ => {
            lines.push(Line::from(Span::styled(
                if run.receipt.is_some() {
                    "Loading receipt..."
                } else {
                    "No receipt sealed yet for this run."
                },
                theme.muted(),
            )));
        }
    }
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    app.receipt_scroll = app.receipt_scroll.min(max_scroll);
    let scroll_tag = if total > inner_h {
        let first_row = app.receipt_scroll + 1;
        let last_row = (app.receipt_scroll + inner_h).min(total);
        format!(" ({first_row}-{last_row}/{total})")
    } else {
        String::new()
    };
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.receipt_scroll)
        .take(inner_h)
        .collect();
    let block = Block::default()
        .title(format!(" Receipt{scroll_tag} "))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(visible).block(block), area);
}

fn render_events_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    run: &RunView,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match &app.active_events {
        Some((rid, events)) if rid == &run.id && !events.is_empty() => {
            for ev in events {
                let row = format!(
                    "#{:<4} {:22} {}",
                    ev.seq.get(),
                    ev.body.kind_name(),
                    ev.actor.id.as_str()
                );
                lines.push(Line::from(Span::styled(
                    truncate_to_width(&row, inner_w, theme.ellipsis()),
                    theme.body(),
                )));
            }
        }
        _ => {
            lines.push(Line::from(Span::styled(
                "No run events loaded yet.",
                theme.muted(),
            )));
        }
    }
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    app.events_scroll = app.events_scroll.min(max_scroll);
    let scroll_tag = if total > inner_h {
        let first_row = app.events_scroll + 1;
        let last_row = (app.events_scroll + inner_h).min(total);
        format!(" ({first_row}-{last_row}/{total})")
    } else {
        String::new()
    };
    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.events_scroll)
        .take(inner_h)
        .collect();
    let block = Block::default()
        .title(format!(" Events{scroll_tag} "))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(visible).block(block), area);
}
