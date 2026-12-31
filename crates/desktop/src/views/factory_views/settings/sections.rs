//! One list opens at a time. It takes the arrow keys while focus stays on
//! the selector. A search spans all sections and choosing one clears the search.

use super::*;
use crate::actions::DismissOverlay;
use crate::views::picker::{beside, neighbor, select_list, select_option, Select};
use gpui::{MouseDownEvent, ScrollHandle};
use yunta_render::settings_navigation::sections;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Menu {
    Section,
    Owner,
    Project,
}

impl Menu {
    fn id(self) -> &'static str {
        match self {
            Self::Section => "settings-section",
            Self::Owner => "settings-owner",
            Self::Project => "settings-project",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Section => "Settings section",
            Self::Owner => "Settings owner",
            Self::Project => "Project exceptions",
        }
    }

    fn focus(self, panel: &Panel) -> &FocusHandle {
        match self {
            Self::Section => &panel.section_focus,
            Self::Owner => &panel.owner_focus,
            Self::Project => &panel.project_focus,
        }
    }
}

pub(super) struct Choices {
    pub menu: Menu,
    pub names: Vec<String>,
    pub selected: Option<usize>,
    pub shown: String,
    pub pending: Vec<String>,
}

impl Panel {
    pub(super) fn menu_focused(&self, window: &Window) -> bool {
        self.sections
            .as_ref()
            .is_some_and(|open| open.menu.focus(self).is_focused(window))
    }
}

pub(super) struct Open {
    menu: Menu,
    active: usize,
    scroll: ScrollHandle,
}

impl FactoryWorkspaceView {
    pub(super) fn settings_navigation(
        &self,
        form: &ConfigForm,
        searching: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let search = div()
            .debug_selector(|| "settings-search".into())
            .child(self.settings.search.clone());
        let scope = self.store.read(cx).active_settings_scope;
        if scope == ConfigScope::Organization {
            return search;
        }
        let headings = form.fields.iter().map(|field| field.section.as_str());
        let records = RECORDS
            .into_iter()
            .filter(|record| scope != ConfigScope::Shared || matches!(record, Record::Assignment))
            .map(|record| record.id().0);
        let choices = sections(
            headings
                .chain(records)
                .chain([AGENT_PROFILES])
                .chain((scope != ConfigScope::Shared).then_some("Other")),
        );
        let names: Vec<_> = choices
            .into_iter()
            .map(|(name, _)| name.to_owned())
            .collect();
        let selected = names.iter().position(|name| name == &self.settings.section);
        let leeway = form.fields.iter().find(|field| field.leeway.is_some());
        let leeway = leeway.filter(|_| self.leeway.read(cx).is_unfinished(cx));
        let profiles = self.agent_profiles.read(cx).is_unfinished(cx);
        let unfinished = |name: &str| {
            (profiles && name == AGENT_PROFILES)
                || leeway.is_some_and(|field| section(&field.section) == name)
        };
        let pending: Vec<_> = names
            .iter()
            .filter(|name| unfinished(name))
            .cloned()
            .collect();
        let note =
            (!pending.is_empty()).then(|| format!("Unfinished edits in {}", pending.join(" and ")));
        let shown = if searching {
            "Search results"
        } else {
            &self.settings.section
        };
        let selector = self.settings_selector(
            Choices {
                menu: Menu::Section,
                names,
                selected: selected.filter(|_| !searching),
                shown: shown.to_owned(),
                pending,
            },
            t,
            cx,
        );
        let bar = row(t)
            .gap(t.space(Space::Sm))
            .child(selector)
            .child(search.flex_1().min_w(t.scaled(216.)).max_w_full());
        col(t).child(bar).when_some(note, |column, note| {
            column.child(hint(note, t).text_color(t.tone_warning_fg()))
        })
    }

    pub(super) fn settings_selector(
        &self,
        choices: Choices,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let Choices {
            menu,
            names,
            selected,
            shown,
            pending,
        } = choices;
        let open = self.settings.sections.as_ref().filter(|v| v.menu == menu);
        let id = menu.id();
        let label = menu.label();
        let control = Select {
            id: id.into(),
            label: label.into(),
            shown: shown.into(),
            values: names.iter().cloned().map(SharedString::from).collect(),
            changed: false,
            wrong: false,
            off: false,
            open: open.is_some(),
        }
        .draw(t)
        .track_focus(menu.focus(&self.settings))
        .when(!pending.is_empty(), |control| {
            control.aria_description(format!("Unfinished edits in {}", pending.join(" and ")))
        })
        .on_click(cx.listener(move |view, _, window, cx| {
            menu.focus(&view.settings).focus(window, cx);
            view.toggle_sections(menu, selected, cx);
        }))
        .when(open.is_some(), |control| {
            control.on_action(cx.listener(|view, _: &DismissOverlay, _, cx| {
                view.settings.sections = None;
                cx.notify();
            }))
        });
        let rows = open.map(|open| {
            names
                .iter()
                .enumerate()
                .map(|(at, name)| {
                    let label = if pending.contains(name) {
                        format!("{name} · unfinished")
                    } else {
                        name.clone()
                    };
                    let active = open.active == at;
                    let name = name.clone();
                    select_option(
                        format!("{id}-{name}").into(),
                        label.into(),
                        None,
                        selected == Some(at),
                        active,
                        t,
                    )
                    .when(active, |row| row.aria_active_descendant())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        menu.focus(&view.settings).focus(window, cx);
                        view.choose_setting(menu, &name, cx);
                    }))
                })
                .collect::<Vec<_>>()
        });
        let control = beside(
            control.capture_key_down(cx.listener(move |view, event, _, cx| {
                view.walk_sections(menu, event, selected, &names, cx);
            })),
        );
        let selector = if let Some((open, rows)) = open.zip(rows) {
            let t = *t;
            let scroll = open.scroll.clone();
            let close = cx.listener(|view, _: &MouseDownEvent, _, cx| {
                view.settings.sections = None;
                cx.notify();
            });
            control.panel(1, move |room, _, _| {
                select_list(
                    SharedString::from(format!("{id}s")),
                    label,
                    &scroll,
                    &room,
                    &t,
                )
                .debug_selector(move || format!("{id}s"))
                .children(rows)
                .on_mouse_down_out(move |event, window, cx| {
                    if !room.control.contains(&event.position) {
                        close(event, window, cx);
                    }
                })
                .into_any_element()
            })
        } else {
            control
        };
        selector.into_any_element()
    }

    fn choose_setting(&mut self, menu: Menu, name: &str, cx: &mut Context<Self>) {
        self.settings.switch_scope(cx);
        match menu {
            Menu::Section => {
                self.store.update(cx, |s, cx| {
                    s.owners.delivery.close();
                    cx.notify();
                });
                self.settings.section = name.to_owned();
            }
            Menu::Owner => self.choose_settings_owner(name, cx),
            Menu::Project => self.choose_settings_project(name, cx),
        }
        cx.notify();
    }

    fn toggle_sections(&mut self, menu: Menu, selected: Option<usize>, cx: &mut Context<Self>) {
        self.settings.sections = self
            .settings
            .sections
            .as_ref()
            .is_none_or(|open| open.menu != menu)
            .then(|| {
                let active = selected.unwrap_or_default();
                let scroll = ScrollHandle::new();
                scroll.scroll_to_item(active);
                Open {
                    menu,
                    active,
                    scroll,
                }
            });
        cx.notify();
    }

    fn walk_sections(
        &mut self,
        menu: Menu,
        event: &KeyDownEvent,
        selected: Option<usize>,
        names: &[String],
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        if stroke.modifiers.control || stroke.modifiers.alt || stroke.modifiers.platform {
            return;
        }
        let key = stroke.key.as_str();
        let Some(open) = self.settings.sections.as_mut().filter(|v| v.menu == menu) else {
            if matches!(key, "down" | "up") {
                self.toggle_sections(menu, selected, cx);
                cx.stop_propagation();
            }
            return;
        };
        let next = match key {
            "down" | "up" => neighbor(names.len(), Some(open.active), key == "down"),
            "home" => Some(0),
            "end" => names.len().checked_sub(1),
            "enter" | "space" => {
                if let Some(name) = names.get(open.active).filter(|_| !event.is_held) {
                    self.choose_setting(menu, name, cx);
                }
                cx.stop_propagation();
                return;
            }
            "tab" => {
                self.settings.sections = None;
                cx.notify();
                return;
            }
            _ if key.len() == 1 => (1..=names.len())
                .map(|offset| (open.active + offset) % names.len())
                .find(|&at| {
                    names
                        .get(at)
                        .is_some_and(|name| name.to_lowercase().starts_with(key))
                }),
            _ => return,
        };
        if let Some(at) = next {
            open.active = at;
            open.scroll.scroll_to_item(at);
            cx.notify();
        }
        cx.stop_propagation();
    }
}
