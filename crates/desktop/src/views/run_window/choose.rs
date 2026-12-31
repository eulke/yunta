//! The lists that open from a control, including the recipient and run menus.
//!
//! The focus stays on the control and the arrows walk the list, so closing it takes the person
//! nowhere. One list is open at a time.

use std::rc::Rc;

use gpui::{
    div, prelude::*, AnyElement, Context, Div, FocusHandle, KeyDownEvent, MouseDownEvent, Role,
    ScrollHandle, SharedString, Stateful, Window,
};
use yunta_render::run_window::{Action, Audience, Press};

use super::piece::Does;
use super::RunWindowView;
use crate::run_window::{Evidence, RecordSection};
use crate::theme::DesktopTheme;
use crate::views::components::{AgentProfileMark, Icon};
use crate::views::picker::{beside, select_list, select_option, Room, Select};

/// The width a select may take. Two reviewers of one step differ in the end of their names, which
/// has to show.
const SELECT_MOST: f32 = 270.;

pub(super) const OPEN_RECORD: Does = Does::Show(Evidence::Record(RecordSection::Events), None);

#[derive(Debug, Clone)]
pub(super) struct Value {
    pub(super) label: SharedString,
    pub(super) agent_profile: Option<AgentProfileMark>,
    pub(super) picked: bool,
    pub(super) does: Does,
}

pub(super) struct OpenList {
    /// The control it hangs from.
    of: SharedString,
    active: usize,
    scroll: ScrollHandle,
}

impl RunWindowView {
    pub(super) fn is_list_open(&self, of: &str) -> bool {
        self.list.as_ref().is_some_and(|list| *list.of == *of)
    }

    pub(super) fn select(
        &mut self,
        id: &'static str,
        label: impl Into<SharedString>,
        values: Vec<Value>,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let label = label.into();
        let picked = values.iter().find(|value| value.picked);
        let shown = picked.map(|value| value.label.clone());
        let select = Select {
            id: id.into(),
            label: label.clone(),
            shown: shown.unwrap_or_default(),
            values: values.iter().map(|value| value.label.clone()).collect(),
            changed: false,
            wrong: false,
            off: false,
            open: self.is_list_open(id),
        };
        let handle = self.handle(&id.into(), cx);
        self.opens(
            select.draw(t).max_w(t.scaled(SELECT_MOST)),
            &handle,
            id,
            label,
            Role::ListBox,
            values,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn opens(
        &self,
        control: Stateful<Div>,
        handle: &FocusHandle,
        id: &'static str,
        label: SharedString,
        role: Role,
        values: Vec<Value>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let values: Rc<[Value]> = values.into();
        let (to_toggle, to_walk) = (Rc::clone(&values), Rc::clone(&values));
        let control = control
            .track_focus(handle)
            .on_click(cx.listener(move |view, _, _, cx| view.toggle_list(id, &to_toggle, cx)))
            // Before the control takes Enter for a press of its own.
            .capture_key_down(cx.listener(move |view, event, window, cx| {
                view.walk_list(event, id, &to_walk, window, cx);
            }));
        let control = beside(control);
        if !self.is_list_open(id) {
            return control.into_any_element();
        }
        let view = cx.entity();
        let panel = control.panel(1, move |room, _, cx| {
            view.update(cx, |view, cx| view.list(&label, role, &values, &room, cx))
        });
        panel.into_any_element()
    }

    fn list(
        &self,
        label: &str,
        role: Role,
        values: &[Value],
        room: &Room,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = self.theme(cx);
        let Some(open) = &self.list else {
            return div().into_any_element();
        };
        let control = room.control;
        let is_menu = role == Role::Menu;
        select_list("run-list", label, &open.scroll, room, &t)
            .role(role)
            .children(values.iter().enumerate().map(|(at, value)| {
                let id = format!("{}-value-{at}", open.of);
                let active = at == open.active;
                let does = value.does.clone();
                let recipient = matches!(
                    does,
                    Does::Act(Action::WriteTo(_) | Action::AddressMessage(_))
                );
                let private = does == Does::Act(Action::AddressMessage(Audience::SideChat));
                let leading = if private {
                    Some(
                        Icon::Lock
                            .draw(&t, 18., t.tone_accent_fg())
                            .into_any_element(),
                    )
                } else {
                    value
                        .agent_profile
                        .as_ref()
                        .map(|agent_profile| agent_profile.draw(&id, &t, 18.).into_any_element())
                };
                select_option(
                    id.into(),
                    value.label.clone(),
                    leading,
                    value.picked,
                    active,
                    &t,
                )
                .when(is_menu, |row| row.role(Role::MenuItem))
                .when(is_menu && recipient, |row| {
                    row.role(Role::MenuItemRadio)
                        .aria_toggled(value.picked.into())
                })
                .when(private, |row| {
                    row.aria_description("Only you")
                        .child(div().text_color(t.ink_muted()).child("Only you"))
                })
                .when(does == Does::Act(Action::Press(Press::Interrupt)), |row| {
                    row.mt(t.scaled(5.))
                        .border_t_1()
                        .border_color(t.border_subtle())
                })
                .when(does == OPEN_RECORD, |row| row.aria_keyshortcuts("["))
                .when(active, |row| row.aria_active_descendant())
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.pick(&does, window, cx);
                }))
            }))
            .on_mouse_down_out(cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                // A press on the control closes the list by itself.
                if !control.contains(&event.position) {
                    view.list = None;
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    fn pick(&mut self, does: &Does, window: &mut Window, cx: &mut Context<Self>) {
        self.list = None;
        self.does(does, window, cx);
        cx.notify();
    }

    fn toggle_list(&mut self, of: &'static str, values: &[Value], cx: &mut Context<Self>) {
        self.list = (!self.is_list_open(of)).then(|| {
            let active = values.iter().position(|value| value.picked);
            let active = active.unwrap_or_default();
            let scroll = ScrollHandle::new();
            scroll.scroll_to_item(active);
            OpenList {
                of: of.into(),
                active,
                scroll,
            }
        });
        cx.notify();
    }

    fn walk_list(
        &mut self,
        event: &KeyDownEvent,
        of: &'static str,
        values: &[Value],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        if stroke.modifiers.modified() {
            return;
        }
        let key = stroke.key.as_str();
        let Some(list) = self.list.as_mut().filter(|list| *list.of == *of) else {
            if matches!(key, "down" | "up") {
                self.toggle_list(of, values, cx);
                cx.stop_propagation();
            }
            return;
        };
        let last = values.len().saturating_sub(1);
        let goes_to = match key {
            "down" if list.active >= last => 0,
            "down" => list.active + 1,
            "up" if list.active == 0 => last,
            "up" => list.active - 1,
            "home" => 0,
            "end" => last,
            "enter" | "space" => {
                let does = values.get(list.active).map(|value| value.does.clone());
                if let Some(does) = does.filter(|_| !event.is_held) {
                    self.pick(&does, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            // Leaves the control, and its list with it.
            "tab" => {
                self.list = None;
                cx.notify();
                return;
            }
            _ => return,
        };
        list.active = goes_to;
        list.scroll.scroll_to_item(goes_to);
        cx.notify();
        cx.stop_propagation();
    }
}
