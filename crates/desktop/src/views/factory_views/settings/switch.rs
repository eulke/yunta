//! The switch shows the value in force. For layered settings a separate checkbox
//! follows the source, or pins its current value before the switch becomes editable.

use super::*;
use crate::views::picker::{checkbox_row, focus_ring};
use gpui::{ClickEvent, Role, Stateful};

/// A disabled switch reports why it cannot move and has no click action or tab stop.
pub(super) fn on_off(
    key: &str,
    label: &str,
    on: bool,
    disabled: Option<&str>,
    t: &DesktopTheme,
    click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<gpui::Div> {
    let id = format!("settings-switch-{key}");
    let track = div()
        .flex()
        .items_center()
        .w(t.scaled(32.))
        .h(t.scaled(18.))
        .px(t.scaled(2.))
        .rounded_full()
        .bg(t.ink_muted())
        .when(on, |track| track.justify_end().bg(t.control_primary_bg()))
        .child(div().size(t.scaled(14.)).rounded_full().bg(if on {
            t.control_primary_ink()
        } else {
            t.surface_base()
        }));
    let control = div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id.clone())
        .role(Role::Switch)
        .aria_label(label.to_owned())
        .aria_toggled(on.into())
        .flex()
        .items_center()
        .gap(t.space(Space::Xs))
        .p(t.space(Space::Xs))
        .rounded(t.radius(RadiusStep::Xs))
        .child(track)
        .child(div().w(t.scaled(22.)).child(if on { "On" } else { "Off" }));
    match disabled {
        Some(why) => control
            .aria_description(why.to_owned())
            .cursor_not_allowed()
            .opacity(0.65),
        None => control
            .tab_index(0)
            .cursor_pointer()
            .hover(|style| style.bg(t.control_highlight()))
            .focus_visible(|style| style.shadow(focus_ring(t)))
            .on_click(click),
    }
}

fn follow_label(field: &ConfigField) -> String {
    let origin = field
        .rules
        .as_ref()
        .and_then(|rules| rules.origin.as_deref());
    match origin {
        Some("Personal") => "Use personal setting".into(),
        Some("Machine") => "Use machine setting".into(),
        Some("Organization" | "Organization policy") => "Use organization setting".into(),
        Some("Shared defaults") => "Use shared setting".into(),
        Some(name) => format!("Use {name} setting"),
        None => "Use default".into(),
    }
}

pub(super) fn controls(
    field: &ConfigField,
    local: Option<&Value>,
    editable: bool,
    t: &DesktopTheme,
    cx: &Context<FactoryWorkspaceView>,
) -> gpui::Div {
    let key = field.path.join(".");
    let on = current_choice(field, local).and_then(|value| value.parse::<bool>().ok());
    let blocked = |value: bool| restriction(field, &Value::Bool(value), None);
    let mut controls = row(t);
    let follows = local.is_none();
    if editable && field.section != "Other" {
        let label = follow_label(field);
        let path = field.path.clone();
        let change = if follows {
            on.filter(|value| blocked(*value).is_none())
                .map(|value| ConfigEdit::Set {
                    path,
                    value: value.into(),
                })
        } else {
            Some(ConfigEdit::Unset { path })
        };
        let check = checkbox_row(
            format!("settings-follow-{key}").into(),
            label.clone().into(),
            None,
            follows,
            t,
        )
        .aria_label(format!("{} · {label}", field.label));
        controls = controls.child(match change {
            Some(edit) => check
                .tab_index(0)
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.patch_settings(vec![edit.clone()], cx);
                })),
            None => check
                .aria_description(
                    on.and_then(blocked)
                        .unwrap_or("Value unavailable")
                        .to_owned(),
                )
                .cursor_not_allowed()
                .opacity(0.65),
        });
    }
    let Some(on) = on else {
        return controls.child(hint("Value unavailable", t));
    };
    let disabled = if !editable {
        Some("Read only")
    } else if follows {
        Some("Clear the checkbox to change this setting.")
    } else {
        blocked(!on)
    };
    let path = field.path.clone();
    controls.child(on_off(
        &key,
        &field.label,
        on,
        disabled,
        t,
        cx.listener(move |view, _, _, cx| {
            view.patch_settings(
                vec![ConfigEdit::Set {
                    path: path.clone(),
                    value: (!on).into(),
                }],
                cx,
            );
        }),
    ))
}
