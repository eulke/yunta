//! What a model picker shows and does, for every screen that has one: a row of New run
//! ([`crate::new_run`]), the model a stopped run goes on with ([`crate::next_model`]) and the
//! rule of an agent profile in Settings ([`crate::agent_profile_settings`]). No I/O, no clock, no painting and
//! no key names: a screen gives the time in and paints what comes out.
//!
//! A screen never builds one of these. It sends a [`PickerAction`] to the state of its own place
//! and paints what that state gives back, the same pieces in the three:
//!
//! - [`Section`]s, one for each provider in the order the daemon lists them, whose [`Row`]s are
//!   what a person picks. What a row stands for is its `picks`: a [`ModelRef`] for who starts a
//!   run, a rule for who configures. A screen hands it back untouched in [`PickerAction::Pick`].
//! - A dock, always in the same place under the list: what the picked model is for and its
//!   [`EffortView`].
//! - A [`Footer`].
//!
//! The lists come from `provider.models`, which [`ModelLists`] says when to ask and with what:
//! first for what the daemon already has, so the picker opens at once, then for the lists that
//! are old, and for all of them only when a person looks for new models. The person's effort is
//! remembered while they move between models that have it and models that do not, so passing over
//! one that lacks it loses nothing.
//!
//! The web holds the same rules in its own code. `yunta_testkit::new_run` and
//! `yunta_testkit::model_picker` are the scripts every screen runs: a rule all of them share is a
//! case there.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use yunta_domain::breakdown::counted;
use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::id::{AgentName, ProviderId, Timestamp};
use yunta_domain::model::{
    adapts, at_effort, effort_name, name_of, ExactModel, Model, ProviderModels, ADAPTIVE,
};
use yunta_protocol::methods::Refresh;
use yunta_protocol::views::{Distinct, LaunchIssueView, ProviderModelsView, ProviderStatusView};

use crate::words::{sentence, time_ago, HOUR_MS};

/// What the search of a picker reads while it is empty.
pub const SEARCH_MODELS: &str = "Search models";
/// The action of a [`Footer`], taken with [`PickerAction::LookForNew`].
pub const LOOK_FOR_NEW_MODELS: &str = "Look for new models";
/// What stands where a model would while nobody chose one.
pub const CHOOSE_A_MODEL: &str = "Choose a model";
/// Why a model an organization refuses cannot be picked.
pub(crate) const NOT_ALLOWED: &str = "Not allowed by your organization";
/// The heading over the levels of [`EffortView`].
pub const EFFORT: &str = "Effort";

/// The code of an agent profile stopped by one it falls back to.
pub(crate) const FALLBACK_CANNOT_LAUNCH: &str = "fallback_cannot_launch";
const CHECKING: &str = "Checking…";
/// What a provider reads that starts in some of the steps a model is picked for.
pub(crate) const NOT_IN_EVERY_STEP: &str = "Not in every step";

/// Which model a row is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModelRef {
    pub provider: ProviderId,
    /// Absent for what the provider runs when no version is known: `Antigravity default`.
    pub id: Option<String>,
}

/// A model at an effort, as a picker holds it. Not an [`ExactModel`]: the version can be unknown,
/// and then its name is the words of the rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub model: ModelRef,
    /// The CLI that runs it, for its mark. Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// `Opus 5.6`, or `Antigravity default`.
    pub name: String,
    pub effort: Option<String>,
}

impl From<&ExactModel> for ModelChoice {
    fn from(exact: &ExactModel) -> Self {
        Self {
            model: ModelRef {
                provider: exact.provider.clone(),
                id: Some(exact.id.clone()),
            },
            cli: exact.cli,
            name: exact.name.clone(),
            effort: exact.effort.clone(),
        }
    }
}

impl fmt::Display for ModelChoice {
    /// `Opus 5.6 · High`, or the name alone without an effort.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&at_effort(&self.name, self.effort.as_deref()))
    }
}

impl ModelChoice {
    /// What a reader who does not see the mark is told: `Opus 5.6, High effort, Claude Code`.
    #[must_use]
    pub fn spoken(&self, provider: &str) -> String {
        match &self.effort {
            Some(effort) => format!("{}, {} effort, {provider}", self.name, effort_name(effort)),
            None => format!("{}, {provider}", self.name),
        }
    }
}

/// What a person does in a picker. `P` is what its rows stand for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickerAction<P = ModelRef> {
    /// Makes the search `text`. An empty one shows every section again.
    Search(String),
    /// Opens the older versions of a provider, or closes them.
    FoldOlder(ProviderId),
    Pick(P),
    /// Enter in the search: picks the first row that can be. Nothing while the search is empty.
    TakeFirstMatch,
    /// Down in the list: the next row that can be picked, across providers, stopping at the last.
    /// The first one when none on screen is picked.
    PickNext,
    PickPrevious,
    TakeEffort(String),
    /// The next level of the picked model, stopping at its last.
    RaiseEffort,
    LowerEffort,
    /// Takes [`EffortNote::TakeOwn`].
    TakeOwnEffort,
    /// Asks every CLI for its models: [`LOOK_FOR_NEW_MODELS`].
    LookForNew,
}

/// One provider of a picker, with `rows` that stand for `P`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section<P = ModelRef> {
    pub provider: ProviderId,
    /// `Claude Code`: said once here, not in every row.
    pub name: String,
    pub cli: Option<KnownCli>,
    /// What a person should know of the provider before they pick: `Not installed`, `Ran out of
    /// quota 20 min ago`, `List from 2 hours ago`.
    pub status: Option<String>,
    /// Empty when no session starts on the provider: the section is its heading alone.
    pub rows: Vec<Row<P>>,
    /// Under the rows.
    pub older: Option<Older<P>>,
    /// `12 not allowed by your organization`, the last line and no row: said once for all of
    /// them. A search finds each one, with that reason under it.
    pub refused: Option<String>,
}

impl<P> Section<P> {
    /// Every row on screen, in order: the ones of an open fold too.
    pub fn shown(&self) -> impl Iterator<Item = &Row<P>> {
        let older = self.older.iter().flat_map(|older| &older.rows);
        self.rows.iter().chain(older)
    }

    pub(crate) fn map<Q>(self, each: impl Fn(Row<P>) -> Row<Q>) -> Section<Q> {
        Section {
            provider: self.provider,
            name: self.name,
            cli: self.cli,
            status: self.status,
            rows: self.rows.into_iter().map(&each).collect(),
            older: self.older.map(|older| Older {
                label: older.label,
                open: older.open,
                rows: older.rows.into_iter().map(&each).collect(),
            }),
            refused: self.refused,
        }
    }

    /// Says that the organization keeps `count` rows out: beside the rest, or in place of what the
    /// provider says when nothing is left to pick.
    pub(crate) fn leaves_out(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        if self.rows.is_empty() && self.older.is_none() {
            self.status = Some(NOT_ALLOWED.to_owned());
        } else {
            self.refused = Some(words_of_refused(count));
        }
    }
}

fn words_of_refused(count: usize) -> String {
    format!("{count} not allowed by your organization")
}

/// The versions a newer one of their family replaced, folded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Older<P = ModelRef> {
    /// `9 older versions`, which [`PickerAction::FoldOlder`] opens and closes.
    pub label: String,
    /// It opens by itself around the picked one.
    pub open: bool,
    /// Empty while it is closed.
    pub rows: Vec<Row<P>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row<P = ModelRef> {
    pub picks: P,
    /// `Opus 5.6`: the section says the provider.
    pub label: String,
    /// `Workflow default`, `Was in use`, or the version a rule stands for: `5.6`.
    pub tag: Option<String>,
    pub picked: bool,
    /// Why it cannot be picked, to read under it.
    pub forbidden: Option<String>,
}

/// What a picker says of the picked model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dock {
    pub about: About,
    pub effort: EffortView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum About {
    /// What the model is for, or what to do while none is picked.
    Words(String),
    /// Its ID, to read as code: its provider says nothing else of it.
    Id(String),
}

/// The effort levels of the picked model, under [`EFFORT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortView {
    /// No model is picked, or nobody says which levels it has.
    Unsaid,
    /// `Haiku 4.5 has no effort levels.`
    None(String),
    Levels {
        /// Weakest first.
        levels: Vec<EffortLevel>,
        note: Option<EffortNote>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffortLevel {
    /// What [`PickerAction::TakeEffort`] takes: `xhigh`.
    pub level: String,
    /// `Extra high`.
    pub label: String,
    pub picked: bool,
}

/// The one thing said beside [`EFFORT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortNote {
    Says(String),
    /// `Model default is High`, an action: [`PickerAction::TakeOwnEffort`].
    TakeOwn(String),
}

/// The last line of a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footer {
    /// `Applies to this run only.`
    pub scope: &'static str,
    /// `Checked 2 min ago`, beside [`LOOK_FOR_NEW_MODELS`].
    pub checked: String,
    /// The lists are on their way.
    pub checking: bool,
}

/// A whole picker over exact models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsView {
    pub search: String,
    pub sections: Vec<Section>,
    /// `No model matches “x”.`, in place of the sections.
    pub no_match: Option<String>,
    pub dock: Dock,
    pub footer: Footer,
}

/// The lists of models a screen picks from, and which question about them is on its way.
///
/// Every method that gives a [`Refresh`] gives the `provider.models` to send now. Its answer
/// goes to [`Self::listed`] and its error to [`Self::unanswered`], with the question it answers.
#[derive(Debug, Clone, Default)]
pub struct ModelLists {
    /// `None` until the daemon says which providers there are.
    lists: Option<Vec<ProviderModelsView>>,
    asked: Option<Refresh>,
}

impl ModelLists {
    /// A person comes to a place that shows models.
    #[must_use]
    pub fn opened(&mut self) -> Option<Refresh> {
        let ask = match self.lists {
            None => Refresh::Never,
            Some(_) => Refresh::WhenOld,
        };
        self.asked.is_none().then(|| *self.asked.insert(ask))
    }

    /// A person looks for new models. Nothing to send while that is already on its way.
    #[must_use]
    pub fn look_for_new(&mut self) -> Option<Refresh> {
        let looking = self.asked == Some(Refresh::Now);
        (!looking).then(|| *self.asked.insert(Refresh::Now))
    }

    /// The daemon answered `asked`. The first answer is what the daemon had, so the lists that
    /// are old are asked for next. One that lands after a later question was answered is older
    /// than what is here, and changes nothing.
    #[must_use]
    pub fn listed(&mut self, asked: Refresh, lists: Vec<ProviderModelsView>) -> Option<Refresh> {
        let waited = self.asked?;
        self.lists = Some(lists);
        if waited != asked {
            return None;
        }
        self.asked = (asked == Refresh::Never).then_some(Refresh::WhenOld);
        self.asked
    }

    /// `asked` got no answer. What the lists said stays, and coming back asks again.
    pub fn unanswered(&mut self, asked: Refresh) {
        self.asked.take_if(|waited| *waited == asked);
    }

    /// The connection dropped with a question on its way, which never gets its answer.
    pub const fn connection_dropped(&mut self) {
        self.asked = None;
    }

    #[must_use]
    pub const fn is_checking(&self) -> bool {
        self.asked.is_some()
    }

    /// Whether the first answer is on its way: nothing here comes from the daemon yet.
    pub(crate) const fn waits_for_the_first(&self) -> bool {
        self.lists.is_none() && self.asked.is_some()
    }

    /// The providers, in the order the daemon gives them.
    #[must_use]
    pub fn providers(&self) -> &[ProviderModelsView] {
        self.lists.as_deref().unwrap_or_default()
    }

    /// The list of the provider that an agent profile which writes `provider` runs on.
    pub(crate) fn of(&self, provider: &ProviderId) -> Option<&ProviderModelsView> {
        let mut lists = self.providers().iter();
        lists.find(|list| list.answers_to(provider.as_str()))
    }

    /// `provider` by the name of its list, or as it is while no list answers to it.
    pub(crate) fn listed_as(&self, provider: &ProviderId) -> ProviderId {
        let list = self.of(provider);
        list.map_or(provider, |list| &list.provider).clone()
    }

    /// The name that takes an agent profile to the listed `provider`: that of the CLI whose place it
    /// takes, which means the same on a machine without that profile.
    pub(crate) fn to_write(&self, provider: &ProviderId) -> ProviderId {
        let aliases = self.of(provider).into_iter().flat_map(|list| &list.aliases);
        let mut of_a_cli = aliases.filter(|name| KnownCli::from_id(name.as_str()).is_some());
        of_a_cli.next().unwrap_or(provider).clone()
    }

    /// What `provider` offers, to read a rule against. `configured` is the CLI its configuration
    /// says it runs, which stands while no list says it.
    pub(crate) fn offered(
        &self,
        provider: &ProviderId,
        configured: Option<KnownCli>,
    ) -> ProviderModels {
        let list = self.of(provider);
        ProviderModels {
            cli: list.map_or(configured, |list| list.cli),
            default_model: list.and_then(|list| list.default_model.clone()),
            models: list.map_or_else(Vec::new, |list| list.models.clone()),
        }
    }

    /// The model `model` is, when its provider lists it.
    pub(crate) fn model(&self, model: &ModelRef) -> Option<&Model> {
        let id = model.id.as_deref()?;
        let listed = self.of(&model.provider)?;
        listed.models.iter().find(|each| each.id == id)
    }

    /// Whether the organization refuses `model`.
    pub(crate) fn refuses(&self, model: &ModelRef) -> bool {
        let list = self.of(&model.provider);
        let refused = |id: &String| list.is_some_and(|list| list.refused.contains(id));
        model.id.as_ref().is_some_and(refused)
    }

    /// The model and effort `model` is picked at when `wanted` is asked for, and what to say when
    /// the model does not have that level. It keeps one that nobody says it lacks.
    pub(crate) fn fit(&self, model: &ModelRef, wanted: Option<&str>) -> Option<Fit> {
        let list = self.of(&model.provider)?;
        let id = model.id.as_deref()?;
        let listed = self.model(model);
        let levels = self.levels(model);
        let takes = |level: &&str| levels.as_ref().is_none_or(|levels| levels.take(level));
        let own = listed.and_then(|model| model.default_effort.as_deref());
        let effort = wanted.filter(takes).or(own);
        let lacks = listed.zip(wanted).filter(|(model, level)| {
            let some = model.efforts.as_ref().is_some_and(|all| !all.is_empty());
            some && effort != Some(level)
        });
        let note = lacks.map(|(model, level)| {
            let uses = effort.map_or_else(|| "its own level".to_owned(), effort_name);
            format!(
                "{} has no {}, so it uses {uses}",
                model.name,
                effort_name(level)
            )
        });
        let choice = ModelChoice {
            model: model.clone(),
            cli: list.cli,
            name: listed.map_or_else(|| name_of(list.cli, id), |model| model.name.clone()),
            effort: effort.map(str::to_owned),
        };
        Some(Fit { choice, note })
    }

    /// The levels of `model`: its own, or every one its CLI knows when nobody says them. `None`
    /// for an agent Yunta knows nothing about.
    pub(crate) fn levels(&self, model: &ModelRef) -> Option<Levels> {
        let list = self.of(&model.provider)?;
        model.id.as_ref()?;
        let listed = self.model(model);
        let said = listed.and_then(|model| model.efforts.clone());
        let known = || Some(list.cli?.profile().efforts.iter().map(ToString::to_string));
        let all = said.or_else(|| Some(known()?.collect()))?;
        Some(Levels {
            own: listed.and_then(|model| model.default_effort.clone()),
            adapts: adapts(&all),
            all,
        })
    }

    /// The models of `provider` in the order they are tried when no person chooses one: its
    /// default, then the ones it lists.
    pub(crate) fn models_to_try<'a>(
        &'a self,
        provider: &'a ProviderId,
    ) -> impl Iterator<Item = ModelRef> + 'a {
        let list = self.of(provider);
        let default = list.and_then(|list| list.default_model.clone());
        let listed = list.into_iter().flat_map(|list| &list.models);
        let listed = listed.map(|model| model.id.clone());
        default.into_iter().chain(listed).map(|id| ModelRef {
            provider: provider.clone(),
            id: Some(id),
        })
    }

    pub(crate) fn footer(&self, scope: &'static str, now: Timestamp) -> Footer {
        let newest = self.providers().iter().filter_map(|of| of.checked_at).max();
        Footer {
            scope,
            checked: match newest {
                _ if self.is_checking() => CHECKING.to_owned(),
                Some(at) => format!("Checked {}", time_ago(at, now)),
                None => "Not checked yet".to_owned(),
            },
            checking: self.is_checking(),
        }
    }
}

/// A model as [`ModelLists::fit`] picks it.
pub(crate) struct Fit {
    pub(crate) choice: ModelChoice,
    pub(crate) note: Option<String>,
}

pub(crate) struct Levels {
    pub(crate) all: Vec<String>,
    /// The one it uses when none is asked for, when its CLI says it.
    pub(crate) own: Option<String>,
    /// Whether [`ADAPTIVE`] has every level it chooses among.
    adapts: bool,
}

impl Levels {
    fn take(&self, level: &str) -> bool {
        self.all.iter().any(|each| each == level) || (self.adapts && level == ADAPTIVE)
    }
}

/// Whether sessions start on a provider, for what a picker is opened over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Starts {
    Yes,
    /// They start in some of the steps picked for. The others keep what they have.
    InSomeSteps,
    /// Why they do not on this machine, for a pick that can be for another one: its models stay.
    NotHere(String),
    /// Why they do not, in a few words.
    No(String),
}

/// One provider as a screen knows it before any list arrives, and what stops it.
#[derive(Debug, Clone)]
pub(crate) struct Provider {
    pub(crate) id: ProviderId,
    pub(crate) name: String,
    pub(crate) cli: Option<KnownCli>,
    pub(crate) starts: Starts,
    pub(crate) out_of_quota_at: Option<Timestamp>,
}

/// Another reviewer of a step, whose model limits what this one can take.
#[derive(Debug, Clone)]
pub(crate) struct OtherReviewer {
    pub(crate) role: Option<AgentName>,
    pub(crate) model: ModelChoice,
    pub(crate) must_differ_in: Distinct,
}

/// What a picker is opened over.
pub(crate) struct Offer<'a> {
    pub(crate) lists: &'a ModelLists,
    pub(crate) providers: Vec<Provider>,
    pub(crate) others: Vec<OtherReviewer>,
    /// The choice in force.
    pub(crate) picked: Option<ModelChoice>,
    /// A model that keeps its row, with its tag, whether a list has it or not.
    pub(crate) tagged: Option<(ModelChoice, &'static str)>,
    /// Models that have no row, because what the picker adds to has them.
    pub(crate) without: Vec<ModelRef>,
    pub(crate) now: Timestamp,
}

/// What a launch issue says in two or three words, or its own message.
pub(crate) fn words_of_stop(issue: &LaunchIssueView) -> String {
    name_of_stop(issue).map_or_else(|| sentence(&issue.message), str::to_owned)
}

/// The name of a launch issue that has one.
fn name_of_stop(issue: &LaunchIssueView) -> Option<&'static str> {
    Some(match issue.code.as_str() {
        "provider_binary_not_found" => "Not installed",
        "provider_login_missing" => "Not signed in",
        "policy_provider_denied" => NOT_ALLOWED,
        FALLBACK_CANNOT_LAUNCH => "Fallback not available",
        _ => return None,
    })
}

/// Whether a provider can be used, beside its name in a list of them. An issue with no name of its
/// own is `Not ready`, because whoever lists the provider tells its issues in full.
#[must_use]
pub fn words_of_provider(provider: &ProviderStatusView) -> &'static str {
    provider.issues.first().map_or("Available", |issue| {
        name_of_stop(issue).unwrap_or("Not ready")
    })
}

/// Why no session starts on each provider `provider.status` says has something to fix.
pub(crate) fn words_of_stops(providers: &[ProviderStatusView]) -> BTreeMap<ProviderId, String> {
    let stops = providers.iter().filter_map(|provider| {
        let issue = provider.issues.first()?;
        Some((provider.id.parse().ok()?, words_of_stop(issue)))
    });
    stops.collect()
}

impl Offer<'_> {
    /// The providers of the lists, in their order, then the ones the screen knows that no list
    /// names yet.
    pub(crate) fn providers(&self) -> Vec<Provider> {
        let known = |id: &ProviderId| self.providers.iter().find(|known| known.id == *id);
        let of_lists = self.lists.providers().iter().map(|list| {
            let known = known(&list.provider);
            Provider {
                id: list.provider.clone(),
                name: list.provider_name.clone(),
                cli: list.cli,
                starts: known.map_or(Starts::Yes, |known| known.starts.clone()),
                out_of_quota_at: list
                    .out_of_quota_at
                    .max(known.and_then(|known| known.out_of_quota_at)),
            }
        });
        let unlisted = |known: &&Provider| self.lists.of(&known.id).is_none();
        let rest = self.providers.iter().filter(unlisted).cloned();
        of_lists.chain(rest).collect()
    }

    /// The name of the provider of `model`.
    pub(crate) fn provider_name(&self, model: &ModelChoice) -> String {
        let id = &model.model.provider;
        let listed = self.lists.of(id).map(|list| list.provider_name.clone());
        let known = || self.providers.iter().find(|known| known.id == *id);
        listed
            .or_else(|| known().map(|known| known.name.clone()))
            .unwrap_or_else(|| provider_name(id, model.cli))
    }

    fn cli_of(&self, provider: &ProviderId) -> Option<KnownCli> {
        let known = || self.providers.iter().find(|known| known.id == *provider);
        match self.lists.of(provider) {
            Some(list) => list.cli,
            None => known()?.cli,
        }
    }

    fn status(&self, provider: &Provider) -> Option<String> {
        let list = self.lists.of(&provider.id);
        let has_none = list.is_none_or(|list| list.models.is_empty());
        let old = |at: &Timestamp| self.now.as_millis() - at.as_millis() >= HOUR_MS;
        let ago = |at| time_ago(at, self.now);
        match &provider.starts {
            Starts::No(why) | Starts::NotHere(why) => return Some(why.clone()),
            Starts::InSomeSteps => return Some(NOT_IN_EVERY_STEP.to_owned()),
            Starts::Yes => {}
        }
        if let Some(at) = provider.out_of_quota_at {
            return Some(format!("Ran out of quota {}", ago(at)));
        }
        if has_none && self.lists.is_checking() {
            return Some(CHECKING.to_owned());
        }
        let checked = list.and_then(|list| list.checked_at).filter(old);
        checked.map(|at| format!("List from {}", ago(at)))
    }

    /// `provider` with `rows` and nothing more to say.
    pub(crate) fn section<P>(&self, provider: &Provider, rows: Vec<Row<P>>) -> Section<P> {
        Section {
            provider: provider.id.clone(),
            name: provider.name.clone(),
            cli: provider.cli,
            status: self.status(provider),
            rows,
            older: None,
            refused: None,
        }
    }

    /// Whether `model` has a row here, one that can be picked or one that says why it cannot.
    pub(crate) fn has(&self, model: &ModelRef) -> bool {
        !self.without.contains(model)
    }

    /// Why `model` cannot be picked here.
    pub(crate) fn forbids(&self, model: &ModelRef, cli: Option<KnownCli>) -> Option<String> {
        let id = model.id.as_ref()?;
        if self.lists.refuses(model) {
            return Some(NOT_ALLOWED.to_owned());
        }
        self.others.iter().find_map(|other| {
            let theirs = &other.model;
            let role = other.role.as_ref();
            let who = role.map_or("Another reviewer", |role| role.as_str());
            match other.must_differ_in {
                Distinct::Model => (theirs.model.id.as_ref() == Some(id))
                    .then(|| format!("{who} uses it, and this step asks for different models")),
                Distinct::Provider => {
                    let same = theirs.model.provider == model.provider
                        || (cli.is_some() && theirs.cli == cli);
                    same.then(|| {
                        let provider = self.provider_name(theirs);
                        format!(
                            "{who} runs on {provider}, and this step asks for different providers"
                        )
                    })
                }
            }
        })
    }
}

/// What a person does with a picker while it is open. Opening it again starts clean.
#[derive(Debug, Clone, Default)]
pub(crate) struct OpenPicker {
    search: String,
    /// The providers whose older versions the person opened.
    unfolded: BTreeSet<ProviderId>,
    /// The effort they want, whatever model they pass over.
    pub(crate) wanted: Option<String>,
    /// What to say of the last pick, until the next one.
    pub(crate) note: Option<String>,
}

impl OpenPicker {
    /// Opened over a choice at `effort`.
    pub(crate) fn at(effort: Option<String>) -> Self {
        Self {
            wanted: effort,
            ..Self::default()
        }
    }

    pub(crate) fn search(&mut self, text: String) {
        self.search = text;
    }

    pub(crate) fn searched(&self) -> &str {
        &self.search
    }

    /// The search as it is matched, or `None` while it is empty.
    pub(crate) fn needle(&self) -> Option<String> {
        let needle = self.search.trim().to_lowercase();
        (!needle.is_empty()).then_some(needle)
    }

    pub(crate) fn fold_older(&mut self, provider: &ProviderId) {
        if !self.unfolded.remove(provider) {
            self.unfolded.insert(provider.clone());
        }
    }

    /// The providers on screen and their models: the newest of each family first, then the fold
    /// of the others. A search shows every match flat, the ones the organization refuses too.
    pub(crate) fn sections(&self, offer: &Offer<'_>) -> Vec<Section> {
        let providers = offer.providers().into_iter();
        providers
            .filter_map(|provider| self.section(offer, &provider))
            .collect()
    }

    pub(crate) fn section(&self, offer: &Offer<'_>, provider: &Provider) -> Option<Section> {
        let needle = self.needle();
        let mut section = offer.section(provider, Vec::new());
        if matches!(provider.starts, Starts::No(_)) {
            return needle.is_none().then_some(section);
        }
        let matches = |row: &Row| {
            let id = row.picks.id.as_deref().unwrap_or_default();
            let text = format!("{} {} {id}", provider.name, row.label).to_lowercase();
            needle.as_ref().is_none_or(|needle| text.contains(needle))
        };
        let row = |model: &Model| {
            let picks = ModelRef {
                provider: provider.id.clone(),
                id: Some(model.id.clone()),
            };
            self.row(offer, picks, provider.cli, &model.name)
        };
        let models = offer.lists.of(&provider.id).into_iter();
        let models = models.flat_map(|list| &list.models);
        let (latest, older): (Vec<&Model>, Vec<&Model>) = models.partition(|model| model.latest);
        section.rows = self.unlisted(offer, provider);
        section.rows.extend(latest.into_iter().map(row));
        let mut older: Vec<Row> = older.into_iter().map(row).collect();
        let every = section.rows.len() + older.len();
        section.rows.retain(|row| offer.has(&row.picks));
        older.retain(|row| offer.has(&row.picks));
        if needle.is_some() {
            section.rows.extend(older);
            section.rows.retain(matches);
            return (!section.rows.is_empty()).then_some(section);
        }
        let listed = section.rows.len() + older.len();
        let stays = |row: &Row| {
            let is_in_force = row.picked || row.tag.is_some();
            is_in_force || !offer.lists.refuses(&row.picks)
        };
        section.rows.retain(stays);
        older.retain(stays);
        let refused = listed - section.rows.len() - older.len();
        if listed < every && section.rows.is_empty() && older.is_empty() {
            // The rest of its models are taken, so the provider itself is not what is refused.
            section.refused = (refused > 0).then(|| words_of_refused(refused));
            return section.refused.is_some().then_some(section);
        }
        section.older = (!older.is_empty()).then(|| {
            let open = self.unfolded.contains(&provider.id) || older.iter().any(|row| row.picked);
            Older {
                label: counted(older.len(), "older version", "older versions"),
                open,
                rows: if open { older } else { Vec::new() },
            }
        });
        section.leaves_out(refused);
        Some(section)
    }

    fn row(&self, offer: &Offer<'_>, picks: ModelRef, cli: Option<KnownCli>, name: &str) -> Row {
        let tag = offer.tagged.as_ref();
        let is_picked = |choice: &ModelChoice| choice.model == picks;
        Row {
            label: name.to_owned(),
            tag: tag
                .filter(|(tagged, _)| tagged.model == picks)
                .map(|(_, tag)| (*tag).to_owned()),
            picked: offer.picked.as_ref().is_some_and(is_picked),
            forbidden: offer.forbids(&picks, cli),
            picks,
        }
    }

    /// The rows of `provider` its list does not have: the tagged model and the picked one, so a
    /// person sees what is in force and can come back to it. A provider that lists nothing shows
    /// what it runs by default, which a run can name only when the provider says its ID.
    fn unlisted(&self, offer: &Offer<'_>, provider: &Provider) -> Vec<Row> {
        let tagged = offer.tagged.iter().map(|(choice, _)| choice);
        let mut rows: Vec<Row> = Vec::new();
        for choice in tagged.chain(&offer.picked) {
            let here = choice.model.provider == provider.id;
            let shown = rows.iter().any(|row| row.picks == choice.model);
            if here && !shown && offer.lists.model(&choice.model).is_none() {
                rows.push(self.row(offer, choice.model.clone(), provider.cli, &choice.name));
            }
        }
        let list = offer.lists.of(&provider.id);
        let Some(list) = list.filter(|list| list.models.is_empty() && rows.is_empty()) else {
            return rows;
        };
        let default = ModelRef {
            provider: provider.id.clone(),
            id: list.default_model.clone(),
        };
        match &list.default_model {
            Some(id) => {
                let name = name_of(provider.cli, id);
                rows.push(self.row(offer, default, provider.cli, &name));
            }
            None if offer.lists.is_checking() => {}
            None => {
                let name = format!("{} default", provider.name);
                let unknown = || format!("{} doesn't say which version it is", provider.name);
                rows.push(Row {
                    forbidden: Some(list.note.clone().unwrap_or_else(unknown)),
                    ..self.row(offer, default, provider.cli, &name)
                });
            }
        }
        rows
    }

    /// What it says when the search leaves no row.
    pub(crate) fn no_match<P>(&self, sections: &[Section<P>]) -> Option<String> {
        let none = self.needle().is_some() && sections.is_empty();
        none.then(|| format!("No model matches “{}”.", self.search.trim()))
    }

    pub(crate) fn dock(&self, offer: &Offer<'_>, nothing_picked: &str) -> Dock {
        let Some(choice) = &offer.picked else {
            return Dock {
                about: About::Words(nothing_picked.to_owned()),
                effort: EffortView::Unsaid,
            };
        };
        let about = offer.lists.model(&choice.model);
        let about = about.and_then(|model| model.about.clone());
        Dock {
            about: match (about, &choice.model.id) {
                (Some(about), _) => About::Words(about),
                (None, Some(id)) => About::Id(id.clone()),
                (None, None) => {
                    let provider = offer.provider_name(choice);
                    About::Words(if choice.name == format!("{provider} default") {
                        format!("{provider} decides the model and doesn't say which.")
                    } else {
                        format!("{provider} has not said which version that is.")
                    })
                }
            },
            effort: self.effort(offer.lists, choice, EffortsOf::Run),
        }
    }

    /// The levels of `choice` with the one in force and one note.
    pub(crate) fn effort(
        &self,
        lists: &ModelLists,
        choice: &ModelChoice,
        of: EffortsOf,
    ) -> EffortView {
        let Some(levels) = lists.levels(&choice.model) else {
            return EffortView::Unsaid;
        };
        let says = |words: &str| Some(EffortNote::Says(words.to_owned()));
        if levels.all.is_empty() {
            return EffortView::None(format!("{} has no effort levels.", choice.name));
        }
        let in_force = choice.effort.as_deref();
        let note = match (&self.note, in_force, levels.own.as_deref()) {
            (Some(note), ..) => says(note),
            (None, Some("ultra"), _) => {
                says("Ultra: maximum reasoning, and it hands out tasks by itself.")
            }
            (None, Some("persistent"), _) => says("Persistent: keeps working on long tasks."),
            (None, Some(ADAPTIVE), _) => {
                says("Adaptive: low, medium or high, depending on each task.")
            }
            (None, ..) if of == EffortsOf::RuleThatWritesNone => says("Model default"),
            (None, None, _) => None,
            (None, Some(_), None) => {
                (of == EffortsOf::Rule).then(|| EffortNote::TakeOwn("Model default".to_owned()))
            }
            (None, Some(level), Some(own)) if level != own => Some(EffortNote::TakeOwn(format!(
                "Model default is {}",
                effort_name(own)
            ))),
            (None, ..) => says("Model default"),
        };
        EffortView::Levels {
            levels: offered_levels(&levels, of)
                .into_iter()
                .map(|level| EffortLevel {
                    label: effort_name(&level),
                    picked: in_force == Some(level.as_str()),
                    level,
                })
                .collect(),
            note,
        }
    }

    /// What `action` takes over `offer`, for a picker of exact models. `None` when it lands on
    /// nothing, and for the actions that take nothing: the search, the folds and the lists.
    pub(crate) fn taken(&self, action: PickerAction, offer: &Offer<'_>) -> Option<Taken> {
        let picked = offer.picked.as_ref();
        let step = |way| beside(&self.sections(offer), way).map(Taken::Model);
        let level = |way| {
            let choice = picked?;
            let levels = offer.lists.levels(&choice.model)?;
            let in_force = choice.effort.as_deref();
            level_beside(&levels, EffortsOf::Run, in_force, way).map(Taken::Effort)
        };
        match action {
            PickerAction::Pick(model) => {
                let forbidden = offer.forbids(&model, offer.cli_of(&model.provider));
                forbidden.is_none().then_some(Taken::Model(model))
            }
            PickerAction::TakeFirstMatch => {
                self.first_match(&self.sections(offer)).map(Taken::Model)
            }
            PickerAction::PickNext => step(Way::Next),
            PickerAction::PickPrevious => step(Way::Previous),
            PickerAction::TakeEffort(level) => Some(Taken::Effort(level)),
            PickerAction::RaiseEffort => level(Way::Next),
            PickerAction::LowerEffort => level(Way::Previous),
            PickerAction::TakeOwnEffort => {
                let own = offer.lists.levels(&picked?.model)?.own;
                own.map(Taken::Effort)
            }
            PickerAction::Search(_) | PickerAction::FoldOlder(_) | PickerAction::LookForNew => None,
        }
    }

    /// The first row a search leaves that can be picked.
    pub(crate) fn first_match<P: Clone>(&self, sections: &[Section<P>]) -> Option<P> {
        self.needle()?;
        let mut rows = sections.iter().flat_map(Section::shown);
        let first = rows.find(|row| row.forbidden.is_none())?;
        Some(first.picks.clone())
    }
}

/// What a person takes in a picker of exact models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Taken {
    Model(ModelRef),
    Effort(String),
}

/// Whose effort levels [`OpenPicker::effort`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffortsOf {
    /// A run fixes one level.
    Run,
    /// A rule can also choose by the task, with [`ADAPTIVE`].
    Rule,
    /// One that leaves the level to the model.
    RuleThatWritesNone,
}

pub(crate) fn offered_levels(levels: &Levels, of: EffortsOf) -> Vec<String> {
    let adaptive = of != EffortsOf::Run && levels.adapts;
    let adaptive = adaptive.then(|| ADAPTIVE.to_owned());
    adaptive.into_iter().chain(levels.all.clone()).collect()
}

/// Which way a step goes: to the next row or level, or to the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    Next,
    Previous,
}

/// The row a step from the picked one lands on, over the rows that cannot be picked.
pub(crate) fn beside<P: Clone>(sections: &[Section<P>], way: Way) -> Option<P> {
    let rows: Vec<&Row<P>> = sections.iter().flat_map(Section::shown).collect();
    let can = |row: &&&Row<P>| row.forbidden.is_none();
    let found = match (rows.iter().position(|row| row.picked), way) {
        (None, _) => rows.iter().find(can),
        (Some(at), Way::Next) => rows.iter().skip(at + 1).find(can),
        (Some(at), Way::Previous) => rows.iter().take(at).rev().find(can),
    }?;
    Some(found.picks.clone())
}

/// The level a step from `in_force` lands on, stopping at the ends.
pub(crate) fn level_beside(
    levels: &Levels,
    of: EffortsOf,
    in_force: Option<&str>,
    way: Way,
) -> Option<String> {
    let offered = offered_levels(levels, of);
    let at = offered
        .iter()
        .position(|level| Some(level.as_str()) == in_force);
    let to = match (at, way) {
        (None, _) => 0,
        (Some(at), Way::Next) => (at + 1).min(offered.len().checked_sub(1)?),
        (Some(at), Way::Previous) => at.saturating_sub(1),
    };
    offered.get(to).cloned()
}

#[cfg(test)]
mod tests;
