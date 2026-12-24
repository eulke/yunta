//! What setting a project up would write, for an administrator to read before they confirm it:
//! where a New run screen finds no configuration, and in the project's settings.

use gpui::{div, prelude::*, App, Div, Entity, SharedString};
use surco_tokens::{RadiusStep, Space, TypeRole};

use crate::connection::DaemonConnection;
use crate::syntax::{highlight_lines_for_language, LanguageId};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::workspace::DesktopStore;

/// A starter configuration fits whole. A longer one would push the buttons under it away.
const MOST_LINES: usize = 80;

/// What the detection found, and the whole file while the person has it open.
pub(crate) fn preview(store: &DesktopStore, t: &DesktopTheme) -> Option<Div> {
    let line = |text: String| {
        div()
            .font_family(mono_font_family())
            .text_size(t.type_px(TypeRole::Caption))
            .child(SharedString::from(text))
    };
    let lines = div().flex().flex_col().gap(t.space(Space::Xs));
    if store.init_preview_loading {
        return Some(
            lines.child(
                div()
                    .text_size(t.type_px(TypeRole::Caption))
                    .text_color(t.ink_muted())
                    .child("Detecting local provider CLIs and test commands..."),
            ),
        );
    }
    let found = store.init_preview.as_ref()?;
    let providers = if found.detected_providers.is_empty() {
        "none detected".to_string()
    } else {
        found.detected_providers.join(", ")
    };
    Some(
        lines
            .child(
                line(format!(
                    "Detected providers: {providers} | primary: {}",
                    found.primary_provider
                ))
                .text_color(t.ink_body()),
            )
            .child(line(format!("Test command: {}", found.test_command)).text_color(t.ink_muted()))
            .when(store.init_show_yaml, |lines| {
                lines.child(configuration(&found.config_yaml, t))
            }),
    )
}

fn configuration(yaml: &str, t: &DesktopTheme) -> Div {
    let lines = highlight_lines_for_language(LanguageId::Yaml, yaml);
    let omitted = lines.len().saturating_sub(MOST_LINES);
    let painted = lines.into_iter().take(MOST_LINES).map(|spans| {
        div().flex().children(spans.into_iter().map(|span| {
            div()
                .text_color(
                    span.role
                        .map_or_else(|| t.ink_body(), |role| t.syntax_color(role)),
                )
                .child(SharedString::from(span.text))
        }))
    });
    div()
        .p(t.space(Space::Sm))
        .rounded(t.radius(RadiusStep::Xs))
        .bg(t.surface_subtle())
        .border_1()
        .border_color(t.border_subtle())
        .font_family(mono_font_family())
        .text_size(t.type_px(TypeRole::Caption))
        .flex()
        .flex_col()
        .children(painted)
        .when(omitted > 0, |lines| {
            let noun = if omitted == 1 { "line" } else { "lines" };
            lines.child(
                div()
                    .pt(t.space(Space::Xxs))
                    .text_color(t.ink_muted())
                    .child(SharedString::from(format!(
                        "... {omitted} more {noun} omitted"
                    ))),
            )
        })
}

/// What the control beside the setup does next: detect, show the file, or hide it. `None` while
/// the detection runs.
pub(crate) const fn next_look(store: &DesktopStore) -> Option<&'static str> {
    match (
        store.init_preview.is_some(),
        store.init_preview_loading,
        store.init_show_yaml,
    ) {
        (true, _, true) => Some("Hide Config YAML"),
        (true, _, false) => Some("Preview Config YAML"),
        (false, false, _) => Some("Preview Starter Config"),
        (false, true, _) => None,
    }
}

/// Does what [`next_look`] reads.
pub(crate) fn look(
    store: &Entity<DesktopStore>,
    connection: &Entity<DaemonConnection>,
    cx: &mut App,
) {
    if store.read(cx).init_preview.is_none() {
        connection.update(cx, |connection, cx| connection.preview_project_init(cx));
        return;
    }
    store.update(cx, |s, cx| {
        s.init_show_yaml = !s.init_show_yaml;
        cx.notify();
    });
}
