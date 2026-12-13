//! Scoped CAS Settings renderer (`Person`, `Project`, `Organization`).

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use surco_tokens::Tone;

use crate::geometry::{hard_wrap_tokens, truncate_to_width};
use crate::intent::SettingsScope;
use crate::state::TuiApp;
use crate::theme::TuiTheme;
use crate::views::{render_cockpit_header, render_status_bar};

/// Renders the three-scope Settings editor screen.
pub(crate) fn render_settings(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, theme: &TuiTheme) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(6),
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

    let scope = app.settings_scope;
    let cfg = app.config_state(scope);
    let rev_label = cfg.revision.as_deref().unwrap_or("absent");
    let dirty_tag = if cfg.dirty { " [modified]" } else { "" };
    let title = if scope == SettingsScope::Organization {
        format!(" Settings: {} (read-only policy) ", scope.as_str())
    } else {
        format!(
            " Settings: {} (rev {rev_label}){dirty_tag} ",
            scope.as_str()
        )
    };

    let block = Block::default()
        .title(truncate_to_width(
            &title,
            usize::from(body_area.width.saturating_sub(2)),
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let inner = block.inner(body_area);
    let inner_w = usize::from(inner.width).max(1);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let scopes = [
        SettingsScope::Person,
        SettingsScope::Project,
        SettingsScope::Organization,
    ];
    let scope_spans: Vec<Span<'static>> = scopes
        .iter()
        .flat_map(|s| {
            let label = format!(" {} ", s.as_str());
            let st = if *s == scope {
                theme.selected()
            } else {
                theme.muted()
            };
            [Span::styled(label, st), Span::raw(" ")]
        })
        .collect();
    lines.push(Line::from(scope_spans));
    lines.push(Line::default());

    if !cfg.loaded {
        lines.push(Line::from(Span::styled(
            "Loading configuration scope...",
            theme.muted(),
        )));
    } else if cfg.source.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            "(empty layer; press i to append a YAML line, w to save)",
            theme.muted(),
        )));
    } else {
        for (i, raw_line) in cfg.source.lines().enumerate() {
            let formatted = format!("{:>3} | {raw_line}", i + 1);
            lines.push(Line::from(Span::styled(
                truncate_to_width(&formatted, inner_w, theme.ellipsis()),
                theme.body(),
            )));
        }
    }

    if app.editing_settings {
        lines.push(Line::default());
        let (before, after) = app.settings_edit_line.split_at_cursor();
        let prompt = format!("Append YAML > {before}|{after}");
        for chunk in hard_wrap_tokens(&prompt, inner_w) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Accent))));
        }
    }

    frame.render_widget(Paragraph::new(lines).block(block), body_area);

    let mode = if app.editing_settings {
        "EDIT"
    } else {
        "SETTINGS"
    };
    let hints = if app.editing_settings {
        "Enter append line | Esc cancel"
    } else if scope == SettingsScope::Organization {
        "Tab scope | r reload policy | : palette | ? keys"
    } else {
        "Tab scope | e $EDITOR | i line | w save CAS | r reload | ? keys"
    };
    render_status_bar(frame, status_area, mode, scope.as_str(), hints, theme);
}
