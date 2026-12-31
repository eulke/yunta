//! The agent profile whose identity is being edited stays named while the personality scrolls.

use ratatui::layout::{Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use surco_tokens::Tone;
use yunta_domain::config::{AgentProfileIcon, AgentProfilePersonality};
use yunta_render::agent_profile_settings::AgentProfileRef;

use crate::geometry::truncate_to_width;
use crate::state::new_run::picker_cells;
use crate::state::settings::identity::{icons, Field, Identity};
use crate::state::TuiApp;
use crate::theme::TuiTheme;
use crate::views::popup::{ends, flow, paint_with_keys, rule, Popup, Region};
use crate::views::text_box::{wrapped, written_text};

/// A few lines of instructions stay in sight with both the warning and the keys at 60×24.
const TEXT_ROWS: usize = 5;

pub(super) fn paint(
    frame: &mut Frame<'_>,
    app: &TuiApp,
    edit: &Identity,
    anchor: Position,
    area: Rect,
    theme: &TuiTheme,
) {
    let width = picker_cells(usize::from(area.width));
    let inside = Popup::inside(width);
    let name = match &edit.agent_profile {
        AgentProfileRef::Named(name) => name.as_str(),
        AgentProfileRef::New => "new agent profile",
    };
    let heading = format!("Edit identity for {name}");
    let mut head = Region::default();
    let field = |on, label| {
        let sign = if edit.on == on {
            theme.cursor_glyph()
        } else {
            " "
        };
        Span::styled(format!("{sign} {label}"), theme.primary())
    };
    let choose = match edit.on {
        Field::Icon => format!("{} choose   Home default", theme.left_right_keys()),
        Field::Personality => "Tab to choose".to_owned(),
    };
    head.lines.extend(ends(
        field(Field::Icon, "Icon"),
        Span::styled(choose, theme.muted()),
        inside,
    ));
    let choices = icons().map(|icon| {
        let label = icon.map_or("Default", AgentProfileIcon::label);
        let choice = if edit.icon == icon {
            let style = if edit.on == Field::Icon {
                theme.selected()
            } else {
                theme.primary()
            };
            Span::styled(format!("[{label}]"), style)
        } else {
            Span::styled(format!(" {label} "), theme.body())
        };
        (vec![choice], false)
    });
    head.append(flow(choices, 1, inside));
    head.gap();
    let text = &app.settings_edit_line;
    let used = text.as_str().trim().chars().count();
    let limit = AgentProfilePersonality::MAX_CHARS;
    let count = if used > limit {
        theme.tone(Tone::Danger)
    } else {
        theme.muted()
    };
    let clear = if text.is_empty() {
        ""
    } else {
        "Ctrl+U clear    "
    };
    head.lines.extend(ends(
        field(Field::Personality, "Personality"),
        Span::styled(format!("{clear}{used}/{limit}"), count),
        inside,
    ));
    let written = written_text(
        text,
        "How should this agent work?",
        inside,
        TEXT_ROWS,
        theme,
    );
    let mut list = Region {
        cursor: (edit.on == Field::Personality).then_some(written.cursor),
        lines: written.lines,
        ..Region::default()
    };
    list.lines.resize(TEXT_ROWS, Line::default());
    let mut foot = Region::default();
    foot.push(rule(inside, theme));
    foot.extend(
        [
            "Guides this agent on each new task.",
            "Sent to the provider and saved in the run record.",
            "Keep secrets out.",
        ]
        .map(str::to_owned),
        theme.muted(),
    );
    if let Some(error) = &app.config_state(app.settings_scope).fields.error {
        foot.extend(
            wrapped(error, inside).into_iter().take(3),
            theme.tone(Tone::Danger),
        );
    }
    let popup = Popup {
        heading: truncate_to_width(&heading, inside, theme.ellipsis()),
        head,
        list,
        foot,
        width,
        least: usize::from(area.height),
        covers: true,
    };
    let keys = [
        ("Tab", "field"),
        ("Enter", "done"),
        ("Esc", "cancel"),
        ("Ctrl+N", "newline"),
    ];
    paint_with_keys(frame, app, popup, anchor, area, ("", &keys), theme);
}
