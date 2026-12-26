//! Centered overlays for the `nucleo-matcher` fuzzy command palette (`:` / `Ctrl+K`)
//! and the contextual `?` keymap cheat-sheet.

use std::borrow::Cow;

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;

use crate::geometry::{pad_to_width, truncate_to_width};
use crate::state::{ScreenId, TuiApp};
use crate::theme::TuiTheme;
use crate::views::runs::compute_cursor_span;

/// Maximum width in cells for the centered fuzzy command palette overlay.
const PALETTE_MAX_WIDTH: u16 = 68;

/// Maximum height in rows for the centered fuzzy command palette overlay.
const PALETTE_MAX_HEIGHT: u16 = 16;

/// Maximum width in cells for the centered contextual `?` keymap overlay.
const HELP_MAX_WIDTH: u16 = 68;

/// Maximum height in rows for the centered contextual `?` keymap overlay.
const HELP_MAX_HEIGHT: u16 = 18;

/// Renders the `:` / `Ctrl+K` `nucleo-matcher` fuzzy command palette centered inside `area`.
pub(crate) fn render_command_palette(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    theme: &TuiTheme,
) {
    let items = app.palette_candidates();
    let modal_w = PALETTE_MAX_WIDTH.min(area.width.saturating_sub(2)).max(24);
    let modal_h = PALETTE_MAX_HEIGHT.min(area.height.saturating_sub(2)).max(7);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    frame.render_widget(Clear, rect);
    let block = Block::default()
        .title(" Command Palette ")
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.overlay());
    let inner = block.inner(rect);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    let (before, after) = app.palette.query.split_at_cursor();
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);
    lines.push(Line::from(Span::styled(
        truncate_to_width(&format!(": {before}|{after}"), w, theme.ellipsis()),
        theme.tone(Tone::Accent),
    )));
    lines.push(Line::from(Span::styled(
        truncate_to_width(
            &format!("{} matches  Enter run  Esc close", items.len()),
            w,
            theme.ellipsis(),
        ),
        theme.muted(),
    )));

    let list_h = h.saturating_sub(2).max(1);
    if items.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_to_width("No matching commands or views.", w, theme.ellipsis()),
            theme.muted(),
        )));
    } else {
        let sel = app.palette.selected.min(items.len().saturating_sub(1));
        let (start, end) = compute_cursor_span(items.len(), sel, list_h);
        for (idx, item) in items
            .iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start))
        {
            let is_sel = idx == sel;
            let cursor = if is_sel { theme.cursor_glyph() } else { " " };
            let row = if item.hint.is_empty() {
                format!("{cursor} [{}] {}", item.category, item.label)
            } else {
                format!(
                    "{cursor} [{}] {} ({})",
                    item.category, item.label, item.hint
                )
            };
            lines.push(Line::from(Span::styled(
                pad_to_width(&row, w, theme.ellipsis()),
                if is_sel {
                    theme.selected()
                } else {
                    theme.body()
                },
            )));
        }
    }

    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

/// Returns the maximum valid scroll offset for the contextual `?` keymap overlay.
#[must_use]
pub(crate) fn keymap_max_scroll(screen: ScreenId, viewport_rows: u16) -> usize {
    let entries = contextual_keymap_entries(screen);
    let modal_h = HELP_MAX_HEIGHT.min(viewport_rows.saturating_sub(2)).max(8);
    let inner_h = usize::from(modal_h.saturating_sub(2)).max(1);
    entries.len().saturating_sub(inner_h)
}

/// Renders the contextual `?` keymap cheat-sheet overlay centered inside `area`.
pub(crate) fn render_keymap_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let entries = contextual_keymap_entries(app.screen);
    let modal_w = HELP_MAX_WIDTH.min(area.width.saturating_sub(2)).max(28);
    let modal_h = HELP_MAX_HEIGHT.min(area.height.saturating_sub(2)).max(8);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    frame.render_widget(Clear, rect);
    let title = format!(" Keymap {} {} ", theme.sep(), screen_label(app.screen));
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.overlay());
    let inner = block.inner(rect);
    let w = usize::from(inner.width).max(1);
    let h = usize::from(inner.height).max(1);

    let max_scroll = entries.len().saturating_sub(h);
    let offset = app.help_scroll.min(max_scroll);
    app.help_scroll = offset;
    let lines: Vec<Line<'static>> = entries
        .into_iter()
        .skip(offset)
        .take(h)
        .map(|(keys, desc)| {
            if keys.is_empty() {
                Line::from(Span::styled(
                    truncate_to_width(&desc, w, theme.ellipsis()),
                    theme.primary(),
                ))
            } else {
                let row = format!("  {keys:<14} {desc}");
                Line::from(Span::styled(
                    truncate_to_width(&row, w, theme.ellipsis()),
                    theme.body(),
                ))
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

fn screen_label(screen: ScreenId) -> &'static str {
    match screen {
        ScreenId::Inbox => "Inbox",
        ScreenId::Runs => "Runs",
        ScreenId::NewRun => "New run",
        ScreenId::RunMap => "Run Map",
        ScreenId::LiveSession => "Live Voice",
        ScreenId::PlanReview => "Plan Review",
        ScreenId::Health => "Health",
        ScreenId::Knowledge => "Knowledge",
        ScreenId::Packs => "Packs",
        ScreenId::Providers => "Providers",
        ScreenId::Daemon => "Daemon",
        ScreenId::Migrations => "Migrations",
        ScreenId::Settings => "Settings",
        ScreenId::EditorDiagnostics => "Editor Recovery",
    }
}

fn contextual_keymap_entries(screen: ScreenId) -> Vec<(&'static str, Cow<'static, str>)> {
    let mut rows: Vec<(&'static str, &'static str)> = vec![
        ("", "Global"),
        (": / Ctrl+K", "Open fuzzy command palette"),
        ("?", "Toggle contextual keymap"),
        (
            "1..8",
            "Runs, Queue, Packs, Health, Knowledge, Init, Providers, Daemon",
        ),
        ("t / S / M", "Inbox overview / Settings / Migrations"),
        ("Ctrl+Z", "Suspend to parent shell (SIGTSTP)"),
        ("Ctrl+C", "Close overlay or exit (code 130)"),
        ("j/k, gg/G", "Move cursor / jump top or bottom"),
        ("Ctrl+D / U", "Scroll half page down / up"),
        ("", "Current View"),
    ];

    match screen {
        ScreenId::Inbox => {
            rows.extend([
                ("/", "Filter by project, run, decision, or step"),
                ("Enter / d", "Inspect the selected case"),
                ("m / l", "Open the run map / live session"),
                ("x / u", "Stop / Resume the highlighted run"),
                ("g", "Preview a local practice run when available"),
                ("Esc", "Undo an edit or clear an applied filter"),
                ("v", "Verify the selected receipt"),
                ("s / r", "New run / refresh Inbox"),
            ]);
        }
        ScreenId::Runs => {
            rows.extend([
                ("/", "Live fuzzy filter runs"),
                ("a", "Toggle Active / All runs"),
                ("Enter", "Open selected run map"),
                ("d", "Open Plan Review on waiting run"),
                ("s", "New run"),
                ("x / u / y", "Stop / Resume / Sync run"),
                ("c / D", "Close / Delete run (2-step confirm)"),
                ("Space / .", "Contextual command chord (m/v/p/g/P)"),
            ]);
        }
        ScreenId::RunMap | ScreenId::LiveSession => {
            rows.extend([
                ("Tab", "Cycle DAG / Voice / Receipt / Events"),
                ("d", "Open Plan Review on waiting decision"),
                ("v / m / !", "Live voice / Steer session / Interrupt"),
                ("e", "Edit workflow YAML in $EDITOR"),
                (
                    "o / u",
                    "Pick the model a stopped run goes on with / Resume",
                ),
                ("y / x / c / D", "Sync / Stop / Close / Delete run"),
                ("C", "Start a correction for a stopped run"),
                ("v on Receipt", "Verify the run receipt"),
                ("q / Esc", "Return to the list"),
            ]);
        }
        ScreenId::PlanReview => {
            rows.extend([
                ("[ / ] / Tab", "Previous / Next review place"),
                ("b / f", "Jump to The Change / Findings"),
                ("p / w", "Switch changes and proof / Next file"),
                ("Q", "Jump to questions"),
                ("a / x", "Arm approve or accept / adjust when offered"),
                ("i", "Return to Inbox"),
                ("h / l / 0", "Pan long code lines left / right / reset"),
                ("v / n", "Visual passage range / Compose note"),
                ("Ctrl+E", "Edit the active note in $EDITOR"),
                ("y / n / 1-9", "Answer questions or arm decision option"),
                ("d", "Toggle digits between choices and decisions"),
                ("Enter / Esc", "Commit armed CONFIRM / Disarm or back"),
            ]);
        }
        ScreenId::NewRun => {
            rows.extend([
                (
                    "Enter",
                    "Start from a text / open or take what has the focus",
                ),
                ("Ctrl+S", "Start from anywhere"),
                ("Ctrl+N", "New line in the text"),
                ("Tab / S-Tab", "Next / Previous place"),
                ("Arrows", "Move among neighbours"),
                ("/", "Choose a workflow while the text is empty"),
                ("Ctrl+O", "Edit the YAML of the workflow on the cursor"),
                ("Esc", "Close the list / go back and keep the draft"),
            ]);
        }
        ScreenId::Health => {
            rows.extend([
                ("j / k", "Select metric across 4 quadrants"),
                ("Enter", "Inspect raw numeric buckets and gaps"),
                ("b", "Toggle Braille / block sparkline style"),
                ("r", "Refresh metrics summary and flaky tests"),
            ]);
        }
        ScreenId::Knowledge => {
            rows.extend([
                ("Tab", "Cycle Sources / Search / Proposals"),
                ("/", "Search RBAC-authorized knowledge"),
                ("s", "Sync configured knowledge sources"),
                ("x", "Dismiss selected learning proposal"),
            ]);
        }
        ScreenId::Settings => {
            rows.extend([
                ("Tab / ← →", "Cycle Person / Project / Organization"),
                ("/", "Search settings and runner values"),
                ("+ / x / ← →", "Add, remove or move a reference in a list"),
                (
                    "Ctrl+N / Tab",
                    "New command line / change a time or size unit",
                ),
                ("j / k / PgUp/Dn", "Move between fields or scroll YAML"),
                ("Enter / x", "Edit a setting / remove the local override"),
                ("← → / Enter", "Choose a value / keep it in this draft"),
                ("+ / c", "Add a runner / add a command"),
                (
                    "← → / Enter",
                    "On a runner: its model or fallbacks / open it",
                ),
                ("y / e", "Toggle Advanced YAML / open $EDITOR"),
                ("I", "Initialize starter project config (Admin)"),
                ("M", "Open Migrations for advisory config diffs"),
                ("e", "Edit config YAML in $EDITOR (Admin, CAS save)"),
                ("i / w", "Append inline YAML line / Save CAS (Admin)"),
                ("r", "Reload active scope and migration plan"),
            ]);
        }
        ScreenId::EditorDiagnostics => {
            rows.extend([
                ("e", "Reopen recovery buffer in $EDITOR at error line"),
                ("r", "Reload latest daemon revision (on conflict)"),
                ("q", "Prompt to discard unsaved edits"),
            ]);
        }
        ScreenId::Migrations => {
            rows.extend([
                ("Tab", "Switch focus between Pending list and Preview"),
                ("j / k / J / K", "Select pending migration / scroll preview"),
                ("h / l / 0", "Pan diff or SQL preview left / right / reset"),
                ("a", "Arm reflow-safe 2-step CONFIRM apply (Admin)"),
                ("Enter / Esc", "Confirm armed apply / Cancel"),
                ("r", "Refresh daemon status and migration plan"),
            ]);
        }
        ScreenId::Providers => {
            rows.extend([
                ("j / k", "Select provider"),
                ("J / K / PgUp/Dn", "Scroll the provider's detail"),
                ("p", "Probe how the provider would launch; sends no turn"),
                ("T", "Test it with one turn, which uses tokens"),
                ("r", "Look for new models and read the status again"),
                ("C", "Start a correction for a stopped run"),
                ("v on Receipt", "Verify the run receipt"),
                ("q / Esc", "Return to the list"),
            ]);
        }
        ScreenId::Packs | ScreenId::Daemon => {
            rows.extend([
                ("j / k", "Select entry"),
                ("M", "Open Migrations view"),
                ("r", "Refresh from daemon"),
                ("C", "Start a correction for a stopped run"),
                ("v on Receipt", "Verify the run receipt"),
                ("q / Esc", "Return to the list"),
            ]);
        }
    }
    let mut rows: Vec<(&'static str, Cow<'static, str>)> = rows
        .into_iter()
        .map(|(keys, desc)| (keys, Cow::Borrowed(desc)))
        .collect();
    if screen == ScreenId::LiveSession {
        rows.push((
            "t / f",
            Cow::Borrowed("Open tools and reasons / Choose who takes over"),
        ));
    }
    // `g` grants on the run map; on the live session it jumps to the top of the stream.
    if screen == ScreenId::RunMap {
        let after_resume = rows
            .iter()
            .position(|(keys, _)| *keys == "o / u")
            .map_or(rows.len(), |at| at + 1);
        rows.insert(
            after_resume,
            ("g", Cow::Owned(crate::state::quick_grant_hint())),
        );
    }
    rows
}
