//! The New run screen: a title that says where the run starts, the box a person writes in, what
//! the run does and the recent runs to start from.
//!
//! [`yunta_render::new_run::NewRun`] holds every rule and every word, and
//! [`crate::new_run`] holds one for each place. This view paints the one a person is on and turns
//! presses and keys into its [`Action`]s. It keeps only what no other window needs: the text
//! fields, what is open over the page and which control has the focus.
//!
//! The model asks for the focus with a count that grows, see `DesktopStore::new_run_focus`. Each
//! window moves its focus once per count, while it paints the screen, so a window that shows
//! something else keeps its own.
//!
//! `page` paints what stays on the page, `pickers` what opens over it, and `limit` what a run may
//! use, in both.

mod limit;
mod page;
mod pickers;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::{
    container_query, div, prelude::*, Bounds, Context, Entity, FocusHandle, Focusable, Pixels,
    Point, Render, ScrollHandle, SharedString, Subscription, Window,
};
use yunta_domain::spend::Measure;
use yunta_protocol::views::RemediationAction;
use yunta_render::model_picker::ModelRef;
use yunta_render::new_run::{
    Action, BoxText, Control, Field, FieldView, Focus, ModelsAction, NewRun, PillKind, WayOut,
};

use super::arrival::KeptParts;
use super::model_picker::{Does, HoldsModelPicker, ModelPanel};
use super::text_input::{TextInput, TextInputEvent};
use super::writing_box::{LEAST_HEIGHT, LETTER, LINE, MOST_HEIGHT, NARROW_TALK};
use crate::actions::StartRun;
use crate::connection::DaemonConnection;
use crate::new_run::NewRunPlace;
use crate::theme::DesktopTheme;
use crate::workspace::{ConfigScope, DesktopStore, FactorySection};

/// A field in a picker is as tall as one of its rows until its text needs more.
const OPTION_LEAST_HEIGHT: f32 = 21.;

/// The New run screen of one pane.
pub struct NewRunView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    /// What the text fields hold the texts of.
    held_for: Option<HeldFor>,
    texts: Vec<TextField>,
    search: Entity<TextInput>,
    _search_events: Subscription,
    handles: BTreeMap<SharedString, FocusHandle>,
    picker: Option<OpenPicker>,
    list: Option<OpenList>,
    models: ModelPanel,
    /// Whether the person opened the details under the summary.
    detailed: bool,
    /// The count of the last focus this pane moved.
    focused: Option<u64>,
    /// The page around the controls. It has the focus while none of them does, so the keys of the
    /// screen work where there is nothing to write.
    focus: FocusHandle,
    /// Whether the person was off the screen since this pane last painted it.
    comes: bool,
    kept: KeptParts,
    /// Where the start control was last painted.
    start_place: Rc<Cell<Bounds<Pixels>>>,
}

#[derive(Clone, PartialEq, Eq)]
struct HeldFor {
    place: NewRunPlace,
    workflow: Option<String>,
}

struct TextField {
    field: Field,
    lines: bool,
    input: Entity<TextInput>,
    _events: Subscription,
}

/// A text the screen shows, and the field that takes it.
struct ShownText {
    field: Field,
    label: String,
    placeholder: String,
    text: String,
    /// Whether it takes many lines.
    lines: bool,
    /// Whether it is an option, which a picker holds instead of the box.
    option: bool,
    /// What stands under it, which who hears it hears with it.
    said: Option<String>,
    /// Whether `said` is what is wrong with it.
    wrong: bool,
    least: f32,
}

/// A panel over the page, and the control it hangs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Picker {
    Project,
    StartFrom,
    Pill(PillKind),
}

struct OpenPicker {
    picker: Picker,
    scroll: ScrollHandle,
    /// The row the arrows are on in the list of workflows, once they moved.
    walked: Option<usize>,
    /// The row of the list of steps whose models the person went into.
    entered: Option<SharedString>,
    /// Where the focus starts, until the first paint puts it there.
    starts_at: Option<StartsAt>,
    /// What Tab and the arrows walk, in the order it is painted.
    stops: Vec<Stop>,
}

enum StartsAt {
    /// The search, the row picked or the first control, whichever the panel has first.
    Usual,
    Control(SharedString),
}

/// A control of a picker a person can be on.
struct Stop {
    id: SharedString,
    handle: FocusHandle,
    /// The row that holds it among the ones that scroll. `None` when it stays in sight.
    row: Option<usize>,
    /// It shows what is picked.
    picked: bool,
}

/// The list a select has open.
struct OpenList {
    /// The select's.
    id: SharedString,
    active: usize,
    scroll: ScrollHandle,
}

impl OpenPicker {
    /// Scrolls to `stop`.
    fn show(&self, stop: &Stop) {
        if let Some(row) = stop.row {
            self.scroll.scroll_to_item(row);
        }
    }
}

impl Picker {
    const fn control(self) -> &'static str {
        match self {
            Self::Project => "new-run-project",
            Self::StartFrom => "new-run-from",
            Self::Pill(PillKind::Workflow) => "new-run-pill-workflow",
            Self::Pill(PillKind::Model) => "new-run-pill-model",
            Self::Pill(PillKind::Decisions) => "new-run-pill-decisions",
            Self::Pill(PillKind::Limit) => "new-run-pill-limit",
            Self::Pill(PillKind::Options) => "new-run-pill-options",
        }
    }
}

impl ShownText {
    fn all(run: &NewRun) -> Vec<Self> {
        let of_input = |view: FieldView, option: bool| {
            let lines = match view.control {
                Control::ShortText => false,
                Control::LongText => true,
                Control::Choice(_) | Control::Checkbox => return None,
            };
            Some(Self {
                field: Field::Input(view.input),
                label: view.label,
                placeholder: view.description.unwrap_or_default(),
                text: view.text,
                lines,
                option,
                wrong: view.words.is_some(),
                said: view.words,
                least: if option { OPTION_LEAST_HEIGHT } else { LINE },
            })
        };
        let alone = run.fields().is_empty() && run.needs_nothing().is_none();
        let text = match run.text_box() {
            BoxText::Offered(_) => None,
            BoxText::Shown(text) => Some(Self {
                field: Field::Text,
                label: text.label.to_string(),
                placeholder: text.placeholder,
                text: text.text,
                lines: true,
                option: false,
                wrong: text.words.is_some(),
                said: text.words,
                least: if alone { LEAST_HEIGHT } else { LINE },
            }),
        };
        let fields = run.fields().into_iter().map(|view| of_input(view, false));
        let options = run.options().into_iter().map(|view| of_input(view, true));
        let limits = run.limit_picker().map(|limit| limit.fields);
        let limits = limits.into_iter().flatten().map(|view| {
            Some(Self {
                field: Field::Limit(view.measure),
                label: view.label.to_string(),
                placeholder: view.placeholder.to_string(),
                text: view.text,
                lines: false,
                option: true,
                wrong: view.words.is_some(),
                said: view.words.or(view.set_by),
                least: OPTION_LEAST_HEIGHT,
            })
        });
        (fields.chain([text]).chain(options).chain(limits))
            .flatten()
            .collect()
    }
}

/// The id of the control that holds `field`, in the box or in a picker.
fn control_of(field: &Field) -> SharedString {
    match field {
        Field::Text => "new-run-text".into(),
        Field::Input(name) => format!("new-run-field-{name}").into(),
        Field::Limit(Measure::Cost) => "new-run-limit-cost".into(),
        Field::Limit(Measure::Tokens) => "new-run-limit-tokens".into(),
    }
}

fn way_out_id(at: usize) -> SharedString {
    format!("new-run-way-{at}").into()
}

impl NewRunView {
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let search = cx.new(|cx| {
            TextInput::new(pickers::FIND_A_WORKFLOW, false, theme, cx)
                .into_form_field(pickers::FIND_A_WORKFLOW)
                .plain(14., 21.)
        });
        let search_events =
            cx.subscribe_in(&search, window, |view, _, event, window, cx| match event {
                TextInputEvent::Changed(_) => {
                    if let Some(open) = &mut view.picker {
                        open.walked = None;
                    }
                    cx.notify();
                }
                TextInputEvent::Submitted(_) if view.is_open(Picker::Project) => {
                    view.pick_found_project(window, cx);
                }
                TextInputEvent::Submitted(_) => view.pick_active_workflow(window, cx),
                TextInputEvent::Cancelled | TextInputEvent::Left(_) => {}
            });
        cx.observe(&store, |view, store, cx| {
            view.comes |= !store.read(cx).shows_new_run();
            cx.notify();
        })
        .detach();
        Self {
            store,
            connection,
            held_for: None,
            texts: Vec::new(),
            search,
            _search_events: search_events,
            handles: BTreeMap::new(),
            picker: None,
            list: None,
            models: ModelPanel::new(theme, window, cx),
            detailed: false,
            focused: None,
            focus: cx.focus_handle(),
            comes: true,
            kept: KeptParts::default(),
            start_place: Rc::default(),
        }
    }

    /// Where this pane last painted the box and the rail.
    pub(crate) fn kept_parts(&self) -> &KeptParts {
        &self.kept
    }

    fn act(&self, action: Action, cx: &mut Context<Self>) {
        self.connection.update(cx, |connection, cx| {
            connection.act_on_new_run(action, cx);
        });
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.picker = None;
        self.list = None;
        self.act(Action::Start, cx);
        cx.notify();
    }

    fn is_starting(&self, cx: &Context<Self>) -> bool {
        self.store
            .read(cx)
            .new_run()
            .is_some_and(NewRun::is_starting)
    }

    /// The focus of the control `id`, the same one from paint to paint.
    fn handle(&mut self, id: &SharedString, cx: &Context<Self>) -> FocusHandle {
        self.handles
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    fn text_of(&self, field: &Field) -> Option<&Entity<TextInput>> {
        self.texts
            .iter()
            .find(|text| text.field == *field)
            .map(|text| &text.input)
    }

    /// Gives each text field what the screen holds, except the one a person is typing in while
    /// the two differ by the spaces at its ends, which the screen does not hold.
    fn hold_texts(
        &mut self,
        held_for: HeldFor,
        shown: Vec<ShownText>,
        still: bool,
        theme: DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        match &self.held_for {
            Some(before) if before.place != held_for.place => self.texts.clear(),
            Some(before) if before.workflow != held_for.workflow => {
                self.texts.retain(|text| text.field == Field::Text);
            }
            _ => {}
        }
        self.held_for = Some(held_for);
        let mut held: Vec<TextField> = std::mem::take(&mut self.texts);
        for text in shown {
            let at = held
                .iter()
                .position(|held| held.field == text.field && held.lines == text.lines);
            let field = match at {
                Some(at) => held.swap_remove(at),
                None => Self::text_field(&text, theme, window, cx),
            };
            field.input.update(cx, |input, cx| {
                input.set_theme(theme);
                input.set_form_label(&text.label, cx);
                input.set_disabled(still, Some(text.placeholder));
                input.set_said(text.said, text.wrong);
                if text.lines {
                    input.set_growing(text.least, MOST_HEIGHT);
                }
                let writing = input.focus_handle(cx).is_focused(window);
                if !(writing && input.text().trim() == text.text.trim()) {
                    input.set_text(text.text, cx);
                }
            });
            self.texts.push(field);
        }
    }

    fn text_field(
        text: &ShownText,
        theme: DesktopTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> TextField {
        let input = cx.new(|cx| {
            let input = TextInput::new(text.placeholder.clone(), text.lines, theme, cx)
                .into_form_field(&text.label)
                .with_submit_on_enter(false);
            match text.field {
                // Whoever opens an amount writes another one, and does not add digits to it.
                Field::Limit(_) => input.with_text_selected_on_focus(),
                _ if text.option => input,
                _ => input.plain(LETTER, LINE),
            }
        });
        let field = text.field.clone();
        let events = cx.subscribe_in(
            &input,
            window,
            move |view, _, event, window, cx| match event {
                TextInputEvent::Changed(text) => {
                    let (field, text) = (field.clone(), text.clone());
                    view.act(Action::Type { field, text }, cx);
                }
                TextInputEvent::Submitted(_) if matches!(field, Field::Limit(_)) => {
                    view.act(Action::LeaveField, cx);
                    view.close_picker(window, cx);
                }
                TextInputEvent::Left(_) | TextInputEvent::Submitted(_) => {
                    view.act(Action::LeaveField, cx);
                }
                TextInputEvent::Cancelled => {}
            },
        );
        TextField {
            field: text.field.clone(),
            lines: text.lines,
            input,
            _events: events,
        }
    }

    /// Moves the focus where the screen asks, once it is painted.
    fn follow_focus(&mut self, window: &Window, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let Some((count, focus)) = store.new_run_focus().cloned() else {
            return;
        };
        if self.focused == Some(count) {
            return;
        }
        let Some(run) = store.new_run() else {
            return;
        };
        let options: Vec<Field> = (run.options().into_iter())
            .map(|option| Field::Input(option.input))
            .collect();
        let ways_out = store
            .new_run_notice()
            .map(|notice| notice.ways_out)
            .unwrap_or_default();
        self.focused = Some(count);
        let handle = match focus {
            Focus::Field(field) if options.contains(&field) => {
                let at = StartsAt::Control(control_of(&field));
                self.open_at(Picker::Pill(PillKind::Options), at);
                return;
            }
            Focus::Field(field @ Field::Limit(_)) => {
                let at = StartsAt::Control(control_of(&field));
                self.open_at(Picker::Pill(PillKind::Limit), at);
                self.act(Action::OpenLimit, cx);
                return;
            }
            Focus::Field(field) => {
                self.picker = None;
                match self.text_of(&field) {
                    Some(text) => text.focus_handle(cx),
                    None => self.handle(&control_of(&field), cx),
                }
            }
            Focus::WayOut(way_out) => {
                self.picker = None;
                // The notice on show may be the app's own, with ways out of its own.
                let at = ways_out.iter().position(|way| *way == way_out);
                self.handle(&way_out_id(at.unwrap_or_default()), cx)
            }
        };
        self.list = None;
        window.defer(cx, move |window, cx| handle.focus(window, cx));
    }

    fn open_at(&mut self, picker: Picker, starts_at: StartsAt) {
        self.list = None;
        self.picker = Some(OpenPicker {
            picker,
            scroll: ScrollHandle::new(),
            walked: None,
            entered: None,
            starts_at: Some(starts_at),
            stops: Vec::new(),
        });
    }

    /// Puts the focus of the open picker at `starts_at` once it is painted again.
    fn land_at(&mut self, starts_at: StartsAt) {
        if let Some(open) = &mut self.picker {
            open.starts_at = Some(starts_at);
        }
    }

    /// Opens `picker`, or closes it when it is the one open.
    fn toggle(&mut self, picker: Picker, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_starting(cx) {
            return;
        }
        if self.is_open(picker) {
            self.close_picker(window, cx);
            return;
        }
        let label = if picker == Picker::Project {
            pickers::FIND_A_PROJECT
        } else {
            pickers::FIND_A_WORKFLOW
        };
        self.search.update(cx, |search, cx| {
            search.clear(cx);
            search.set_placeholder(label);
            search.set_form_label(label, cx);
        });
        self.open_at(picker, StartsAt::Usual);
        match picker {
            Picker::Pill(PillKind::Model) => {
                self.models.open();
                self.act(Action::Models(ModelsAction::Open), cx);
            }
            Picker::Pill(PillKind::Limit) => self.act(Action::OpenLimit, cx),
            Picker::Project | Picker::StartFrom | Picker::Pill(_) => {}
        }
        cx.notify();
    }

    fn is_open(&self, picker: Picker) -> bool {
        self.picker
            .as_ref()
            .is_some_and(|open| open.picker == picker)
    }

    /// Closes the picker and goes back to the control that opened it.
    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list = None;
        if let Some(open) = self.picker.take() {
            if open.picker == Picker::Pill(PillKind::Model) {
                self.act(Action::Models(ModelsAction::Close), cx);
            }
            let control = self.handle(&open.picker.control().into(), cx);
            control.focus(window, cx);
        }
        cx.notify();
    }

    fn open_section(&self, section: FactorySection, cx: &mut Context<Self>) {
        self.connection
            .update(cx, |connection, cx| connection.open_section(section, cx));
    }

    fn take_way_out(&mut self, way_out: &WayOut, cx: &mut Context<Self>) {
        let action = match way_out {
            WayOut::Here(remedy) => {
                self.act(Action::Take(remedy.clone()), cx);
                return;
            }
            WayOut::Elsewhere(action) => action,
        };
        match action {
            RemediationAction::InitProject if self.store.read(cx).is_admin() => {
                self.connection
                    .update(cx, |connection, cx| connection.init_project(false, cx));
            }
            RemediationAction::InitProject => self.open_settings(ConfigScope::Project, cx),
            RemediationAction::EditConfig { scope } => {
                let scope = ConfigScope::named(scope).unwrap_or(ConfigScope::Project);
                self.open_settings(scope, cx);
            }
            RemediationAction::EditExecution { scope } => {
                let scope = ConfigScope::named(scope).unwrap_or(ConfigScope::Project);
                self.connection.update(cx, |connection, cx| {
                    connection.open_agent_profiles(scope, cx)
                });
            }
            RemediationAction::CheckProviders => self.open_section(FactorySection::Providers, cx),
            RemediationAction::RunMigrate => self.open_section(FactorySection::Migrations, cx),
            RemediationAction::InspectWorkflow { workflow } if workflow.is_empty() => {
                self.open_section(FactorySection::Workflows, cx);
            }
            RemediationAction::InspectWorkflow { workflow } => {
                let workflow = workflow.clone();
                self.connection
                    .update(cx, |connection, cx| connection.open_workflow(workflow, cx));
            }
        }
    }

    fn open_settings(&self, scope: ConfigScope, cx: &mut Context<Self>) {
        self.connection
            .update(cx, |connection, cx| connection.open_settings(scope, cx));
    }
}

impl HoldsModelPicker for NewRunView {
    type Pick = ModelRef;

    fn model_panel(&mut self) -> &mut ModelPanel {
        &mut self.models
    }

    /// The start sends the model on screen, so a check of it on the way out would be one too many.
    fn stays_for(&self, place: Point<Pixels>) -> bool {
        self.start_place.get().contains(&place)
    }

    fn take(&mut self, does: Does<ModelRef>, window: &mut Window, cx: &mut Context<Self>) {
        let entered = self.picker.as_ref().and_then(|open| open.entered.clone());
        let (action, lands_at) = match (does, entered) {
            (Does::Picks(action), _) => {
                self.act(Action::Models(ModelsAction::Picker(action)), cx);
                return;
            }
            (Does::GoesBack | Does::Escapes, Some(row)) => {
                (ModelsAction::Back, StartsAt::Control(row))
            }
            (Does::ChoosesByStep, _) => (ModelsAction::ChooseByStep, StartsAt::Usual),
            (Does::Finishes | Does::Escapes, _) => {
                self.close_picker(window, cx);
                return;
            }
            (Does::GoesBack | Does::ShowsTab(_) | Does::FollowsLatest, _) => return,
        };
        self.act(Action::Models(action), cx);
        if let Some(open) = &mut self.picker {
            open.entered = None;
        }
        self.land_at(lands_at);
        cx.notify();
    }
}

impl Render for NewRunView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.clone();
        let theme = store.read(cx).theme;
        let shown = store.read(cx).new_run().map(|run| {
            let held_for = HeldFor {
                place: store.read(cx).new_run_place(),
                workflow: run.workflow().map(str::to_string),
            };
            (held_for, ShownText::all(run), run.is_starting())
        });
        let page = div()
            .id("new-run")
            .key_context("NewRun")
            .track_focus(&self.focus)
            .tab_group()
            .on_action(cx.listener(|view, _: &StartRun, _, cx| view.start(cx)))
            .size_full()
            .overflow_y_scroll()
            .bg(theme.surface_base())
            .text_color(theme.ink_body())
            .text_size(theme.scaled(14.))
            .line_height(theme.scaled(21.));
        let Some((held_for, texts, still)) = shown else {
            return page.into_any_element();
        };
        let moved = |before: &HeldFor| before.place != held_for.place;
        if still || self.held_for.as_ref().is_some_and(moved) {
            self.picker = None;
            self.list = None;
        }
        self.hold_texts(held_for, texts, still, theme, window, cx);
        if std::mem::take(&mut self.comes) {
            let page = self.focus.clone();
            window.defer(cx, move |window, cx| page.focus(window, cx));
        }
        self.follow_focus(window, cx);
        let view = cx.entity();
        container_query(move |size, window, cx| {
            let narrow = size.width < theme.scaled(NARROW_TALK);
            view.update(cx, |view, cx| {
                page.child(view.page(narrow, &theme, window, cx))
            })
        })
        .into_any_element()
    }
}
