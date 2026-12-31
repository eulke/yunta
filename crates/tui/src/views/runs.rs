//! Inbox and Runs share a queue and a selection preview. Only the highlighted case
//! gets a detailed inspection. The list stays in view while the preview moves
//! below it on narrow terminals. Delivery and initiatives use the same shell.
//!
//! A row starts with the sign of its case. Its word stands at the other side only where the heading
//! over it does not say the same, and always in the row under the cursor, whose sign has no weight
//! of its own on a terminal with no color.

use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::breakdown::{counted, Breakdown};
use yunta_domain::event::{DecisionKind, RunStatus};
use yunta_domain::id::{NodePath, Timestamp};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::meter::Meter;
use yunta_domain::relay::Figure;
use yunta_domain::spend::Measure;
use yunta_domain::visits::VisitsSign;
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::usage::LimitReachedView;
use yunta_protocol::views::{DecisionSummaryView, NodeFailureView, RunView, StepStanding};
use yunta_render::mark::{step_word, tone_of};
use yunta_render::next_model::same_model_button;
use yunta_render::relay::{conversation_of, role_of};
use yunta_render::views::{
    checks_failed, decision_kind_label, how_it_failed, review_reports_of, run_mark, run_word,
    stop_reason_label, RunGroup,
};

use super::figure::{rows, Inks};
use super::text_box::wrapped;
use super::totals;
use crate::geometry::{display_width, hard_wrap_tokens, pad_to_width, truncate_to_width};
use crate::inbox::{Row, Section};
use crate::state::{ScreenId, TuiApp, WorkTab, MIN_FULL_COLS};
use crate::theme::TuiTheme;
use crate::views::{
    compact_target, render_canonical_dag_lines, render_cockpit_header, render_status_bar, usage,
};

/// At 80 cells both a two-line case and a complete run identifier fit side by side.
const SIDE_SPLIT_MIN_COLS: u16 = 80;

/// The cells a fact's name takes: the longest one and two spaces.
const FIELD_CELLS: usize = 10;

/// The part of a row that its word may take, so that the id and the workflow are always there.
const WORD_PART: usize = 2;

/// The cells between a summary and what is counted apart from it.
const APART: usize = 4;

/// The cells before the second line of a case: under the first letter of its name.
const UNDER_NAME: usize = 4;

/// The cells of a bar in the list: enough to see how much of the limit is left, and it leaves the
/// rest of the row to what the run is.
const LIST_BAR: usize = 10;

/// The fewest cells what a run is keeps beside its bar: `The run reached its limit.` whole.
const FEWEST_WORDS: usize = UNDER_NAME + 26;

/// The rows from which a detail has room for the bar of what the run used and its parts.
const DETAIL_BAR_ROWS: u16 = 14;

/// The cells of a decision's id where there is no room for all of it: its last ones tell the
/// decisions of a run apart.
const SHORT_DECISION_CELLS: usize = 6;

pub(crate) fn render_inbox(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    if app.practice_prompt {
        render_practice(frame, area, app, theme);
        return;
    }
    let inbox = app.inbox();
    let needs_you = match inbox.cases.total() {
        0 => "Nothing needs your action".to_string(),
        cases => counted(
            cases as usize,
            "case needs your attention",
            "cases need your attention",
        ),
    };
    let mut summary = vec![Span::styled(needs_you, theme.muted())];
    for part in totals::beside_needs_you(&inbox.cases) {
        let sep = format!(" {} ", theme.sep());
        summary.push(Span::styled(sep, theme.muted()));
        summary.extend(totals::part(part, theme));
    }
    let apart = (inbox.stopped_by_a_person > 0).then(|| {
        let runs = counted(inbox.stopped_by_a_person, "run", "runs");
        format!("{runs} stopped by a person")
    });
    let summary = Summary {
        says: summary,
        apart,
    };
    render_queue(
        frame,
        area,
        app,
        theme,
        summary,
        &inbox.rows,
        inbox.selected,
    );
}

/// What stands beside the title of a list.
struct Summary {
    says: Vec<Span<'static>>,
    /// Counted apart from the rest. It gives way where there is no room for it, because the list
    /// has a heading for it.
    apart: Option<String>,
}

impl Summary {
    /// In exactly `width` cells.
    fn in_cells(self, width: usize, theme: &TuiTheme) -> Vec<Span<'static>> {
        let cells = |spans: &[Span<'_>]| spans.iter().map(Span::width).sum::<usize>();
        let mut spans = self.says;
        if let Some(apart) = self.apart {
            if cells(&spans) + APART + display_width(&apart) <= width {
                spans.push(Span::raw(" ".repeat(APART)));
                spans.push(Span::styled(apart, theme.muted()));
            }
        }
        while cells(&spans) > width {
            let over = cells(&spans) - width;
            let Some(last) = spans.pop() else { break };
            let left = last.width().saturating_sub(over);
            if left > 0 {
                let words = truncate_to_width(&last.content, left, theme.ellipsis());
                spans.push(Span::styled(words, last.style));
            }
        }
        spans.push(Span::raw(" ".repeat(width.saturating_sub(cells(&spans)))));
        spans
    }
}

fn render_practice(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    queue_header(frame, header, app, "Practice", theme);
    let body = body.inner(Margin {
        horizontal: (area.width / 12).clamp(2, 12),
        vertical: 2,
    });
    let mut lines = vec![
        Line::styled("First run  /  Practice project", theme.primary()),
        Line::default(),
        Line::styled(
            "1  Check README.md    2  Decide    3  Verify",
            theme.tone(Tone::Accent),
        ),
        Line::default(),
    ];
    let action = if let Some(root) = &app.practice {
        for text in [
            "Create a separate Git repository and commit these files".to_string(),
            format!("  {}",root.display()),
            "  README.md".into(),
            "  .yunta/config.yaml".into(),
            "  .yunta/workflows/intro.yaml".into(),
            String::new(),
            "The workflow checks for a nonempty README and waits for your decision. Accept or check again, then verify the receipt.".into(),
            "No AI provider required. The local daemon keeps the run history.".into(),
        ] {
            lines.extend(hard_wrap_tokens(&text,usize::from(body.width)).into_iter().map(|l|Line::styled(l,theme.body())));
        }
        if app.can_practice() {
            key_line(&[("Enter", "Create and run"), ("Esc", "Cancel")], theme)
        } else {
            Line::styled(
                "Check access and connection. Esc returns to Inbox.",
                theme.tone(Tone::Warning),
            )
        }
    } else {
        Line::styled("Starting practice...  Esc returns to Inbox.", theme.muted())
    };
    frame.render_widget(Paragraph::new(lines), body);
    frame.render_widget(Paragraph::new(action).style(theme.subtle()), footer);
}

fn render_runs(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let rows: Vec<_> = app
        .visible_runs()
        .into_iter()
        .map(|run| app.run_row(run))
        .collect();
    let selected = rows
        .iter()
        .position(|row| Some(&row.run.id) == app.selected_run_id.as_ref())
        .unwrap_or(0);
    let scope = if app.show_all_runs { "All" } else { "Active" };
    let toggle = if app.show_all_runs {
        "Active only"
    } else {
        "Show all"
    };
    let summary = format!("{scope} {}/{}  a {toggle}", rows.len(), app.runs.len());
    let summary = Summary {
        says: vec![Span::styled(summary, theme.muted())],
        apart: None,
    };
    render_queue(frame, area, app, theme, summary, &rows, selected);
}

fn queue_header(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, title: &str, theme: &TuiTheme) {
    let w = usize::from(area.width);
    let (state, tone) = if !app.connection.connected {
        ("Offline", Tone::Danger)
    } else if app.connection.resyncing {
        ("Resyncing", Tone::Warning)
    } else if app.is_in_maintenance() {
        ("Maintenance", Tone::Warning)
    } else {
        ("Connected", Tone::Muted)
    };
    let role = match app.connected_role {
        Some(Role::Admin) => " Admin",
        Some(Role::Approver) => " Approver",
        Some(Role::Runner) => " Runner",
        Some(Role::Viewer) => " Viewer",
        Some(Role::Worker) => " Worker",
        Some(Role::BridgeRelay) => " Bridge relay",
        Some(Role::Deployer) => " Deployer",
        None => "",
    };
    let trailing = format!("{role}  {state}   ? Keys  ");
    let name = format!("  yunta  / {title}");
    let target_width = w
        .saturating_sub(display_width(&name) + display_width(&trailing) + 2)
        .min(display_width(&app.target_label));
    let nav = Line::from(vec![
        Span::styled(
            pad_to_width(
                &name,
                w.saturating_sub(target_width + display_width(&trailing)),
                theme.ellipsis(),
            ),
            theme.primary(),
        ),
        Span::styled(
            truncate_to_width(&app.target_label, target_width, theme.ellipsis()),
            theme.muted(),
        ),
        Span::styled(role, theme.muted()),
        Span::styled(format!("  {state}"), theme.tone(tone)),
        Span::styled("   ? Keys  ", theme.tone(Tone::Accent)),
    ]);
    frame.render_widget(Paragraph::new(nav).style(theme.subtle()), area);
}

fn key_line(hints: &[(&'static str, &'static str)], theme: &TuiTheme) -> Line<'static> {
    Line::from(
        hints
            .iter()
            .flat_map(|(key, label)| {
                [
                    Span::styled(*key, theme.tone(Tone::Accent)),
                    Span::styled(format!(" {label}  "), theme.body()),
                ]
            })
            .collect::<Vec<_>>(),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_queue(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    theme: &TuiTheme,
    summary: Summary,
    rows: &[Row<'_>],
    selected: usize,
) {
    let inbox = app.screen == ScreenId::Inbox;
    let title = if inbox { "Inbox" } else { "Runs" };
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);
    queue_header(frame, header, app, title, theme);
    let wide = area.width >= SIDE_SPLIT_MIN_COLS;
    let body = body.inner(Margin {
        horizontal: (area.width / 26).clamp(1, 8),
        vertical: u16::from(area.height >= 28),
    });
    let w = usize::from(body.width);
    let mut lines = Vec::new();
    let filter = if app.filter_active {
        "Esc undo"
    } else if !app.run_filter.is_empty() {
        "Esc clear"
    } else {
        "/ Filter"
    };
    let lead = format!("{title}  ");
    let room = w.saturating_sub(lead.len() + filter.len() + 1);
    let mut head = vec![Span::styled(lead, theme.primary())];
    head.extend(summary.in_cells(room, theme));
    head.push(Span::styled(format!(" {filter}"), theme.tone(Tone::Accent)));
    lines.push(Line::from(head));
    if let Some(error) = super::error_summary_rows(app, w) {
        for chunk in error {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Danger))));
        }
    } else if let Some(reason) = app.maintenance_reason() {
        for chunk in hard_wrap_tokens(&format!("{reason}  M migrations"), w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
    } else if let Some(stale) = &app.connection.stale_notice {
        for chunk in hard_wrap_tokens(stale, w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
    } else if !app.connection.connected || app.connection.resyncing {
        let msg = match &app.connection.detail {
            Some(detail) => format!("{detail} Showing last update. Press r to refresh."),
            None => "Showing last update. Press r to refresh.".to_string(),
        };
        let tone = if !app.connection.connected {
            Tone::Danger
        } else {
            Tone::Warning
        };
        for chunk in hard_wrap_tokens(&msg, w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(tone))));
        }
    } else if let Some(notice) = &app.notice {
        for chunk in hard_wrap_tokens(&theme.words(notice), w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
    }
    if app.filter_active || !app.run_filter.is_empty() {
        let query = if app.filter_active {
            let (before, after) = app.run_filter.split_at_cursor();
            format!("/ {before}|{after}")
        } else {
            format!("/ {}", app.run_filter.as_str())
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(&query, w, theme.ellipsis()),
            theme.tone(Tone::Accent),
        )));
    }

    let [summary_area, rest] = Layout::vertical([
        Constraint::Length(u16::try_from(lines.len()).unwrap_or(1)),
        Constraint::Fill(1),
    ])
    .areas(body);
    frame.render_widget(Paragraph::new(lines), summary_area);
    let list_w = body.width / 2 - body.width / 25;
    let width = if wide { list_w - 1 } else { body.width };
    let list = QueueList {
        rows,
        selected,
        inbox,
        compact: !wide && rows.len() > 2,
        bars: area.width >= MIN_FULL_COLS,
        width: usize::from(width),
        now: app.now,
        theme,
    };
    let (mut list, cursor) = list.lines();
    let filters = !app.run_filter.is_empty();
    if list.is_empty() {
        let empty = if filters {
            "No matching runs. Esc clears the filter."
        } else if app.runs.is_empty() && !app.can(Method::RunStart) {
            "No runs yet. Press r to refresh."
        } else if app.runs.is_empty() {
            "No runs yet. Press s to start one."
        } else if inbox {
            "Inbox clear. Press 1 to browse runs."
        } else {
            "No active runs. Press a to show history."
        };
        list.extend(
            hard_wrap_tokens(empty, usize::from(width))
                .into_iter()
                .map(|l| Line::styled(l, theme.body())),
        );
    }
    let grid_h = if wide && inbox {
        u16::try_from(list.len())
            .unwrap_or(u16::MAX)
            .saturating_add(4)
            .max(15)
    } else {
        rest.height
    };
    let [grid, hint] = Layout::vertical([
        Constraint::Length(grid_h.min(rest.height.saturating_sub(2))),
        Constraint::Fill(1),
    ])
    .areas(rest);
    let block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_set(theme.border_set())
        .border_style(theme.border(false));
    let inside = block.inner(grid);
    frame.render_widget(block, grid);
    let [list_area, preview_area] = if wide {
        Layout::horizontal([Constraint::Length(list_w), Constraint::Fill(1)]).areas(inside)
    } else {
        Layout::vertical([
            Constraint::Length(
                (inside.height / 2)
                    .min(8)
                    .min(u16::try_from(list.len()).unwrap_or(u16::MAX)),
            ),
            Constraint::Fill(1),
        ])
        .areas(inside)
    };
    let offset = compute_cursor_window(list.len(), cursor, usize::from(list_area.height));
    frame.render_widget(
        Paragraph::new(list.into_iter().skip(offset).collect::<Vec<_>>()),
        list_area,
    );
    let divider = Block::default()
        .borders(if wide { Borders::LEFT } else { Borders::TOP })
        .border_style(theme.border(false))
        .border_set(theme.border_set());
    let preview = divider.inner(preview_area).inner(Margin {
        horizontal: if wide { 2 } else { 0 },
        vertical: u16::from(wide && preview_area.height >= 12),
    });
    frame.render_widget(divider, preview_area);
    if let Some(row) = rows.get(selected) {
        render_inspector(frame, preview, app, *row, theme);
    } else {
        let guidance = if filters {
            "Search by ID, workflow, step, status, project or work item."
        } else if app.can(Method::RunStart) {
            "New run
Write what you need, pick a workflow and start.

7 Providers    S Settings"
        } else {
            "Read only
Ask a project operator to start a run."
        };
        frame.render_widget(
            Paragraph::new(guidance)
                .wrap(ratatui::widgets::Wrap { trim: true })
                .style(theme.muted()),
            preview,
        );
    }
    let help = if app.practice.is_some() && app.can_practice() && inbox {
        key_line(
            &[
                ("g", "Try a first run"),
                ("", "Local practice without a provider"),
            ],
            theme,
        )
    } else if inbox {
        key_line(
            &[("r", "Refresh"), ("7", "Providers"), ("S", "Settings")],
            theme,
        )
    } else {
        key_line(
            &[
                ("Space", "Actions"),
                ("2", "Delivery"),
                ("6", "Initiatives"),
            ],
            theme,
        )
    };
    frame.render_widget(Paragraph::new(help), hint);
    let keys = if app.filter_active {
        key_line(
            &[("Enter", "Apply"), ("Esc", "Undo"), ("Ctrl+U", "Clear")],
            theme,
        )
    } else if app.space_chord {
        key_line(&[("Space", "Actions"), ("Esc", "Cancel")], theme)
    } else {
        let switch = if inbox { ("1", "Runs") } else { ("i", "Inbox") };
        let mut keys = rows
            .get(selected)
            .map(|r| row_actions(r, app, inbox))
            .unwrap_or_default();
        keys.extend([
            ("j/k", "Move"),
            if app.can(Method::RunStart) {
                ("s", "New run")
            } else {
                ("r", "Refresh")
            },
            switch,
            (":", "Jump"),
            ("q", "Quit"),
        ]);
        key_line(&keys, theme)
    };
    frame.render_widget(Paragraph::new(keys).style(theme.subtle()), footer);
}

fn short_decision_id(id: &yunta_domain::id::DecisionId) -> &str {
    let raw = id.as_str();
    raw.get(raw.len().saturating_sub(SHORT_DECISION_CELLS)..)
        .unwrap_or(raw)
}

fn row_actions(row: &Row<'_>, app: &TuiApp, inbox: bool) -> Vec<(&'static str, &'static str)> {
    let run = row.run;
    let mut actions = if inbox && row.decision.is_some() {
        let action = if row.section == Section::ReadOnly {
            "Inspect"
        } else if row
            .decision
            .is_some_and(|d| d.kind == DecisionKind::Failure)
        {
            "Review failure"
        } else {
            "Review decision"
        };
        vec![("Enter", action)]
    } else if inbox && row.section == Section::Receipt {
        vec![("Enter", "Receipt"), ("v", "Verify")]
    } else {
        let mut actions = vec![("Enter", "Open")];
        if row.decision.is_some() {
            actions.push(("d", "Review"));
        } else if run.status == RunStatus::Stopped && app.can(Method::RunResume) {
            actions.push(("u", same_model_button(run)));
        } else if run.status.goes_on_by_itself() && app.can(Method::RunStop) {
            actions.push(("x", "Stop"));
        }
        actions
    };
    if !app.connection.connected || app.connection.resyncing || app.is_in_maintenance() {
        actions.retain(|(k, _)| !matches!(*k, "x" | "u" | "v"));
    }
    actions
}

/// The cases of a list, under the heading of each group.
struct QueueList<'a> {
    rows: &'a [Row<'a>],
    selected: usize,
    /// Inbox groups by what the reader can do, and Runs by how a run stands.
    inbox: bool,
    /// Only the row under the cursor has its second line.
    compact: bool,
    /// Whether the terminal is wide enough for a bar beside an amount.
    bars: bool,
    width: usize,
    now: Timestamp,
    theme: &'a TuiTheme,
}

/// The cells at the end of a row for what each run used, whose amounts line up at their end.
#[derive(Clone, Copy)]
struct UsageColumns {
    /// A bar and what keeps it apart from the amount. None where there is no room for bars.
    bar: usize,
    amount: usize,
}

impl QueueList<'_> {
    /// Its lines, and the one the cursor is on.
    fn lines(&self) -> (Vec<Line<'static>>, Option<usize>) {
        let columns = self.usage_columns();
        let mut lines = Vec::new();
        let mut cursor = None;
        let mut at = 0;
        let together = |one: &Row<'_>, next: &Row<'_>| self.heading(one) == self.heading(next);
        for group in self.rows.chunk_by(together) {
            lines.extend(
                group
                    .first()
                    .map(|row| self.title(self.heading(row), group)),
            );
            for row in group {
                if at == self.selected {
                    cursor = Some(lines.len());
                }
                lines.extend(self.case(row, at == self.selected, columns));
                at += 1;
            }
        }
        (lines, cursor)
    }

    /// Wide enough for the widest amount of the list.
    fn usage_columns(&self) -> UsageColumns {
        let meters = || self.rows.iter().filter_map(|row| self.meter(row));
        let figures = meters().map(|meter| usage::cells(&usage::figure(meter, self.theme)));
        let amount = figures.max().map_or(0, |cells| cells + usage::GAP);
        let bar = LIST_BAR + usage::GAP;
        let has_bars = self.bars && meters().any(|meter| meter.bar.is_some());
        let fits = self.width >= FEWEST_WORDS + bar + amount;
        UsageColumns {
            bar: if has_bars && fits { bar } else { 0 },
            amount,
        }
    }

    fn heading(&self, row: &Row<'_>) -> &'static str {
        if self.inbox {
            row.section.says()
        } else {
            RunGroup::of(row.run).says()
        }
    }

    /// `Needs you 7  ✕ 3 failed`. Inbox counts its cases beside its own title.
    fn title(&self, heading: &str, rows: &[Row<'_>]) -> Line<'static> {
        let theme = self.theme;
        if self.inbox {
            return Line::styled(heading.to_string(), theme.muted());
        }
        let total = Breakdown::of(rows.iter().map(|row| row.mark));
        let title = format!("{heading} {}", total.total());
        let mut title = vec![Span::styled(title, theme.muted())];
        if let Some(failed) = totals::failed(&total) {
            title.push(Span::raw("  "));
            title.extend(totals::part(failed, theme));
        }
        Line::from(title)
    }

    /// What the row shows an amount of. A case of the Inbox is about the limit it reached, which
    /// can be the project's or one step's.
    fn meter<'r>(&self, row: &Row<'r>) -> Option<&'r Meter> {
        let reached = row.limit_reached().filter(|_| self.inbox);
        let reached = reached.and_then(|limit| limit.meter.as_ref());
        reached.or(row.run.usage.meter.as_ref())
    }

    /// The bar and the amount of `row` in the cells of `columns`.
    fn spent(&self, row: &Row<'_>, columns: UsageColumns) -> Vec<Span<'static>> {
        let theme = self.theme;
        let meter = self.meter(row);
        let bar = meter.filter(|_| columns.bar > 0);
        let mut spans = bar.map_or_else(Vec::new, |meter| usage::bar(meter, LIST_BAR, theme));
        let amount = meter.map_or_else(Vec::new, |meter| usage::figure(meter, theme));
        let taken = usage::cells(&spans) + usage::cells(&amount);
        let blank = (columns.bar + columns.amount).saturating_sub(taken);
        spans.push(Span::raw(" ".repeat(blank)));
        spans.extend(amount);
        spans
    }

    fn case(&self, row: &Row<'_>, active: bool, columns: UsageColumns) -> Vec<Line<'static>> {
        let theme = self.theme;
        let run = row.run;
        let id = run
            .target
            .as_ref()
            .and_then(|t| t.work_item.as_deref())
            .unwrap_or_else(|| run.id.short_id());
        let one_line = self.compact && !active;
        let mut name = format!(" {id}  {}", run.workflow);
        if one_line {
            if let Some(d) = row.decision {
                name.push_str(&format!(" / {}", d.node));
            }
        }
        let style = if active {
            theme.selected()
        } else {
            theme.body()
        };
        let on_the_row = |mut spans: Vec<Span<'static>>| {
            for span in spans.iter_mut().filter(|_| active) {
                span.style = style.patch(span.style);
            }
            spans
        };
        let heading = self.heading(row);
        // The headings over what waits say for whom, and `Stopped by a person` says who did it.
        let waits = row.decision.is_some() && row.mark == Mark::NeedsYou;
        let is_said = waits
            || row.mark == Mark::Running
            || heading.to_ascii_lowercase().starts_with(row.word);
        let word = if active || !is_said { row.word } else { "" };
        let mut word = truncate_to_width(word, self.width / WORD_PART, theme.ellipsis());
        if !word.is_empty() {
            word = format!(" {word} ");
        }
        // In one line the amount goes before the word, where the names of the run end.
        let beside = if one_line {
            self.spent(row, UsageColumns { bar: 0, ..columns })
        } else {
            Vec::new()
        };
        let cursor = if active { theme.cursor_glyph() } else { " " };
        let before = format!("{cursor} ");
        let sign = theme.glyph(row.mark);
        let used = display_width(&before) + display_width(sign);
        let after = usage::cells(&beside) + display_width(&word);
        let room = self.width.saturating_sub(used + after);
        let mut first = vec![
            Span::styled(before, style),
            Span::styled(sign, style.patch(theme.sign(row.mark))),
            Span::styled(pad_to_width(&name, room, theme.ellipsis()), style),
        ];
        first.extend(on_the_row(beside));
        first.push(Span::styled(
            word,
            style.patch(theme.tone(tone_of(row.mark))),
        ));
        let mut lines = vec![Line::from(first)];
        if !one_line {
            // Only a bar needs the amounts in a column. Without one each row keeps for its words
            // all that its own amount leaves.
            let columns = if columns.bar > 0 {
                columns
            } else {
                let amount = self.meter(row).map(|meter| usage::figure(meter, theme));
                UsageColumns {
                    bar: 0,
                    amount: amount.map_or(0, |amount| usage::cells(&amount) + 1),
                }
            };
            let beside = self.spent(row, columns);
            // The words end a cell before what stands beside them.
            let room = self.width.saturating_sub(usage::cells(&beside) + 1);
            let about = self.about(row, room.saturating_sub(UNDER_NAME));
            let about = format!("{}{about}", " ".repeat(UNDER_NAME));
            let about = format!("{} ", pad_to_width(&about, room, theme.ellipsis()));
            let mut second = vec![Span::styled(
                about,
                if active { style } else { theme.muted() },
            )];
            second.extend(on_the_row(beside));
            lines.push(Line::from(second));
        }
        lines
    }
    /// The second line of a case: the limit it reached, what is asked, or what the run is for. It
    /// says as much of a limit and of a failure as `room` takes whole.
    fn about(&self, row: &Row<'_>, room: usize) -> String {
        let theme = self.theme;
        let run = row.run;
        if let Some(limit) = row.limit_reached() {
            let again = crate::inbox::starts_again(limit, self.now);
            let again = again.map_or_else(String::new, |again| format!(" {again}"));
            let (title, whole) = (&limit.title, limit.in_a_line());
            let ways = [
                format!("{whole}.{again}"),
                format!("{title}.{again}"),
                whole,
            ];
            let mut fit = ways.into_iter().filter(|says| display_width(says) <= room);
            return fit.next().unwrap_or_else(|| title.clone());
        }
        if let Some(d) = row.decision {
            if let Some(checks) = checks_failed(&d.node, d.about_the_checks) {
                return checks;
            }
            let step = step_with_visits(&d.node, sign_of_step(run, &d.node), theme);
            if d.kind == DecisionKind::Failure {
                let failed = failure_of(run, &d.node);
                let failed = failed.map(|failure| theme.words(&how_it_failed(failure)));
                let failed = failed.unwrap_or_else(|| decision_kind_label(d.kind).to_string());
                let sep = format!(" {} ", theme.sep());
                let whole = format!("{step}{sep}{failed}");
                // The code it ended with gives way before the rest is cut.
                match whole.rsplit_once(&sep) {
                    Some((shorter, _)) if display_width(&whole) > room && shorter != step => {
                        shorter.to_owned()
                    }
                    _ => whole,
                }
            } else {
                let asks = run.request.as_deref();
                format!("{step}  {}", asks.unwrap_or(decision_kind_label(d.kind)))
            }
        } else if let Some(request) = &run.request {
            request.clone()
        } else if let Some(reason) = &run.stop_reason {
            format!("Stopped by {}", stop_reason_label(reason))
        } else {
            let project = run.project.as_deref().unwrap_or(run.id.short_id());
            format!("{project}  rev {}", run.revision)
        }
    }
}

/// The name of a step, and its visits once the run had to come back to it: `upload ↻ 4`.
fn step_with_visits(node: &NodePath, sign: Option<&VisitsSign>, theme: &TuiTheme) -> String {
    match sign {
        Some(sign) => format!("{node} {}", theme.visits(sign.total)),
        None => node.to_string(),
    }
}

fn sign_of_step<'a>(run: &'a RunView, node: &NodePath) -> Option<&'a VisitsSign> {
    let mut steps = run.route.nodes.iter();
    steps.find(|step| step.path == *node)?.sign.as_ref()
}

fn failure_of<'a>(run: &'a RunView, node: &NodePath) -> Option<&'a NodeFailureView> {
    let mut last_first = run.failures.iter().rev();
    last_first.find(|failure| failure.node == *node)
}

/// What the panel says of a run, each fact behind its name.
struct Facts<'a> {
    lines: Vec<Line<'static>>,
    width: usize,
    theme: &'a TuiTheme,
}

impl Facts<'_> {
    fn add(&mut self, label: &str, text: String, tone: Tone) {
        let field = Self::field(label);
        let room = self.width.saturating_sub(field.len());
        let text = truncate_to_width(&text, room, self.theme.ellipsis());
        self.lines.push(Line::from(vec![
            Span::styled(field, self.theme.muted()),
            Span::styled(text, self.theme.tone(tone)),
        ]));
    }

    /// The models of `figure`, in as many rows as they need.
    fn add_models(&mut self, label: &str, figure: &Figure) {
        let mut field = Self::field(label);
        let room = self.width.saturating_sub(field.len());
        for mut row in rows(figure, room, Inks::of(self.theme), self.theme) {
            let under = " ".repeat(field.len());
            let before = std::mem::replace(&mut field, under);
            row.spans
                .insert(0, Span::styled(before, self.theme.muted()));
            self.lines.push(row);
        }
    }

    /// What the run used of its limit, and what it is made of where there is room for more than
    /// one row.
    fn add_usage(&mut self, meter: &Meter, roomy: bool) {
        let theme = self.theme;
        let field = Self::field(match meter.measure {
            Measure::Cost => "Cost",
            Measure::Tokens => "Used",
        });
        let room = self.width.saturating_sub(field.len());
        let mut rows = usage::whole(meter, room, theme);
        if roomy {
            let parts = usage::made_of(meter);
            let parts = parts.map_or_else(Vec::new, |parts| wrapped(&parts, room));
            rows.extend((parts.into_iter()).map(|row| Line::styled(row, theme.muted())));
        } else {
            rows.truncate(1);
        }
        self.add_rows(field, rows);
    }

    /// Who reached `limit`, how far it got, and when it starts again if nobody raises it.
    fn add_limit(&mut self, limit: &LimitReachedView, now: Timestamp) {
        let field = Self::field("Stopped");
        let room = self.width.saturating_sub(field.len());
        let again = crate::inbox::starts_again(limit, now);
        let (warning, body) = (self.theme.tone(Tone::Warning), self.theme.body());
        let title = wrapped(&format!("{}.", limit.title), room).into_iter();
        let says = [Some(format!("{}.", limit.says)), again];
        let says = says.into_iter().flatten().flat_map(|it| wrapped(&it, room));
        let rows = title
            .map(|row| (row, warning))
            .chain(says.map(|row| (row, body)));
        let rows = rows.map(|(row, ink)| Line::from(Span::styled(row, ink)));
        self.add_rows(field, rows);
    }

    /// `rows` after the name of their field, which only the first one says.
    fn add_rows(&mut self, mut field: String, rows: impl IntoIterator<Item = Line<'static>>) {
        let under = " ".repeat(field.len());
        for mut row in rows {
            let before = std::mem::replace(&mut field, under.clone());
            row.spans
                .insert(0, Span::styled(before, self.theme.muted()));
            self.lines.push(row);
        }
    }

    fn field(label: &str) -> String {
        if label.is_empty() {
            String::new()
        } else {
            format!("{label:<FIELD_CELLS$}")
        }
    }
}

fn render_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    row: Row<'_>,
    theme: &TuiTheme,
) {
    let run = row.run;
    let w = usize::from(area.width);
    let inbox = app.screen == ScreenId::Inbox;
    let sep = theme.sep();
    let target = run
        .target
        .as_ref()
        .map(compact_target)
        .or_else(|| run.project.clone())
        .unwrap_or_else(|| app.target_label.clone());
    let mut facts = Facts {
        lines: Vec::new(),
        width: w,
        theme,
    };
    facts.add(
        "",
        format!(
            "{}  {} {sep} rev {}",
            run.workflow,
            run.id.short_id(),
            run.revision
        ),
        Tone::Strong,
    );
    if let Some(d) = row.decision {
        facts.add(
            "",
            format!(
                "{target} / {} {sep} {}",
                step_with_visits(&d.node, sign_of_step(run, &d.node), theme),
                decision_kind_label(d.kind)
            ),
            Tone::Muted,
        );
    } else {
        facts.add("", format!("{target} {sep} {}", run_word(run)), Tone::Muted);
    }
    let checks = |d: &DecisionSummaryView| checks_failed(&d.node, d.about_the_checks);
    if let Some(checks) = row.decision.and_then(checks) {
        facts.add("", checks, Tone::Danger);
    } else if let Some(d) = row.decision {
        // The line above names the step.
        let failed = (d.kind == DecisionKind::Failure).then(|| failure_of(run, &d.node));
        if let Some(failure) = failed.flatten() {
            facts.add("", theme.words(&how_it_failed(failure)), Tone::Danger);
        }
    } else if let Some(failure) = run.failures.last() {
        let step = step_with_visits(&failure.node, failure.sign.as_ref(), theme);
        let says = format!("{step} {sep} {}", theme.words(&how_it_failed(failure)));
        facts.add("", says, Tone::Danger);
    }
    if let Some(limit) = row.limit_reached() {
        facts.add_limit(limit, app.now);
    }
    if let Some(d) = row.decision {
        let open = run.findings.iter().filter(|f| !f.settled).count();
        let notes = counted(d.note_count, "note", "notes");
        facts.add("Review", notes, Tone::Default);
        if let Some(finding) = run.findings.iter().find(|f| !f.settled) {
            facts.add(
                "Findings",
                format!("{open} open {sep} {}", finding.summary),
                Tone::Warning,
            );
        }
        if row.section == Section::ReadOnly {
            facts.add(
                "Access",
                "Read only. Ask an approver.".into(),
                Tone::Warning,
            );
        }
        let mut steps = run.route.steps().rev();
        if let Some(step) = steps.find(|it| it.standing == StepStanding::Done && it.path != d.node)
        {
            facts.add("Complete", step.path.to_string(), Tone::Success);
        }
        let decision = if w < FIELD_CELLS + d.id.as_str().len() {
            short_decision_id(&d.id)
        } else {
            d.id.as_str()
        };
        facts.add("Decision", decision.to_string(), Tone::Muted);
    } else if let Some(reason) = &run.stop_reason {
        if run.limit_reached.is_none() {
            let tone = tone_of(run_mark(run));
            facts.add("Stopped", stop_reason_label(reason).into(), tone);
        }
        facts.add("Base", run.base_sha.clone(), Tone::Muted);
    } else if let Some(digest) = &run.receipt {
        let verdict = match app.verification(run) {
            Some(report) if report.ok => "Verified",
            Some(_) => "Invalid",
            None => "Receipt",
        };
        facts.add(verdict, digest.to_string(), Tone::Default);
    } else if let Some(active) = run.sessions.iter().find(|s| s.active) {
        if let Some(talk) = conversation_of(&run.sessions, &active.id) {
            let role = role_of(&talk);
            let who = crate::theme::with_agent_profile(
                role,
                Some(role),
                &active.agent_profile,
                active.icon,
            );
            let session = format!("{} / {who}", talk.first().node);
            facts.add("Session", theme.words(&session), Tone::Default);
            facts.add_models("Model", &talk.figure());
        }
    }
    if let Some(meter) = &run.usage.meter {
        facts.add_usage(meter, area.height >= DETAIL_BAR_ROWS);
    }
    if let Some(follows) = &run.follows {
        facts.add("Follows", follows.run.to_string(), Tone::Muted);
    }
    if let Some(req) = &run.request {
        for chunk in hard_wrap_tokens(req, w).into_iter().take(2) {
            facts.add("", chunk, Tone::Default);
        }
    }
    let mut lines = facts.lines;
    if !inbox {
        if let Some(target) = &run.target {
            lines.extend(super::target_lines(target, w, theme));
            if !target.changed_paths.is_empty() || !target.rejected_paths.is_empty() {
                // by hand: whether what the audit saw reached a branch
                let state = if run.outcome == Some(yunta_domain::event::RunOutcome::Delivered) {
                    "observed"
                } else {
                    "not delivered"
                };
                lines.push(Line::styled(
                    format!(
                        "Audited paths ({state}): {}, {} rejected",
                        target.changed_paths.len(),
                        target.rejected_paths.len()
                    ),
                    theme.muted(),
                ));
            }
        }
        let reports = review_reports_of(run);
        if reports.total() > 0 {
            let mut reviews = vec![Span::styled("Reviews  ", theme.muted())];
            reviews.extend(totals::filled(&reports, theme));
            lines.push(Line::from(reviews));
        }
        // A clipped graph can hide the selected gate or half of an edge.
        let room = usize::from(area.height).saturating_sub(lines.len() + 1);
        let diagram = app
            .run_graphs
            .get(&run.id)
            .filter(|_| room > 0)
            .map(|graph| render_canonical_dag_lines(graph, area.width, theme))
            .filter(|diagram| diagram.len() <= room);
        if let Some(diagram) = diagram {
            lines.extend(diagram.into_iter().map(|l| Line::styled(l, theme.body())));
        } else {
            lines.extend(run.route.steps().take(room).map(|step| {
                let mark = step.standing.mark();
                let sign = Span::styled(theme.glyph(mark), theme.sign(mark));
                let name = step_with_visits(&step.path, step.sign.as_ref(), theme);
                let word = step_word(run, &step.path, step.standing);
                let says = format!(" {name}  {word}");
                let says = truncate_to_width(&says, w.saturating_sub(1), theme.ellipsis());
                Line::from(vec![sign, Span::styled(says, theme.body())])
            }));
        }
    }
    let actions = row_actions(&row, app, inbox);
    let h = usize::from(area.height).saturating_sub(1);
    lines.truncate(h);
    if lines.len() < h {
        lines.push(Line::default());
    }
    lines.push(key_line(&actions, theme));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Renders the `Work` cockpit (`Runs` / `Queue` / `Initiatives`).
pub(crate) fn render_work(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    if app.work_tab == WorkTab::Runs {
        render_runs(frame, area, app, theme);
        return;
    }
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
        WorkTab::Runs => {}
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
                "The merge queue is empty.",
                theme.muted(),
            )));
        }
        Some(mq) => {
            let total = mq.to_merge();
            let title = format!("{} in the queue", total.total());
            let mut title = vec![Span::styled(title, theme.muted())];
            for part in total.exceptions() {
                title.push(Span::styled(format!(" {} ", theme.sep()), theme.muted()));
                title.extend(totals::part(part, theme));
            }
            if mq.paused {
                title.push(Span::styled("    The queue is paused", theme.muted()));
            }
            lines.push(Line::from(title));
            let mut body_lines: Vec<Line<'static>> = Vec::with_capacity(mq.items.len());
            for (idx, item) in mq.items.iter().enumerate() {
                let selected = idx == app.selected_queue_item;
                let cursor = if selected { theme.cursor_glyph() } else { " " };
                let mark = item.state.mark();
                let before = format!("{cursor} ");
                let sign = theme.glyph(mark);
                let room = inner_w.saturating_sub(display_width(&before) + display_width(sign));
                let row = format!(
                    " #{}  {}  {} -> {}  {}",
                    item.pr_number,
                    item.item_id,
                    item.branch_name,
                    item.target_branch,
                    item.state.word()
                );
                let style = if selected {
                    theme.selected()
                } else {
                    theme.body()
                };
                body_lines.push(Line::from(vec![
                    Span::styled(before, style),
                    Span::styled(sign, style.patch(theme.sign(mark))),
                    Span::styled(pad_to_width(&row, room, theme.ellipsis()), style),
                ]));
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
