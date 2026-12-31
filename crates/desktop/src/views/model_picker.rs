//! The panel a person picks a model in, or the rule of an agent profile, wherever they are: a search,
//! the models under each provider, what the picked one is for with its effort levels, and a last
//! line that never moves.
//!
//! [`yunta_render::model_picker`] holds every rule and every word. A view that shows the panel
//! [holds](HoldsModelPicker) the state of its own place: it hands a [`Shown`] to [`model_panel`]
//! and gets back what the person [`Does`].
//!
//! The keys work the same in all of them. Up and down pick the next model as they move, left and
//! right change its effort, `/` goes to the search, Enter is done and Escape goes one level back.
//! Only where a pick acts at once do the arrows move without it, see
//! [`HoldsModelPicker::ARROWS_PICK`].
//! Tab walks the search, the list, the effort and the links in the order they are painted, and
//! comes round. The list is one stop and so is the effort: the focus is on what is picked.
//!
//! [`ModelPanel`] keeps what only this panel needs, the search field, the scroll and the focuses,
//! so a view has one and opens it as many times as it wants.

use std::collections::BTreeMap;

use gpui::{
    div, percentage, point, prelude::*, px, AccessibleAction, AnyElement, App, ClickEvent, Context,
    Div, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseDownEvent, Pixels, Point,
    Role, ScrollHandle, SharedString, Stateful, Subscription, Text, Transformation, Window,
};
use yunta_domain::id::ProviderId;
use yunta_render::agent_profile_settings::Tab;
use yunta_render::model_picker::{
    About, Dock, EffortLevel, EffortNote, EffortView, Footer, ModelRef, ModelsView, Older,
    PickerAction, Row, Section, EFFORT, LOOK_FOR_NEW_MODELS, SEARCH_MODELS,
};
use yunta_render::new_run::CHOOSE_BY_STEP;

use super::components::{agent_mark, AgentProfileMark, Icon};
use super::picker::{self, entering, focus_ring, panel_body, Room};
use super::text_input::{TextInput, TextInputEvent};
use super::writing_box::turning;
use crate::actions::DismissOverlay;
use crate::theme::{mono_font_family, DesktopTheme};

/// Room for three providers with their newest models over the effort. Past it the list scrolls,
/// so the panel stays beside its control on a tall window.
const MOST_HEIGHT: f32 = 536.;

/// Four models between the search and the effort. With less room beside its control the panel
/// covers it, rather than show one model at a time.
const LEAST_HEIGHT: f32 = 380.;

/// A row of a model and a little air: enough to part the providers in a scrolled list.
const HEADING_HEIGHT: f32 = 32.;

/// Under a picked row that comes in sight, so the row after it shows that more follow.
const ROOM_UNDER_PICK: f32 = 28.;

/// A row of levels this long takes smaller letters to fit in one line.
const DENSE_LEVELS: usize = 5;

/// One line holds this many levels. More of them make a grid of [`LEVELS_IN_LINE`] in a line.
const LEVELS_IN_ONE_LINE: usize = 7;

/// Two even lines for the eight levels a model can have.
const LEVELS_IN_LINE: usize = 4;

/// What a person does in the panel. `P` is what its rows stand for.
#[derive(Debug, Clone)]
pub(crate) enum Does<P> {
    Picks(PickerAction<P>),
    /// Goes back from the models of some steps to the list of steps.
    GoesBack,
    ChoosesByStep,
    ShowsTab(Tab),
    FollowsLatest,
    /// Is done, with what is picked.
    Finishes,
    /// Escape: goes one level back, or is done where there is none.
    Escapes,
}

/// A view that shows a [`model_panel`] and holds what it picks in.
pub(crate) trait HoldsModelPicker: Sized + 'static {
    /// What a row stands for.
    type Pick: Clone + 'static;

    /// Whether the arrows pick each row they come to. In a list where a pick does something and
    /// closes the rows, they only move the focus, and Enter picks.
    const ARROWS_PICK: bool = true;

    fn model_panel(&mut self) -> &mut ModelPanel;

    fn take(&mut self, does: Does<Self::Pick>, window: &mut Window, cx: &mut Context<Self>);

    /// Whether a press at `place`, outside the panel, leaves it open for the control there to
    /// close it with what it does.
    fn stays_for(&self, _place: Point<Pixels>) -> bool {
        false
    }
}

/// What the panel shows.
pub(crate) struct Shown<P> {
    pub(crate) id: &'static str,
    /// What it is, for someone who does not see it.
    pub(crate) label: SharedString,
    pub(crate) head: Option<Head>,
    /// What the search reads while it is empty, and its text.
    pub(crate) search: Option<(&'static str, String)>,
    pub(crate) sections: Vec<Section<P>>,
    pub(crate) no_match: Option<String>,
    pub(crate) dock: Dock,
    pub(crate) follow_latest: Option<String>,
    pub(crate) foot: Foot,
}

/// What stands over the search.
pub(crate) enum Head {
    /// Whose models these are, with the way back to the list of steps when there is one.
    Steps {
        title: String,
        agent_profile: Option<AgentProfileMark>,
        goes_back: bool,
        by_step: bool,
    },
    Tabs(Tab),
}

pub(crate) enum Foot {
    /// How far a pick reaches.
    Reaches(Footer),
    /// The keys a rule writes.
    Writes {
        yaml: Vec<(&'static str, String)>,
        checked: String,
        checking: bool,
    },
}

impl Shown<ModelRef> {
    /// The models of `view`, with nothing over the search.
    pub(crate) fn models(id: &'static str, view: ModelsView) -> Self {
        Self {
            id,
            label: "Model".into(),
            head: None,
            search: Some((SEARCH_MODELS, view.search)),
            sections: view.sections,
            no_match: view.no_match,
            dock: view.dock,
            follow_latest: None,
            foot: Foot::Reaches(view.footer),
        }
    }
}

/// What a view keeps of the panel while it is open and closed.
pub(crate) struct ModelPanel {
    search: Entity<TextInput>,
    _search_events: Subscription,
    scroll: ScrollHandle,
    /// The one picked in the list, or the first a person can pick.
    list: FocusHandle,
    /// The level in force, or the first.
    effort: FocusHandle,
    links: BTreeMap<SharedString, FocusHandle>,
    /// What Tab walks, in the order it is painted.
    stops: Vec<FocusHandle>,
    /// The rows a person can pick, in the order they are painted.
    free: Vec<Place>,
    /// Where the arrows left the focus of a list in which nothing is picked.
    at: Option<Place>,
    /// How many lines the list had when it was last painted.
    lines: usize,
    /// Whether the picked row is on screen.
    shows_pick: bool,
    landing: Option<Landing>,
}

/// What the scroll does once the panel is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Landing {
    /// It just opened: on the choice in force, which takes the focus.
    Opens,
    /// It shows other rows: on the choice in force, and the focus stays.
    Turns,
    /// The pick moved: as little as leaves it in sight.
    Follows,
}

/// Where a row is: its provider, and which of its rows on screen.
type Place = (ProviderId, usize);

/// Where a row and the heading over it are among the lines that scroll.
#[derive(Debug, Clone, Copy)]
struct Spot {
    heading: usize,
    row: usize,
}

impl ModelPanel {
    pub(crate) fn new<V: HoldsModelPicker>(
        theme: DesktopTheme,
        window: &Window,
        cx: &mut Context<V>,
    ) -> Self {
        let search = cx.new(|cx| {
            TextInput::new(SEARCH_MODELS, false, theme, cx)
                .into_form_field(SEARCH_MODELS)
                .plain(14., 21.)
        });
        let events =
            cx.subscribe_in(
                &search,
                window,
                |view: &mut V, _, event, window, cx| match event {
                    TextInputEvent::Changed(text) => {
                        let panel = view.model_panel();
                        panel.scroll.set_offset(point(px(0.), px(0.)));
                        panel.at = None;
                        let search = PickerAction::Search(text.clone());
                        view.take(Does::Picks(search), window, cx);
                    }
                    TextInputEvent::Submitted(_) => {
                        view.take(Does::Picks(PickerAction::TakeFirstMatch), window, cx);
                        view.take(Does::Finishes, window, cx);
                    }
                    TextInputEvent::Cancelled | TextInputEvent::Left(_) => {}
                },
            );
        let handle = || cx.focus_handle().tab_stop(true);
        Self {
            scroll: ScrollHandle::new(),
            list: handle(),
            effort: handle(),
            links: BTreeMap::new(),
            stops: Vec::new(),
            free: Vec::new(),
            at: None,
            lines: 0,
            shows_pick: false,
            landing: None,
            _search_events: events,
            search,
        }
    }

    /// Lands on the choice in force the next time it is painted.
    pub(crate) fn open(&mut self) {
        self.scroll = ScrollHandle::new();
        self.at = None;
        self.landing = Some(Landing::Opens);
    }

    /// Goes to the choice in force among other rows the next time it is painted.
    pub(crate) fn turn(&mut self) {
        self.landing = Some(Landing::Turns);
    }

    /// The focuses of the links painted since [`Self::forget_links`], for a view that paints them
    /// under rows of its own.
    pub(crate) fn links(&self) -> impl Iterator<Item = FocusHandle> + use<> {
        self.stops.clone().into_iter()
    }

    pub(crate) fn forget_links(&mut self) {
        self.stops.clear();
    }

    /// Moves the focus of the list to the next row a person can pick, or to the one before. It
    /// stays at the ends.
    fn step(&mut self, forth: bool) {
        let on = self.at.as_ref();
        let on = on.and_then(|at| self.free.iter().position(|row| row == at));
        let on = on.unwrap_or(0);
        let next = if forth { on + 1 } else { on.saturating_sub(1) };
        if let Some(next) = self.free.get(next) {
            self.at = Some(next.clone());
            self.landing = Some(Landing::Follows);
        }
    }

    /// The focus of the link `id`, the next stop of Tab.
    fn link(&mut self, id: &SharedString, cx: &App) -> FocusHandle {
        let handle = self
            .links
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        self.stops.push(handle.clone());
        handle
    }

    /// The heading that stays at the top while its rows scroll under it, and how far the next one
    /// pushes it out.
    fn stuck(&self, headings: &[usize], height: Pixels) -> Option<(usize, Pixels)> {
        let top = self.scroll.bounds().top() - self.scroll.offset().y;
        let starts = |line: &usize| Some(self.scroll.bounds_for_item(*line)?.top());
        let at = headings
            .iter()
            .rposition(|line| starts(line).is_some_and(|start| start < top))?;
        let next = headings.get(at + 1).and_then(starts);
        let push = next.map_or(px(0.), |next| (next - top - height).min(px(0.)));
        Some((at, push))
    }
}

impl Landing {
    fn scroll(self, scroll: &ScrollHandle, spot: Spot, t: &DesktopTheme) {
        let (Some(row), Some(heading)) = (
            scroll.bounds_for_item(spot.row),
            scroll.bounds_for_item(spot.heading),
        ) else {
            return;
        };
        let view = scroll.bounds();
        let (start, end) = (row.top() - view.top(), row.bottom() - view.top());
        let section = heading.top() - view.top();
        let height = view.size.height;
        let now = -scroll.offset().y;
        let under = t.scaled(ROOM_UNDER_PICK);
        let over = t.scaled(HEADING_HEIGHT);
        let to = match self {
            Self::Opens | Self::Turns if end + under <= height => px(0.),
            Self::Opens | Self::Turns if end + under - section <= height => section,
            Self::Opens | Self::Turns => start - height / 2.,
            Self::Follows if end + under > now + height => end + under - height,
            Self::Follows if start - over < now => start - over,
            Self::Follows => now,
        };
        let to = to.min(scroll.max_offset().y).max(px(0.));
        scroll.set_offset(point(px(0.), -to));
    }
}

fn act<V: HoldsModelPicker>(
    view: &mut V,
    does: Does<V::Pick>,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    if let Does::Picks(
        PickerAction::Pick(_) | PickerAction::PickNext | PickerAction::PickPrevious,
    ) = does
    {
        view.model_panel().landing = Some(Landing::Follows);
    }
    view.take(does, window, cx);
    cx.notify();
}

/// The least height a [`model_panel`] is of use with, for the control that opens it.
pub(crate) fn least_height(t: &DesktopTheme) -> Pixels {
    t.scaled(LEAST_HEIGHT)
}

/// The panel of `shown` for `view`, which it hangs from the control of `room`.
pub(crate) fn model_panel<V: HoldsModelPicker>(
    view: &mut V,
    shown: Shown<V::Pick>,
    room: &Room,
    t: &DesktopTheme,
    window: &mut Window,
    cx: &mut Context<V>,
) -> AnyElement {
    let most = room.most.min(t.scaled(MOST_HEIGHT));
    let control = room.control;
    view.model_panel().forget_links();
    let head = shown.head.map(|head| match head {
        Head::Steps {
            title,
            agent_profile,
            goes_back,
            by_step,
        } => steps_head(view, &title, agent_profile, goes_back, by_step, t, cx),
        Head::Tabs(tab) => tabs(view, tab, t, cx),
    });
    let search = shown
        .search
        .map(|(reads, text)| search_row(view, reads, text, t, window, cx));
    let body = list(view, shown.sections, shown.no_match, t, window, cx);
    let dock = dock(view, shown.dock, shown.follow_latest, t, cx);
    let foot = match shown.foot {
        Foot::Reaches(footer) => reach(view, footer, None, t, cx),
        Foot::Writes {
            yaml,
            checked,
            checking,
        } => writes(view, yaml, checked, checking, t, cx),
    };
    let panel = picker::panel(shown.id, &shown.label, room, t)
        .max_h(most)
        .children(head)
        .children(search)
        .child(body)
        .child(dock)
        .child(foot)
        .on_mouse_down_out(
            cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                // The control that opened the panel closes it itself.
                if !control.contains(&event.position) && !view.stays_for(event.position) {
                    act(view, Does::Finishes, window, cx);
                }
            }),
        )
        .on_key_down(cx.listener(walk::<V>))
        .on_action(cx.listener(|view, _: &DismissOverlay, window, cx| {
            act(view, Does::Escapes, window, cx);
        }));
    entering(panel, "model-panel-entry", t)
}

fn walk<V: HoldsModelPicker>(
    view: &mut V,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let stroke = &event.keystroke;
    if stroke.key == "tab" && is_plain(event) {
        cx.stop_propagation();
        let stops = &view.model_panel().stops;
        picker::walk_stops(stops, !stroke.modifiers.shift, window, cx);
        return;
    }
    walk_models(view, event, window, cx);
}

fn is_plain(event: &KeyDownEvent) -> bool {
    let held = &event.keystroke.modifiers;
    !(held.platform || held.control || held.alt)
}

/// What the keys do in the search, the list and the effort of `view`. Tab is of the panel they are
/// in.
pub(crate) fn walk_models<V: HoldsModelPicker>(
    view: &mut V,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    if !is_plain(event) {
        return;
    }
    let panel = view.model_panel();
    let search = panel.search.focus_handle(cx);
    let searches = panel.stops.contains(&search);
    let in_search = search.is_focused(window);
    let in_list = panel.list.is_focused(window);
    let in_effort = panel.effort.is_focused(window);
    let action = match event.keystroke.key.as_str() {
        "/" if searches && !in_search => {
            cx.stop_propagation();
            search.focus(window, cx);
            return;
        }
        // Where the arrows only move, Enter presses the row they came to.
        "enter" if (in_list && V::ARROWS_PICK) || in_effort => {
            cx.stop_propagation();
            act(view, Does::Finishes, window, cx);
            return;
        }
        "down" | "up" if in_search => {
            cx.stop_propagation();
            let list = panel.list.clone();
            // The arrow lands on the pick when it is on screen, and picks the first row when not.
            if panel.stops.contains(&list) {
                if V::ARROWS_PICK && !panel.shows_pick {
                    act(view, Does::Picks(PickerAction::PickNext), window, cx);
                }
                list.focus(window, cx);
            }
            return;
        }
        key @ ("down" | "up") if in_list && !V::ARROWS_PICK => {
            cx.stop_propagation();
            panel.step(key == "down");
            cx.notify();
            return;
        }
        "down" if in_list => PickerAction::PickNext,
        "up" if in_list => PickerAction::PickPrevious,
        "right" if in_list || in_effort => PickerAction::RaiseEffort,
        "left" if in_list || in_effort => PickerAction::LowerEffort,
        _ => return,
    };
    cx.stop_propagation();
    act(view, Does::Picks(action), window, cx);
}

/// What a press on a control does.
fn does<V: HoldsModelPicker>(
    does: Does<V::Pick>,
    cx: &Context<V>,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let view = cx.weak_entity();
    move |_, window, cx| {
        // best-effort: a press on a view that is gone does nothing.
        let _ = view.update(cx, |view, cx| act(view, does.clone(), window, cx));
    }
}

/// A line of the list that does something. A screen reader presses it wherever it is: what GPUI
/// does on its own is a click at the middle of the line, which for one scrolled out of view is
/// over something else.
fn pressed<V: HoldsModelPicker>(
    line: Stateful<Div>,
    cx: &Context<V>,
    takes: impl Fn(&mut V, &mut Window, &mut Context<V>) + Clone + 'static,
) -> Stateful<Div> {
    let view = cx.weak_entity();
    let read_out = takes.clone();
    line.on_click(cx.listener(move |view, _, window, cx| takes(view, window, cx)))
        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
            // best-effort: a press on a view that is gone does nothing.
            let _ = view.update(cx, |view, cx| read_out(view, window, cx));
        })
}

pub(crate) fn search_row<V: HoldsModelPicker>(
    view: &mut V,
    reads: &'static str,
    text: String,
    t: &DesktopTheme,
    window: &Window,
    cx: &mut Context<V>,
) -> Div {
    let search = view.model_panel().search.clone();
    let handle = search.focus_handle(cx);
    let writing = handle.is_focused(window);
    view.model_panel().stops.push(handle);
    search.update(cx, |search, cx| {
        search.set_theme(*t);
        search.set_form_label(reads, cx);
        search.set_disabled(false, Some(reads.to_string()));
        search.set_text(text, cx);
    });
    picker::search_row(search, "model-search", writing, t)
}

/// Whose models these are, with the way back.
fn steps_head<V: HoldsModelPicker>(
    view: &mut V,
    title: &str,
    agent_profile: Option<AgentProfileMark>,
    goes_back: bool,
    by_step: bool,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Div {
    let back = goes_back.then(|| {
        icon_place(view, "model-back", "Back to every step", t, cx)
            .child(Icon::Back.draw(t, 14., t.ink_muted()))
            .on_click(does(Does::GoesBack, cx))
    });
    let split = by_step.then(|| {
        text_link(view, "model-by-step", CHOOSE_BY_STEP, t, cx)
            .on_click(does(Does::ChoosesByStep, cx))
    });
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(6.))
        .py(t.scaled(6.))
        .min_h(t.scaled(38.))
        .pl(t.scaled(if goes_back { 6. } else { 14. }))
        .pr(t.scaled(12.))
        .border_b_1()
        .border_color(t.border_default())
        .text_size(t.scaled(12.))
        .children(back)
        .children(agent_profile.map(|agent_profile| agent_profile.draw("model-title", t, 18.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(t.scaled(13.))
                .line_height(t.scaled(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.ink_primary())
                .child(Text::new(
                    "model-title".into(),
                    SharedString::from(title.to_string()),
                )),
        )
        .children(split)
}

fn tabs<V: HoldsModelPicker>(view: &mut V, on: Tab, t: &DesktopTheme, cx: &Context<V>) -> Div {
    let tabs = [Tab::Latest, Tab::Fixed].map(|tab| {
        let id = SharedString::from(match tab {
            Tab::Latest => "model-tab-latest",
            Tab::Fixed => "model-tab-fixed",
        });
        let handle = view.model_panel().link(&id, cx);
        let selector = id.to_string();
        let picked = tab == on;
        div()
            .id(id)
            .role(Role::Tab)
            .aria_label(tab.label())
            .aria_selected(picked)
            .debug_selector(move || selector.clone())
            .track_focus(&handle)
            .flex_1()
            .h(t.scaled(40.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(t.scaled(13.))
            .border_b_2()
            .cursor_pointer()
            .map(|cell| {
                if picked {
                    cell.font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.ink_primary())
                        .border_color(t.control_primary_bg())
                } else {
                    cell.font_weight(FontWeight::MEDIUM)
                        .text_color(t.ink_muted())
                        .border_color(gpui::transparent_black())
                        .hover(|cell| cell.text_color(t.ink_primary()))
                }
            })
            .focus_visible(|cell| cell.rounded(t.scaled(6.)).shadow(focus_ring(t)))
            .child(tab.label())
            .on_click(does(Does::ShowsTab(tab), cx))
    });
    div()
        .flex_shrink_0()
        .flex()
        .px(t.scaled(8.))
        .border_b_1()
        .border_color(t.border_default())
        .children(tabs)
}

/// The row the focus of the list is on, and whether it is the picked one: that one when it is on
/// screen, else the one the arrows came `to`, else the first a person can pick.
fn row_in_focus<P>(sections: &[Section<P>], to: Option<&Place>) -> Option<(Place, bool)> {
    let rows = || {
        sections.iter().flat_map(|section| {
            let rows = section.shown().enumerate();
            rows.map(|(at, row)| ((section.provider.clone(), at), row))
        })
    };
    let picked = rows().find(|(_, row)| row.picked);
    let free = || rows().filter(|(_, row)| row.forbidden.is_none());
    let came_to = || free().find(|(place, _)| Some(place) == to);
    let (place, row) = picked.or_else(came_to).or_else(|| free().next())?;
    Some((place, row.picked))
}

/// One model. `list` is the focus of the whole list, which the row has while it is `on`.
fn row<V: HoldsModelPicker>(
    id: String,
    row: Row<V::Pick>,
    older: bool,
    on: bool,
    list: &FocusHandle,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> AnyElement {
    let said = [&row.tag, &row.forbidden].into_iter().flatten().cloned();
    let said = said.collect::<Vec<_>>().join(". ");
    let selector = id.clone();
    let why = SharedString::from(format!("{id}-why")).into();
    let off = row.forbidden.is_some();
    let list = list.clone();
    let picks = row.picks;
    let ink = if off {
        t.ink_muted()
    } else if older && !row.picked {
        t.ink_body()
    } else {
        t.ink_primary()
    };
    let line = div()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(ink)
                .child(SharedString::from(row.label.clone())),
        )
        .children(row.tag.map(|tag| {
            div()
                .flex_shrink_0()
                .text_size(t.scaled(12.))
                .font_weight(FontWeight::NORMAL)
                .text_color(if row.picked {
                    t.ink_body()
                } else {
                    t.ink_muted()
                })
                .child(SharedString::from(tag))
        }))
        .child(if row.picked {
            Icon::Check
                .draw(t, 16., t.tone_accent_fg())
                .into_any_element()
        } else {
            div().size(t.scaled(16.)).flex_shrink_0().into_any_element()
        });
    div()
        .id(SharedString::from(id))
        .role(Role::RadioButton)
        .aria_label(row.label)
        .aria_toggled(row.picked.into())
        .when(!said.is_empty(), |line| line.aria_description(said))
        .debug_selector(move || selector.clone())
        .when(on, |line| line.track_focus(&list))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .justify_center()
        .min_h(t.scaled(31.))
        .pl(t.scaled(34.))
        .pr(t.scaled(8.))
        .rounded(t.scaled(7.))
        .line_height(t.scaled(20.))
        .when(row.picked, |line| {
            line.bg(t.control_selected())
                .font_weight(FontWeight::SEMIBOLD)
        })
        .focus_visible(|line| line.shadow(focus_ring(t)))
        .child(line)
        .children(row.forbidden.map(|words| {
            div()
                .pb(t.scaled(6.))
                .text_size(t.scaled(12.))
                .line_height(t.scaled(17.))
                .font_weight(FontWeight::NORMAL)
                .text_color(t.ink_muted())
                .child(Text::new(why, words.into()))
        }))
        .map(|line| {
            if off {
                return line.cursor_not_allowed();
            }
            line.cursor_pointer()
                .when(!row.picked, |line| {
                    line.hover(|line| line.bg(t.control_active()))
                })
                .map(|line| {
                    let pick = Does::Picks(PickerAction::Pick(picks));
                    pressed(line, cx, move |view, window, cx| {
                        list.focus(window, cx);
                        act(view, pick.clone(), window, cx);
                    })
                })
        })
        .into_any_element()
}

/// The name of a provider over its rows, with what to know of it.
fn heading<P>(section: &Section<P>, t: &DesktopTheme) -> Div {
    let ink = if section.rows.is_empty() {
        t.ink_muted()
    } else {
        t.ink_primary()
    };
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .min_h(t.scaled(HEADING_HEIGHT))
        .px(t.scaled(8.))
        .bg(t.surface_overlay())
        .text_size(t.scaled(13.))
        .line_height(t.scaled(18.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(ink)
        .child(agent_mark(section.cli, t, 16., ink))
        .child(
            div()
                .flex_shrink_0()
                .child(SharedString::from(section.name.clone())),
        )
        .children(section.status.clone().map(|status| {
            div()
                .flex_1()
                .min_w_0()
                .text_right()
                .text_size(t.scaled(12.))
                .font_weight(FontWeight::NORMAL)
                .text_color(t.tone_warning_fg())
                .child(SharedString::from(status))
        }))
}

fn fold<V: HoldsModelPicker>(
    view: &mut V,
    provider: &ProviderId,
    older: &Older<V::Pick>,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Stateful<Div> {
    let id = SharedString::from(format!("model-older-{provider}"));
    let selector = id.to_string();
    let handle = view.model_panel().link(&id, cx);
    let open = older.open;
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(older.label.clone())
        .aria_expanded(open)
        .debug_selector(move || selector.clone())
        .track_focus(&handle)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(t.scaled(10.))
        .min_h(t.scaled(31.))
        .pl(t.scaled(34.))
        .pr(t.scaled(8.))
        .rounded(t.scaled(7.))
        .text_size(t.scaled(13.))
        .line_height(t.scaled(20.))
        .text_color(t.ink_muted())
        .cursor_pointer()
        .hover(|line| line.bg(t.control_active()))
        .focus_visible(|line| line.shadow(focus_ring(t)))
        .child(SharedString::from(older.label.clone()))
        .child(Icon::Down.draw(t, 14., t.ink_muted()).when(open, |icon| {
            icon.with_transformation(Transformation::rotate(percentage(0.5)))
        }))
        .map(|line| {
            let fold = Does::Picks(PickerAction::FoldOlder(provider.clone()));
            pressed(line, cx, move |view, window, cx| {
                act(view, fold.clone(), window, cx);
            })
        })
}

pub(crate) fn list<V: HoldsModelPicker>(
    view: &mut V,
    sections: Vec<Section<V::Pick>>,
    no_match: Option<String>,
    t: &DesktopTheme,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let panel = view.model_panel();
    let focused = row_in_focus(&sections, panel.at.as_ref());
    let handle = panel.list.clone();
    let mut free = Vec::new();
    let mut lines: Vec<AnyElement> = Vec::new();
    let mut headings: Vec<usize> = Vec::new();
    let mut names: Vec<Div> = Vec::new();
    let mut spot = None;
    for (at, section) in sections.into_iter().enumerate() {
        let top = lines.len();
        headings.push(top);
        names.push(heading(&section, t));
        lines.push(
            heading(&section, t)
                .id(SharedString::from(format!(
                    "model-provider-{}",
                    section.provider
                )))
                .role(Role::Heading)
                .aria_label(section.name.clone())
                .when_some(section.status.clone(), |line, status| {
                    line.aria_description(status)
                })
                .when(at > 0, |line| line.mt(t.scaled(6.)))
                .into_any_element(),
        );
        let mut shown = 0;
        let mut push = |view: &mut V, lines: &mut Vec<AnyElement>, row: Row<V::Pick>, older| {
            let place = (section.provider.clone(), shown);
            let on = focused.as_ref().is_some_and(|(on, _)| *on == place);
            if row.forbidden.is_none() {
                free.push(place);
            }
            if on {
                view.model_panel().stops.push(handle.clone());
                spot = Some(Spot {
                    heading: top,
                    row: lines.len(),
                });
            }
            let id = format!("model-{}-{shown}", section.provider);
            lines.push(self::row(id, row, older, on, &handle, t, cx));
            shown += 1;
        };
        for row in section.rows {
            push(view, &mut lines, row, false);
        }
        if let Some(older) = section.older {
            lines.push(fold(view, &section.provider, &older, t, cx).into_any_element());
            for row in older.rows {
                push(view, &mut lines, row, true);
            }
        }
        if let Some(refused) = section.refused {
            let id = SharedString::from(format!("model-refused-{}", section.provider));
            lines.push(
                div()
                    .py(t.scaled(6.))
                    .pl(t.scaled(34.))
                    .pr(t.scaled(8.))
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(19.))
                    .text_color(t.ink_muted())
                    .child(Text::new(id.into(), refused.into()))
                    .into_any_element(),
            );
        }
    }
    if let Some(no_match) = no_match {
        lines.push(
            div()
                .px(t.scaled(10.))
                .py(t.scaled(18.))
                .text_color(t.ink_muted())
                .child(Text::new("model-no-match".into(), no_match.into()))
                .into_any_element(),
        );
    }
    view.model_panel().free = free;
    let shows_pick = focused.is_some_and(|(_, picked)| picked);
    settle(view, lines.len(), spot, shows_pick, t, window, cx);
    let panel = view.model_panel();
    let stuck = panel.stuck(&headings, t.scaled(HEADING_HEIGHT));
    let stuck = stuck.and_then(|(at, push)| {
        let name = names.into_iter().nth(at)?;
        let over = div().absolute().top(push).left(t.scaled(6.));
        Some(over.right(t.scaled(6.)).child(name))
    });
    panel_body(&panel.scroll, lines, t)
        .overflow_hidden()
        .children(stuck)
        .id("model-list")
        .debug_selector(|| "model-list".into())
        .role(Role::RadioGroup)
        .aria_label("Model")
}

/// Scrolls and focuses once the list is painted, and paints it again when what it says of its own
/// scroll comes from a list with other lines.
fn settle<V: HoldsModelPicker>(
    view: &mut V,
    lines: usize,
    on: Option<Spot>,
    shows_pick: bool,
    t: &DesktopTheme,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let panel = view.model_panel();
    panel.shows_pick = shows_pick;
    let changed = std::mem::replace(&mut panel.lines, lines) != lines;
    let landing = panel.landing.take();
    if landing.is_none() && !changed {
        return;
    }
    let scroll = panel.scroll.clone();
    let first = if on.is_some() {
        Some(panel.list.clone())
    } else {
        panel.stops.first().cloned()
    };
    let (view, t) = (cx.entity(), *t);
    window.defer(cx, move |window, cx| {
        if let (Some(landing), Some(spot)) = (landing, on) {
            landing.scroll(&scroll, spot, &t);
        }
        if landing == Some(Landing::Opens) {
            if let Some(first) = first {
                first.focus(window, cx);
            }
        }
        view.update(cx, |_, cx| cx.notify());
    });
}

/// What the picked model is for, and its effort levels.
fn dock<V: HoldsModelPicker>(
    view: &mut V,
    dock: Dock,
    follow_latest: Option<String>,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Div {
    let about = match dock.about {
        About::Words(words) => {
            div().child(Text::new("model-about".into(), SharedString::from(words)))
        }
        About::Id(id) => div()
            .font_family(mono_font_family())
            .text_size(t.scaled(12.))
            .text_color(t.ink_muted())
            .child(Text::new("model-about".into(), SharedString::from(id))),
    };
    let follow = follow_latest.map(|label| {
        text_link(view, "model-follow-latest", label, t, cx).on_click(does(Does::FollowsLatest, cx))
    });
    let head = |note: Option<AnyElement>| {
        div()
            .mt(t.scaled(9.))
            .mb(t.scaled(5.))
            .flex()
            .items_center()
            .justify_between()
            .gap(t.scaled(12.))
            .text_size(t.scaled(12.))
            .line_height(t.scaled(18.))
            .text_color(t.ink_muted())
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(EFFORT),
            )
            .children(note)
    };
    let effort = match dock.effort {
        EffortView::Unsaid => None,
        EffortView::None(words) => Some(
            div().child(head(None)).child(
                div()
                    .py(t.scaled(6.))
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(20.))
                    .text_color(t.ink_muted())
                    .child(Text::new("model-no-effort".into(), words.into())),
            ),
        ),
        EffortView::Levels { levels, note } => {
            let levels = self::levels(view, levels, t, cx);
            let note = note.map(|note| match note {
                EffortNote::Says(words) => div()
                    .min_w_0()
                    .text_right()
                    .child(Text::new("model-effort-note".into(), words.into()))
                    .into_any_element(),
                EffortNote::TakeOwn(label) => text_link(view, "model-effort-own", label, t, cx)
                    .on_click(does(Does::Picks(PickerAction::TakeOwnEffort), cx))
                    .into_any_element(),
            });
            Some(div().child(head(note)).child(levels))
        }
    };
    div()
        .flex_shrink_0()
        .border_t_1()
        .border_color(t.border_default())
        .px(t.scaled(14.))
        .pt(t.scaled(10.))
        .pb(t.scaled(12.))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_x(t.scaled(6.))
                .text_size(t.scaled(13.))
                .line_height(t.scaled(18.))
                .text_color(t.ink_body())
                .child(about.max_w_full())
                .children(follow),
        )
        .children(effort)
}

fn levels<V: HoldsModelPicker>(
    view: &mut V,
    levels: Vec<EffortLevel>,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Stateful<Div> {
    let count = levels.len();
    let dense = count > DENSE_LEVELS;
    let grid = count > LEVELS_IN_ONE_LINE;
    let on = levels
        .iter()
        .position(|level| level.picked)
        .unwrap_or_default();
    let effort = view.model_panel().effort.clone();
    view.model_panel().stops.push(effort.clone());
    // The one in force stands out of the row: lighter than it in both themes.
    let raised = if t.surface_overlay().l > 0.5 {
        t.surface_overlay()
    } else {
        t.control_active()
    };
    let cells = levels.into_iter().enumerate().map(|(at, level)| {
        let id = SharedString::from(format!("model-effort-{}", level.level));
        let selector = id.to_string();
        let effort = effort.clone();
        let takes = level.level;
        div()
            .id(id)
            .role(Role::RadioButton)
            .aria_label(level.label.clone())
            .aria_toggled(level.picked.into())
            .debug_selector(move || selector.clone())
            .when(at == on, |cell| cell.track_focus(&effort))
            .map(|cell| {
                if grid {
                    cell.flex_1().min_w_0()
                } else {
                    cell.flex_auto()
                }
            })
            .flex()
            .items_center()
            .justify_center()
            .h(t.scaled(28.))
            .px(t.scaled(if dense { 4. } else { 7. }))
            .rounded(t.scaled(6.))
            .whitespace_nowrap()
            .cursor_pointer()
            .map(|cell| {
                if level.picked {
                    cell.bg(raised)
                        .shadow(t.shadow(t.tokens.shadows.sm))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.ink_primary())
                } else {
                    cell.font_weight(FontWeight::MEDIUM)
                        .text_color(t.ink_muted())
                        .hover(|cell| cell.text_color(t.ink_primary()))
                }
            })
            .focus_visible(|cell| cell.shadow(focus_ring(t)))
            .child(SharedString::from(level.label))
            .on_click(cx.listener(move |view, _, window, cx| {
                let level = PickerAction::TakeEffort(takes.clone());
                act(view, Does::Picks(level), window, cx);
                effort.focus(window, cx);
            }))
            .into_any_element()
    });
    let mut cells: Vec<AnyElement> = cells.collect();
    let mut rows = Vec::new();
    while grid && !cells.is_empty() {
        let rest = cells.split_off(cells.len().min(LEVELS_IN_LINE));
        let missing = LEVELS_IN_LINE - cells.len();
        rows.push(
            div()
                .flex()
                .gap(t.scaled(2.))
                .children(std::mem::replace(&mut cells, rest))
                .children((0..missing).map(|_| div().flex_1())),
        );
    }
    div()
        .id("model-effort")
        .debug_selector(|| "model-effort".into())
        .role(Role::RadioGroup)
        .aria_label(EFFORT)
        .flex()
        .map(|group| {
            if grid {
                group.flex_col()
            } else {
                group.flex_wrap()
            }
        })
        .gap(t.scaled(2.))
        .p(t.scaled(2.))
        .rounded(t.scaled(8.))
        .bg(t.surface_canvas())
        .text_size(t.scaled(if dense { 12. } else { 13. }))
        .children(cells)
        .children(rows)
}

/// The last line of a panel: how far a pick reaches, and `instead` or when the lists came.
pub(crate) fn reach<V: HoldsModelPicker>(
    view: &mut V,
    footer: Footer,
    instead: Option<AnyElement>,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Div {
    let end = div().flex().items_center().gap(t.scaled(2.));
    let end = match instead {
        Some(instead) => end.child(instead),
        None => end
            .whitespace_nowrap()
            .child(Text::new("model-checked".into(), footer.checked.into()))
            .child(look_for_new(view, footer.checking, t, cx)),
    };
    last_line(t)
        .justify_between()
        .gap(t.scaled(12.))
        .text_size(t.scaled(12.))
        .text_color(t.ink_muted())
        .child(
            div()
                .min_w_0()
                .child(Text::new("model-reach".into(), footer.scope.into())),
        )
        .child(end.flex_shrink_0())
}

fn writes<V: HoldsModelPicker>(
    view: &mut V,
    yaml: Vec<(&'static str, String)>,
    checked: String,
    checking: bool,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Div {
    let said = yaml.iter().map(|(key, value)| format!("{key}: {value}"));
    let said = said.collect::<Vec<_>>().join(" ");
    let keys = yaml.into_iter().map(|(key, value)| {
        div()
            .flex()
            .child(SharedString::from(format!("{key}: ")))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.ink_body())
                    .child(SharedString::from(value)),
            )
    });
    last_line(t)
        .py(t.scaled(4.))
        .gap(t.scaled(8.))
        .child(
            div()
                .id("model-yaml")
                .role(Role::Label)
                .aria_label(said)
                .flex_1()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_x(t.scaled(14.))
                .font_family(mono_font_family())
                .text_size(t.scaled(12.))
                .line_height(t.scaled(18.))
                .text_color(t.ink_muted())
                .children(keys),
        )
        .child(look_for_new(view, checking, t, cx).aria_description(checked))
}

fn last_line(t: &DesktopTheme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .min_h(t.scaled(34.))
        .pl(t.scaled(14.))
        .pr(t.scaled(8.))
        .border_t_1()
        .border_color(t.border_default())
}

fn look_for_new<V: HoldsModelPicker>(
    view: &mut V,
    checking: bool,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Stateful<Div> {
    let sign = if checking {
        turning(Icon::Refresh, 14., t.ink_muted(), t).into_any_element()
    } else {
        Icon::Refresh.draw(t, 14., t.ink_muted()).into_any_element()
    };
    icon_place(view, "model-look-for-new", LOOK_FOR_NEW_MODELS, t, cx)
        .child(sign)
        .on_click(does(Does::Picks(PickerAction::LookForNew), cx))
}

/// The button of an icon, which Tab stops at.
fn icon_place<V: HoldsModelPicker>(
    view: &mut V,
    id: &'static str,
    label: &'static str,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Stateful<Div> {
    let handle = view.model_panel().link(&id.into(), cx);
    picker::icon_place(id, label, t).track_focus(&handle)
}

/// Words that do something, which Tab stops at.
pub(crate) fn text_link<V: HoldsModelPicker>(
    view: &mut V,
    id: &'static str,
    label: impl Into<SharedString>,
    t: &DesktopTheme,
    cx: &Context<V>,
) -> Stateful<Div> {
    let handle = view.model_panel().link(&id.into(), cx);
    picker::text_link(id, label, t).track_focus(&handle)
}
