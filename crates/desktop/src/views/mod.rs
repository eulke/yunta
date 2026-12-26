//! Focused native GPUI workstation views: IME text input, the New run screen,
//! virtualized agent voice stream and the box to write to it, Raycast-style `Cmd+K` switcher,
//! Layer 2 confirmation sheet, 7-place `tree-sitter` Plan Review & Split/Unified
//! Diff desk, 120fps Workflow DAG Canvas, and on-demand control-plane views.

use std::collections::BTreeMap;

use gpui::{div, prelude::*, Div, FontWeight, SharedString};
use surco_tokens::{RadiusStep, Space, TypeRole};

use crate::theme::{mono_font_family, DesktopTheme};
use crate::workspaces_model::format_operation_inputs_for_display;

pub(crate) mod arrival;
pub mod canvas;
pub(crate) mod components;
pub mod confirmation;
pub mod diff_and_plan;
pub mod factory_views;
pub mod going_on;
pub mod inbox;
pub(crate) mod model_picker;
pub mod new_run;
pub mod palette;
pub(crate) mod picker;
pub(crate) mod project_setup;
pub(crate) mod relay;
pub(crate) mod route_rail;
pub mod session_view;
pub mod talk;
pub mod text_input;
pub(crate) mod writing_box;

pub(crate) fn render_operation_inputs_card(
    id_prefix: &str,
    title: &str,
    subtitle: Option<&str>,
    inputs: &BTreeMap<String, String>,
    max_height_px: f32,
    theme: &DesktopTheme,
) -> Option<Div> {
    let rows = format_operation_inputs_for_display(inputs);
    if rows.is_empty() {
        return None;
    }

    let mut list = div()
        .id(SharedString::from(format!("{id_prefix}-scroll")))
        .w_full()
        .min_w_0()
        .max_h(theme.scaled(max_height_px))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(theme.space(Space::Xs));

    for (idx, row) in rows.iter().enumerate() {
        let mut val_box = div()
            .id(SharedString::from(format!("{id_prefix}-val-{idx}")))
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .px(theme.space(Space::Sm))
            .py(theme.space(Space::Xs))
            .rounded(theme.radius(RadiusStep::Xs))
            .bg(theme.surface_base())
            .border_1()
            .border_color(theme.border_subtle())
            .font_family(mono_font_family())
            .text_size(theme.mono_compact_px())
            .text_color(theme.ink_primary())
            .flex()
            .flex_col()
            .gap(theme.space(Space::Xxs));

        for line in row.value.split('\n') {
            let text = if line.is_empty() {
                "\u{00a0}".to_string()
            } else {
                line.to_string()
            };
            val_box = val_box.child(div().w_full().min_w_0().child(SharedString::from(text)));
        }

        let key_row = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(theme.space(Space::Xs))
            .child(
                div()
                    .min_w_0()
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(TypeRole::Caption))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.ink_primary())
                    .child(SharedString::from(row.key.clone())),
            )
            .when(row.had_control_chars, |r| {
                r.child(
                    div()
                        .px(theme.space(Space::Xs))
                        .py(theme.space(Space::Xxs))
                        .rounded(theme.radius(RadiusStep::Xs))
                        .bg(theme.tone_warning_bg())
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.tone_warning_fg())
                        .child("control chars escaped"),
                )
            });

        list = list.child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme.space(Space::Xxs))
                .child(key_row)
                .child(val_box),
        );
    }

    let mut card = div()
        .w_full()
        .min_w_0()
        .p(theme.space(Space::Sm))
        .rounded(theme.radius(RadiusStep::Sm))
        .bg(theme.surface_subtle())
        .border_1()
        .border_color(theme.border_default())
        .flex()
        .flex_col()
        .gap(theme.space(Space::Xs))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme.space(Space::Sm))
                .child(
                    div()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!("{title} ({})", rows.len()))),
                )
                .child(
                    div()
                        .text_size(theme.type_px(TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child("Read-only"),
                ),
        );

    if let Some(sub) = subtitle {
        card = card.child(
            div()
                .text_size(theme.type_px(TypeRole::Caption))
                .text_color(theme.ink_muted())
                .child(SharedString::from(sub.to_string())),
        );
    }

    Some(card.child(list))
}
