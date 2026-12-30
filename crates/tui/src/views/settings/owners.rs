//! Owner and project pickers share a keyboard cursor. Provider and repository
//! actions show the affected registrations and open pull requests before review.

use super::{
    hard_wrap_tokens, render_status_bar, truncate_to_width, Block, Borders, Frame, Line, Paragraph,
    Rect, Tone, TuiApp, TuiTheme,
};
use crate::settings_calls::Target;
use crate::state::settings::owners::{group_label, Menu, Section};
use yunta_domain::breakdown::counted;

pub(super) const SHORTCUTS: &str = " A Agents  D Delivery  P Projects  H Host  O Policy";

pub(super) fn render(
    frame: &mut Frame<'_>,
    body: Rect,
    status: Rect,
    app: &mut TuiApp,
    theme: &TuiTheme,
) {
    let owners = &app.owners;
    let Some(menu) = owners.menu.as_ref() else {
        return;
    };
    let width = usize::from(body.width.saturating_sub(2)).max(1);
    let height = usize::from(body.height.saturating_sub(2)).max(1);
    let mut lines = Vec::new();
    let mut options = Vec::new();
    let (title, help) = match menu {
        Menu::Owners(section) => {
            let section = match section {
                Section::Agents => "Agents",
                Section::Delivery => "Delivery",
                Section::Projects => "Projects",
            };
            for group in &owners.groups {
                let role = if group.can_manage {
                    ""
                } else {
                    "Read-only · "
                };
                options.push(format!(
                    "{role}{} · {}",
                    group_label(group),
                    counted(group.projects.len(), "project", "projects")
                ));
            }
            if options.is_empty() && !owners.loading && owners.message.is_none() {
                lines.push(Line::styled("No settings available.", theme.muted()));
            }
            (
                format!("{section} · Choose owner"),
                "Enter open  r reload  Esc back",
            )
        }
        Menu::Projects => {
            if let Some(group) = owners.group() {
                options.clone_from(&group.projects);
            }
            if options.is_empty() {
                lines.push(Line::styled(
                    "No visible projects for this owner.",
                    theme.muted(),
                ));
            }
            (
                format!("Projects · {}", owners.label()),
                "Enter exceptions  d delivery access  Tab owners",
            )
        }
        Menu::Delivery(target) => {
            if let Some(delivery) = &owners.delivery {
                for line in &delivery.summary {
                    lines.extend(
                        hard_wrap_tokens(&theme.words(line), width)
                            .into_iter()
                            .map(|text| Line::styled(text, theme.body())),
                    );
                }
                options.extend(delivery.options.iter().map(|option| option.title.clone()));
            }
            let title = match target {
                Target::Owner(_) => format!("Delivery · {}", owners.label()),
                Target::Project { name, .. } => format!("Project access · {name}"),
            };
            let help = if options.is_empty() {
                "r reload  Tab owners  Esc back"
            } else {
                "Enter review  PgDn impact  r reload  Esc back"
            };
            (title, help)
        }
    };

    if owners.loading || owners.draft.saving {
        let text = if owners.loading {
            "Loading…"
        } else {
            "Saving…"
        };
        lines.push(Line::styled(theme.words(text), theme.muted()));
    }
    if let Some(message) = &owners.message {
        lines.extend(
            hard_wrap_tokens(&theme.words(message), width)
                .into_iter()
                .map(|text| Line::styled(text, theme.tone(Tone::Warning))),
        );
    }
    let mut selected = 0;
    if !options.is_empty() {
        lines.push(Line::default());
        for (index, option) in options.iter().enumerate() {
            let (marker, ink) = if owners.cursor == index {
                selected = lines.len();
                (theme.cursor_glyph(), theme.selected())
            } else {
                (" ", theme.body())
            };
            let row = format!("{marker} {option}");
            lines.push(Line::styled(
                truncate_to_width(&theme.words(&row), width, theme.ellipsis()),
                ink,
            ));
        }
    }
    if let Some(delivery) = &owners.delivery {
        if !delivery.impact.is_empty() {
            lines.push(Line::default());
            lines.push(Line::styled(
                "Affected projects and open pull requests",
                theme.primary(),
            ));
            for line in &delivery.impact {
                lines.push(Line::styled(
                    truncate_to_width(&theme.words(line), width, theme.ellipsis()),
                    theme.muted(),
                ));
            }
        }
    }
    let block = Block::default()
        .title(truncate_to_width(
            &theme.words(&format!(" {title} ")),
            width,
            theme.ellipsis(),
        ))
        .borders(Borders::ALL)
        .border_set(theme.border_set())
        .border_style(theme.border(true))
        .style(theme.surface());
    let room = height.saturating_sub(1);
    app.settings_scroll = app.settings_scroll.min(lines.len().saturating_sub(room));
    let start = selected
        .saturating_sub(room.saturating_sub(1))
        .max(app.settings_scroll);
    let mut visible = vec![Line::styled(SHORTCUTS, theme.tone(Tone::Accent))];
    visible.extend(lines.into_iter().skip(start).take(room));
    frame.render_widget(Paragraph::new(visible).block(block), body);
    render_status_bar(frame, status, "SETTINGS", "", help, theme);
}
