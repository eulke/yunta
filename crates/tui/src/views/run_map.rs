//! `RunDetail` (`DAG`, `Voice`, `Receipt`, `Events`) and fullscreen `LiveSession` views.
//!
//! Both screens carry the run's message line under the run header when there is something to
//! say about that run: a decision resolved from Plan Review lands here, and so do `g`, `u`, the
//! lifecycle keys and a refusal that arrives after the person left Plan Review, so what they did
//! (or the engine's refusal) reads where the person is. The line paints only a message about the
//! run on display; a notice about no run keeps its place in the cockpit header.

use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_protocol::views::{NodeRouteView, RunView, SessionView};
use yunta_render::session_model::SessionModelWords;
use yunta_render::views::{node_status_tone, run_status_label, run_status_tone, run_target_label};

use super::next_model::{goes_on_line, paint_picker};
use super::rail::rail_around_now;
use super::text_box::{written_text, WrittenText};
use super::{cell_at, error_line, render_canonical_dag_lines, render_key_bar, render_status_bar};
use crate::geometry::{hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::message_box::{message_cells, MESSAGE_ROWS, MESSAGE_SIDE};
use crate::state::{RunDetailTab, RunWords, TuiApp, VoiceLine};
use crate::theme::TuiTheme;

/// The fewest rows the message under a run header may take, whatever the screen's height: a
/// refusal's fix at 60 columns.
const MIN_MESSAGE_ROWS: usize = 3;

/// The share of the screen's rows the message under a run header may take, so the body keeps
/// most of them: one row in three.
const MESSAGE_SHARE_OF_SCREEN: u16 = 3;

/// The share of the screen's rows the route under the title may take: one row in six, so a route
/// of many stops shows where the run is and the body keeps the rest.
const ROUTE_SHARE_OF_SCREEN: u16 = 6;

/// The fewest rows the message box shows, so it reads as a place to write more than a word in.
const MIN_MESSAGE_TEXT_ROWS: usize = 2;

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

/// The rows over the body: what the run is about and where it is, the tabs, and the message about
/// it. Under what stopped it, the model it goes on with, which is where its picker opens.
fn header_lines(app: &TuiApp, area: Rect, theme: &TuiTheme) -> Header {
    let Some(run) = &app.active_run else {
        return Header::default();
    };
    let w = usize::from(area.width);
    let mut lines = vec![
        Line::from(Span::styled(
            truncate_to_width(run_title(run), w, theme.ellipsis()),
            theme.primary(),
        )),
        identity_line(run, app, w, theme),
    ];
    if let Some(target) = &run.target {
        let label = run_target_label(target);
        lines.push(Line::from(Span::styled(
            truncate_to_width(&label, w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
    }
    let rail_rows = usize::from(area.height / ROUTE_SHARE_OF_SCREEN).max(1);
    lines.extend(rail_around_now(&run.route.rail(), w, rail_rows, theme));
    let picks_at = lines.len();
    lines.extend(goes_on_line(app, w, theme));
    lines.push(tab_line(app, theme));
    let (words, tone) = message_rows(app, area);
    let words = words.into_iter();
    lines.extend(words.map(|row| Line::from(Span::styled(row, theme.tone(tone)))));
    Header { lines, picks_at }
}

#[derive(Default)]
struct Header {
    lines: Vec<Line<'static>>,
    /// The row the picker of the next model opens from.
    picks_at: usize,
}

impl Header {
    /// Paints the header, and returns where the picker of the next model opens.
    fn paint(self, frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) -> Position {
        frame.render_widget(Paragraph::new(self.lines).style(theme.canvas()), area);
        cell_at(area, 0, self.picks_at)
    }
}

/// What the run is about: the first line of its request, or its workflow when it has none.
fn run_title(run: &RunView) -> &str {
    let request = run.request.as_deref().unwrap_or_default().trim();
    request.lines().next().unwrap_or(&run.workflow)
}

/// The rows of a run's screen: its header, what the tab shows, and the keys.
struct RunRows {
    header: Rect,
    body: Rect,
    keys: Rect,
}

fn run_rows(area: Rect, header: usize) -> RunRows {
    let header = u16::try_from(header).unwrap_or(u16::MAX);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .split(area);
    let row = |at: usize| rows.get(at).copied().unwrap_or(area);
    RunRows {
        header: row(0),
        body: row(1),
        keys: row(2),
    }
}

/// Renders the `RunDetail` / `RunMap` screen with DAG, Voice, Receipt, and Events tabs.
pub(crate) fn render_run_map(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let header = header_lines(app, area, theme);
    let rows = run_rows(area, header.lines.len());
    let Some(run) = app.active_run.clone() else {
        let block = Block::default()
            .title(" Run Detail ")
            .borders(Borders::ALL)
            .border_set(theme.border_set())
            .style(theme.surface());
        frame.render_widget(Paragraph::new("Loading run...").block(block), rows.body);
        render_status_bar(frame, rows.keys, "NORMAL", "Run", "Esc back", theme);
        return;
    };
    let picks_at = header.paint(frame, rows.header, theme);

    match app.run_detail_tab {
        RunDetailTab::Dag => render_dag_tab(frame, rows.body, &run, app, theme),
        RunDetailTab::Voice => render_voice_pane(frame, rows.body, app, theme),
        RunDetailTab::Receipt => render_receipt_tab(frame, rows.body, &run, app, theme),
        RunDetailTab::Events => render_events_tab(frame, rows.body, &run, app, theme),
    }

    if app.message_box.open {
        render_message_keys(frame, rows.keys, theme);
        return;
    }
    let goes_on = app.go_on_word(&run).to_lowercase();
    let stopped;
    let hints = if run.status == yunta_domain::event::RunStatus::Stopped
        && app.can(yunta_protocol::methods::Method::RunStart)
    {
        stopped = if app.going_on().is_some() {
            format!("u {goes_on}  o model  C correct in a new run  Esc back")
        } else {
            format!("C correct in a new run  u {goes_on}  Esc back")
        };
        stopped.as_str()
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
    render_status_bar(frame, rows.keys, "NORMAL", "RunMap", hints, theme);
    paint_picker(frame, app, picks_at, area, theme);
}

/// Renders the fullscreen `LiveSession` voice stream view.
pub(crate) fn render_live_session(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let header = header_lines(app, area, theme);
    let rows = run_rows(area, header.lines.len());
    let picks_at = header.paint(frame, rows.header, theme);
    render_voice_pane(frame, rows.body, app, theme);

    if app.message_box.open {
        render_message_keys(frame, rows.keys, theme);
        return;
    }
    let stopped;
    let hints = if app.session_control(yunta_protocol::methods::Method::SessionSteer)
        && app
            .active_run
            .as_ref()
            .is_some_and(|run| app.run_row(run).has_session())
    {
        "m steer  ! interrupt  x stop  Esc back"
    } else if let Some(run) = app
        .active_run
        .as_ref()
        .filter(|run| run.status == yunta_domain::event::RunStatus::Stopped)
        .filter(|_| app.session_control(yunta_protocol::methods::Method::RunResume))
    {
        let model = if app.going_on().is_some() {
            "  o model"
        } else {
            ""
        };
        let goes_on = app.go_on_word(run).to_lowercase();
        stopped = format!("u {goes_on}{model}  Esc back  i Inbox");
        stopped.as_str()
    } else {
        "j/k scroll  End tail  Esc back  i Inbox"
    };
    render_status_bar(frame, rows.keys, "VOICE", "LiveSession", hints, theme);
    paint_picker(frame, app, picks_at, area, theme);
}

fn render_message_keys(frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) {
    let hints = [("Enter", "send"), ("Ctrl+N", "new line"), ("Esc", "back")];
    render_key_bar(frame, area, "STEER", &hints, theme);
}

/// Which run this is and how it goes.
fn identity_line(run: &RunView, app: &TuiApp, w: usize, theme: &TuiTheme) -> Line<'static> {
    let words = if w < 85 {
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
    Line::from(Span::styled(
        pad_to_width(&words, w, theme.ellipsis()),
        theme
            .subtle()
            .patch(theme.tone(run_status_tone(run.status))),
    ))
}

fn tab_line(app: &TuiApp, theme: &TuiTheme) -> Line<'static> {
    let tab_span = |key: &str, label: &str, active: bool| {
        let s = format!("[{key}] {label}  ");
        if active {
            Span::styled(s, theme.selected())
        } else {
            Span::styled(s, theme.muted())
        }
    };
    Line::from(vec![
        tab_span("1", "DAG", app.run_detail_tab == RunDetailTab::Dag),
        tab_span("2", "Voice", app.run_detail_tab == RunDetailTab::Voice),
        tab_span("3", "Receipt", app.run_detail_tab == RunDetailTab::Receipt),
        tab_span("4", "Events", app.run_detail_tab == RunDetailTab::Events),
    ])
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
    if let Some(graph) = app.run_graphs.get(&run.id) {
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
        for words in models_of(run, n) {
            let words = theme.words(&words);
            let wrapped = hard_wrap_tokens(&words, node_inner_w.saturating_sub(4).max(1));
            let wrapped = wrapped.into_iter();
            node_lines.extend(wrapped.map(|row| Line::styled(format!("    {row}"), theme.muted())));
        }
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

/// The model of each session of a step, a line each: the one it was asked to run, once it is open,
/// else the one it starts with, and below it who else answered. A step with several reviewers says
/// whose each is.
fn models_of(run: &RunView, node: &NodeRouteView) -> Vec<String> {
    let last = run.sessions.iter().rev().filter(|session| {
        session.node == node.path && session.visit == node.visits && !session.model_name.is_empty()
    });
    let opened: Vec<&SessionView> = last.collect();
    let alone = node.seats.len() == 1;
    let mut lines = Vec::new();
    for seat in &node.seats {
        let mut own = opened.iter();
        let own = own.find(|session| alone || session.runner == seat.role.as_str());
        let words = own.map(|session| SessionModelWords::of(session));
        let model = words.as_ref().map_or(&seat.model, |words| &words.pick);
        lines.push(if alone {
            model.clone()
        } else {
            format!("{}: {model}", seat.role)
        });
        lines.extend(words.into_iter().flat_map(|words| words.others));
    }
    lines
}

fn render_voice_pane(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    let message = app.message_box.open.then(|| message_text(app, area, theme));
    let box_rows = message.as_ref().map_or(0, |text| text.lines.len() + 2);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(u16::try_from(box_rows).unwrap_or(0)),
        ])
        .split(area);
    let stream_area = rows.first().copied().unwrap_or(area);

    let inner_w = usize::from(stream_area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(stream_area.height.saturating_sub(2)).max(1);
    app.voice_pane = Some((inner_w, inner_h));
    let mut lines: Vec<Line<'static>> = Vec::new();
    if app.voice.is_empty() {
        app.voice_scroll = 0;
        let words = if app.awaits_an_agent() {
            "Waiting for the first update from this agent."
        } else {
            "No live voice messages yet."
        };
        lines.push(Line::from(Span::styled(words, theme.muted())));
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
            lines.push(match line {
                VoiceLine::Said(text) => Line::styled(text, theme.body()),
                VoiceLine::By { name, why } => Line::from(vec![
                    Span::styled(name, theme.body()),
                    Span::styled(why, theme.muted()),
                ]),
            });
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
    let title = truncate_to_width(
        &title,
        usize::from(stream_area.width.saturating_sub(2)),
        theme.ellipsis(),
    );
    // The quiet border is too faint to read words in.
    let title_style = if app.message_box.open {
        theme.muted()
    } else {
        theme.border(true)
    };
    let block = Block::default()
        .title(Span::styled(title, title_style))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(!app.message_box.open))
        .style(theme.surface());
    frame.render_widget(Paragraph::new(lines).block(block), stream_area);

    if let Some((text, &area)) = message.zip(rows.get(1)) {
        render_message_box(frame, area, text, app, theme);
    }
}

/// The message being written, as it wraps in the box.
fn message_text(app: &TuiApp, area: Rect, theme: &TuiTheme) -> WrittenText {
    let placeholder = match app.recipient().and_then(|to| to.runner) {
        Some(runner) => format!("Message {runner}…"),
        None => "Message the agent…".to_string(),
    };
    let cells = message_cells(usize::from(area.width));
    let text = &app.message_box.text;
    let mut text = written_text(text, &placeholder, cells, MESSAGE_ROWS, theme);
    while text.lines.len() < MIN_MESSAGE_TEXT_ROWS {
        text.lines.push(Line::default());
    }
    text
}

/// The box to write to the agent, with whom the message goes to on its border.
fn render_message_box(
    frame: &mut Frame<'_>,
    area: Rect,
    text: WrittenText,
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let mut title = Vec::new();
    if let Some(to) = app.recipient() {
        title.push(Span::styled(format!(" To {} ", to.step), theme.primary()));
        let runner = to.runner.map(|runner| format!("· {runner} "));
        let model = to.model.map(|model| format!("· {model} "));
        let visit = (to.visit > 1).then(|| format!("· visit {} ", to.visit));
        let others = to.others.iter().map(|sentence| format!("· {sentence} "));
        let more = runner.into_iter().chain(model).chain(visit).chain(others);
        let more = theme.words(&more.collect::<String>());
        let room = usize::from(area.width.saturating_sub(2));
        let room = room.saturating_sub(title.iter().map(Span::width).sum());
        let more = truncate_to_width(&more, room, theme.ellipsis());
        title.push(Span::styled(more, theme.body()));
    } else {
        let (ended, tone) = if app.message_box.text.is_empty() {
            (" Visit ended ", theme.muted())
        } else {
            (" Visit ended · draft kept ", theme.tone(Tone::Warning))
        };
        title.push(Span::styled(theme.words(ended), tone));
    }
    let block = Block::default()
        .title(Line::from(title))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    frame.render_widget(block, area);
    let side = u16::try_from(MESSAGE_SIDE).unwrap_or(1);
    let inside = Rect {
        x: area.x.saturating_add(side),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2 * side),
        height: area.height.saturating_sub(2),
    };
    let (row, column) = text.cursor;
    frame.render_widget(Paragraph::new(text.lines), inside);
    if !app.is_covered() {
        frame.set_cursor_position(cell_at(inside, column, row));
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
                    let SessionModelWords { pick, others } = SessionModelWords::of_receipt(s);
                    let row = format!("  {}  {pick}  sandbox: {}", s.provider, s.sandbox);
                    lines.push(Line::from(Span::styled(
                        truncate_to_width(&row, inner_w, theme.ellipsis()),
                        theme.body(),
                    )));
                    for sentence in others {
                        let room = inner_w.saturating_sub(4).max(1);
                        let wrapped = hard_wrap_tokens(&theme.words(&sentence), room).into_iter();
                        lines.extend(
                            wrapped.map(|row| Line::styled(format!("    {row}"), theme.muted())),
                        );
                    }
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
