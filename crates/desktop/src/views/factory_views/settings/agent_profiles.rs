//! The agent profiles of one configuration layer, with their identities, models and fallbacks.
//!
//! [`yunta_render::agent_profile_settings::AgentProfileSettings`] holds the rules and the words, one for each
//! layer a person looks at. This view paints it and hands every edit to Settings as an event, for
//! the draft of the layer: that draft, its check and its save are the ones of any other setting.
//! The draft comes back as a form, which is what the table reads again.

mod identity;

use std::collections::BTreeMap;

use gpui::{
    AnyElement, EventEmitter, FontWeight, MouseDownEvent, Role, ScrollHandle, Stateful,
    Subscription, Text,
};
use yunta_domain::config::AgentProfile;
use yunta_domain::settings::{ConfigEdit, ConfigForm};
use yunta_protocol::methods::Refresh;
use yunta_render::agent_profile_settings::{
    AgentProfileRef, AgentProfileRow, AgentProfileSettings, AgentProfilesAction, FallbackKind,
    FallbackList, FallbackModels, FallbackRow, OpenView, ProviderRule, RulePicker, RuleState,
    ADD_AGENT_PROFILE, ANOTHER_MODEL, FALLBACKS_IN_ORDER, FROM_OTHER_LAYERS, IF_IT_CANNOT_RUN,
    SEARCH_OR_TYPE,
};
use yunta_render::model_picker::{ModelRef, CHOOSE_A_MODEL, SEARCH_MODELS};

use self::identity::Identity;
use super::{layer, Layer};
use crate::actions::DismissOverlay;
use crate::connection::models::ModelsOutcome;
use crate::connection::DaemonConnection;
use crate::theme::DesktopTheme;
use crate::views::components::{agent_profile_face, heading, marked, Chevron, Icon};
use crate::views::factory_views::*;
use crate::views::model_picker::{
    least_height, list, model_panel, search_row, walk_models, Does, Foot, Head, HoldsModelPicker,
    ModelPanel, Shown,
};
use crate::views::picker::{
    self, agent_profile_line, beside, entering, field_outline, focus_ring, group_heading,
    icon_place, panel_body, panel_heading, text_link, Beside, Room,
};
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::views::writing_box::side_button;
use crate::workspace::DesktopStore;

/// Holds a face beside the name or the new agent profile's name field.
const NAME_WIDTH: f32 = 138.;

/// Holds two names of agent profiles, or what happens without any.
const FALLBACK_WIDTH: f32 = 148.;

/// The icon that takes an agent profile away.
const REMOVE_WIDTH: f32 = 26.;

/// A pane narrower than this has no room for the three columns, which go one under the other.
const NARROW: f32 = 680.;

/// Past this a line is long to follow from a name to its fallback.
const TABLE_WIDTH: f32 = 720.;

const ADD: &str = "settings-add-agent-profiles";
const NAME: &str = "new-agent-profile-name";
const NEW_MODEL: &str = "new-agent-profile-model";
const FALLBACKS: &str = "agent-profile-fallbacks";
const ANOTHER: &str = "fallbacks-another";

/// Room for the heading of a provider and four of its models, whatever the list over them holds.
const LEAST_MODELS: f32 = 166.;

/// The air left under a control that the page scrolls to.
const UNDER_CONTROL: f32 = 16.;

/// Edits for the draft of the layer on screen.
pub(in crate::views::factory_views) struct AgentProfileEdits {
    pub(super) edits: Vec<ConfigEdit>,
    retry_identity: Option<Identity>,
}

pub(in crate::views::factory_views) struct AgentProfilesView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    layers: BTreeMap<Layer, Held>,
    shown_layer: Option<Layer>,
    place: Place,
    models: ModelPanel,
    /// The control whose panel is open.
    opened: Option<SharedString>,
    /// The agent profile whose list of fallbacks opens as soon as the layer is read.
    to_open: Option<String>,
    /// Whether the control of the open panel can be out of sight, because nobody pressed it.
    seeks_control: bool,
    fallbacks: ScrollHandle,
    /// The models that list can take.
    to_add: Entity<ModelsToAdd>,
    _to_add_events: Subscription,
    /// The page the table is on.
    page: ScrollHandle,
    /// What Tab walks in the open list of fallbacks.
    stops: Vec<FocusHandle>,
    handles: BTreeMap<SharedString, FocusHandle>,
    name: Entity<TextInput>,
    _name_events: Subscription,
    /// The agent profile a person is asked about before it goes away.
    removing: Option<String>,
}

/// The agent profiles of a layer, and the form they were read from.
struct Held {
    settings: AgentProfileSettings,
    read: Option<ConfigForm>,
    identity: Option<Identity>,
}

/// Where the table is, as Settings says each time it paints.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Place {
    pub(super) shows: bool,
    /// How wide the pane is.
    pub(super) width: f32,
    /// The text of the search of Settings, in lowercase.
    pub(super) query: String,
}

impl EventEmitter<AgentProfileEdits> for AgentProfilesView {}

/// The models a list of fallbacks can take, with a search, a scroll and a focus of their own. The
/// ones of a rule are in [`AgentProfilesView::models`].
struct ModelsToAdd {
    models: ModelPanel,
}

impl EventEmitter<Does<ModelRef>> for ModelsToAdd {}

impl HoldsModelPicker for ModelsToAdd {
    type Pick = ModelRef;

    const ARROWS_PICK: bool = false;

    fn model_panel(&mut self) -> &mut ModelPanel {
        &mut self.models
    }

    fn take(&mut self, does: Does<ModelRef>, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(does);
    }
}

impl AgentProfilesView {
    pub(in crate::views::factory_views) fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        let name = cx.new(|cx| {
            TextInput::new("name", false, theme, cx)
                .into_form_field("Profile name")
                .with_submit_on_enter(true)
        });
        let events = cx.subscribe_in(&name, window, |view, _, event, window, cx| match event {
            TextInputEvent::Changed(name) => {
                view.act(AgentProfilesAction::NameAgentProfile(name.clone()), cx);
            }
            TextInputEvent::Submitted(_) => view.toggle(
                NEW_MODEL.into(),
                AgentProfilesAction::OpenModel(AgentProfileRef::New),
                window,
                cx,
            ),
            TextInputEvent::Cancelled => view.cancel(window, cx),
            TextInputEvent::Left(_) => {}
        });
        let to_add = cx.new(|cx| ModelsToAdd {
            models: ModelPanel::new(theme, window, cx),
        });
        cx.observe(&to_add, |_, _, cx| cx.notify()).detach();
        let to_add_events = cx.subscribe_in(&to_add, window, |view, _, does, window, cx| {
            if let Does::Picks(action) = does {
                let action = AgentProfilesAction::FallbackModels(action.clone());
                view.act_in_models_to_add(action, window, cx);
            }
        });
        Self {
            models: ModelPanel::new(theme, window, cx),
            to_add,
            _to_add_events: to_add_events,
            store,
            connection,
            layers: BTreeMap::new(),
            shown_layer: None,
            place: Place::default(),
            opened: None,
            to_open: None,
            seeks_control: false,
            fallbacks: ScrollHandle::new(),
            page: ScrollHandle::new(),
            stops: Vec::new(),
            handles: BTreeMap::new(),
            name,
            _name_events: events,
            removing: None,
        }
    }

    /// Forgets every layer: they are of a daemon the app left.
    pub(in crate::views::factory_views) fn forget(&mut self, cx: &mut Context<Self>) {
        self.layers.clear();
        self.shown_layer = None;
        self.opened = None;
        self.removing = None;
        self.name.update(cx, |name, cx| name.clear(cx));
        cx.notify();
    }

    /// Reads the form again, after a draft that did not take an edit.
    pub(super) fn read_again(&mut self, refused: &AgentProfileEdits, cx: &mut Context<Self>) {
        let on = layer(self.store.read(cx));
        if let Some(held) = self.layers.get_mut(&on) {
            held.read = None;
            if let Some(identity) = &refused.retry_identity {
                held.identity = Some(identity.clone());
            }
        }
        cx.notify();
    }

    pub(super) const fn page(&self) -> &ScrollHandle {
        &self.page
    }

    /// Opens the list of who takes over from `agent_profile` the next time the table paints.
    pub(super) fn opens_fallbacks_of(&mut self, agent_profile: String) {
        self.to_open = Some(agent_profile);
    }

    /// Settings paints at `place`. The lists are asked for when the agent profiles come on screen.
    pub(super) fn paints_at(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        let on = layer(self.store.read(cx));
        let changed = self.shown_layer.as_ref() != Some(&on);
        if changed {
            if let Some(held) = self
                .shown_layer
                .as_ref()
                .and_then(|key| self.layers.get_mut(key))
            {
                held.settings.act(AgentProfilesAction::Close);
            }
            self.opened = None;
            self.removing = None;
            // The field is shared by the table. Its text and undo history belong to one draft.
            let name = self
                .layers
                .get(&on)
                .and_then(|held| {
                    held.settings
                        .agent_profiles()
                        .into_iter()
                        .find(|row| row.agent_profile == AgentProfileRef::New)
                })
                .map(|row| row.name)
                .unwrap_or_default();
            self.name.update(cx, |field, cx| field.reset_text(name, cx));
            self.shown_layer = Some(on.clone());
        }
        let came = place.shows && (changed || !self.place.shows || !self.layers.contains_key(&on));
        if came || place.query.is_empty() != self.place.query.is_empty() {
            self.page = ScrollHandle::new();
        }
        self.place = place;
        if !self.place.shows {
            self.to_open = None;
            self.close(cx);
            return;
        }
        self.sync(cx);
        if self.held(cx).is_some() {
            if let Some(agent_profile) = self.to_open.take() {
                self.close(cx);
                let opens = AgentProfilesAction::OpenFallbacks(agent_profile.clone());
                self.toggle(fallback_id(&agent_profile), opens, window, cx);
                self.seeks_control = true;
            }
        }
        // The layer is read after the place shows, and every paint until then gets here.
        let Some(held) = self.layers.get_mut(&on).filter(|_| came) else {
            return;
        };
        if let Some(refresh) = held.settings.shown() {
            self.ask(on, refresh, cx);
        }
        self.connection
            .update(cx, |conn, cx| conn.load_provider_statuses(cx));
    }

    /// The agent profiles of the layer on screen, once its form came.
    fn held(&self, cx: &App) -> Option<&Held> {
        self.layers.get(&layer(self.store.read(cx)))
    }

    /// Whether the draft can be saved. An agent profile being added counts as a change once it is whole.
    pub(in crate::views::factory_views) fn can_save(&self, dirty: bool, cx: &App) -> bool {
        self.held(cx).map_or(dirty, |held| {
            (dirty || held.is_adding() || held.identity_changed(cx)) && held.can_save()
        })
    }

    /// Whether an agent profile needs a correction before the layer can be saved.
    pub(super) fn is_unfinished(&self, cx: &App) -> bool {
        self.held(cx).is_some_and(|held| !held.can_save())
    }

    /// Stage both edits on a copy. Creating an agent profile consumes its unfinished row.
    pub(super) fn finish(&mut self, cx: &mut Context<Self>) -> Option<Vec<ConfigEdit>> {
        self.close(cx);
        let Some(held) = self.held(cx) else {
            return Some(Vec::new());
        };
        if !held.can_save() {
            return None;
        }
        let mut settings = held.settings.clone();
        let mut edits = Vec::new();
        if let Some(identity) = &held.identity {
            edits = settings.act(identity.action(cx)).edits;
        }
        edits.extend(settings.act(AgentProfilesAction::CreateAgentProfile).edits);
        Some(edits)
    }

    pub(super) fn accepted(&mut self, cx: &mut Context<Self>) {
        let on = layer(self.store.read(cx));
        let Some(held) = self.layers.get_mut(&on) else {
            return;
        };
        held.identity = None;
        if held.is_adding() {
            held.settings.act(AgentProfilesAction::CancelAgentProfile);
            self.name.update(cx, |name, cx| name.clear(cx));
        }
        cx.notify();
    }

    /// Whether a search for the text of the place finds something here.
    pub(super) fn is_found(&self, cx: &App) -> bool {
        let finds = |held: &Held| self.rows(held).next().is_some();
        self.finds_all() || self.held(cx).is_some_and(finds)
    }

    fn finds_all(&self) -> bool {
        super::AGENT_PROFILES
            .to_lowercase()
            .contains(&self.place.query)
            || ["agent_profiles", "identity"]
                .into_iter()
                .chain(AgentProfile::KEYS.iter().copied())
                .any(|word| word.contains(&self.place.query))
    }

    fn rows<'a>(&'a self, held: &'a Held) -> impl Iterator<Item = AgentProfileRow> + 'a {
        let all = self.finds_all();
        let found = move |row: &AgentProfileRow| {
            let model = row.model.as_ref();
            let words = [
                Some(row.name.as_str()),
                model.map(|model| model.label.as_str()),
                model.map(|model| model.provider.as_str()),
                row.fallbacks.as_deref(),
            ];
            let mut words = words.into_iter().flatten();
            words.any(|word| word.to_lowercase().contains(&self.place.query))
        };
        let rows = held.settings.agent_profiles().into_iter();
        rows.filter(move |row| all || row.agent_profile == AgentProfileRef::New || found(row))
    }

    /// Reads what the store has of the layer on screen.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let on = layer(store);
        let editor = store.config_editors.get(&on.0);
        let Some(form) = editor.and_then(|editor| editor.fields.as_ref().ok()) else {
            return;
        };
        let held = self.layers.entry(on.clone()).or_insert_with(|| Held {
            settings: AgentProfileSettings::new(store.settings_project()),
            read: None,
            identity: None,
        });
        held.settings.providers_read(&store.providers);
        if held.read.as_ref() != Some(form) {
            held.settings.form_read(form);
            held.read = Some(form.clone());
            if let Some(edit) = &mut held.identity {
                edit.sync(&held.settings, cx);
            }
        }
    }

    fn ask(&self, on: Layer, refresh: Refresh, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        self.connection.update(cx, |conn, cx| {
            conn.list_models(refresh, cx, move |outcome, cx| {
                // best-effort: the window can close before its lists come.
                let _ = view.update(cx, |view, cx| view.listed(on, refresh, outcome, cx));
            });
        });
    }

    fn listed(
        &mut self,
        on: Layer,
        refresh: Refresh,
        outcome: ModelsOutcome,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        let Some(held) = self.layers.get_mut(&on) else {
            return;
        };
        let lists = match outcome {
            ModelsOutcome::Listed(lists) => lists,
            ModelsOutcome::Failed(err) => {
                self.store.update(cx, |s, cx| {
                    s.status_notice = Some(crate::workspace::StatusNotice::of_protocol_error(&err));
                    cx.notify();
                });
                held.settings.models_unlisted(refresh);
                return;
            }
            ModelsOutcome::StaleDaemon => {
                held.settings.models_unlisted(refresh);
                return;
            }
        };
        if let Some(refresh) = held.settings.models_listed(refresh, lists) {
            self.ask(on, refresh, cx);
        }
    }

    fn act(&mut self, action: AgentProfilesAction, cx: &mut Context<Self>) {
        let on = layer(self.store.read(cx));
        let Some(held) = self.layers.get_mut(&on) else {
            return;
        };
        let reaction = held.settings.act(action);
        if !reaction.edits.is_empty() {
            cx.emit(AgentProfileEdits {
                edits: reaction.edits,
                retry_identity: None,
            });
        }
        if let Some(refresh) = reaction.ask {
            self.ask(on, refresh, cx);
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.opened.take().is_some() {
            self.act(AgentProfilesAction::Close, cx);
        }
    }

    /// Closes the panel and goes back to the control that opened it.
    fn finish_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let control = self.opened.clone();
        self.close(cx);
        if let Some(control) = control {
            self.handle(&control, cx).focus(window, cx);
        }
    }

    fn toggle(
        &mut self,
        control: SharedString,
        opens: AgentProfilesAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.opened.as_ref() == Some(&control) {
            self.finish_panel(window, cx);
            return;
        }
        self.removing = None;
        self.act(opens, cx);
        self.opened = Some(control);
        match self.open_view(cx) {
            Some(OpenView::Rule(_)) => self.models.open(),
            Some(OpenView::Fallbacks(list)) => {
                self.fallbacks = ScrollHandle::new();
                self.land(&list, window, cx);
            }
            None => self.opened = None,
        }
    }

    fn open_view(&self, cx: &App) -> Option<OpenView> {
        let now = self.store.read(cx).clock.now();
        self.held(cx)?.settings.open_view(now)
    }

    fn open_list(&self, cx: &App) -> Option<FallbackList> {
        match self.open_view(cx)? {
            OpenView::Fallbacks(list) => Some(list),
            OpenView::Rule(_) => None,
        }
    }

    fn opens_models_to_add(&self, cx: &App) -> bool {
        self.open_list(cx).is_some_and(|list| list.models.is_some())
    }

    /// Opens the models the list can take, or closes them.
    fn toggle_models_to_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.act(AgentProfilesAction::AnotherModel, cx);
        if self.opens_models_to_add(cx) {
            self.to_add.update(cx, |to_add, _| to_add.models.open());
        } else {
            self.handle(&ANOTHER.into(), cx).focus(window, cx);
        }
    }

    /// Takes a step among the models the list can take. One that was picked is the last of the
    /// list, and its models close.
    fn act_in_models_to_add(
        &mut self,
        action: AgentProfilesAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.act(action, cx);
        let Some(list) = self.open_list(cx).filter(|list| list.models.is_none()) else {
            return;
        };
        if let Some(added) = list.entries.len().checked_sub(1) {
            self.handle(&remove_id(added), cx).focus(window, cx);
        }
    }

    /// Focuses the first thing a person can do in the list of fallbacks.
    fn land(&mut self, list: &FallbackList, window: &mut Window, cx: &mut Context<Self>) {
        let first = match (list.entries.as_slice(), list.others.first()) {
            ([], Some(other)) => add_id(&other.name),
            ([], None) => ANOTHER.into(),
            _ if list.moves => down_id(0),
            _ => remove_id(0),
        };
        self.handle(&first, cx).focus(window, cx);
    }

    /// Changes the open list of fallbacks. The focus goes to `then` when what was pressed is gone.
    fn change_fallbacks(
        &mut self,
        action: AgentProfilesAction,
        then: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.act(action, cx);
        if let Some(then) = then {
            self.handle(&then, cx).focus(window, cx);
        } else if let Some(list) = self.open_list(cx) {
            self.land(&list, window, cx);
        }
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);
        self.act(AgentProfilesAction::AddAgentProfile, cx);
        if self.place.query.is_empty() {
            // The new row is the last of the page. A search can show more under it.
            self.page.scroll_to_bottom();
        }
        self.name.focus_handle(cx).focus(window, cx);
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(cx);
        self.discard_identity(&AgentProfileRef::New, cx);
        self.act(AgentProfilesAction::CancelAgentProfile, cx);
        self.name.update(cx, |name, cx| name.clear(cx));
        self.handle(&ADD.into(), cx).focus(window, cx);
    }

    /// Takes `agent_profile` out of the layer, or asks first when another one falls back to it.
    fn remove(&mut self, row: &AgentProfileRow, cx: &mut Context<Self>) {
        self.close(cx);
        if row.named_by.is_some() {
            self.removing = Some(row.name.clone());
            cx.notify();
        } else {
            self.discard_identity(&row.agent_profile, cx);
            self.act(
                AgentProfilesAction::RemoveAgentProfile(row.name.clone()),
                cx,
            );
        }
    }

    fn handle(&mut self, id: &SharedString, cx: &Context<Self>) -> FocusHandle {
        self.handles
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    /// The outline of a control of the table, 36 high. A mild one shows its border under the
    /// pointer.
    fn control(
        &mut self,
        id: &SharedString,
        opens: AgentProfilesAction,
        mild: bool,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let open = self.opened.as_ref() == Some(id);
        let handle = self.handle(id, cx);
        let control = id.clone();
        field_outline(id, open, mild, t).map(|line| {
            if !editable {
                return line;
            }
            line.track_focus(&handle)
                .cursor_pointer()
                .when(!open, |line| {
                    line.hover(|line| line.border_color(t.border_default()))
                })
                .focus_visible(|line| line.shadow(focus_ring(t)))
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.toggle(control.clone(), opens.clone(), window, cx);
                }))
        })
    }

    /// `control`, with the panel it opened.
    fn with_panel(
        &self,
        id: &SharedString,
        control: Beside,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.opened.as_ref() != Some(id) {
            return control.into_any_element();
        }
        let (view, t) = (cx.entity(), *t);
        let panel = control.panel(1, move |room, window, cx| {
            view.update(cx, |view, cx| {
                view.bring_into_sight(room.control, window);
                match view.open_view(cx) {
                    Some(OpenView::Rule(rule)) => {
                        model_panel(view, shown(*rule), &room, &t, window, cx)
                    }
                    Some(OpenView::Fallbacks(list)) => {
                        view.fallback_panel(list, &room, &t, window, cx)
                    }
                    None => gpui::Empty.into_any_element(),
                }
            })
        });
        panel.into_any_element()
    }

    /// Scrolls the page to the control of a panel that nobody pressed, once.
    fn bring_into_sight(&mut self, control: gpui::Bounds<gpui::Pixels>, window: &mut Window) {
        if !std::mem::take(&mut self.seeks_control) {
            return;
        }
        let page = self.page.bounds();
        let under = (control.bottom() + px(UNDER_CONTROL) - page.bottom()).max(px(0.));
        let over = (page.top() - control.top()).max(px(0.));
        if under > px(0.) || over > px(0.) {
            let at = self.page.offset();
            self.page.set_offset(gpui::point(at.x, at.y - under + over));
            window.request_animation_frame();
        }
    }

    fn model_control(
        &mut self,
        row: &AgentProfileRow,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id: SharedString = match &row.agent_profile {
            AgentProfileRef::Named(name) => format!("agent-profile-model-{name}").into(),
            AgentProfileRef::New => NEW_MODEL.into(),
        };
        let whose = match row.name.trim() {
            "" => "the new agent profile",
            name => name,
        };
        let says = row.model.as_ref().map_or_else(
            || CHOOSE_A_MODEL.to_owned(),
            |model| {
                let state = model
                    .state
                    .as_ref()
                    .map(|state| format!(". {}", words_of(state)));
                let state = state.unwrap_or_default();
                format!("{}, {}{state}", model.label, model.provider)
            },
        );
        let opens = AgentProfilesAction::OpenModel(row.agent_profile.clone());
        let control = self
            .control(&id, opens, false, editable, t, cx)
            .aria_label(format!("Model for {whose}: {says}"))
            .map(|line| match &row.model {
                Some(model) => line
                    .child(marked(model.cli, model.label.clone(), 16., t).flex_1())
                    .children(model.state.as_ref().map(|state| {
                        div()
                            .flex_shrink_0()
                            .text_size(t.scaled(12.))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(match state {
                                RuleState::Today(_) => t.ink_muted(),
                                RuleState::NewerIsOut(_) => t.tone_warning_fg(),
                            })
                            .child(words_of(state).to_owned())
                    })),
                None => line.child(
                    div()
                        .flex_1()
                        .text_color(t.ink_muted())
                        .child(CHOOSE_A_MODEL),
                ),
            })
            .when(editable, |line| {
                line.child(Icon::Down.draw(t, 14., t.ink_muted()))
            });
        let control = beside(control).at_least(least_height(t));
        self.with_panel(&id, control, t, cx)
    }

    fn fallback_control(
        &mut self,
        name: &str,
        fallbacks: String,
        narrow: bool,
        editable: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = fallback_id(name);
        let opens = AgentProfilesAction::OpenFallbacks(name.to_owned());
        let lead = narrow.then(|| {
            div()
                .flex_shrink_0()
                .text_color(t.ink_muted())
                .child(format!("{IF_IT_CANNOT_RUN}:"))
        });
        let control = self
            .control(&id, opens, true, editable, t, cx)
            .aria_label(format!("If {name} can't run: {fallbacks}"))
            .children(lead)
            .child(
                div()
                    .min_w_0()
                    .when(!narrow, |words| words.flex_1())
                    .truncate()
                    .child(fallbacks),
            )
            .when(editable, |line| {
                line.child(Icon::Down.draw(t, 14., t.ink_muted()))
            });
        let control = beside(control).at_least(least_height(t));
        self.with_panel(&id, control, t, cx)
    }

    /// The field with the name of the agent profile being added.
    fn name_field(&self, t: &DesktopTheme, cx: &mut Context<Self>) -> gpui::Div {
        self.name.update(cx, |name, _| name.set_theme(*t));
        div()
            .debug_selector(|| NAME.into())
            .w_full()
            .child(self.name.clone())
    }

    fn row(
        &mut self,
        row: &AgentProfileRow,
        narrow: bool,
        editable: bool,
        t: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_new = row.agent_profile == AgentProfileRef::New;
        let name = if is_new {
            self.name_field(t, cx).into_any_element()
        } else {
            div()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.ink_primary())
                .child(Text::new(
                    SharedString::from(format!("agent-profile-{}", row.name)).into(),
                    row.name.clone().into(),
                ))
                .into_any_element()
        };
        let name = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(t.scaled(8.))
            .child(self.identity_button(row, editable, t, cx))
            .child(div().min_w_0().flex_1().child(name));
        let model = self.model_control(row, editable, t, cx);
        let last = match &row.fallbacks {
            Some(fallbacks) => {
                self.fallback_control(&row.name, fallbacks.clone(), narrow, editable, t, cx)
            }
            None => side_button("new-agent-profile-cancel", "Cancel profile", false, t)
                .border_color(gpui::transparent_black())
                .bg(gpui::transparent_black())
                .tab_index(0)
                .on_click(cx.listener(|view, _, window, cx| view.cancel(window, cx)))
                .into_any_element(),
        };
        let removes = (editable && !is_new && !row.inherited).then(|| {
            let id = format!("agent-profile-remove-{}", row.name);
            let gone = row.clone();
            icon_place(id, format!("Remove {}", row.name), t)
                .when_some(row.named_by.clone(), |place, named_by| {
                    place.aria_description(named_by)
                })
                .tab_index(0)
                .child(Icon::Close.draw(t, 14., t.ink_muted()))
                .on_click(cx.listener(move |view, _, _, cx| view.remove(&gone, cx)))
        });
        let line = div().flex().map(|line| {
            if narrow {
                return line
                    .flex_col()
                    .gap(t.scaled(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .min_h(t.scaled(34.))
                            .child(name.flex_1())
                            .children(removes),
                    )
                    .child(model)
                    .child(last);
            }
            line.items_center()
                .gap(t.scaled(14.))
                .child(div().flex_shrink_0().w(t.scaled(NAME_WIDTH)).child(name))
                .child(div().flex_1().min_w_0().child(model))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(t.scaled(FALLBACK_WIDTH))
                        .child(last),
                )
                .when(editable, |line| {
                    line.child(
                        div()
                            .flex_shrink_0()
                            .w(t.scaled(REMOVE_WIDTH))
                            .children(removes),
                    )
                })
        });
        div()
            .child(line)
            .children(self.under(row, narrow, t, cx))
            .children(self.identity_editor(row, narrow, editable, t, cx))
    }

    /// What there is to say of an agent profile, under its line.
    fn under(
        &self,
        row: &AgentProfileRow,
        narrow: bool,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let is_new = row.agent_profile == AgentProfileRef::New;
        let says = |id: &str, words: &str| {
            let id = SharedString::from(format!("agent-profile-{id}-{}", row.name));
            div().child(Text::new(id.into(), words.to_owned().into()))
        };
        let removing = self.removing.as_ref() == Some(&row.name);
        let line = if let Some(named_by) = row.named_by.as_ref().filter(|_| removing) {
            let name = row.name.clone();
            let keep = text_link("agent-profile-keep", "Keep it", t).tab_index(0);
            let remove =
                text_link("agent-profile-remove", format!("Remove {name}"), t).tab_index(0);
            div()
                .flex()
                .flex_wrap()
                .gap(t.scaled(12.))
                .text_color(t.tone_warning_fg())
                .child(says("named", named_by))
                .child(remove.on_click(cx.listener(move |view, _, _, cx| {
                    view.removing = None;
                    view.discard_identity(&AgentProfileRef::Named(name.clone()), cx);
                    view.act(AgentProfilesAction::RemoveAgentProfile(name.clone()), cx);
                })))
                .child(keep.on_click(cx.listener(|view, _, _, cx| {
                    view.removing = None;
                    cx.notify();
                })))
        } else if let Some(problem) = &row.problem {
            let id = if is_new { "new" } else { "problem" };
            says(id, problem).text_color(t.tone_warning_fg())
        } else if row.inherited {
            says("inherited", FROM_OTHER_LAYERS).text_color(t.ink_muted())
        } else {
            return None;
        };
        // Under the name for what is wrong with it, and under the model for the rest.
        let indent = !narrow && !is_new;
        Some(
            line.pt(t.scaled(2.))
                .when(indent, |line| line.pl(t.scaled(NAME_WIDTH + 14. + 11.)))
                .text_size(t.scaled(12.))
                .line_height(t.scaled(18.)),
        )
    }

    /// What a run does without an agent profile, in order, and what else it can try.
    fn fallback_panel(
        &mut self,
        list: FallbackList,
        room: &Room,
        t: &DesktopTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.stops.clear();
        let mut rows: Vec<AnyElement> = Vec::new();
        let last = list.entries.len().saturating_sub(1);
        for (at, entry) in list.entries.iter().enumerate() {
            let moves = list.moves.then_some(last);
            rows.push(self.fallback_row(at, moves, entry, t, cx));
        }
        if let Some(empty) = list.empty {
            rows.push(reads("fallbacks-empty", empty, t));
        }
        rows.push(picker::separator(t).into_any_element());
        rows.push(reads("fallbacks-add", list.add, t));
        for other in &list.others {
            rows.push(self.other_row(other, list.entries.len(), t, cx));
        }
        rows.push(self.another_row(list.models.is_some(), t, cx));
        let models = list
            .models
            .map(|models| self.models_to_add(models, t, window, cx));
        let place = self.handle(&FALLBACKS.into(), cx);
        let control = room.control;
        let panel = picker::panel(FALLBACKS, &list.title, room, t)
            .track_focus(&place)
            .child(panel_heading(list.title, t))
            .child(panel_body(&self.fallbacks, rows, t))
            .children(models)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .min_h(t.scaled(34.))
                    .px(t.scaled(14.))
                    .border_t_1()
                    .border_color(t.border_subtle())
                    .text_size(t.scaled(12.))
                    .text_color(t.ink_muted())
                    .child(Text::new(
                        "fallbacks-order".into(),
                        FALLBACKS_IN_ORDER.into(),
                    )),
            )
            .on_mouse_down_out(
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    if !control.contains(&event.position) {
                        view.finish_panel(window, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "tab" {
                    cx.stop_propagation();
                    picker::walk_stops(&view.stops, !event.keystroke.modifiers.shift, window, cx);
                } else if view.opens_models_to_add(cx) {
                    view.to_add
                        .update(cx, |to_add, cx| walk_models(to_add, event, window, cx));
                }
            }))
            .on_action(cx.listener(|view, _: &DismissOverlay, window, cx| {
                if view.opens_models_to_add(cx) {
                    view.toggle_models_to_add(window, cx);
                } else {
                    view.finish_panel(window, cx);
                }
            }));
        entering(panel, "agent-profile-fallbacks-entry", t)
    }

    /// The line that opens the models of every provider, for a list that takes one of them.
    fn another_row(&mut self, open: bool, t: &DesktopTheme, cx: &Context<Self>) -> AnyElement {
        let handle = self.handle(&ANOTHER.into(), cx);
        self.stops.push(handle.clone());
        let chevron = Chevron {
            id: "fallbacks-another-chevron".into(),
            open,
            size: 14.,
            theme: *t,
        };
        div()
            .id(ANOTHER)
            .role(Role::Button)
            .aria_label(ANOTHER_MODEL)
            .aria_expanded(open)
            .debug_selector(|| ANOTHER.into())
            .track_focus(&handle)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .min_h(t.scaled(36.))
            .px(t.scaled(8.))
            .rounded(t.scaled(7.))
            .text_size(t.scaled(13.))
            .text_color(t.ink_primary())
            .cursor_pointer()
            .hover(|line| line.bg(t.control_active()))
            .focus_visible(|line| line.shadow(focus_ring(t)))
            .child(ANOTHER_MODEL)
            .child(chevron)
            .on_click(cx.listener(|view, _, window, cx| view.toggle_models_to_add(window, cx)))
            .into_any_element()
    }

    /// The models of every provider under [`Self::another_row`], as the pickers show them.
    fn models_to_add(
        &mut self,
        shown: FallbackModels,
        t: &DesktopTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let FallbackModels {
            search,
            sections,
            no_match,
        } = shown;
        let (body, stops) = self.to_add.update(cx, |to_add, cx| {
            to_add.models.forget_links();
            let search = search_row(to_add, SEARCH_MODELS, search, t, window, cx);
            let list = list(to_add, sections, no_match, t, window, cx);
            let body = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(t.scaled(LEAST_MODELS))
                .border_t_1()
                .border_color(t.border_default())
                .child(search)
                .child(list);
            (body, to_add.models.links())
        });
        self.stops.extend(stops);
        body
    }

    /// The entry at `at`, which moves up and down when there is a `last` one to move it to.
    fn fallback_row(
        &mut self,
        at: usize,
        last: Option<usize>,
        entry: &FallbackRow,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let name = &entry.name;
        let moves = last.map(|last| {
            [
                (
                    up_id(at),
                    format!("Move {name} up"),
                    Icon::Up,
                    at > 0,
                    AgentProfilesAction::MoveFallbackUp(at),
                    at.checked_sub(1).map(up_id),
                ),
                (
                    down_id(at),
                    format!("Move {name} down"),
                    Icon::Lower,
                    at < last,
                    AgentProfilesAction::MoveFallbackDown(at),
                    Some(down_id(at + 1)),
                ),
            ]
        });
        let remove = (
            remove_id(at),
            format!("Remove {name}"),
            Icon::Close,
            true,
            AgentProfilesAction::RemoveFallback(at),
            None,
        );
        let buttons = moves.into_iter().flatten().chain([remove]);
        let buttons: Vec<_> = buttons
            .map(|(id, label, icon, on, action, then)| {
                let handle = self.handle(&id, cx);
                if on {
                    self.stops.push(handle.clone());
                }
                // One that has nowhere to go keeps the focus it got by going there.
                icon_place(id, label, t)
                    .track_focus(&handle)
                    .child(icon.draw(t, 15., t.ink_muted()))
                    .when(!on, |button| button.opacity(0.35).cursor_default())
                    .when(on, |button| {
                        button.on_click(cx.listener(move |view, _, window, cx| {
                            view.change_fallbacks(action.clone(), then.clone(), window, cx);
                        }))
                    })
            })
            .collect();
        // A model is its own name, so its row says it once.
        let agent_profile = (entry.kind == FallbackKind::AgentProfile).then(|| name.clone());
        let model = entry.model.as_ref();
        let model = model.map(|model| format!("{}, {}", model.label, model.provider));
        let said: Vec<_> = [agent_profile.clone(), model]
            .into_iter()
            .flatten()
            .collect();
        let mut said = said.join(", ");
        if let Some(problem) = &entry.problem {
            said += &format!(". {problem}");
        }
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(t.scaled(10.))
            .min_h(t.scaled(36.))
            .py(t.scaled(2.))
            .pl(t.scaled(8.))
            .pr(t.scaled(4.))
            .text_size(t.scaled(13.))
            .child(
                div()
                    .w(t.scaled(16.))
                    .flex_shrink_0()
                    .text_center()
                    .text_color(t.ink_muted())
                    .child((at + 1).to_string()),
            )
            .child(
                div()
                    .id(SharedString::from(format!("fallback-{at}")))
                    .role(Role::ListItem)
                    .aria_label(said)
                    .when_some(
                        entry.icon.filter(|_| agent_profile.is_some()),
                        |item, icon| item.aria_description(format!("{} icon", icon.label())),
                    )
                    .flex_1()
                    .min_w_0()
                    .children(agent_profile.map(|name| {
                        div()
                            .flex()
                            .items_center()
                            .gap(t.scaled(6.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.ink_primary())
                            .child(agent_profile_face(entry.icon, t, 18.))
                            .child(name)
                    }))
                    .children(entry.model.as_ref().map(|model| {
                        let words = marked(model.cli, model.label.clone(), 14., t);
                        let words = words.gap(t.scaled(6.));
                        match entry.kind {
                            FallbackKind::AgentProfile => {
                                words.text_size(t.scaled(12.)).text_color(t.ink_muted())
                            }
                            FallbackKind::Model => words
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.ink_primary()),
                        }
                    }))
                    .children(entry.problem.clone().map(|problem| {
                        div()
                            .text_size(t.scaled(12.))
                            .text_color(t.tone_warning_fg())
                            .child(problem)
                    })),
            )
            .child(div().flex().flex_shrink_0().children(buttons))
            .into_any_element()
    }

    /// An agent profile that can come in, as the entry at `at`.
    fn other_row(
        &mut self,
        other: &FallbackRow,
        at: usize,
        t: &DesktopTheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = add_id(&other.name);
        let handle = self.handle(&id, cx);
        self.stops.push(handle.clone());
        let action = AgentProfilesAction::AddFallback(other.name.clone());
        let then = remove_id(at);
        let model = other.model.as_ref();
        let model = model.map(|model| (model.cli, model.label.as_str(), model.provider.as_str()));
        agent_profile_line(id, &other.name, other.icon, model, t)
            .role(Role::Button)
            .when_some(other.icon, |line, icon| {
                line.aria_description(format!("{} icon", icon.label()))
            })
            .track_focus(&handle)
            .child(Icon::Plus.draw(t, 14., t.tone_accent_fg()))
            .on_click(cx.listener(move |view, _, window, cx| {
                view.change_fallbacks(action.clone(), Some(then.clone()), window, cx);
            }))
            .into_any_element()
    }
}

impl Held {
    fn is_adding(&self) -> bool {
        let rows = self.settings.agent_profiles();
        rows.last()
            .is_some_and(|row| row.agent_profile == AgentProfileRef::New)
    }
}

/// Words between the agent profiles of the panel.
fn reads(id: &'static str, words: impl Into<SharedString>, t: &DesktopTheme) -> AnyElement {
    group_heading(Text::new(id.into(), words.into()), t).into_any_element()
}

fn words_of(state: &RuleState) -> &str {
    match state {
        RuleState::Today(words) | RuleState::NewerIsOut(words) => words,
    }
}

fn fallback_id(agent_profile: &str) -> SharedString {
    format!("agent-profile-fallback-{agent_profile}").into()
}

fn add_id(name: &str) -> SharedString {
    format!("fallback-add-{name}").into()
}

// The buttons of an entry go by its place, because two entries of a list can read the same.

fn remove_id(at: usize) -> SharedString {
    format!("fallback-remove-{at}").into()
}

fn up_id(at: usize) -> SharedString {
    format!("fallback-up-{at}").into()
}

fn down_id(at: usize) -> SharedString {
    format!("fallback-down-{at}").into()
}

/// The panel of a rule: what the shared one shows with the rules over it.
fn shown(rule: RulePicker) -> Shown<ProviderRule> {
    Shown {
        id: "agent-profile-model",
        label: rule.title.into(),
        head: Some(Head::Tabs(rule.tab)),
        search: rule.search.map(|text| (SEARCH_OR_TYPE, text)),
        sections: rule.sections,
        no_match: rule.no_match,
        dock: rule.dock,
        follow_latest: rule.follow_latest,
        foot: Foot::Writes {
            yaml: rule.yaml,
            checked: rule.checked,
            checking: rule.checking,
        },
    }
}

impl HoldsModelPicker for AgentProfilesView {
    type Pick = ProviderRule;

    fn model_panel(&mut self) -> &mut ModelPanel {
        &mut self.models
    }

    fn take(&mut self, does: Does<ProviderRule>, window: &mut Window, cx: &mut Context<Self>) {
        match does {
            Does::Picks(action) => self.act(AgentProfilesAction::Picker(action), cx),
            Does::ShowsTab(tab) => {
                self.act(AgentProfilesAction::ShowTab(tab), cx);
                self.models.turn();
            }
            Does::FollowsLatest => {
                self.act(AgentProfilesAction::FollowLatest, cx);
                self.models.turn();
            }
            Does::Finishes | Does::Escapes => self.finish_panel(window, cx),
            Does::GoesBack | Does::ChoosesByStep => {}
        }
    }
}

impl Render for AgentProfilesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(cx);
        let store = self.store.read(cx);
        let t = store.theme;
        let on = layer(store);
        let editor = store.config_editors.get(&on.0);
        let editable = store.can_edit_config(on.0)
            && editor.is_some_and(|editor| !editor.read_only && !editor.saving);
        let Some(held) = self.held(cx) else {
            return div();
        };
        let lead = held.settings.lead();
        let rows: Vec<_> = self.rows(held).collect();
        let is_adding = held.is_adding();
        let narrow = self.place.width / t.zoom < NARROW;
        let add = editable.then(|| {
            let handle = self.handle(&ADD.into(), cx);
            side_button(ADD, "", false, &t)
                .aria_label(ADD_AGENT_PROFILE)
                .track_focus(&handle)
                .gap(t.scaled(7.))
                .when(is_adding, |button| button.opacity(0.5).cursor_default())
                .child(Icon::Plus.draw(&t, 14., t.ink_primary()))
                .child(ADD_AGENT_PROFILE)
                .on_click(cx.listener(|view, _, window, cx| view.add(window, cx)))
        });
        let head = |words: &'static str| {
            div()
                .text_size(t.scaled(12.))
                .text_color(t.ink_muted())
                .child(words)
        };
        let heads = (!narrow && !rows.is_empty()).then(|| {
            div()
                .flex()
                .gap(t.scaled(14.))
                .child(
                    head("Agent profile")
                        .flex_shrink_0()
                        .w(t.scaled(NAME_WIDTH)),
                )
                .child(head("Model").flex_1())
                .child(
                    head(IF_IT_CANNOT_RUN)
                        .flex_shrink_0()
                        .w(t.scaled(FALLBACK_WIDTH))
                        .pl(t.scaled(12.)),
                )
                .when(editable, |line| {
                    line.child(div().flex_shrink_0().w(t.scaled(REMOVE_WIDTH)))
                })
        });
        let is_empty = rows.is_empty();
        let rows: Vec<_> = rows
            .iter()
            .map(|row| self.row(row, narrow, editable, &t, cx))
            .collect();
        div()
            .pt(t.scaled(12.))
            .max_w(t.scaled(TABLE_WIDTH))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(t.scaled(12.))
                    .child(heading("Agent profiles", 15., &t))
                    .children(add),
            )
            .child(
                div()
                    .mt(t.scaled(4.))
                    .mb(t.scaled(14.))
                    .text_size(t.scaled(13.))
                    .line_height(t.scaled(19.))
                    .text_color(t.ink_muted())
                    .child(Text::new("agent-profiles-lead".into(), lead.into())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(t.scaled(8.))
                    .children(heads)
                    .children(rows)
                    .when(is_empty, |table| {
                        table.child(
                            div()
                                .text_size(t.scaled(13.))
                                .text_color(t.ink_muted())
                                .child("No agent profiles yet."),
                        )
                    }),
            )
    }
}
