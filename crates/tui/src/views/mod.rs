//! Ratatui view renderers for every screen in the native Yunta TUI cockpit.

mod agent_profiles;
mod amount_lines;
mod figure;
mod leeway;
mod migrations;
mod model_picker;
mod new_run;
mod palette;
mod popup;
mod rail;
mod run;
mod runs;
mod secondary;
mod settings;
// The script comes from a crate that builds on Unix alone.
#[cfg(unix)]
#[cfg(test)]
mod tests;
mod text_box;
mod totals;
pub(crate) mod usage;
mod ways;

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use surco_term::render_graph;
use surco_tokens::Tone;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::{RunTargetView, WorkflowGraphView};
use yunta_render::views::{
    run_delivery_conditions_label, run_protected_label, run_read_context_label, run_scope_label,
    run_target_label, workflow_graph_to_spec,
};

use crate::geometry::{display_width, hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::state::{ScreenId, TuiApp, WorkTab, MIN_FULL_COLS, MIN_FULL_ROWS};
use crate::theme::TuiTheme;

pub(crate) use palette::keymap_max_scroll;

fn compact_target(target: &RunTargetView) -> String {
    match &target.workspace {
        Some(ws) => format!("{ws}/{}", target.project_id),
        None => target.project_id.clone(),
    }
}

/// Narrowest width of the floating `Space` which-key overlay box, so short menus keep one
/// steady shape; the box widens to its longest entry.
const WHICH_KEY_WIDTH: u16 = 34;

fn target_lines(target: &RunTargetView, width: usize, theme: &TuiTheme) -> Vec<Line<'static>> {
    let mut rows = vec![(run_target_label(target), theme.tone(Tone::Accent))];
    if let Some(read_ctx) = run_read_context_label(target) {
        rows.push((format!("Read context: {read_ctx}"), theme.muted()));
    }
    rows.push((
        format!("Write scope: {}", run_scope_label(target)),
        theme.body(),
    ));
    if let Some(protected) = run_protected_label(target) {
        rows.push((format!("Protected: {protected}"), theme.muted()));
    }
    if let Some(delivery) = run_delivery_conditions_label(target) {
        rows.push((format!("Delivery: {delivery}"), theme.muted()));
    }
    let mut lines = Vec::new();
    for (text, style) in rows {
        for chunk in hard_wrap_tokens(&text, width) {
            lines.push(Line::from(Span::styled(chunk, style)));
        }
    }
    lines
}

/// Renders the entire active screen, overlays, and pinned status chrome into `frame`.
pub fn render_frame(frame: &mut Frame<'_>, app: &mut TuiApp, theme: &TuiTheme) {
    let area = frame.area();
    if app.viewport != (area.width, area.height) {
        app.on_resize(area.width, area.height);
    }

    frame.render_widget(Block::default().style(theme.canvas()), area);

    if area.width < MIN_FULL_COLS || area.height < MIN_FULL_ROWS {
        render_too_small_guard(frame, area, app, theme);
        return;
    }

    match app.screen {
        ScreenId::NewRun => new_run::render_new_run(frame, area, app, theme),
        ScreenId::Run => run::render_run(frame, area, app, theme),
        ScreenId::Health => secondary::render_health(frame, area, app, theme),
        ScreenId::Knowledge => secondary::render_knowledge(frame, area, app, theme),
        ScreenId::Packs => secondary::render_packs(frame, area, app, theme),
        ScreenId::Providers => secondary::render_providers(frame, area, app, theme),
        ScreenId::Daemon => secondary::render_daemon(frame, area, app, theme),
        ScreenId::Migrations => migrations::render_migrations(frame, area, app, theme),
        ScreenId::Settings => settings::render_settings(frame, area, app, theme),
        ScreenId::EditorDiagnostics => {
            secondary::render_editor_diagnostics(frame, area, app, theme)
        }
        ScreenId::Inbox => runs::render_inbox(frame, area, app, theme),
        ScreenId::Runs => runs::render_work(frame, area, app, theme),
    }

    if app.space_chord && app.screen == ScreenId::Runs {
        render_space_which_key(frame, area, app, theme);
    }
    if let Some(err) = &app.last_error {
        if let Some(offset) = &mut app.error_scroll {
            render_error_detail_overlay(frame, area, err, offset, theme);
        } else {
            match app.screen {
                ScreenId::Inbox | ScreenId::NewRun | ScreenId::Run => {}
                ScreenId::Runs if app.work_tab == WorkTab::Runs => {}
                ScreenId::Migrations if app.migrations.confirm.is_some() => {}
                _ => render_active_error_bar(frame, area, err, app, theme),
            }
        }
    }
    render_lifecycle_confirm(frame, area, app, theme);
    if app.show_help {
        palette::render_keymap_overlay(frame, area, app, theme);
    }
    if app.palette.open {
        palette::render_command_palette(frame, area, app, theme);
    }
}

/// Renders `app` deterministically onto a headless [`TestBackend`] and returns the raw [`Buffer`].
#[must_use]
pub fn render_app_to_buffer(app: &mut TuiApp, width: u16, height: u16, theme: &TuiTheme) -> Buffer {
    let backend = TestBackend::new(width, height);
    let Ok(mut terminal) = Terminal::new(backend);
    // best-effort: in-memory TestBackend draw never fails on valid dimensions.
    let _ = terminal.draw(|frame| render_frame(frame, app, theme));
    terminal.backend().buffer().clone()
}

/// Renders `app` deterministically onto a headless [`TestBackend`] and returns plain lines.
#[must_use]
pub fn render_app_to_text(app: &mut TuiApp, width: u16, height: u16, theme: &TuiTheme) -> String {
    let buf = render_app_to_buffer(app, width, height, theme);
    buffer_to_plain_lines(&buf).join("\n")
}

/// Extracts exact row strings from a Ratatui [`Buffer`], skipping trailing continuation
/// cells of East Asian wide glyphs so each row's Unicode display width equals `buf.area.width`.
#[must_use]
pub fn buffer_to_plain_lines(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    let mut rows = Vec::with_capacity(usize::from(area.height));
    for y in area.y..area.y.saturating_add(area.height) {
        let mut line = String::with_capacity(usize::from(area.width));
        let mut x = area.x;
        let end_x = area.x.saturating_add(area.width);
        while x < end_x {
            let sym = buf.cell((x, y)).map_or(" ", ratatui::buffer::Cell::symbol);
            line.push_str(sym);
            let step = match sym.len() {
                1 => 1,
                _ => u16::try_from(display_width(sym).max(1)).unwrap_or(1),
            };
            x = x.saturating_add(step);
        }
        rows.push(line);
    }
    rows
}

/// Renders a shared canonical workflow DAG (`surco_term::render_graph`) into display lines
/// strictly fitting within `max_width` columns.
#[must_use]
pub(crate) fn render_canonical_dag_lines(
    graph: &WorkflowGraphView,
    max_width: u16,
    theme: &TuiTheme,
) -> Vec<String> {
    if max_width < 8 {
        return Vec::new();
    }
    let spec = workflow_graph_to_spec(graph);
    let grid = render_graph(
        &spec,
        max_width,
        &theme.surco_theme,
        theme.depth,
        theme.glyphs,
    );
    grid.to_plain_string()
        .lines()
        .map(|l| truncate_to_width(l, usize::from(max_width), theme.ellipsis()))
        .collect()
}

/// The border leaves 70 cells for each line of the recovery steps on a wide terminal.
const ERROR_MODAL_MAX_WIDTH: u16 = 72;

fn error_key_hint(app: &TuiApp) -> Option<&'static str> {
    if !app.error_keys_available() {
        None
    } else if app.screen_owns_esc_over_error() {
        Some("E details  X dismiss")
    } else {
        Some("E details  Esc/X dismiss")
    }
}

/// Keep the inline notice within three rows, including the keys to read the rest.
fn error_summary_rows(app: &TuiApp, width: usize) -> Option<Vec<String>> {
    let presented = yunta_render::views::present_error(app.last_error.as_ref()?);
    let mut rows = hard_wrap_tokens(&presented.problem, width);
    rows.truncate(2);
    if let Some(hint) = error_key_hint(app) {
        let hint = format!("[{hint}]");
        if let Some(last) = rows
            .last_mut()
            .filter(|row| display_width(row) + 1 + hint.len() <= width)
        {
            last.push(' ');
            last.push_str(&hint);
        } else {
            rows.push(hint);
        }
    }
    Some(rows)
}

fn render_active_error_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    err: &ProtocolError,
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let presented = yunta_render::views::present_error(err);
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let wrapped = hard_wrap_tokens(&presented.problem, inner_w);
    let max_body_rows = usize::from((area.height / 3).max(2));
    let mut lines: Vec<Line<'static>> = wrapped
        .into_iter()
        .take(max_body_rows)
        .map(|row| Line::from(Span::styled(row, theme.tone(Tone::Danger))))
        .collect();
    let box_h = u16::try_from(lines.len() + 2)
        .unwrap_or(4)
        .min(area.height.saturating_sub(3));
    if box_h < 3 {
        return;
    }
    let y = area.y.saturating_add(area.height.saturating_sub(1 + box_h));
    let rect = Rect::new(area.x, y, area.width, box_h);
    frame.render_widget(Clear, rect);
    let title = error_key_hint(app)
        .map_or_else(|| " Error ".to_string(), |hint| format!(" Error ({hint}) "));
    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Danger))
        .style(theme.overlay());
    if lines.is_empty() {
        lines.push(Line::default());
    }
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_error_detail_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    err: &ProtocolError,
    offset: &mut usize,
    theme: &TuiTheme,
) {
    let presented = yunta_render::views::present_error(err);
    let modal_w = ERROR_MODAL_MAX_WIDTH
        .min(area.width.saturating_sub(2))
        .max(28);
    let inner_w = usize::from(modal_w.saturating_sub(2)).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for chunk in hard_wrap_tokens(&presented.problem, inner_w) {
        lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
    }
    if let Some(fix) = &presented.fix {
        lines.push(Line::default());
        for chunk in hard_wrap_tokens(fix, inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.body())));
        }
    }
    lines.push(Line::default());
    for tech_line in presented.technical.copy_text().lines() {
        for chunk in hard_wrap_tokens(tech_line, inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.muted())));
        }
    }
    let modal_h = u16::try_from(lines.len() + 2)
        .unwrap_or(u16::MAX)
        .min(area.height.saturating_sub(2))
        .max(5);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);
    frame.render_widget(Clear, rect);
    let inner_h = usize::from(modal_h.saturating_sub(2));
    let max_scroll = lines.len().saturating_sub(inner_h);
    *offset = (*offset).min(max_scroll);
    let keys = if max_scroll > 0 {
        " j/k scroll  End bottom  E collapse  Esc/X dismiss "
    } else {
        " E collapse  Esc/X dismiss "
    };
    let block = Block::default()
        .title(" Error Details ")
        .title_bottom(Span::styled(keys, theme.tone(Tone::Accent)))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Danger))
        .style(theme.overlay());
    let visible: Vec<_> = lines.into_iter().skip(*offset).take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible).block(block), rect);
}

/// Renders the shared 2-row top cockpit header (`[1] Runs [2] Queue [3] Packs [4] Health [5] Knowledge [6] Initiatives [7] Providers [8] Daemon [t] Inbox [S] Settings`
/// plus connection / revision / stale-notice line).
pub(crate) fn render_cockpit_header(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let w = usize::from(area.width);
    let active_tab = match (app.screen, app.work_tab) {
        (ScreenId::Inbox, _) => "inbox",
        (ScreenId::Runs, WorkTab::Runs) => "runs",
        (ScreenId::Runs, WorkTab::Queue) => "queue",
        (ScreenId::Runs, WorkTab::Initiatives) => "initiatives",
        (ScreenId::Packs, _) => "packs",
        (ScreenId::Health, _) => "health",
        (ScreenId::Knowledge, _) => "knowledge",
        (ScreenId::Providers, _) => "providers",
        (ScreenId::Daemon, _) => "daemon",
        (ScreenId::Migrations, _) => "migrations",
        (ScreenId::Settings, _) => "settings",
        _ => "",
    };

    let tab_span = |key: &str, label: &str, is_active: bool| -> Span<'static> {
        let txt = format!("[{key}] {label}  ");
        if is_active {
            Span::styled(txt, theme.selected())
        } else {
            Span::styled(txt, theme.body())
        }
    };

    let mut nav_spans = vec![
        tab_span("t", "Inbox", active_tab == "inbox"),
        tab_span("1", "Runs", active_tab == "runs"),
        tab_span("2", "Queue", active_tab == "queue"),
        tab_span("3", "Packs", active_tab == "packs"),
        tab_span("4", "Health", active_tab == "health"),
    ];
    if w >= 80 {
        nav_spans.push(tab_span("5", "Knowledge", active_tab == "knowledge"));
        nav_spans.push(tab_span("S", "Settings", active_tab == "settings"));
    }
    let has_pending_migrations = app
        .migrations
        .plan
        .as_ref()
        .is_some_and(|p| !p.items.is_empty());
    let show_mig =
        w >= 118 || active_tab == "migrations" || app.is_in_maintenance() || has_pending_migrations;
    let secondary_min_w = if show_mig { 125 } else { 119 };
    if w >= secondary_min_w {
        nav_spans.push(tab_span("6", "Init", active_tab == "initiatives"));
        nav_spans.push(tab_span("7", "Prov", active_tab == "providers"));
        nav_spans.push(tab_span("8", "Daemon", active_tab == "daemon"));
    }
    if show_mig {
        nav_spans.insert(1, tab_span("M", "Mig", active_tab == "migrations"));
    }
    let nav_line = Line::from(nav_spans);

    let conn_status = if !app.connection.connected {
        format!("Offline {} showing last update", theme.sep())
    } else if app.is_in_maintenance() {
        format!("Maintenance {} M view", theme.sep())
    } else if app.connection.resyncing {
        format!(
            "Resyncing {} rev {}",
            theme.sep(),
            app.connection.last_revision
        )
    } else {
        format!(
            "Connected {} rev {}",
            theme.sep(),
            app.connection.last_revision
        )
    };
    let left_info = if let Some(reason) = app.maintenance_reason() {
        format!("MAINTENANCE: {reason} (M migrations)")
    } else if (!app.connection.connected || app.connection.resyncing)
        && app.connection.detail.is_some()
    {
        app.connection.detail.clone().unwrap_or_default()
    } else if let Some(stale) = &app.connection.stale_notice {
        stale.clone()
    } else if let Some(notice) = &app.notice {
        theme.words(notice)
    } else if let Some(daemon) = &app.daemon_status {
        format!(
            "{} {sep} {} live {sep} {} waiting for an answer",
            app.target_label,
            daemon.live_runs,
            daemon.waiting_runs,
            sep = theme.sep(),
        )
    } else {
        format!("{} {} cockpit", app.target_label, theme.sep())
    };

    let conn_w = display_width(&conn_status);
    let left_budget = w.saturating_sub(conn_w + 2);
    let left_str = pad_to_width(&left_info, left_budget, theme.ellipsis());
    let status_tone = if !app.connection.connected {
        Tone::Danger
    } else if app.is_in_maintenance()
        || app.connection.resyncing
        || app.connection.stale_notice.is_some()
    {
        Tone::Warning
    } else {
        Tone::Muted
    };
    let conn_tone = if !app.connection.connected {
        Tone::Danger
    } else if app.is_in_maintenance() || app.connection.resyncing {
        Tone::Warning
    } else {
        Tone::Success
    };

    let info_line = Line::from(vec![
        Span::styled(left_str, theme.tone(status_tone)),
        Span::raw("  "),
        Span::styled(
            truncate_to_width(&conn_status, w, theme.ellipsis()),
            theme.tone(conn_tone),
        ),
    ]);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);
    if let Some(&r0) = rows.first() {
        frame.render_widget(Paragraph::new(nav_line).style(theme.subtle()), r0);
    }
    if let Some(&r1) = rows.get(1) {
        frame.render_widget(Paragraph::new(info_line).style(theme.canvas()), r1);
    }
}

/// Renders the single bottom status row with mode badge and contextual key hints.
pub(crate) fn render_status_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    mode: &str,
    scope: &str,
    hints: &str,
    theme: &TuiTheme,
) {
    let w = usize::from(area.width);
    let full = format!(" {mode}  {scope}  {hints}");
    let clipped = pad_to_width(&full, w, theme.ellipsis());
    let mode_tag = format!(" {mode} ");
    let mode_w = display_width(&mode_tag).min(w);
    let rest = clipped.get(mode_tag.len()..).unwrap_or("");
    let line = if mode_w < w && clipped.starts_with(&mode_tag) {
        Line::from(vec![
            Span::styled(mode_tag, theme.selected()),
            Span::styled(rest.to_string(), theme.subtle()),
        ])
    } else {
        Line::from(Span::styled(clipped, theme.subtle()))
    };
    frame.render_widget(Paragraph::new(line).style(theme.subtle()), area);
}

/// The cell of the screen at `column` and `row` of `area`.
pub(crate) fn cell_at(area: Rect, column: usize, row: usize) -> Position {
    let cells = |count: usize| u16::try_from(count).unwrap_or(u16::MAX);
    Position::new(
        area.x.saturating_add(cells(column)),
        area.y.saturating_add(cells(row)),
    )
}

/// Renders the bottom row of a screen a person writes in: the mode when it has one, then each key
/// and what it does, in two tones so the keys read apart from the words. A narrow row leaves out
/// its last keys whole, so the first ones a person needs go first.
pub(crate) fn render_key_bar(
    frame: &mut Frame<'_>,
    area: Rect,
    mode: &str,
    hints: &[(&str, &str)],
    theme: &TuiTheme,
) {
    let mode = if mode.is_empty() {
        String::new()
    } else {
        format!(" {mode} ")
    };
    let mut room = usize::from(area.width).saturating_sub(display_width(&mode));
    let mut spans = vec![Span::styled(mode, theme.selected())];
    for (key, words) in hints {
        // Two cells before the key and one before its words.
        let cells = display_width(key) + display_width(words) + 3;
        if cells > room {
            break;
        }
        room -= cells;
        spans.push(Span::styled(
            format!("  {key}"),
            theme.subtle().patch(theme.primary()),
        ));
        spans.push(Span::styled(format!(" {words}"), theme.subtle()));
    }
    // An open list has its keys over the ones of the screen under it.
    spans.push(Span::raw(" ".repeat(room)));
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(theme.subtle()),
        area,
    );
}

fn render_space_which_key(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let grant = app.quick_grant_line().map(|line| format!("g  {line}"));
    let mut entries: Vec<String> = grant.into_iter().collect();
    entries.push("P  Preview prune".to_string());

    let widest = entries.iter().map(|e| display_width(e)).max().unwrap_or(0);
    let popup_w = u16::try_from(widest + 2)
        .unwrap_or(u16::MAX)
        .max(WHICH_KEY_WIDTH)
        .min(area.width.saturating_sub(2));
    let popup_h = u16::try_from(entries.len() + 2)
        .unwrap_or(7)
        .min(area.height.saturating_sub(3));
    let x = area.x + area.width.saturating_sub(popup_w + 1);
    let y = area.y + area.height.saturating_sub(popup_h + 2);
    let popup = Rect::new(x, y, popup_w, popup_h);

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Space ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.overlay());
    let inner_w = usize::from(popup_w.saturating_sub(2));
    let lines: Vec<Line<'static>> = entries
        .into_iter()
        .map(|entry| {
            Line::from(Span::styled(
                pad_to_width(&entry, inner_w, theme.ellipsis()),
                theme.body(),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// The action to confirm, and under it the file it writes when there is one to read first.
fn render_lifecycle_confirm(frame: &mut Frame<'_>, area: Rect, app: &mut TuiApp, theme: &TuiTheme) {
    let Some(confirm) = app.lifecycle_confirm.clone() else {
        return;
    };
    let modal_w = area.width.saturating_sub(4).min(64);
    let inner_w = usize::from(modal_w.saturating_sub(2)).max(16);
    let mut lines: Vec<Line<'static>> = hard_wrap_tokens(&confirm.consequence, inner_w)
        .into_iter()
        .map(|l| Line::from(Span::styled(l, theme.body())))
        .collect();
    let written = app.starter_config().map(|yaml| {
        let rows = yaml
            .lines()
            .flat_map(|line| hard_wrap_tokens(line, inner_w));
        rows.collect::<Vec<_>>()
    });
    let mut keys = "Enter confirm  Esc cancel";
    if let Some(rows) = written {
        // The borders, the row of keys and the empty rows around the file.
        let around = lines.len() + 5;
        let room = usize::from(area.height).saturating_sub(2 + around).max(1);
        let last = rows.len().saturating_sub(room);
        app.starter_config_scroll = app.starter_config_scroll.min(last);
        if last > 0 {
            keys = "Enter confirm  Up/Down scroll  Esc cancel";
        }
        let shown = rows.into_iter().skip(app.starter_config_scroll).take(room);
        lines.push(Line::default());
        lines.extend(shown.map(|row| Line::from(Span::styled(row, theme.muted()))));
        lines.push(Line::default());
    }
    let modal_h = u16::try_from(lines.len() + 3)
        .unwrap_or(6)
        .min(area.height.saturating_sub(2));
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    frame.render_widget(Clear, rect);
    let title = format!(
        " {} ",
        truncate_to_width(&confirm.title, inner_w, theme.ellipsis())
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.tone(Tone::Warning))
        .style(theme.overlay());
    lines.push(Line::from(Span::styled(
        truncate_to_width(keys, inner_w, theme.ellipsis()),
        theme.tone(Tone::Warning),
    )));
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn render_too_small_guard(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let w = usize::from(area.width);
    let msg = format!(
        "Terminal too small ({}x{}). Resize to at least {MIN_FULL_COLS}x{MIN_FULL_ROWS}.",
        area.width, area.height
    );
    let mut lines: Vec<Line<'static>> = hard_wrap_tokens(&msg, w.max(1))
        .into_iter()
        .map(|l| Line::from(Span::styled(l, theme.tone(Tone::Warning))))
        .collect();
    if app.lifecycle_confirm.is_some()
        || app.migrations.confirm.is_some()
        || (app.run_screens.shown()).is_some_and(|screen| screen.confirmation().is_some())
    {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "Confirmation blocked until viewport fits.",
                w,
                theme.ellipsis(),
            ),
            theme.tone(Tone::Danger),
        )));
    }
    frame.render_widget(Paragraph::new(lines).style(theme.canvas()), area);
}
