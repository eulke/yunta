//! How far a step goes by itself, for one layer: whom the layer speaks for, who is stricter, and
//! the options with the cases of the one that is picked.
//!
//! The daemon words it whole and says what is picked, see
//! [`yunta_domain::settings::LeewaySetting`]. What a person does here goes to the draft of the
//! layer at once, as any other choice of Settings. This view holds only what is not a value yet:
//! an option that lacks the case it needs, a line with nothing written, and the cases of the
//! options a person went through, which come back with them. While something is not a value the
//! layer is not saved, and its fields say what it lacks.

use std::collections::BTreeMap;

use gpui::{
    canvas, AnyElement, Bounds, EventEmitter, FontWeight, Pixels, Role, ScrollHandle, Subscription,
    WeakFocusHandle,
};
use serde_json::Value;
use yunta_domain::settings::{ConfigEdit, ConfigField, LeewayChoice, LeewayPlaces, LeewaySetting};

use super::written::{says_the_same, value_from, Cases};
use super::{layer, value_at, Layer};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::components::Icon;
use crate::views::factory_views::*;
use crate::views::picker::{icon_place, text_link};
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::views::ways::{bring_into_sight, ways, Way, WORDS_START};
use crate::views::writing_box::side_button;
use crate::workspace::DesktopStore;

/// A pane narrower than this has the options under what they are about.
const NARROW: f32 = 620.;

/// Holds what the layer is about in lines of about forty letters.
const ABOUT_WIDTH: f32 = 252.;

/// Past this a line under an option is long to follow.
const OPTIONS_WIDTH: f32 = 620.;

/// Holds a number of four figures.
const FILES_WIDTH: f32 = 64.;

/// What a person goes to has this much around it on the page, for its ring to show whole.
const AROUND: f32 = 8.;

const WAYS: &str = "settings-ways";
const ADD: &str = "settings-add-place";

/// An edit for the draft of the layer on screen, made on one option.
pub(in crate::views::factory_views) struct LeewayEdit {
    /// The key of the option.
    pub(super) on: String,
    pub(super) edit: ConfigEdit,
}

pub(in crate::views::factory_views) struct LeewayView {
    store: Entity<DesktopStore>,
    layers: BTreeMap<Layer, Written>,
    fields: Fields,
    handles: BTreeMap<SharedString, FocusHandle>,
    /// How wide the pane is.
    width: f32,
    /// What scrolls the page of its section, while that is the one on screen, and whose layer.
    page: Option<(Layer, ScrollHandle)>,
    options: ScrollHandle,
    /// What had the focus when it painted last, and whether another thing has it now.
    focus: Option<WeakFocusHandle>,
    came: bool,
    /// What a person pressed is gone, so they go to the option that is picked.
    lands: bool,
}

/// What a person wrote in one layer besides the value of its draft.
#[derive(Default)]
struct Written {
    unfinished: Option<Unfinished>,
    /// The cases of each option they went through, by its key.
    kept: BTreeMap<String, Cases>,
}

/// An option whose cases are no value.
#[derive(Clone)]
struct Unfinished {
    on: String,
    /// What the draft holds under it. Another value there takes its place.
    over: Option<Value>,
    why: String,
}

/// The fields of the cases on screen, of one option of one layer.
#[derive(Default)]
struct Fields {
    of: Option<(Layer, String)>,
    places: Vec<Line>,
    files: Option<Line>,
}

struct Line {
    input: Entity<TextInput>,
    _events: Subscription,
}

/// The setting of the layer on screen as its draft has it.
struct Shown {
    path: Vec<String>,
    label: String,
    leeway: LeewaySetting,
    value: Option<Value>,
    is_editable: bool,
}

impl EventEmitter<LeewayEdit> for LeewayView {}

fn way_id(key: &str) -> SharedString {
    format!("settings-way-{key}").into()
}

/// The lines of the places of `way`. A list that is always there has one to write in.
fn lines(way: &LeewayChoice, cases: &Cases) -> Vec<String> {
    let is_always_there = way.places.as_ref().is_some_and(|it| it.opens.is_none());
    if cases.places.is_empty() && is_always_there {
        return vec![String::new()];
    }
    cases.places.clone()
}

impl Shown {
    fn of(field: &ConfigField, values: &Value, is_editable: bool) -> Option<Self> {
        Some(Self {
            path: field.path.clone(),
            label: field.label.clone(),
            leeway: field.leeway.clone()?,
            value: value_at(values, &field.path).cloned(),
            is_editable,
        })
    }

    /// The option a person is on: the one they did not finish, else the one the draft picks.
    fn picked(&self, unfinished: Option<&Unfinished>) -> Option<&LeewayChoice> {
        let options = &self.leeway.options;
        let on = |key: &String| options.iter().find(|way| way.key == *key);
        unfinished
            .and_then(|it| on(&it.on))
            .or_else(|| options.iter().find(|way| way.picked))
    }
}

impl LeewayView {
    pub(in crate::views::factory_views) fn new(
        store: Entity<DesktopStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            layers: BTreeMap::new(),
            fields: Fields::default(),
            handles: BTreeMap::new(),
            width: 0.,
            page: None,
            options: ScrollHandle::new(),
            focus: None,
            came: false,
            lands: false,
        }
    }

    /// Forgets every layer: they are of a daemon the app left.
    pub(in crate::views::factory_views) fn forget(&mut self, cx: &mut Context<Self>) {
        self.layers.clear();
        self.fields = Fields::default();
        cx.notify();
    }

    /// Settings paints it in a pane `width` wide, on the page of its section or not.
    pub(super) fn paints_in(&mut self, width: f32, on_its_page: bool, cx: &mut Context<Self>) {
        let of = on_its_page.then(|| layer(self.store.read(cx)));
        if self.page.as_ref().map(|(of, _)| of) != of.as_ref() {
            self.page = of.map(|of| (of, ScrollHandle::new()));
        }
        if (self.width - width).abs() >= 1. {
            self.width = width;
            cx.notify();
        }
    }

    /// What scrolls the page of its section, while that is the one on screen.
    pub(super) fn page(&self) -> Option<&ScrollHandle> {
        self.page.as_ref().map(|(_, page)| page)
    }

    /// Whether an option of the layer on screen lacks something to be a value.
    pub(in crate::views::factory_views) fn is_unfinished(&self, cx: &App) -> bool {
        let shown = self.shown(cx);
        shown.is_some_and(|shown| self.unfinished(&shown, cx).is_some())
    }

    /// The draft did not take what was written on the option `on`.
    pub(super) fn is_refused(&mut self, on: String, why: String, cx: &mut Context<Self>) {
        let over = self.shown(cx).and_then(|shown| shown.value);
        self.here(cx).unfinished = Some(Unfinished { on, over, why });
        cx.notify();
    }

    fn shown(&self, cx: &App) -> Option<Shown> {
        let store = self.store.read(cx);
        let scope = store.active_settings_scope;
        let editor = store.config_editors.get(&scope)?;
        let form = editor.fields.as_ref().ok()?;
        let is_editable = store.can_edit_config(scope) && !editor.read_only && !editor.saving;
        let mut fields = form.fields.iter();
        fields.find_map(|field| Shown::of(field, &form.values, is_editable))
    }

    fn here(&mut self, cx: &App) -> &mut Written {
        let on = layer(self.store.read(cx));
        self.layers.entry(on).or_default()
    }

    fn unfinished(&self, shown: &Shown, cx: &App) -> Option<&Unfinished> {
        let written = self.layers.get(&layer(self.store.read(cx)))?;
        let unfinished = written.unfinished.as_ref()?;
        (unfinished.over == shown.value).then_some(unfinished)
    }

    /// The cases of `way` as a person has them on screen: what they wrote while it says the same as
    /// the draft, else what the draft says.
    fn cases(&self, way: &LeewayChoice, shown: &Shown, cx: &App) -> Cases {
        let held = Cases::of(way);
        let written = self.layers.get(&layer(self.store.read(cx)));
        let kept = written.and_then(|it| it.kept.get(&way.key));
        let is_unfinished = self
            .unfinished(shown, cx)
            .is_some_and(|it| it.on == way.key);
        kept.filter(|kept| is_unfinished || says_the_same(way, kept, &held))
            .cloned()
            .unwrap_or(held)
    }

    /// Puts a person on the option `key`, with the cases they left there.
    fn pick(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(shown) = self.shown(cx) else {
            return;
        };
        let mut options = shown.leeway.options.iter();
        let Some(way) = options.find(|way| way.key == *key) else {
            return;
        };
        let kept = self.here(cx).kept.get(key).cloned();
        let cases = kept.unwrap_or_else(|| Cases::of(way));
        self.write(way, cases, &shown, cx);
    }

    /// Writes `cases` as the ones of `way`, which is picked with them. They go to the draft when
    /// they are a value that it does not hold.
    fn write(&mut self, way: &LeewayChoice, cases: Cases, shown: &Shown, cx: &mut Context<Self>) {
        let value = value_from(way, &cases);
        let was = shown.value.clone();
        let is_same = value.is_some() && value == was;
        let written = self.here(cx);
        written.kept.insert(way.key.clone(), cases);
        written.unfinished = value.is_none().then(|| Unfinished {
            on: way.key.clone(),
            over: was,
            why: way.needs.clone().unwrap_or_default(),
        });
        if let Some(value) = value.filter(|_| !is_same) {
            let path = shown.path.clone();
            cx.emit(LeewayEdit {
                on: way.key.clone(),
                edit: ConfigEdit::Set { path, value },
            });
        }
        cx.notify();
    }

    fn reset(&mut self, on: String, path: Vec<String>, cx: &mut Context<Self>) {
        self.here(cx).unfinished = None;
        self.lands = true;
        cx.emit(LeewayEdit {
            on,
            edit: ConfigEdit::Unset { path },
        });
        cx.notify();
    }

    // The fields of the cases.

    /// What the fields on screen say.
    fn on_screen(&self, cx: &App) -> Cases {
        let says = |line: &Line| line.input.read(cx).text().to_owned();
        let files = self.fields.files.as_ref().map(says).unwrap_or_default();
        Cases {
            places: self.fields.places.iter().map(says).collect(),
            files: files.chars().filter(char::is_ascii_digit).collect(),
        }
    }

    /// Changes the lines of the option on screen, and writes them.
    fn change(&mut self, changes: impl FnOnce(&mut Vec<String>), cx: &mut Context<Self>) {
        let Some(shown) = self.shown(cx).filter(|shown| shown.is_editable) else {
            return;
        };
        let Some(way) = shown.picked(self.unfinished(&shown, cx)).cloned() else {
            return;
        };
        let mut cases = self.on_screen(cx);
        changes(&mut cases.places);
        self.lay(&way, &cases, &shown, cx);
        self.write(&way, cases, &shown, cx);
    }

    /// Makes the fields the ones of `cases`, each the same one while its line stays.
    fn lay(&mut self, way: &LeewayChoice, cases: &Cases, shown: &Shown, cx: &mut Context<Self>) {
        let t = self.store.read(cx).theme;
        let of = (layer(self.store.read(cx)), way.key.clone());
        if self.fields.of.as_ref() != Some(&of) {
            self.fields = Fields {
                of: Some(of),
                ..Fields::default()
            };
        }
        let why = (self.unfinished(shown, cx)).filter(|it| it.on == way.key);
        let why = why.map(|it| it.why.clone());
        let says = |line: &Line, text: &str, label: &str, cx: &mut Context<Self>| {
            line.input.update(cx, |input, cx| {
                input.set_theme(t);
                input.set_form_label(label, cx);
                input.set_said(why.clone(), why.is_some());
                input.set_disabled(!shown.is_editable, None);
                input.set_text(text.to_owned(), cx);
            });
        };
        if let Some(places) = &way.places {
            let texts = lines(way, cases);
            self.fields.places.truncate(texts.len());
            for (at, text) in texts.iter().enumerate() {
                if self.fields.places.len() == at {
                    let line = Self::line(&places.example, t, cx);
                    self.fields.places.push(line);
                }
                if let Some(line) = self.fields.places.get(at) {
                    says(line, text, &format!("{} {}", places.title, at + 1), cx);
                }
            }
        }
        if let Some(files) = &way.files {
            let line = self.fields.files.take();
            let line = line.unwrap_or_else(|| Self::line("", t, cx));
            let label = format!("{} {}", files.before, files.after);
            says(&line, &cases.files, &label, cx);
            self.fields.files = Some(line);
        }
    }

    fn line(example: &str, t: DesktopTheme, cx: &mut Context<Self>) -> Line {
        let input = cx.new(|cx| TextInput::new(example, false, t, cx).into_form_field(""));
        let events = cx.subscribe(&input, |view, _, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                view.change(|_| {}, cx);
            }
        });
        Line {
            input,
            _events: events,
        }
    }

    /// Goes to a line with nothing written, which is a new one when all have something.
    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let written = self.on_screen(cx).places;
        let blank = written.iter().position(|place| place.trim().is_empty());
        if blank.is_none() {
            self.change(|places| places.push(String::new()), cx);
        }
        let at = blank.unwrap_or(written.len());
        if let Some(line) = self.fields.places.get(at) {
            line.input.focus_handle(cx).focus(window, cx);
        }
    }

    /// Takes the line `at` out. A person goes to the one that takes its place.
    fn remove(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        if at >= self.fields.places.len() {
            return;
        }
        // The others keep their fields, and what can be undone in them.
        self.fields.places.remove(at);
        self.change(|_| {}, cx);
        let last = self.fields.places.len().checked_sub(1);
        let line = last.and_then(|last| self.fields.places.get(at.min(last)));
        match line.map(|line| line.input.focus_handle(cx)) {
            Some(line) => line.focus(window, cx),
            None => self.handle(&ADD.into(), cx).focus(window, cx),
        }
    }

    fn handle(&mut self, id: &SharedString, cx: &Context<Self>) -> FocusHandle {
        self.handles
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    // What keeps where a person is in sight.

    fn follows_the_focus(&mut self, window: &Window, cx: &App) {
        let focus = window.focused(cx).map(|focus| focus.downgrade());
        self.came = focus != self.focus;
        self.focus = focus;
    }

    /// Scrolls the page to `place`, which is asked with the place of what this stands in, when a
    /// person comes to one of `stops`.
    fn comes_to(
        &self,
        stops: &[&FocusHandle],
        place: impl FnOnce(Bounds<Pixels>) -> Option<Bounds<Pixels>> + 'static,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let is_here = self.came && stops.iter().any(|stop| stop.is_focused(window));
        let page = self.page().filter(|_| is_here)?.clone();
        let view = cx.entity();
        let scrolls = move |around: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
            if let Some(place) = place(around) {
                bring_into_sight(place.dilate(px(AROUND)), &page, view, window, cx);
            }
        };
        Some(canvas(scrolls, |_, (), _, _| {}).absolute().inset_0())
    }

    // What is painted.

    /// What the layer is about: whom it speaks for, who is stricter, where its value is from and
    /// what its key is called in the file of the layer.
    fn about(&self, shown: &Shown, on: String, t: &DesktopTheme, cx: &Context<Self>) -> gpui::Div {
        let LeewaySetting {
            whom,
            locked,
            note,
            status,
            reset,
            ..
        } = &shown.leeway;
        let line = |id: &'static str, words: &str| {
            let words = SharedString::from(words.to_owned());
            div()
                .id(id)
                .role(Role::Label)
                .aria_label(words.clone())
                .child(words)
        };
        let reset = reset.as_ref().filter(|_| shown.is_editable).map(|reset| {
            let id = format!("settings-reset-{}", shown.path.join("."));
            let path = shown.path.clone();
            text_link(id, reset.clone(), t)
                .aria_label(format!("{reset} {}", shown.label))
                .tab_index(0)
                .underline()
                .text_decoration_color(t.border_strong())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.reset(on.clone(), path.clone(), cx);
                }))
        });
        div()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(t.scaled(8.))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(19.))
            .text_color(t.ink_muted())
            .child(
                div()
                    .text_size(t.scaled(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.ink_primary())
                    .child(SharedString::from(shown.label.clone())),
            )
            .child(line("settings-leeway-whom", whom))
            .child(line("settings-leeway-locked", locked))
            .children(note.as_ref().map(|note| {
                line("settings-leeway-note", note)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.tone_warning_fg())
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x(t.scaled(8.))
                    .text_color(t.ink_body())
                    .child(line("settings-leeway-status", status))
                    .children(reset),
            )
            .child(
                line("settings-leeway-key", &shown.path.join(".")).font_family(mono_font_family()),
            )
    }

    fn way(
        &mut self,
        way: &LeewayChoice,
        is_picked: bool,
        is_editable: bool,
        more: Option<AnyElement>,
        cx: &Context<Self>,
    ) -> Way {
        let id = way_id(&way.key);
        let key = way.key.clone();
        let picks = cx.listener(move |view, _: &gpui::ClickEvent, _, cx| view.pick(&key, cx));
        Way {
            focus: self.handle(&id, cx),
            id,
            name: way.name.clone().into(),
            says: way.says.clone().into(),
            tag: way.tag.clone().map(Into::into),
            picked: is_picked,
            blocked: way.blocked.clone().map(Into::into),
            picks: is_editable.then(|| Box::new(picks) as _),
            more,
        }
    }

    /// The cases of `way`: its places, one a line, and how many files.
    fn cases_painted(
        &mut self,
        way: &LeewayChoice,
        is_editable: bool,
        why: Option<String>,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .items_start()
            .gap(t.scaled(7.))
            .pt(t.scaled(2.))
            .pr(t.scaled(12.))
            .pb(t.scaled(12.))
            .pl(t.scaled(WORDS_START))
            .text_size(t.scaled(13.))
            .line_height(t.scaled(19.))
            .text_color(t.ink_body());
        if let Some(places) = &way.places {
            body = body.children(self.places(places, is_editable, t, window, cx));
        }
        if let Some((files, line)) = way.files.as_ref().zip(self.fields.files.as_ref()) {
            let focus = line.input.focus_handle(cx);
            let field = div()
                .debug_selector(|| "settings-files".into())
                .relative()
                .w(t.scaled(FILES_WIDTH))
                .child(line.input.clone())
                .children(self.comes_to(&[&focus], Some, window, cx));
            body = body.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(t.scaled(8.))
                    .mt(t.scaled(4.))
                    .child(SharedString::from(files.before.clone()))
                    .child(field)
                    .child(SharedString::from(files.after.clone())),
            );
        }
        let why = why.map(|why| {
            let why = SharedString::from(why);
            div()
                .id("settings-leeway-needs")
                .role(Role::Alert)
                .aria_label(why.clone())
                .debug_selector(|| "settings-leeway-needs".into())
                .text_color(t.tone_danger_fg())
                .child(why)
        });
        body.children(why).into_any_element()
    }

    fn places(
        &mut self,
        places: &LeewayPlaces,
        is_editable: bool,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let mut painted = Vec::new();
        let is_open = !self.fields.places.is_empty();
        if is_open {
            let title = SharedString::from(places.title.clone());
            painted.push(div().child(title).into_any_element());
        }
        let count = self.fields.places.len();
        for at in 0..count {
            painted.push(self.place(places, at, is_editable, t, window, cx));
        }
        if is_editable {
            let words = if is_open {
                Some(&places.add)
            } else {
                places.opens.as_ref()
            };
            let words = SharedString::from(words.unwrap_or(&places.add).clone());
            let handle = self.handle(&ADD.into(), cx);
            let button = side_button(ADD, words, false, t)
                .track_focus(&handle)
                // The sign goes before the words.
                .flex_row_reverse()
                .gap(t.scaled(7.))
                .h(t.scaled(30.))
                .child(Icon::Plus.draw(t, 14., t.ink_muted()))
                .relative()
                .children(self.comes_to(&[&handle], Some, window, cx))
                .on_click(cx.listener(|view, _, window, cx| view.add(window, cx)));
            painted.push(button.into_any_element());
        }
        painted
    }

    fn place(
        &mut self,
        places: &LeewayPlaces,
        at: usize,
        is_editable: bool,
        t: &DesktopTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let count = self.fields.places.len();
        let Some(line) = self.fields.places.get(at) else {
            return div().into_any_element();
        };
        let text = line.input.read(cx).text().trim().to_owned();
        // The one line of a list that is always there comes back as it goes.
        let stays = count == 1 && text.is_empty() && places.opens.is_none();
        let field = div()
            .debug_selector(move || format!("settings-place-{at}"))
            .flex_1()
            .min_w_0()
            .font_family(mono_font_family())
            .child(line.input.clone());
        let whose = if text.is_empty() {
            (at + 1).to_string()
        } else {
            text
        };
        let focus = line.input.focus_handle(cx);
        let id = SharedString::from(format!("settings-remove-place-{at}"));
        let remove = self.handle(&id, cx);
        let removes = (is_editable && !stays).then(|| {
            icon_place(id.clone(), format!("{} {whose}", places.remove), t)
                .track_focus(&remove)
                .size(t.scaled(36.))
                .child(Icon::Close.draw(t, 14., t.ink_muted()))
                .on_click(cx.listener(move |view, _, window, cx| view.remove(at, window, cx)))
        });
        let holds_its_place = (is_editable && stays).then(|| div().w(t.scaled(36.)));
        div()
            .w_full()
            .flex()
            .items_center()
            .gap(t.scaled(4.))
            .child(field)
            .children(removes)
            .children(holds_its_place)
            .relative()
            .children(self.comes_to(&[&focus, &remove], Some, window, cx))
            .into_any_element()
    }
}

impl gpui::Render for LeewayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.store.read(cx).theme;
        let Some(shown) = self.shown(cx) else {
            return div();
        };
        self.follows_the_focus(window, cx);
        let unfinished = self.unfinished(&shown, cx).cloned();
        let picked = shown.picked(unfinished.as_ref()).cloned();
        let is_set_here = unfinished.is_some() || shown.value.is_some();
        let with_cases = picked.clone().filter(|way| way.shows_cases(is_set_here));
        match &with_cases {
            Some(way) => {
                let cases = self.cases(way, &shown, cx);
                self.lay(way, &cases, &shown, cx);
            }
            None => self.fields = Fields::default(),
        }
        let key = picked.map(|way| way.key).unwrap_or_default();
        if std::mem::take(&mut self.lands) {
            let on = self.handle(&way_id(&key), cx);
            window.defer(cx, move |window, cx| on.focus(window, cx));
        }
        let mut more = with_cases.map(|way| {
            let why = unfinished.map(|it| it.why);
            self.cases_painted(&way, shown.is_editable, why, &t, window, cx)
        });
        let stops = shown.leeway.options.iter();
        let stops: Vec<_> = stops
            .map(|way| self.handle(&way_id(&way.key), cx))
            .collect();
        let on = stops.iter().position(|stop| stop.is_focused(window));
        let of_the_option = on.and_then(|at| {
            let (stop, options) = (stops.get(at)?, self.options.clone());
            self.comes_to(&[stop], move |_| options.bounds_for_item(at), window, cx)
        });
        let options = shown.leeway.options.iter().map(|way| {
            let is_picked = way.key == key;
            let more = more.take_if(|_| is_picked);
            self.way(way, is_picked, shown.is_editable, more, cx)
        });
        let options = options.collect();
        let options = ways(WAYS, shown.label.clone(), options, &t, window);
        let about = self.about(&shown, key, &t, cx);
        let is_narrow = self.width / t.zoom < NARROW;
        div()
            .debug_selector(|| "settings-leeway".into())
            .w_full()
            .min_w_0()
            .flex()
            .gap_x(t.scaled(24.))
            .gap_y(t.scaled(12.))
            .border_t_1()
            .border_color(t.border_subtle())
            .py(t.space(Space::Md))
            .when(is_narrow, |row| row.flex_col())
            .child(about.when(!is_narrow, |about| {
                about.flex_shrink_0().w(t.scaled(ABOUT_WIDTH))
            }))
            .child(
                options
                    .track_scroll(&self.options)
                    .when(!is_narrow, |options| options.flex_1())
                    .max_w(t.scaled(OPTIONS_WIDTH)),
            )
            .relative()
            .children(of_the_option)
    }
}
