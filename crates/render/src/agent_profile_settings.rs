//! The agent profiles in Settings: what the screen of one configuration layer holds while a person
//! chooses each agent profile's identity, model and fallbacks. No I/O, no clock and no painting.
//!
//! A person who configures writes a rule, not a version: what the provider runs by default, the
//! newest of a family, or one version that stays. The picker is the one of a run
//! ([`crate::model_picker`]) with the rules in one tab and the versions in the other, and every
//! row stands for the [`ProviderRule`] it writes. Provider, model and effort change together, so
//! an agent profile never keeps the model of a provider it left.
//!
//! A screen makes one [`AgentProfileSettings`] for each layer it edits and calls it in this order:
//!
//! 1. [`AgentProfileSettings::form_read`] with each [`ConfigForm`] the daemon gives, and
//!    [`AgentProfileSettings::shown`] when the agent profiles come on screen, which gives the `provider.models`
//!    to send. The answers go to [`AgentProfileSettings::models_listed`] and
//!    [`AgentProfileSettings::models_unlisted`], and what `provider.status` said to
//!    [`AgentProfileSettings::providers_read`].
//! 2. [`AgentProfileSettings::agent_profiles`] to paint the table, under [`AgentProfileSettings::lead`].
//! 3. [`AgentProfileSettings::act`] for each thing the person does. Its [`AgentProfilesReaction::edits`] go to
//!    the draft at once, the way the screen applies any other edit, and the form the daemon gives
//!    back for that draft goes to `form_read` again. The editor keeps the text draft and applies
//!    both identity fields with [`AgentProfilesAction::SetIdentity`].
//! 4. [`AgentProfileSettings::open_view`] to paint what is open, if anything is: the rule of an agent profile or
//!    its fallbacks.
//! 5. Before it saves, [`AgentProfilesAction::CreateAgentProfile`], whose edits write the agent profile being added.
//!    [`AgentProfileSettings::can_save`] says whether that agent profile is complete.
//!
//! What it changed shows at once, without waiting for the form: a layer overrides a whole agent profile,
//! so the entry of this layer is the one in force, and an agent profile of another layer is written whole
//! here the first time it is edited.
//!
//! `yunta_testkit::model_picker` is the script every screen runs.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use yunta_domain::config::{knows_effort, provider_name, AgentProfile, AgentProfileIcon, KnownCli};
use yunta_domain::id::{AgentName, IdError, ProviderId, Timestamp};
use yunta_domain::model::{at_effort, Fallback, FallbackModel, Model, ModelRule, ProviderModels};
use yunta_domain::settings::{ConfigAgentProfileChoice, ConfigEdit, ConfigForm};
use yunta_protocol::methods::Refresh;
use yunta_protocol::views::{ProviderModelsView, ProviderStatusView};

use crate::model_picker::{
    beside, level_beside, offered_levels, words_of_stops, About, Dock, EffortView, EffortsOf,
    ModelChoice, ModelLists, ModelRef, Offer, OpenPicker, PickerAction, Provider, Row, Section,
    Starts, Way,
};
use crate::words::{listed, sentence};

/// The action that starts an agent profile: [`AgentProfilesAction::AddAgentProfile`].
pub const ADD_AGENT_PROFILE: &str = "Add agent profile";
/// The heading over what a run does without the agent profile.
pub const IF_IT_CANNOT_RUN: &str = "If it can't run";
/// What a run does without an agent profile that has no fallback.
const STOP_THE_RUN: &str = "Stop the run";
/// What an agent profile this layer does not write reads beside its name.
pub const FROM_OTHER_LAYERS: &str = "Inherited from other layers";
/// What the search of [`Tab::Fixed`] reads while it is empty.
pub const SEARCH_OR_TYPE: &str = "Search or type a model ID";
/// The row of a [`FallbackList`] that opens its models: [`AgentProfilesAction::AnotherModel`].
pub const ANOTHER_MODEL: &str = "Another model";
/// The last line of a [`FallbackList`].
pub const FALLBACKS_IN_ORDER: &str = "In order, also when a request is flagged.";
const STOPS_AND_WAITS: &str = "The run stops and waits for you.";
const PICK_ONE: &str = "Pick what this agent profile should use.";
const NOT_REPORTED: &str = "not reported";
const NAME_RULE: &str = "Use lowercase letters, numbers and hyphens.";

/// The key of the configuration that holds the agent profiles.
const AGENT_PROFILES: &str = "agent_profiles";

/// An agent profile of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentProfileRef {
    /// By its name, as the configuration writes it.
    Named(String),
    /// The one being added, which has no entry yet.
    New,
}

/// What an agent profile says of its model, for one provider: what a row of the picker writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRule {
    pub provider: ProviderId,
    pub rule: ModelRule,
}

/// The two kinds of rule, each with its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// The ones that move to new versions by themselves.
    Latest,
    /// One version until someone changes it.
    Fixed,
}

impl Tab {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Latest => "Latest version",
            Self::Fixed => "Fixed version",
        }
    }
}

/// What a person does with the agent profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentProfilesAction {
    /// Applies the editor's draft. A missing icon or blank personality clears that field.
    SetIdentity {
        agent_profile: AgentProfileRef,
        icon: Option<AgentProfileIcon>,
        personality: String,
    },
    /// Opens the rule of an agent profile, on the tab in force.
    OpenModel(AgentProfileRef),
    /// Opens what a run does without the agent profile.
    OpenFallbacks(String),
    ShowTab(Tab),
    /// Takes a step in the open picker.
    Picker(PickerAction<ProviderRule>),
    /// Takes [`RulePicker::follow_latest`].
    FollowLatest,
    /// The model or the fallbacks that are open, whichever.
    Close,
    /// Adds an agent profile to its open list of fallbacks, as the last one.
    AddFallback(String),
    /// Opens the models the open list of fallbacks can take, or closes them.
    AnotherModel,
    /// Takes a step in those models. A pick adds the model to the list, as the last one, and
    /// closes them.
    FallbackModels(PickerAction),
    /// The fallback at this place of the list takes the one before.
    MoveFallbackUp(usize),
    MoveFallbackDown(usize),
    RemoveFallback(usize),
    /// Takes the agent profile out of this layer. One another layer defines comes back.
    RemoveAgentProfile(String),
    /// Starts an agent profile. Nothing while there is one without a name or a model.
    AddAgentProfile,
    /// Makes the name of the agent profile being added this text.
    NameAgentProfile(String),
    /// Writes the agent profile being added. Nothing while [`AgentProfileSettings::can_save`] says no.
    CreateAgentProfile,
    CancelAgentProfile,
}

/// What a screen does after an action.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentProfilesReaction {
    /// For the draft of the layer, in order.
    pub edits: Vec<ConfigEdit>,
    /// The `provider.models` to send.
    pub ask: Option<Refresh>,
}

/// One line of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentProfileRow {
    pub agent_profile: AgentProfileRef,
    /// The text of the field for the one being added.
    pub name: String,
    pub icon: Option<AgentProfileIcon>,
    pub personality: Option<String>,
    /// `None` for an agent profile nobody chose a model for:
    /// [`CHOOSE_A_MODEL`](crate::model_picker::CHOOSE_A_MODEL).
    pub model: Option<RuleWords>,
    /// `reviewer, GPT 6.3 Astra`, or `Stop the run`. `None` for the one being added, whose
    /// fallbacks are chosen once it exists.
    pub fallbacks: Option<String>,
    /// Another layer writes it: [`FROM_OTHER_LAYERS`]. There is nothing here to remove.
    pub inherited: bool,
    /// `fixer falls back to it.`, to say before it is removed.
    pub named_by: Option<String>,
    /// What is wrong with its name or with its fallbacks.
    pub problem: Option<String>,
}

/// The rule of an agent profile in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleWords {
    /// The CLI that runs it, for its mark. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// `Claude Code`, for who does not see the mark.
    pub provider: String,
    /// `Latest Opus · High`.
    pub label: String,
    pub state: Option<RuleState>,
}

/// What a rule stands for today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleState {
    /// The part the rule leaves unsaid: `5.6` beside `Latest Opus`, `Opus 5.6` beside `Claude Code
    /// default`. `not reported` when nobody says it.
    Today(String),
    /// `Opus 5.6 is out`, for a fixed version that is no longer the newest.
    NewerIsOut(String),
}

/// What is open over the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenView {
    Rule(Box<RulePicker>),
    Fallbacks(FallbackList),
}

/// The picker of a rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulePicker {
    /// The agent profile's name, or `Model` for the one being added.
    pub title: String,
    pub tab: Tab,
    /// The text of the search, under [`SEARCH_OR_TYPE`]. `None` on a tab without one.
    pub search: Option<String>,
    pub sections: Vec<Section<ProviderRule>>,
    /// `No model matches “x”.`, in place of the sections.
    pub no_match: Option<String>,
    pub dock: Dock,
    /// `Follow the latest Opus`, an action beside what the dock says of an old version.
    pub follow_latest: Option<String>,
    /// The keys it writes, in order: `provider: claude model: opus effort: high`.
    pub yaml: Vec<(&'static str, String)>,
    /// `Checked 2 min ago`, beside [`LOOK_FOR_NEW_MODELS`](crate::model_picker::LOOK_FOR_NEW_MODELS).
    pub checked: String,
    pub checking: bool,
}

/// What a run does without an agent profile, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackList {
    /// `If builder can't run`.
    pub title: String,
    pub entries: Vec<FallbackRow>,
    /// Whether the entries have an order to change.
    pub moves: bool,
    /// What it says in place of the entries when there is none.
    pub empty: Option<String>,
    /// `Then try`, or `Try first`, over `others` and [`ANOTHER_MODEL`].
    pub add: &'static str,
    /// The agent profiles that can be added: none is itself or already there.
    pub others: Vec<FallbackRow>,
    /// The models that can be added, under [`ANOTHER_MODEL`] while it is open.
    pub models: Option<FallbackModels>,
}

/// One that takes over from an agent profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackRow {
    pub kind: FallbackKind,
    /// An inline model keeps the icon of the agent profile that lists it.
    pub icon: Option<AgentProfileIcon>,
    /// `reviewer` or `GPT 6.3 Astra`: what the table calls it, and what is done with it.
    pub name: String,
    /// `GPT 6.3 Astra · High`. `None` for an agent profile nobody defines.
    pub model: Option<RuleWords>,
    /// Why it takes over from nobody.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackKind {
    /// Another agent profile, whose model stands beside its name.
    AgentProfile,
    /// A model, which is all it shows.
    Model,
}

/// The models a list can take: every one the pickers have, but the agent profile's own and the ones it
/// has already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackModels {
    /// The text of the search, under [`SEARCH_MODELS`](crate::model_picker::SEARCH_MODELS).
    pub search: String,
    pub sections: Vec<Section>,
    /// `No model matches “x”.`, in place of the sections.
    pub no_match: Option<String>,
}

/// The list of the agent profile `name`, which `entry` defines, up to one of its entries.
struct ListSoFar<'a> {
    name: &'a str,
    entry: &'a Entry,
    before: &'a [Fallback],
}

/// One agent profile as a layer writes it. What is not text there reads as absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Entry {
    provider: Option<ProviderId>,
    model: Option<String>,
    effort: Option<String>,
    fallback: Vec<Fallback>,
    icon: Option<AgentProfileIcon>,
    personality: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct NewAgentProfile {
    name: String,
    entry: Entry,
}

#[derive(Debug, Clone)]
enum Open {
    Rule {
        of: AgentProfileRef,
        tab: Tab,
        picker: OpenPicker,
        /// The provider the agent profile had when it opened.
        came_with: Option<ProviderId>,
    },
    Fallbacks {
        of: String,
        /// The models that can be added, while they are open.
        models: Option<OpenPicker>,
    },
}

/// The agent profiles of one layer of the configuration.
#[derive(Debug, Clone, Default)]
pub struct AgentProfileSettings {
    /// The project of the layer. `None` for one of every project.
    project: Option<String>,
    /// The entries this layer writes.
    written: BTreeMap<String, Entry>,
    /// The ones in force that come from other layers, those this layer overrides included when
    /// they are known.
    inherited: BTreeMap<String, Entry>,
    /// The providers of the configuration, which a list may not have yet.
    providers: BTreeMap<ProviderId, Option<KnownCli>>,
    lists: ModelLists,
    /// Why no session starts on a provider on this machine, in a few words.
    stops: BTreeMap<ProviderId, String>,
    open: Option<Open>,
    new: Option<NewAgentProfile>,
}

impl AgentProfileSettings {
    #[must_use]
    pub fn new(project: Option<String>) -> Self {
        Self {
            project,
            ..Self::default()
        }
    }

    /// What the screen says before the table.
    #[must_use]
    pub fn lead(&self) -> String {
        let place = match &self.project {
            Some(project) => format!("in {project}"),
            None => "in every project".to_owned(),
        };
        format!(
            "Workflows request roles. Assign profiles and choose each profile’s model, personality and icon {place}."
        )
    }

    /// The form of the draft, with the catalog the daemon resolved for it. One without a catalog
    /// says nothing of other layers.
    pub fn form_read(&mut self, form: &ConfigForm) {
        let entries = form.values.get(AGENT_PROFILES).and_then(Value::as_object);
        let entries = entries.into_iter().flatten();
        self.written = entries
            .map(|(name, entry)| (name.clone(), Entry::written(entry)))
            .collect();
        if let Some(catalog) = &form.catalog {
            // One this layer overrides is in the catalog as this layer writes it.
            self.inherited
                .retain(|name, _| self.written.contains_key(name));
            let others = catalog.agent_profiles.iter();
            let others =
                others.filter(|agent_profile| !self.written.contains_key(&agent_profile.name));
            self.inherited.extend(
                others
                    .map(|agent_profile| (agent_profile.name.clone(), Entry::from(agent_profile))),
            );
            let providers = catalog.providers.iter().filter_map(|provider| {
                let cli = provider.cli.as_deref().and_then(KnownCli::lookup);
                Some((provider.id.parse().ok()?, cli))
            });
            self.providers = providers.collect();
        }
        let gone = match &self.open {
            Some(Open::Rule { of, .. }) => self.entry(of).is_none(),
            Some(Open::Fallbacks { of, .. }) => self.named(of).is_none(),
            None => false,
        };
        if gone {
            self.open = None;
        }
    }

    /// The agent profiles come on screen. Gives the `provider.models` to send.
    #[must_use]
    pub fn shown(&mut self) -> Option<Refresh> {
        self.lists.opened()
    }

    /// The lists that answer the `provider.models` sent with `refresh`. Gives the next one to
    /// send.
    #[must_use]
    pub fn models_listed(
        &mut self,
        refresh: Refresh,
        lists: Vec<ProviderModelsView>,
    ) -> Option<Refresh> {
        self.lists.listed(refresh, lists)
    }

    /// The `provider.models` sent with `refresh` got an error. The screen keeps what it has.
    pub fn models_unlisted(&mut self, refresh: Refresh) {
        self.lists.unanswered(refresh);
    }

    /// What `provider.status` says of the providers of this machine.
    pub fn providers_read(&mut self, providers: &[ProviderStatusView]) {
        self.stops = words_of_stops(providers);
    }

    /// Takes a step. One the screen does not offer now does nothing.
    pub fn act(&mut self, action: AgentProfilesAction) -> AgentProfilesReaction {
        let edits = match action {
            AgentProfilesAction::SetIdentity {
                agent_profile,
                icon,
                personality,
            } => {
                let Some(mut after) = self.entry(&agent_profile).cloned() else {
                    return AgentProfilesReaction::default();
                };
                let text = personality.trim();
                after.icon = icon;
                after.personality = (!text.is_empty()).then(|| text.to_owned());
                self.write(&agent_profile, after)
            }
            AgentProfilesAction::Picker(PickerAction::LookForNew)
            | AgentProfilesAction::FallbackModels(PickerAction::LookForNew) => {
                return AgentProfilesReaction {
                    ask: self.lists.look_for_new(),
                    ..AgentProfilesReaction::default()
                };
            }
            AgentProfilesAction::OpenModel(of) => {
                let Some(entry) = self.entry(&of) else {
                    return AgentProfilesReaction::default();
                };
                let tab = self.rule_of(entry).map_or(Tab::Latest, |rule| rule.tab());
                let picker = OpenPicker::at(entry.effort.clone());
                let came_with = entry.provider.clone();
                self.open = Some(Open::Rule {
                    of,
                    tab,
                    picker,
                    came_with,
                });
                return AgentProfilesReaction {
                    ask: self.lists.opened(),
                    ..AgentProfilesReaction::default()
                };
            }
            AgentProfilesAction::OpenFallbacks(of) => {
                if self.named(&of).is_some() {
                    self.open = Some(Open::Fallbacks { of, models: None });
                }
                Vec::new()
            }
            AgentProfilesAction::AnotherModel => {
                let Some(Open::Fallbacks { models, .. }) = &mut self.open else {
                    return AgentProfilesReaction::default();
                };
                *models = match models {
                    Some(_) => None,
                    None => Some(OpenPicker::default()),
                };
                let ask = models.is_some().then(|| self.lists.opened());
                return AgentProfilesReaction {
                    ask: ask.flatten(),
                    ..AgentProfilesReaction::default()
                };
            }
            AgentProfilesAction::FallbackModels(action) => self.act_in_fallback_models(action),
            AgentProfilesAction::Close => {
                self.open = None;
                Vec::new()
            }
            AgentProfilesAction::ShowTab(shown) => {
                if let Some(Open::Rule { tab, picker, .. }) = &mut self.open {
                    *tab = shown;
                    picker.search(String::new());
                }
                Vec::new()
            }
            AgentProfilesAction::Picker(action) => self.act_in_picker(action),
            AgentProfilesAction::FollowLatest => {
                let latest = self.in_open_rule().and_then(|rule| self.latest_of(&rule));
                latest.map_or_else(Vec::new, |rule| self.pick(rule))
            }
            AgentProfilesAction::AddFallback(name) => self.change_fallbacks(|fallback| {
                fallback.extend(AgentName::parse(&name).ok().map(Fallback::AgentProfile));
            }),
            AgentProfilesAction::MoveFallbackUp(at) => self.change_fallbacks(|fallback| {
                if let Some(before) = at.checked_sub(1).filter(|_| at < fallback.len()) {
                    fallback.swap(before, at);
                }
            }),
            AgentProfilesAction::MoveFallbackDown(at) => self.change_fallbacks(|fallback| {
                if at + 1 < fallback.len() {
                    fallback.swap(at, at + 1);
                }
            }),
            AgentProfilesAction::RemoveFallback(at) => self.change_fallbacks(|fallback| {
                if at < fallback.len() {
                    fallback.remove(at);
                }
            }),
            AgentProfilesAction::RemoveAgentProfile(name) => self.remove(&name),
            AgentProfilesAction::AddAgentProfile => {
                self.new.get_or_insert_with(NewAgentProfile::default);
                Vec::new()
            }
            AgentProfilesAction::NameAgentProfile(name) => {
                if let Some(new) = &mut self.new {
                    new.name = name;
                }
                Vec::new()
            }
            AgentProfilesAction::CreateAgentProfile => self.create(),
            AgentProfilesAction::CancelAgentProfile => {
                self.new = None;
                let on_it = |open: &mut Open| matches!(open, Open::Rule { of, .. } if *of == AgentProfileRef::New);
                self.open.take_if(on_it);
                Vec::new()
            }
        };
        AgentProfilesReaction { edits, ask: None }
    }

    /// Whether the draft can be saved: not while the agent profile being added lacks a name or a model.
    #[must_use]
    pub fn can_save(&self) -> bool {
        self.new.is_none() || self.complete().is_some()
    }

    /// The table: the agent profiles by name, then the one being added.
    #[must_use]
    pub fn agent_profiles(&self) -> Vec<AgentProfileRow> {
        let row = |name: &String| {
            let entry = self.named(name)?;
            let fallbacks = self.fallbacks(name, entry);
            let names: Vec<&str> = fallbacks.iter().map(|row| row.name.as_str()).collect();
            Some(AgentProfileRow {
                agent_profile: AgentProfileRef::Named(name.clone()),
                name: name.clone(),
                icon: entry.icon,
                personality: entry.personality.clone(),
                model: self.words_of(entry),
                fallbacks: Some(match names.as_slice() {
                    [] => STOP_THE_RUN.to_owned(),
                    names => names.join(", "),
                }),
                inherited: !self.written.contains_key(name),
                named_by: self.named_by(name),
                problem: fallbacks.into_iter().find_map(|row| row.problem),
            })
        };
        let new = self.new.as_ref().map(|new| AgentProfileRow {
            agent_profile: AgentProfileRef::New,
            name: new.name.clone(),
            icon: new.entry.icon,
            personality: new.entry.personality.clone(),
            model: self.words_of(&new.entry),
            fallbacks: None,
            inherited: false,
            named_by: None,
            problem: self.name_problem(&new.name),
        });
        self.names()
            .into_iter()
            .filter_map(row)
            .chain(new)
            .collect()
    }

    /// What is open, or `None` while nothing is.
    #[must_use]
    pub fn open_view(&self, now: Timestamp) -> Option<OpenView> {
        match self.open.as_ref()? {
            Open::Rule {
                of, tab, picker, ..
            } => {
                let picker = self.rule_picker(of, *tab, picker, now)?;
                Some(OpenView::Rule(Box::new(picker)))
            }
            Open::Fallbacks { of: name, models } => {
                let entry = self.named(name)?;
                let entries = self.fallbacks(name, entry);
                let others = self.names().into_iter();
                let others = others
                    .filter(|other| *other != name && !has_agent_profile(&entry.fallback, other));
                let other = |other: &String| {
                    let entry = self.named(other)?;
                    Some(FallbackRow {
                        kind: FallbackKind::AgentProfile,
                        name: other.clone(),
                        icon: entry.icon,
                        model: self.words_of(entry),
                        problem: None,
                    })
                };
                Some(OpenView::Fallbacks(FallbackList {
                    title: format!("If {name} can't run"),
                    moves: entries.len() > 1,
                    empty: entries.is_empty().then(|| self.with_nobody(entry)),
                    add: if entries.is_empty() {
                        "Try first"
                    } else {
                        "Then try"
                    },
                    others: others.filter_map(other).collect(),
                    entries,
                    models: (models.as_ref()).map(|picker| self.models_to_add(entry, picker, now)),
                }))
            }
        }
    }

    /// What a run does when nobody takes over from `entry`, as far as it is known.
    fn with_nobody(&self, entry: &Entry) -> String {
        let cli = entry.provider.as_ref().and_then(|id| self.cli_of(id));
        match cli.filter(|cli| chooses_when_flagged(*cli)) {
            None => STOPS_AND_WAITS.to_owned(),
            Some(cli) => format!(
                "{STOPS_AND_WAITS} On a flagged request, {} goes on with a model it chooses.",
                cli.profile().name
            ),
        }
    }

    fn models_to_add(&self, entry: &Entry, picker: &OpenPicker, now: Timestamp) -> FallbackModels {
        let sections = picker.sections(&self.offer_to_add(entry, now));
        FallbackModels {
            search: picker.searched().to_owned(),
            no_match: picker.no_match(&sections),
            sections,
        }
    }

    /// The models the list of `entry` can take: without its own, the ones it has, and what a
    /// agent profile in it starts with already.
    fn offer_to_add(&self, entry: &Entry, now: Timestamp) -> Offer<'_> {
        let list = self.list_of(entry);
        let starts = list.iter().filter_map(|each| match each {
            Fallback::Model(model) => Some(self.choice_in_place_of(entry, model)),
            Fallback::AgentProfile(agent_profile) => {
                let choice = self.choice_of(self.named(agent_profile.as_str())?)?;
                let added = FallbackModel {
                    provider: choice.model.provider.clone(),
                    model: choice.model.id.clone()?,
                    effort: None,
                };
                (self.choice_in_place_of(entry, &added) == choice).then_some(choice)
            }
        });
        let taken = self.choice_of(entry).into_iter().chain(starts);
        Offer {
            lists: &self.lists,
            providers: self.known_providers(),
            others: Vec::new(),
            picked: None,
            tagged: None,
            without: taken.map(|choice| choice.model).collect(),
            now,
        }
    }

    fn act_in_fallback_models(&mut self, action: PickerAction) -> Vec<ConfigEdit> {
        let Some(Open::Fallbacks {
            of,
            models: Some(picker),
        }) = &mut self.open
        else {
            return Vec::new();
        };
        match &action {
            PickerAction::Search(text) => {
                picker.search(text.clone());
                return Vec::new();
            }
            PickerAction::FoldOlder(provider) => {
                picker.fold_older(provider);
                return Vec::new();
            }
            _ => {}
        }
        let (of, picker) = (of.clone(), picker.clone());
        let Some(entry) = self.named(&of) else {
            return Vec::new();
        };
        let offer = self.offer_to_add(entry, Timestamp(0));
        let picked = match action {
            PickerAction::Pick(model) => Some(model).filter(|model| offer.has(model)),
            PickerAction::TakeFirstMatch => picker.first_match(&picker.sections(&offer)),
            // No model is picked while a list is open, so there is none to step from and no level.
            _ => None,
        };
        let allowed = |model: &ModelRef| {
            let cli = self.cli_of(&model.provider);
            offer.forbids(model, cli).is_none()
        };
        let Some(picked) = picked.filter(allowed) else {
            return Vec::new();
        };
        let provider = self.lists.to_write(&picked.provider);
        let Some(model) = picked.id else {
            return Vec::new();
        };
        if let Some(Open::Fallbacks { models, .. }) = &mut self.open {
            *models = None;
        }
        self.change_fallbacks(|fallback| {
            fallback.push(Fallback::Model(FallbackModel {
                provider,
                model,
                effort: None,
            }));
        })
    }

    fn rule_picker(
        &self,
        of: &AgentProfileRef,
        tab: Tab,
        picker: &OpenPicker,
        now: Timestamp,
    ) -> Option<RulePicker> {
        let entry = self.entry(of)?;
        let in_force = self.rule_of(entry);
        let found = self.rows(tab, picker, in_force.as_ref(), now);
        let sections: Vec<_> = found.into_iter().map(|found| found.section).collect();
        let footer = self.lists.footer("", now);
        let follows = in_force.as_ref().filter(|rule| rule.tab() == tab);
        let latest = follows.and_then(|rule| self.newer_than(rule));
        Some(RulePicker {
            title: match of {
                AgentProfileRef::Named(name) => name.clone(),
                AgentProfileRef::New => "Model".to_owned(),
            },
            tab,
            search: (tab == Tab::Fixed).then(|| picker.searched().to_owned()),
            no_match: picker.no_match(&sections),
            sections,
            dock: Dock {
                about: About::Words(match &in_force {
                    Some(rule) => self.about(rule, tab),
                    None => PICK_ONE.to_owned(),
                }),
                effort: self.effort(entry, picker),
            },
            follow_latest: latest.map(|model| format!("Follow the latest {}", model.family.name)),
            yaml: entry.yaml(in_force.as_ref()),
            checked: footer.checked,
            checking: footer.checking,
        })
    }

    /// What the rule in force does, for the tab on screen.
    fn about(&self, rule: &ProviderRule, tab: Tab) -> String {
        let provider = self.name_of(&rule.provider);
        let name = rule.rule.label(&provider);
        if self.has_one_version(rule) {
            return format!("{name} comes in one version.");
        }
        let is_unknown = self.today(rule).is_none() && !self.is_awaited(rule);
        let is_limited = self.is_limited(rule);
        match (&rule.rule, rule.tab() == tab) {
            (ModelRule::ProviderDefault, false) => {
                format!("Now {provider} decides. Pick a version to stay on it.")
            }
            (ModelRule::Latest { family }, false) => {
                let family = &family.name;
                format!("Now it follows the latest {family}. Pick a version to stay on it.")
            }
            (ModelRule::Fixed { .. }, false) => {
                format!("Now it stays on {name}. Pick one here to get its new versions.")
            }
            (ModelRule::ProviderDefault, true) if is_unknown => {
                format!("{provider} decides the model and doesn't say which.")
            }
            (_, true) if is_unknown => {
                format!("{provider} doesn't list this ID. Yunta passes it as you wrote it.")
            }
            (ModelRule::ProviderDefault, true) if is_limited => {
                format!("{provider} decides the model, among the ones your organization allows.")
            }
            (ModelRule::ProviderDefault, true) => format!("{provider} decides the model."),
            (ModelRule::Latest { family }, true) if is_limited => {
                format!(
                    "Moves to each new {} your organization allows.",
                    family.name
                )
            }
            (ModelRule::Latest { family }, true) => {
                format!("Moves to each new {} by itself.", family.name)
            }
            (ModelRule::Fixed { .. }, true) => format!("Stays on {name} until you change it."),
        }
    }

    /// The rows of `tab`.
    fn rows(
        &self,
        tab: Tab,
        picker: &OpenPicker,
        in_force: Option<&ProviderRule>,
        now: Timestamp,
    ) -> Vec<Found> {
        let fixed = in_force.filter(|rule| rule.tab() == Tab::Fixed);
        let offer = Offer {
            lists: &self.lists,
            providers: self.known_providers(),
            others: Vec::new(),
            picked: fixed.map(|rule| self.choice(rule, None)),
            tagged: None,
            without: Vec::new(),
            now,
        };
        let providers = offer.providers();
        let found = providers.iter().filter_map(|provider| match tab {
            Tab::Latest => {
                let rows = self.latest_rows(&provider.id, in_force);
                let is_refused = |row: &Row<_>| row.forbidden.is_some() && !row.picked;
                let (refused, rows): (Vec<_>, Vec<_>) = rows.into_iter().partition(is_refused);
                let mut section = offer.section(provider, rows);
                section.leaves_out(refused.len());
                Some(Found {
                    section,
                    typed: false,
                })
            }
            Tab::Fixed => self.fixed_rows(picker, &offer, provider),
        });
        found.collect()
    }

    /// The default of `provider`, then the newest of each family. The rule in force keeps its row
    /// when no list has it.
    fn latest_rows(
        &self,
        provider: &ProviderId,
        in_force: Option<&ProviderRule>,
    ) -> Vec<Row<ProviderRule>> {
        let offered = self.offered(provider);
        let row = |label: &str, rule: ModelRule| {
            let picks = ProviderRule {
                provider: provider.clone(),
                rule,
            };
            Row {
                label: label.to_owned(),
                tag: self.words_of_today(&picks),
                picked: in_force == Some(&picks),
                forbidden: self.forbids(&picks),
                picks,
            }
        };
        let mut rows = vec![row("Default", ModelRule::ProviderDefault)];
        // An agent Yunta knows nothing about says no families, so each of its models would be one.
        let families = offered.models.iter();
        let families = families.filter(|model| offered.cli.is_some() && model.latest);
        rows.extend(families.map(|model| {
            let family = &model.family;
            row(&family.name, ModelRule::read(Some(&family.id), &offered))
        }));
        if let Some(ProviderRule { provider: of, rule }) = in_force {
            if let ModelRule::Latest { family } = rule {
                if of == provider && !rows.iter().any(|row| row.picked) {
                    rows.push(Row {
                        tag: None,
                        ..row(&family.name, rule.clone())
                    });
                }
            }
        }
        rows
    }

    /// The versions of `provider`, or the text of the search as an ID where it finds none.
    fn fixed_rows(
        &self,
        picker: &OpenPicker,
        offer: &Offer<'_>,
        provider: &Provider,
    ) -> Option<Found> {
        if let Some(mut section) = picker.section(offer, provider) {
            // What the provider runs by default is a rule of the other tab.
            section.rows.retain(|row| row.picks.id.is_some());
            if picker.needle().is_none() || !section.rows.is_empty() {
                let rule = |row: Row| Row {
                    picks: ProviderRule {
                        provider: row.picks.provider,
                        rule: ModelRule::Fixed {
                            id: row.picks.id.unwrap_or_default(),
                            name: row.label.clone(),
                        },
                    },
                    label: row.label,
                    tag: row.tag,
                    picked: row.picked,
                    forbidden: row.forbidden,
                };
                return Some(Found {
                    section: section.map(rule),
                    typed: false,
                });
            }
        }
        let text = picker.searched().trim();
        // One with no version in it reads as a family, which is a rule all the same.
        let rule = ModelRule::read(Some(text), &self.offered(&provider.id));
        (rule != ModelRule::ProviderDefault).then(|| {
            let row = Row {
                picks: ProviderRule {
                    provider: provider.id.clone(),
                    rule,
                },
                label: format!("Use “{text}”"),
                tag: None,
                picked: false,
                forbidden: None,
            };
            Found {
                section: offer.section(provider, vec![row]),
                typed: true,
            }
        })
    }

    fn act_in_picker(&mut self, action: PickerAction<ProviderRule>) -> Vec<ConfigEdit> {
        let Some(Open::Rule {
            of, tab, picker, ..
        }) = &mut self.open
        else {
            return Vec::new();
        };
        match &action {
            PickerAction::Search(text) => {
                picker.search(text.clone());
                return Vec::new();
            }
            PickerAction::FoldOlder(provider) => {
                picker.fold_older(provider);
                return Vec::new();
            }
            _ => {}
        }
        let (of, tab, picker) = (of.clone(), *tab, picker.clone());
        let Some(entry) = self.entry(&of) else {
            return Vec::new();
        };
        let in_force = self.rule_of(entry);
        // What a step lands on does not depend on how long ago a list came.
        let rows = || self.rows(tab, &picker, in_force.as_ref(), Timestamp(0));
        let step = |way| {
            let sections: Vec<_> = rows().into_iter().map(|found| found.section).collect();
            beside(&sections, way)
        };
        let picked = match action {
            PickerAction::Pick(rule) => Some(rule),
            PickerAction::PickNext => step(Way::Next),
            PickerAction::PickPrevious => step(Way::Previous),
            PickerAction::TakeFirstMatch => {
                let provider = in_force.as_ref().map(|rule| &rule.provider);
                first_match(&picker, rows(), provider)
            }
            PickerAction::TakeEffort(level) => return self.take_effort(Some(level)),
            PickerAction::TakeOwnEffort => return self.take_effort(None),
            PickerAction::RaiseEffort | PickerAction::LowerEffort => {
                let way = match action {
                    PickerAction::RaiseEffort => Way::Next,
                    _ => Way::Previous,
                };
                let level = self.level_beside(entry, way);
                return level.map_or_else(Vec::new, |level| self.take_effort(Some(level)));
            }
            PickerAction::Search(_) | PickerAction::FoldOlder(_) | PickerAction::LookForNew => None,
        };
        let picked = picked.filter(|rule| self.forbids(rule).is_none());
        picked.map_or_else(Vec::new, |rule| self.pick(rule))
    }

    /// Makes `rule` the one of the open agent profile, at the effort the person wants when its model
    /// has it. An agent profile that stays on its provider, or goes back to it, keeps the name it has
    /// there. The tab follows the rule, except to one that is on both.
    fn pick(&mut self, rule: ProviderRule) -> Vec<ConfigEdit> {
        let stays = self.has_one_version(&rule);
        let Some(Open::Rule {
            of,
            picker,
            came_with,
            ..
        }) = &self.open
        else {
            return Vec::new();
        };
        let (of, wanted) = (of.clone(), picker.wanted.clone());
        let Some(before) = self.entry(&of) else {
            return Vec::new();
        };
        let names = [before.provider.as_ref(), came_with.as_ref()];
        let of_rule = |name: &&ProviderId| self.lists.listed_as(name) == rule.provider;
        let had = names.into_iter().flatten().find(of_rule).cloned();
        let (effort, note) = self.effort_at(&rule, wanted, had.is_some());
        let after = Entry {
            provider: Some(had.unwrap_or_else(|| self.lists.to_write(&rule.provider))),
            model: rule.written(),
            effort,
            ..before.clone()
        };
        if let Some(Open::Rule { tab, picker, .. }) = &mut self.open {
            picker.note = note;
            if !stays {
                *tab = rule.tab();
            }
        }
        self.write(&of, after)
    }

    /// The effort `rule` is written with when `wanted` is asked for, and what to say when its
    /// model does not have it. A rule nobody knows the version of keeps the level when the agent profile
    /// `had` that provider, except the default of one, whose levels nobody can tell.
    fn effort_at(
        &self,
        rule: &ProviderRule,
        wanted: Option<String>,
        had: bool,
    ) -> (Option<String>, Option<String>) {
        let model = self.choice(rule, None).model;
        match self.lists.fit(&model, wanted.as_deref()) {
            Some(fit) => {
                let has_it = |level: &String| fit.choice.effort.as_ref() == Some(level);
                (wanted.filter(has_it), fit.note)
            }
            None => {
                let keeps = had && rule.rule != ModelRule::ProviderDefault;
                (wanted.filter(|_| keeps), None)
            }
        }
    }

    /// Writes `effort` for the open agent profile, or leaves it to the model.
    fn take_effort(&mut self, effort: Option<String>) -> Vec<ConfigEdit> {
        let Some(Open::Rule { of, .. }) = &self.open else {
            return Vec::new();
        };
        let of = of.clone();
        let Some(entry) = self.entry(&of) else {
            return Vec::new();
        };
        let levels = || {
            let rule = self.rule_of(entry)?;
            let levels = self.lists.levels(&self.choice(&rule, None).model)?;
            Some(offered_levels(&levels, EffortsOf::Rule))
        };
        if let Some(level) = &effort {
            if !levels().is_some_and(|levels| levels.contains(level)) {
                return Vec::new();
            }
        }
        let after = Entry {
            effort: effort.clone(),
            ..entry.clone()
        };
        if let Some(Open::Rule { picker, .. }) = &mut self.open {
            picker.wanted = effort;
            picker.note = None;
        }
        self.write(&of, after)
    }

    /// The level a step from the one in force lands on. `None` at the ends.
    fn level_beside(&self, entry: &Entry, way: Way) -> Option<String> {
        let rule = self.rule_of(entry)?;
        let choice = self.choice(&rule, entry.effort.as_deref());
        let levels = self.lists.levels(&choice.model)?;
        let in_force = choice.effort.as_deref();
        let level = level_beside(&levels, EffortsOf::Rule, in_force, way)?;
        (Some(level.as_str()) != in_force).then_some(level)
    }

    fn change_fallbacks(&mut self, change: impl FnOnce(&mut Vec<Fallback>)) -> Vec<ConfigEdit> {
        let Some(Open::Fallbacks { of: name, .. }) = &self.open else {
            return Vec::new();
        };
        let name = name.clone();
        let Some(mut after) = self.named(&name).cloned() else {
            return Vec::new();
        };
        change(&mut after.fallback);
        self.write(&AgentProfileRef::Named(name), after)
    }

    /// Makes `after` the entry of `of`. Gives the edits that write it in this layer.
    fn write(&mut self, of: &AgentProfileRef, after: Entry) -> Vec<ConfigEdit> {
        let name = match of {
            AgentProfileRef::Named(name) => name,
            AgentProfileRef::New => {
                if let Some(new) = &mut self.new {
                    new.entry = after;
                }
                return Vec::new();
            }
        };
        if self.named(name) == Some(&after) {
            return Vec::new();
        }
        let edits = match self.written.get(name) {
            Some(before) => before.edits_to(&after, name),
            None => vec![ConfigEdit::Set {
                path: path(name, None),
                value: Value::Object(after.keys()),
            }],
        };
        self.written.insert(name.clone(), after);
        edits
    }

    fn remove(&mut self, name: &str) -> Vec<ConfigEdit> {
        if self.written.remove(name).is_none() {
            return Vec::new();
        }
        let on_it = |open: &mut Open| match open {
            Open::Rule { of, .. } => *of == AgentProfileRef::Named(name.to_owned()),
            Open::Fallbacks { of, .. } => of == name,
        };
        self.open.take_if(on_it);
        vec![ConfigEdit::Unset {
            path: path(name, None),
        }]
    }

    fn create(&mut self) -> Vec<ConfigEdit> {
        let Some(name) = self.complete() else {
            return Vec::new();
        };
        let Some(new) = self.new.take() else {
            return Vec::new();
        };
        if let Some(Open::Rule { of, .. }) = &mut self.open {
            if *of == AgentProfileRef::New {
                *of = AgentProfileRef::Named(name.to_string());
            }
        }
        self.write(&AgentProfileRef::Named(name.to_string()), new.entry)
    }

    /// The name of the agent profile being added, when it has a good one and a model.
    fn complete(&self) -> Option<AgentName> {
        let new = self.new.as_ref()?;
        new.entry.provider.as_ref()?;
        let name = AgentName::parse(new.name.trim()).ok()?;
        self.named(name.as_str()).is_none().then_some(name)
    }

    fn name_problem(&self, name: &str) -> Option<String> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        match AgentName::parse(name) {
            Ok(_) if self.named(name).is_some() => {
                Some(format!("There is already an agent profile called {name}."))
            }
            Ok(_) => None,
            Err(IdError::Invalid { reason, .. }) if name.chars().all(plain) => {
                Some(sentence(reason))
            }
            Err(_) => Some(NAME_RULE.to_owned()),
        }
    }

    /// Every agent profile in force, by name.
    fn names(&self) -> Vec<&String> {
        let mut names: Vec<&String> = self.written.keys().chain(self.inherited.keys()).collect();
        names.sort();
        names.dedup();
        names
    }

    fn named(&self, name: &str) -> Option<&Entry> {
        self.written.get(name).or_else(|| self.inherited.get(name))
    }

    fn entry(&self, of: &AgentProfileRef) -> Option<&Entry> {
        match of {
            AgentProfileRef::Named(name) => self.named(name),
            AgentProfileRef::New => self.new.as_ref().map(|new| &new.entry),
        }
    }

    fn named_by(&self, name: &str) -> Option<String> {
        let names = self.names().into_iter().filter(|other| {
            *other != name
                && (self.named(other)).is_some_and(|entry| has_agent_profile(&entry.fallback, name))
        });
        let names: Vec<String> = names.cloned().collect();
        let verb = match names.len() {
            0 => return None,
            1 => "falls",
            _ => "fall",
        };
        Some(format!("{} {verb} back to it.", listed(&names)))
    }

    /// What each entry in the list of `entry` stands for. The name of a provider that no agent profile has
    /// is the model that provider runs by default.
    fn list_of(&self, entry: &Entry) -> Vec<Fallback> {
        let provider = |name: &AgentName| {
            let id = ProviderId::parse(name.as_str()).ok();
            id.filter(|id| self.named(name.as_str()).is_none() && self.is_provider(id))
        };
        let stands_for = |each: &Fallback| match each {
            Fallback::AgentProfile(name) => provider(name).map(FallbackModel::default_of),
            Fallback::Model(_) => None,
        };
        let list = entry.fallback.iter();
        list.map(|each| stands_for(each).map_or_else(|| each.clone(), Fallback::Model))
            .collect()
    }

    fn fallbacks(&self, name: &str, entry: &Entry) -> Vec<FallbackRow> {
        let list = self.list_of(entry);
        let rows = list.iter().enumerate();
        rows.map(|(at, next)| {
            let before = list.get(..at).unwrap_or_default();
            let list = ListSoFar {
                name,
                entry,
                before,
            };
            match next {
                Fallback::AgentProfile(next) => self.agent_profile_row(&list, next.as_str()),
                Fallback::Model(next) => self.model_row(&list, next),
            }
        })
        .collect()
    }

    fn agent_profile_row(&self, list: &ListSoFar<'_>, next: &str) -> FallbackRow {
        let name = list.name;
        let found = self.named(next);
        let problem = match found {
            _ if next == name => Some(format!("{name} can't take over from itself.")),
            None => Some(format!("There is no agent profile called {next}.")),
            Some(_) if has_agent_profile(list.before, next) => {
                Some(format!("{next} is in the list twice."))
            }
            Some(entry) => (self.rule_of(entry))
                .and_then(|rule| self.starts_again(list, &rule, entry.effort.as_deref())),
        };
        FallbackRow {
            kind: FallbackKind::AgentProfile,
            name: next.to_owned(),
            icon: found.and_then(|entry| entry.icon),
            model: found.and_then(|entry| self.words_of(entry)),
            problem,
        }
    }

    fn model_row(&self, list: &ListSoFar<'_>, next: &FallbackModel) -> FallbackRow {
        let (rule, effort) = self.in_place_of(list.entry, next);
        let label = rule.rule.label(&self.name_of(&rule.provider));
        let problem = if !self.is_provider(&rule.provider) {
            Some(format!("There is no provider called {}.", rule.provider))
        } else if self.forbids(&rule).is_some() {
            Some(format!("Your organization doesn't allow {label}."))
        } else {
            self.starts_again(list, &rule, effort.as_deref())
        };
        FallbackRow {
            kind: FallbackKind::Model,
            name: label,
            icon: list.entry.icon,
            model: Some(self.words(&rule, effort.as_deref())),
            problem,
        }
    }

    /// Why what runs `rule` at `effort` takes over from nobody after `list`: its agent profile or one
    /// before it starts with the same, and what refused that one refuses this one too.
    fn starts_again(
        &self,
        list: &ListSoFar<'_>,
        rule: &ProviderRule,
        effort: Option<&str>,
    ) -> Option<String> {
        let label = rule.rule.label(&self.name_of(&rule.provider));
        let starts_with = self.choice(rule, effort);
        let is_it = |other: Option<ModelChoice>| other.as_ref() == Some(&starts_with);
        if is_it(self.choice_of(list.entry)) {
            return Some(format!("{} already runs {label}.", list.name));
        }
        let starts = |each: &Fallback| match each {
            Fallback::AgentProfile(agent_profile) => {
                self.choice_of(self.named(agent_profile.as_str())?)
            }
            Fallback::Model(model) => Some(self.choice_in_place_of(list.entry, model)),
        };
        let twice = list.before.iter().any(|each| is_it(starts(each)));
        twice.then(|| format!("{label} is in the list twice."))
    }

    /// What `model` runs in the place of `entry`, whose list has it: its rule, and the level it
    /// writes or else the one of `entry` when its CLI knows it.
    fn in_place_of(&self, entry: &Entry, model: &FallbackModel) -> (ProviderRule, Option<String>) {
        let rule = self.rule(&model.provider, Some(&model.model));
        let cli = self.cli_of(&rule.provider);
        let is_known = |level: &String| cli.is_none_or(|cli| knows_effort(cli, level));
        let effort = match model.effort {
            None => entry.effort.clone().filter(is_known),
            Some(_) => model.level().map(str::to_owned),
        };
        (rule, effort)
    }

    /// What a session starts with when `model` takes the place of `entry`.
    fn choice_in_place_of(&self, entry: &Entry, model: &FallbackModel) -> ModelChoice {
        let (rule, effort) = self.in_place_of(entry, model);
        self.choice(&rule, effort.as_deref())
    }

    /// What a session of `entry` starts with. `None` for one without a provider.
    fn choice_of(&self, entry: &Entry) -> Option<ModelChoice> {
        let rule = self.rule_of(entry)?;
        Some(self.choice(&rule, entry.effort.as_deref()))
    }

    /// Whether `id` is a provider. A CLI Yunta knows is one, whether or not its list came.
    fn is_provider(&self, id: &ProviderId) -> bool {
        let listed = self.lists.listed_as(id);
        KnownCli::lookup(id.as_str()).is_some()
            || (self.known_providers().iter()).any(|provider| provider.id == listed)
    }

    /// The providers of the form and of its agent profiles, each once by the name of its list.
    fn known_providers(&self) -> Vec<Provider> {
        let entries = self.written.values().chain(self.inherited.values());
        let of_agent_profiles = entries.filter_map(|entry| entry.provider.as_ref());
        let of_agent_profiles = of_agent_profiles.map(|id| (id, KnownCli::lookup(id.as_str())));
        let mut known: BTreeMap<ProviderId, Option<KnownCli>> = BTreeMap::new();
        for (id, cli) in
            (self.providers.iter().map(|(id, cli)| (id, *cli))).chain(of_agent_profiles)
        {
            known.entry(self.lists.listed_as(id)).or_insert(cli);
        }
        let provider = |(id, cli): (ProviderId, Option<KnownCli>)| Provider {
            name: provider_name(&id, cli),
            starts: match self.stops.get(&id) {
                Some(why) => Starts::NotHere(why.clone()),
                None => Starts::Yes,
            },
            out_of_quota_at: None,
            id,
            cli,
        };
        known.into_iter().map(provider).collect()
    }

    fn name_of(&self, provider: &ProviderId) -> String {
        match self.lists.of(provider) {
            Some(list) => list.provider_name.clone(),
            None => provider_name(provider, self.cli_of(provider)),
        }
    }

    fn cli_of(&self, provider: &ProviderId) -> Option<KnownCli> {
        self.offered(provider).cli
    }

    /// What `provider` offers, to read a rule against.
    fn offered(&self, provider: &ProviderId) -> ProviderModels {
        let configured = match self.providers.get(provider) {
            Some(cli) => *cli,
            None => KnownCli::lookup(provider.as_str()),
        };
        self.lists.offered(provider, configured)
    }

    fn rule_of(&self, entry: &Entry) -> Option<ProviderRule> {
        Some(self.rule(entry.provider.as_ref()?, entry.model.as_deref()))
    }

    /// The rule `model` says for `provider`, which goes by the name of its list.
    fn rule(&self, provider: &ProviderId, model: Option<&str>) -> ProviderRule {
        let provider = self.lists.listed_as(provider);
        let rule = ModelRule::read(model, &self.offered(&provider));
        ProviderRule { provider, rule }
    }

    /// The model `rule` stands for today, when its provider lists it.
    fn today(&self, rule: &ProviderRule) -> Option<Model> {
        self.offered(&rule.provider).today(&rule.rule).cloned()
    }

    fn newer_than(&self, rule: &ProviderRule) -> Option<Model> {
        self.offered(&rule.provider).newer_than(&rule.rule).cloned()
    }

    /// The rule that follows the family of `rule`, a fixed version with a newer one out.
    fn latest_of(&self, rule: &ProviderRule) -> Option<ProviderRule> {
        Some(ProviderRule {
            provider: rule.provider.clone(),
            rule: ModelRule::Latest {
                family: self.newer_than(rule)?.family,
            },
        })
    }

    /// The rule of the open agent profile.
    fn in_open_rule(&self) -> Option<ProviderRule> {
        match self.open.as_ref()? {
            Open::Rule { of, .. } => self.rule_of(self.entry(of)?),
            Open::Fallbacks { .. } => None,
        }
    }

    /// Whether `rule` names a model whose name has no version, which is the newest of its family
    /// and a fixed one at once.
    fn has_one_version(&self, rule: &ProviderRule) -> bool {
        let fixed = matches!(rule.rule, ModelRule::Fixed { .. });
        let known = self.cli_of(&rule.provider).is_some();
        let one = |model: Model| model.latest && model.version.is_none();
        fixed && known && self.today(rule).is_some_and(one)
    }

    /// Whether the organization keeps `rule` from some version it would move to.
    fn is_limited(&self, rule: &ProviderRule) -> bool {
        let family = self.today(rule).map(|model| model.family.id);
        let offered = self.offered(&rule.provider).models.into_iter();
        let mut versions = offered.filter(|model| Some(&model.family.id) == family.as_ref());
        versions.any(|model| {
            self.lists.refuses(&ModelRef {
                provider: rule.provider.clone(),
                id: Some(model.id),
            })
        })
    }

    /// Whether what the provider of `rule` lists is still on its way.
    fn is_awaited(&self, rule: &ProviderRule) -> bool {
        let list = self.lists.of(&rule.provider);
        self.lists.is_checking() && list.is_none_or(|list| list.models.is_empty())
    }

    /// The model `rule` stands for, at the level that a session of it runs at when `effort` is
    /// asked for.
    fn choice(&self, rule: &ProviderRule, effort: Option<&str>) -> ModelChoice {
        let today = self.today(rule);
        let effort = match &today {
            Some(model) => model.effort_for(effort),
            None => effort,
        };
        let id = match &rule.rule {
            ModelRule::Fixed { id, .. } => Some(id.clone()),
            _ => today.as_ref().map(|model| model.id.clone()),
        };
        ModelChoice {
            model: ModelRef {
                provider: rule.provider.clone(),
                id,
            },
            cli: self.cli_of(&rule.provider),
            effort: effort.map(str::to_owned),
            name: match today {
                Some(model) => model.name,
                None => rule.rule.label(&self.name_of(&rule.provider)),
            },
        }
    }

    fn effort(&self, entry: &Entry, picker: &OpenPicker) -> EffortView {
        let Some(rule) = self.rule_of(entry) else {
            return EffortView::Unsaid;
        };
        let of = match entry.effort {
            Some(_) => EffortsOf::Rule,
            None => EffortsOf::RuleThatWritesNone,
        };
        let choice = self.choice(&rule, entry.effort.as_deref());
        picker.effort(&self.lists, &choice, of)
    }

    /// Why the organization stops `rule` today.
    fn forbids(&self, rule: &ProviderRule) -> Option<String> {
        let offer = Offer {
            lists: &self.lists,
            providers: Vec::new(),
            others: Vec::new(),
            picked: None,
            tagged: None,
            without: Vec::new(),
            now: Timestamp(0),
        };
        let choice = self.choice(rule, None);
        offer.forbids(&choice.model, choice.cli)
    }

    /// The version `rule` stands for, as [`RuleState::Today`] says it. `None` for one version that
    /// stays, for a model whose name has no version, and while the lists are on their way.
    fn words_of_today(&self, rule: &ProviderRule) -> Option<String> {
        match (self.today(rule), &rule.rule) {
            (_, ModelRule::Fixed { .. }) => None,
            (Some(model), ModelRule::Latest { .. }) => model.version,
            (Some(model), ModelRule::ProviderDefault) => Some(model.name),
            (None, _) if self.is_awaited(rule) => None,
            (None, _) => Some(NOT_REPORTED.to_owned()),
        }
    }

    fn words_of(&self, entry: &Entry) -> Option<RuleWords> {
        Some(self.words(&self.rule_of(entry)?, entry.effort.as_deref()))
    }

    /// `rule` in words, at the level it runs at when `effort` is asked for.
    fn words(&self, rule: &ProviderRule, effort: Option<&str>) -> RuleWords {
        let provider = self.name_of(&rule.provider);
        let effort = self.choice(rule, effort).effort;
        let label = at_effort(&rule.rule.label(&provider), effort.as_deref());
        let newer = self.newer_than(rule);
        let newer = newer.map(|model| RuleState::NewerIsOut(format!("{} is out", model.name)));
        let today = || self.words_of_today(rule).map(RuleState::Today);
        RuleWords {
            cli: self.cli_of(&rule.provider),
            provider,
            label,
            state: newer.or_else(today),
        }
    }
}

/// One provider of a tab.
struct Found {
    section: Section<ProviderRule>,
    /// Its row is the text of the search, which no model matches.
    typed: bool,
}

/// What Enter in the search takes: the first model it finds, else the text as an ID, for
/// `provider` when it takes one.
fn first_match(
    picker: &OpenPicker,
    found: Vec<Found>,
    provider: Option<&ProviderId>,
) -> Option<ProviderRule> {
    let (typed, listed): (Vec<Found>, Vec<Found>) = found.into_iter().partition(|of| of.typed);
    let sections =
        |found: Vec<Found>| -> Vec<_> { found.into_iter().map(|of| of.section).collect() };
    let mut typed = sections(typed);
    typed.sort_by_key(|section| Some(&section.provider) != provider);
    let listed = picker.first_match(&sections(listed));
    listed.or_else(|| picker.first_match(&typed))
}

impl ProviderRule {
    fn tab(&self) -> Tab {
        match self.rule {
            ModelRule::ProviderDefault | ModelRule::Latest { .. } => Tab::Latest,
            ModelRule::Fixed { .. } => Tab::Fixed,
        }
    }

    /// The `model:` that says it. None for the default of the provider.
    fn written(&self) -> Option<String> {
        match &self.rule {
            ModelRule::ProviderDefault => None,
            ModelRule::Latest { family } => Some(family.id.clone()),
            ModelRule::Fixed { id, .. } => Some(id.clone()),
        }
    }
}

impl Entry {
    fn written(entry: &Value) -> Self {
        let text = |key: &str| {
            let text = entry.get(key)?.as_str()?.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        let fallback = entry.get("fallback").and_then(Value::as_array);
        let fallback = fallback.into_iter().flatten().filter_map(Value::as_str);
        Self {
            provider: text("provider").and_then(|id| id.parse().ok()),
            model: text("model"),
            effort: text("effort"),
            fallback: entries_in(fallback),
            icon: entry
                .get("icon")
                .and_then(Value::as_str)
                .and_then(|key| key.parse().ok()),
            personality: text("personality"),
        }
    }

    /// The keys it has, in the order the configuration writes them.
    fn keys(&self) -> Map<String, Value> {
        let text = |text: &String| Value::String(text.clone());
        let fallback = || {
            let entries = self.fallback.iter();
            entries
                .map(|each| Value::String(each.to_string()))
                .collect()
        };
        let keys = [
            (
                "provider",
                self.provider
                    .as_ref()
                    .map(|id| Value::String(id.to_string())),
            ),
            ("model", self.model.as_ref().map(text)),
            ("effort", self.effort.as_ref().map(text)),
            ("fallback", (!self.fallback.is_empty()).then(fallback)),
            ("icon", self.icon.map(|icon| Value::from(icon.as_str()))),
            ("personality", self.personality.as_ref().map(text)),
        ];
        let keys = keys.into_iter();
        keys.filter_map(|(key, value)| Some((key.to_owned(), value?)))
            .collect()
    }

    /// The edits of the agent profile `name` that turn this into `after`, one for each key that changes.
    fn edits_to(&self, after: &Self, name: &str) -> Vec<ConfigEdit> {
        let (before, after) = (self.keys(), after.keys());
        let edit = |key: &str| {
            let path = path(name, Some(key));
            match (before.get(key), after.get(key)) {
                (before, after) if before == after => None,
                (_, Some(value)) => Some(ConfigEdit::Set {
                    path,
                    value: value.clone(),
                }),
                (_, None) => Some(ConfigEdit::Unset { path }),
            }
        };
        AgentProfile::KEYS
            .iter()
            .copied()
            .filter_map(edit)
            .collect()
    }

    fn yaml(&self, rule: Option<&ProviderRule>) -> Vec<(&'static str, String)> {
        let Some(rule) = rule else {
            return Vec::new();
        };
        let keys = [
            ("provider", self.provider.as_ref().map(ToString::to_string)),
            ("model", rule.written()),
            ("effort", self.effort.clone()),
        ];
        let keys = keys.into_iter();
        keys.filter_map(|(key, value)| Some((key, value?)))
            .collect()
    }
}

impl From<&ConfigAgentProfileChoice> for Entry {
    fn from(agent_profile: &ConfigAgentProfileChoice) -> Self {
        Self {
            provider: agent_profile.provider.parse().ok(),
            model: agent_profile.model.clone(),
            effort: agent_profile.effort.clone(),
            fallback: entries_in(agent_profile.fallback.iter().map(String::as_str)),
            icon: agent_profile.icon,
            personality: agent_profile
                .personality
                .as_ref()
                .map(|text| text.as_str().to_owned()),
        }
    }
}

/// The list `texts` write, without what the configuration does not take.
fn entries_in<'a>(texts: impl Iterator<Item = &'a str>) -> Vec<Fallback> {
    texts.filter_map(|text| text.parse().ok()).collect()
}

fn has_agent_profile(list: &[Fallback], name: &str) -> bool {
    let is_it = |each: &Fallback| matches!(each, Fallback::AgentProfile(agent_profile) if agent_profile.as_str() == name);
    list.iter().any(is_it)
}

/// Whether `cli` goes on with a model it chooses after a flagged request, as far as anybody
/// knows.
const fn chooses_when_flagged(cli: KnownCli) -> bool {
    match cli {
        KnownCli::Claude | KnownCli::Codex => true,
        KnownCli::Antigravity => false,
    }
}

/// Where the configuration writes the agent profile `name`, or one key of it.
fn path(name: &str, key: Option<&str>) -> Vec<String> {
    let path = [Some(AGENT_PROFILES), Some(name), key];
    path.into_iter().flatten().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests;
