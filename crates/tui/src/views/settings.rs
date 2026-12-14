//! Scoped CAS Settings renderer (`Person`, `Project`, `Organization`) with
//! clamped vertical scrolling, Admin RBAC gating, empty-config initialization,
//! and advisory YAML migration diff previews.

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

/// Renders the three-scope Settings editor screen with clamped viewport scrolling.
pub(crate) fn render_settings(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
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
    let is_admin = app.is_admin();
    let cfg = app.config_state(scope).clone();
    let advisory_items: Vec<_> = app
        .advisory_config_migrations_for(scope)
        .into_iter()
        .cloned()
        .collect();
    let has_advisory = !advisory_items.is_empty();
    let is_uninit_project = scope == SettingsScope::Project && cfg.loaded && cfg.revision.is_none();

    let inner_w = usize::from(body_area.width.saturating_sub(2)).max(1);
    let inner_h = usize::from(body_area.height.saturating_sub(2)).max(1);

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

    if scope != SettingsScope::Organization && !is_admin {
        for chunk in hard_wrap_tokens(
            "Read-only access: Admin role is required to initialize or modify configuration.",
            inner_w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
        lines.push(Line::default());
    }

    if is_uninit_project {
        for chunk in hard_wrap_tokens(
            "Project config (.yunta/config.yaml) is not initialized.",
            inner_w,
        ) {
            lines.push(Line::from(Span::styled(chunk, theme.tone(Tone::Warning))));
        }
        if is_admin {
            if let Some(preview) = &app.init_preview {
                let providers = if preview.detected_providers.is_empty() {
                    preview.primary_provider.clone()
                } else {
                    preview.detected_providers.join(", ")
                };
                for chunk in hard_wrap_tokens(
                    &format!(
                        "Starter preview: providers [{providers}] | test: {}",
                        preview.test_command
                    ),
                    inner_w,
                ) {
                    lines.push(Line::from(Span::styled(chunk, theme.body())));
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
            }
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    "[I] Initialize starter config (or use e / i to author YAML manually)",
                    inner_w,
                    theme.ellipsis(),
                ),
                theme.tone(Tone::Accent),
            )));
        } else {
            for chunk in hard_wrap_tokens(
                "Ask a project Admin to initialize .yunta/config.yaml.",
                inner_w,
            ) {
                lines.push(Line::from(Span::styled(chunk, theme.muted())));
            }
        }
        lines.push(Line::default());
    }

    if has_advisory {
        for item in &advisory_items {
            lines.push(Line::from(Span::styled(
                truncate_to_width(
                    &format!("Advisory migration: {} ({})", item.id, item.target),
                    inner_w,
                    theme.ellipsis(),
                ),
                theme.tone(Tone::Info),
            )));
            for chunk in hard_wrap_tokens(&item.summary, inner_w) {
                lines.push(Line::from(Span::styled(chunk, theme.body())));
            }
            for diff_line in item.preview.lines() {
                let style = if diff_line.starts_with("@@") {
                    theme.tone(Tone::Accent)
                } else if diff_line.starts_with('+') && !diff_line.starts_with("+++") {
                    theme.tone(Tone::Success)
                } else if diff_line.starts_with('-') && !diff_line.starts_with("---") {
                    theme.tone(Tone::Danger)
                } else {
                    theme.muted()
                };
                lines.push(Line::from(Span::styled(
                    truncate_to_width(&format!("  {diff_line}"), inner_w, theme.ellipsis()),
                    style,
                )));
            }
            let cta = if is_admin {
                "[M] Open Migrations to review and apply (CAS-safe)"
            } else {
                "[M] View Migrations (Admin role required to apply)"
            };
            lines.push(Line::from(Span::styled(
                truncate_to_width(cta, inner_w, theme.ellipsis()),
                theme.tone(Tone::Accent),
            )));
            lines.push(Line::default());
        }
    }

    if !cfg.loaded {
        lines.push(Line::from(Span::styled(
            truncate_to_width("Loading configuration scope...", inner_w, theme.ellipsis()),
            theme.muted(),
        )));
    } else if cfg.source.trim().is_empty() {
        let empty_msg = if scope == SettingsScope::Organization || !is_admin {
            "(empty layer)"
        } else {
            "(empty layer; press i to append a YAML line, w to save)"
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(empty_msg, inner_w, theme.ellipsis()),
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

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.editing_settings {
        app.settings_scroll = max_scroll;
    } else {
        app.settings_scroll = app.settings_scroll.min(max_scroll);
    }

    let rev_label = cfg.revision.as_deref().unwrap_or("absent");
    let dirty_tag = if cfg.dirty { " [modified]" } else { "" };
    let scroll_tag = if total > inner_h {
        let first_row = app.settings_scroll + 1;
        let last_row = (app.settings_scroll + inner_h).min(total);
        format!(" ({first_row}-{last_row}/{total})")
    } else {
        String::new()
    };
    let title = if scope == SettingsScope::Organization {
        format!(
            " Settings: {} (read-only policy){scroll_tag} ",
            scope.as_str()
        )
    } else if !is_admin {
        format!(
            " Settings: {} (read-only, rev {rev_label}){scroll_tag} ",
            scope.as_str()
        )
    } else {
        format!(
            " Settings: {} (rev {rev_label}){dirty_tag}{scroll_tag} ",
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

    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(app.settings_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible).block(block), body_area);

    let mode = if app.editing_settings {
        "EDIT"
    } else {
        "SETTINGS"
    };
    let hints = if app.editing_settings {
        "Enter append line | Esc cancel"
    } else if scope == SettingsScope::Organization {
        "Tab scope | j/k scroll | r reload policy | : palette | ? keys"
    } else if !is_admin {
        if has_advisory {
            "Tab scope | j/k scroll | M migrations | r reload | ? keys"
        } else {
            "Tab scope | j/k scroll | r reload | : palette | ? keys"
        }
    } else if is_uninit_project {
        "Tab scope | I init starter | e $EDITOR | i line | w save | j/k scroll | ? keys"
    } else if has_advisory {
        "Tab scope | M migrations | e $EDITOR | i line | w save | j/k scroll | ? keys"
    } else {
        "Tab scope | e $EDITOR | i line | w save CAS | j/k scroll | r reload | ? keys"
    };
    render_status_bar(frame, status_area, mode, scope.as_str(), hints, theme);
}
