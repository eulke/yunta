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
use crate::state::settings::{local_value, value_text, Edit};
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
    let structured = scope != SettingsScope::Organization
        && cfg.loaded
        && !cfg.fields.advanced
        && cfg
            .fields
            .form
            .as_ref()
            .is_some_and(|f| f.source == cfg.source);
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

    if structured {
        if is_uninit_project && is_admin {
            lines.push(Line::styled(
                "No project file · I initialize or edit fields",
                theme.tone(Tone::Info),
            ));
        }
        if has_advisory {
            lines.push(Line::styled(
                "Advisory migration · M review",
                theme.tone(Tone::Warning),
            ));
        }
        render_fields(&mut lines, app, inner_w, inner_h, theme);
    } else {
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

        if let Some(error) = &cfg.fields.error {
            lines.push(Line::styled(
                "Advanced YAML · e to repair",
                theme.tone(Tone::Warning),
            ));
            for chunk in hard_wrap_tokens(error, inner_w) {
                lines.push(Line::styled(chunk, theme.tone(Tone::Danger)));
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
    }
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if structured {
        app.settings_scroll = 0;
    } else if app.editing_settings {
        app.settings_scroll = max_scroll;
    } else {
        app.settings_scroll = app.settings_scroll.min(max_scroll);
    }

    let revision = cfg.revision.as_deref().unwrap_or("absent");
    let rev_label = revision.get(..12).unwrap_or(revision);
    let dirty_tag = if cfg.dirty { " [modified]" } else { "" };
    let scroll_tag = if total > inner_h {
        let first_row = app.settings_scroll + 1;
        let last_row = (app.settings_scroll + inner_h).min(total);
        format!(" ({first_row}-{last_row}/{total})")
    } else {
        String::new()
    };
    let title = if structured {
        let count = cfg.fields.form.as_ref().map_or(0, |f| f.fields.len());
        let tag = if cfg.saving { " [saving]" } else { dirty_tag };
        format!(
            " Settings · {}{tag} · {}/{} ",
            scope.as_str(),
            cfg.fields.cursor + 1,
            count
        )
    } else if scope == SettingsScope::Organization {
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
    let hints = if app.editing_field.is_some() {
        "Enter keep · Esc cancel · Ctrl+U clear"
    } else if structured && is_admin {
        "Enter edit  x reset  w save  Tab scope  y YAML  ? keys"
    } else if cfg.fields.form.is_some() && cfg.fields.advanced && !app.editing_settings {
        "y fields  e $EDITOR  w save  Tab scope  ? keys"
    } else if app.editing_settings {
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

fn render_fields(
    lines: &mut Vec<Line<'static>>,
    app: &TuiApp,
    width: usize,
    height: usize,
    theme: &TuiTheme,
) {
    let fields = &app.config_state(app.settings_scope).fields;
    let (Some(form), Some(field)) = (&fields.form, fields.selected()) else {
        return;
    };
    let mut bottom = vec![Line::default()];
    let mut detail = field.path.join(".");
    if let Some(value) = &field.effective {
        detail.push_str(&format!(" · Effective: {value}"));
    }
    bottom.push(Line::styled(
        truncate_to_width(&detail, width, theme.ellipsis()),
        theme.primary(),
    ));
    if let Some(edit) = &app.editing_field {
        let (before, after) = app.settings_edit_line.split_at_cursor();
        let prompt = match edit {
            Edit::Field(f) if !f.options.is_empty() => {
                format!("{}   ←  {before}{after}  →", edit.prompt())
            }
            Edit::Remove { .. } => edit.prompt(),
            _ => format!("{} › {before}|{after}", edit.prompt()),
        };
        if matches!(edit,Edit::Field(f) if f.kind == "list") {
            bottom.push(Line::styled(
                "Comma-separated values or JSON list",
                theme.muted(),
            ));
        }
        if matches!(
            edit,
            Edit::New {
                group: "runners",
                ..
            }
        ) {
            let ids = app.provider_ids();
            if !ids.is_empty() {
                bottom.push(Line::styled(
                    truncate_to_width(&ids.join(" · "), width, theme.ellipsis()),
                    theme.muted(),
                ));
            }
        }
        let mut chunks = hard_wrap_tokens(&prompt, width);
        let skip = chunks.len().saturating_sub((height / 3).max(2));
        for chunk in chunks.drain(skip..) {
            bottom.push(Line::styled(chunk, theme.tone(Tone::Accent)));
        }
    } else {
        let help = if field.description.is_empty() {
            "Enter to edit this field."
        } else {
            &field.description
        };
        bottom.push(Line::styled(
            truncate_to_width(help, width, theme.ellipsis()),
            theme.muted(),
        ));
        if app.is_admin() {
            bottom.push(Line::styled(
                truncate_to_width(
                    "+ runner   c command   a field   y Advanced YAML",
                    width,
                    theme.ellipsis(),
                ),
                theme.tone(Tone::Accent),
            ));
        }
    }
    if let Some(error) = &fields.error {
        for chunk in hard_wrap_tokens(error, width).into_iter().take(3) {
            bottom.push(Line::styled(chunk, theme.tone(Tone::Danger)));
        }
    } else if fields.preview_error.is_some() {
        bottom.push(Line::styled(
            "Effective values unavailable · r reload",
            theme.tone(Tone::Warning),
        ));
    }
    let mut rows = Vec::new();
    let mut section = "";
    let mut selected = 0;
    for (index, item) in form.fields.iter().enumerate() {
        if item.section != section {
            section = &item.section;
            rows.push(Line::styled(
                truncate_to_width(section, width, theme.ellipsis()),
                theme.primary(),
            ));
        }
        let active = index == fields.cursor;
        if active {
            selected = rows.len();
        }
        let local = local_value(form, &item.path);
        let text = match local {
            Some(value) if item.kind == "toggle" => {
                if value.as_bool() == Some(true) {
                    "On".into()
                } else {
                    "Off".into()
                }
            }
            Some(value) => value_text(value),
            None => match item.path.as_slice() {
                [group, _, key] if group == "runners" && key == "model" => "Automatic".into(),
                [group, _, key] if group == "runners" && key == "fallback" => "None".into(),
                [group, _, _] if group == "runners" || group == "commands" => "Default".into(),
                _ => item
                    .effective
                    .as_ref()
                    .map_or_else(|| "Inherited".to_owned(), |v| format!("{v} · inherited")),
            },
        };
        let left = (width / 2).min(31);
        let prefix = if active { "› " } else { "  " };
        let label = truncate_to_width(
            &format!("{prefix}{}", item.label),
            left.saturating_sub(1),
            theme.ellipsis(),
        );
        let label = crate::geometry::pad_to_width(&label, left, theme.ellipsis());
        let value = truncate_to_width(&text, width.saturating_sub(left), theme.ellipsis());
        let style = if active {
            theme.selected()
        } else {
            theme.body()
        };
        let value_style = if !active && local.is_none() {
            theme.muted()
        } else {
            style
        };
        rows.push(Line::from(vec![
            Span::styled(label, style),
            Span::styled(value, value_style),
        ]));
    }
    let visible = height.saturating_sub(lines.len() + bottom.len());
    let first = selected
        .saturating_sub(visible / 2)
        .min(rows.len().saturating_sub(visible));
    lines.extend(rows.into_iter().skip(first).take(visible));
    lines.extend(bottom);
}
