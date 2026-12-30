//! Runs every case of [`ModelPickerScript`] on the bare models of the pickers, through what a
//! screen reads and calls and nothing else, so a rule that fails here is the model's and not a
//! screen's.
//!
//! A person step first finds what it takes in what the picker offers, the way a person finds it
//! on a screen, and a case no person could take fails. Every failing case is reported at once.

// The script's crate builds on Unix alone.
#![cfg(unix)]

use std::collections::{BTreeMap, VecDeque};

use yunta_domain::config::ConfigScope;
use yunta_domain::id::Timestamp;
use yunta_domain::settings::{form, ConfigEdit};
use yunta_protocol::methods::Refresh;
use yunta_protocol::views::ProviderModelsView;
use yunta_render::agent_profile_settings::{
    AgentProfileRef, AgentProfileRow, AgentProfileSettings, AgentProfilesAction, FallbackKind,
    FallbackList, FallbackModels, FallbackRow, OpenView, RulePicker, RuleState, Tab,
    FALLBACKS_IN_ORDER,
};
use yunta_render::model_picker::{About, Dock, EffortView, ModelsView, PickerAction, Section};
use yunta_render::next_model::NextModel;
use yunta_testkit::model_picker::{
    ListChange, ModelPickerScript, Place, ScriptCase, SettingsPlace, ShownAgentProfile,
    ShownFallback, ShownFallbacks, ShownList, ShownRule, Step,
};

use shown::{
    level_called, picked_rows, row_called, same, section_called, shown_dock, shown_section, Outcome,
};

mod shown;

#[test]
fn the_models_run_the_whole_script() {
    let script = ModelPickerScript::load().expect("the model picker script parses");
    let failed: Vec<String> = script
        .cases
        .iter()
        .filter_map(|case| Some(format!("{}: {}", case.name, run(&script, case).err()?)))
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} cases fail:\n{}",
        failed.len(),
        script.cases.len(),
        failed.join("\n")
    );
}

fn run(script: &ModelPickerScript, case: &ScriptCase) -> Outcome {
    match &case.place {
        Place::StoppedRun { stopped_on, stops } => {
            let mut model = NextModel::new(stopped_on.clone());
            model.providers_read(&script.statuses(stops));
            Screen::new(script, case, model).run()
        }
        // What a person sees is the same before and after the daemon answers with the form of
        // their draft.
        Place::Settings(place) => [false, true].into_iter().try_for_each(|answers| {
            let settings = Settings::new(script, place, answers)?;
            let screen = Screen::new(script, case, settings);
            let when = if answers { "with" } else { "before" };
            (screen.run()).map_err(|why| format!("{when} the form of the draft: {why}"))
        }),
    }
}

/// The model of a place, as a screen drives it.
trait Model {
    /// The place comes on screen. Gives the `provider.models` to send, as every other method that
    /// gives a [`Refresh`].
    fn shown(&mut self) -> Option<Refresh>;

    fn models_listed(&mut self, asked: Refresh, lists: Vec<ProviderModelsView>) -> Option<Refresh>;

    /// Does what the person does.
    fn act(&mut self, step: &Step, now: Timestamp) -> Result<Option<Refresh>, String>;

    fn observe(&mut self, step: &Step, now: Timestamp) -> Outcome;

    /// Whether every step a case has to state was stated.
    fn finish(&self) -> Outcome;
}

/// A place, with what it asked the daemon as a screen keeps it.
struct Screen<'a, M> {
    script: &'a ModelPickerScript,
    case: &'a ScriptCase,
    model: M,
    /// The `provider.models` no `models_asked` step took yet, oldest first.
    asked: VecDeque<Refresh>,
    /// The newest one, until it is answered.
    listing: Option<Refresh>,
}

impl<'a, M: Model> Screen<'a, M> {
    const fn new(script: &'a ModelPickerScript, case: &'a ScriptCase, model: M) -> Self {
        Self {
            script,
            case,
            model,
            asked: VecDeque::new(),
            listing: None,
        }
    }

    fn run(mut self) -> Outcome {
        let ask = self.model.shown();
        self.ask(ask);
        for (at, step) in self.case.steps.iter().enumerate() {
            self.take(step)
                .map_err(|why| format!("step {}, {step:?}: {why}", at + 1))?;
        }
        same(&(self.asked, self.listing), &(VecDeque::new(), None))
            .and_then(|()| self.model.finish())
            .map_err(|why| format!("at the end, not taken: {why}"))
    }

    fn ask(&mut self, ask: Option<Refresh>) {
        let Some(refresh) = ask else {
            return;
        };
        self.listing = Some(refresh);
        if self.case.lists.by_step {
            self.asked.push_back(refresh);
        } else {
            self.list(&BTreeMap::new());
        }
    }

    /// Answers the newest `provider.models`.
    fn list(&mut self, changes: &BTreeMap<String, ListChange>) {
        if let Some(asked) = self.listing.take() {
            let lists = self.script.listed(&self.case.lists, changes);
            let ask = self.model.models_listed(asked, lists);
            self.ask(ask);
        }
    }

    fn take(&mut self, step: &Step) -> Outcome {
        match step {
            Step::ModelsListed { changes } => {
                self.listing.ok_or("no provider.models to answer")?;
                self.list(changes);
                Ok(())
            }
            Step::ModelsAsked { refresh } => same(&self.asked.pop_front(), &Some(*refresh)),
            Step::OpenModels { .. }
            | Step::CloseModels {}
            | Step::PickModel { .. }
            | Step::NextModel {}
            | Step::PreviousModel {}
            | Step::SearchModels { .. }
            | Step::EnterInSearch {}
            | Step::FoldOlder { .. }
            | Step::TakeEffort { .. }
            | Step::RaiseEffort {}
            | Step::LowerEffort {}
            | Step::TakeOwnEffort {}
            | Step::LookForModels {}
            | Step::ShowTab { .. }
            | Step::FollowLatest {}
            | Step::OpenFallbacks { .. }
            | Step::CloseFallbacks {}
            | Step::AddFallback { .. }
            | Step::AnotherModel {}
            | Step::MoveFallbackUp { .. }
            | Step::MoveFallbackDown { .. }
            | Step::RemoveFallback { .. }
            | Step::RemoveAgentProfile { .. }
            | Step::AddAgentProfile {}
            | Step::NameAgentProfile { .. }
            | Step::CreateAgentProfile {}
            | Step::CancelAgentProfile {} => {
                let ask = self.model.act(step, self.script.now)?;
                self.ask(ask);
                Ok(())
            }
            observed => self.model.observe(observed, self.script.now),
        }
    }
}

fn picker_of(model: &NextModel, now: Timestamp) -> Result<ModelsView, String> {
    model.view(now).ok_or_else(|| "the picker is closed".into())
}

impl Model for NextModel {
    fn shown(&mut self) -> Option<Refresh> {
        self.shown()
    }

    fn models_listed(&mut self, asked: Refresh, lists: Vec<ProviderModelsView>) -> Option<Refresh> {
        self.models_listed(asked, lists)
    }

    fn act(&mut self, step: &Step, now: Timestamp) -> Result<Option<Refresh>, String> {
        match step {
            Step::OpenModels { .. } => return Ok(self.open()),
            Step::CloseModels {} => {
                self.close();
                return Ok(None);
            }
            _ => {}
        }
        let view = picker_of(self, now)?;
        let ask = self.act(taken(step, &view.sections, &view.dock)?);
        if matches!(step, Step::EnterInSearch {}) {
            self.close();
        }
        Ok(ask)
    }

    fn observe(&mut self, step: &Step, now: Timestamp) -> Outcome {
        match step {
            Step::ModelsOpen { open } => same(&self.is_open(), open),
            Step::GoesOnWith { provider, model } => {
                let choice = self.goes_on_with();
                let shown = choice.map(|choice| (self.provider_name(&choice), choice.to_string()));
                same(&shown.unzip(), &(provider.clone(), model.clone()))
            }
            Step::PickSent { pick } => same(&self.pick(), pick),
            Step::ModelsFooterSays { scope, checked } => {
                let footer = picker_of(self, now)?.footer;
                let says = (footer.scope.to_owned(), footer.checked);
                same(&says, &(scope.clone(), checked.clone()))
            }
            in_picker => {
                let view = picker_of(self, now)?;
                shows(in_picker, &view.sections, view.no_match, &view.dock)
            }
        }
    }

    fn finish(&self) -> Outcome {
        Ok(())
    }
}

/// The models a list can take have nothing under them.
const NO_DOCK: Dock = Dock {
    about: About::Words(String::new()),
    effort: EffortView::Unsaid,
};

/// The agent profiles of a layer, with its draft as a screen keeps it.
struct Settings<'a> {
    script: &'a ModelPickerScript,
    place: &'a SettingsPlace,
    model: AgentProfileSettings,
    /// The configuration being edited.
    source: String,
    /// Whether the daemon answers each edit with the form of the draft.
    answers: bool,
    /// The edits no `edits_made` step took yet, oldest first.
    edits: Vec<ConfigEdit>,
}

impl<'a> Settings<'a> {
    fn new(
        script: &'a ModelPickerScript,
        place: &'a SettingsPlace,
        answers: bool,
    ) -> Result<Self, String> {
        let agent_profiles = place
            .agent_profiles
            .iter()
            .map(|(name, entry)| ConfigEdit::Set {
                path: vec!["agent_profiles".into(), name.clone()],
                value: entry.clone(),
            });
        let source = form(
            "",
            ConfigScope::Project,
            &agent_profiles.collect::<Vec<_>>(),
            None,
        )?
        .source;
        let mut model = AgentProfileSettings::new(place.project.clone());
        model.form_read(&script.form(place, &place.agent_profiles));
        model.providers_read(&script.statuses(&place.stops));
        Ok(Self {
            script,
            place,
            model,
            source,
            answers,
            edits: Vec::new(),
        })
    }

    /// Applies `edits` to the draft, which stays a configuration Yunta reads.
    fn edit(&mut self, edits: Vec<ConfigEdit>) -> Outcome {
        if edits.is_empty() {
            return Ok(());
        }
        let draft = form(&self.source, ConfigScope::Project, &edits, None)?;
        self.source = draft.source;
        self.edits.extend(edits);
        if self.answers {
            let written = draft
                .values
                .get("agent_profiles")
                .and_then(|all| all.as_object());
            let written = written.cloned().unwrap_or_default();
            self.model
                .form_read(&self.script.form(self.place, &written));
        }
        Ok(())
    }

    fn rule(&self, now: Timestamp) -> Result<RulePicker, String> {
        match self.model.open_view(now) {
            Some(OpenView::Rule(rule)) => Ok(*rule),
            other => Err(format!("no rule is open: {other:?}")),
        }
    }

    fn fallbacks(&self, now: Timestamp) -> Result<FallbackList, String> {
        match self.model.open_view(now) {
            Some(OpenView::Fallbacks(list)) => Ok(list),
            other => Err(format!("no list of fallbacks is open: {other:?}")),
        }
    }

    /// The models open under a list of fallbacks.
    fn models_to_add(&self, now: Timestamp) -> Option<FallbackModels> {
        self.fallbacks(now).ok()?.models
    }

    /// The action of `step`, found in what the screen offers.
    fn action(&self, step: &Step, now: Timestamp) -> Result<AgentProfilesAction, String> {
        let at = |name: &String| {
            let entries = self.fallbacks(now)?.entries;
            let at = entries.iter().position(|entry| entry.name == *name);
            at.ok_or_else(|| "the list has no such entry".to_owned())
        };
        let row = |name: &String| {
            let mut rows = self.model.agent_profiles().into_iter();
            let row = rows.find(|row| row.agent_profile == AgentProfileRef::Named(name.clone()));
            row.ok_or("the table has no such agent profile")
        };
        let adds = || {
            let mut rows = self.model.agent_profiles().into_iter();
            let new = rows.find(|row| row.agent_profile == AgentProfileRef::New);
            new.ok_or("no agent profile is being added")
        };
        Ok(match step {
            Step::OpenModels {
                agent_profile: None,
            } => AgentProfilesAction::OpenModel(adds()?.agent_profile),
            Step::OpenModels {
                agent_profile: Some(name),
            } => AgentProfilesAction::OpenModel(row(name)?.agent_profile),
            Step::CloseModels {} => {
                self.rule(now)?;
                AgentProfilesAction::Close
            }
            Step::ShowTab { tab } => {
                let mut tabs = [Tab::Latest, Tab::Fixed].into_iter();
                AgentProfilesAction::ShowTab(
                    tabs.find(|each| each.label() == tab).ok_or("no such tab")?,
                )
            }
            Step::FollowLatest {} => {
                let offered = self.rule(now)?.follow_latest;
                offered.ok_or("nothing offers it")?;
                AgentProfilesAction::FollowLatest
            }
            Step::OpenFallbacks { agent_profile } => {
                AgentProfilesAction::OpenFallbacks(row(agent_profile)?.name)
            }
            Step::CloseFallbacks {} => {
                self.fallbacks(now)?;
                AgentProfilesAction::Close
            }
            Step::AddFallback { agent_profile } => {
                let others = self.fallbacks(now)?.others;
                let offered = others
                    .into_iter()
                    .find(|other| other.name == *agent_profile);
                AgentProfilesAction::AddFallback(offered.ok_or("the list does not offer it")?.name)
            }
            Step::AnotherModel {} => {
                self.fallbacks(now)?;
                AgentProfilesAction::AnotherModel
            }
            Step::MoveFallbackUp { entry } => AgentProfilesAction::MoveFallbackUp(at(entry)?),
            Step::MoveFallbackDown { entry } => AgentProfilesAction::MoveFallbackDown(at(entry)?),
            Step::RemoveFallback { entry } => AgentProfilesAction::RemoveFallback(at(entry)?),
            Step::RemoveAgentProfile { agent_profile } => {
                same(&row(agent_profile)?.inherited, &false)?;
                AgentProfilesAction::RemoveAgentProfile(agent_profile.clone())
            }
            Step::AddAgentProfile {} => AgentProfilesAction::AddAgentProfile,
            Step::NameAgentProfile { name } => {
                adds()?;
                AgentProfilesAction::NameAgentProfile(name.clone())
            }
            Step::CreateAgentProfile {} => AgentProfilesAction::CreateAgentProfile,
            Step::CancelAgentProfile {} => AgentProfilesAction::CancelAgentProfile,
            in_picker => match self.models_to_add(now) {
                Some(models) => {
                    let taken = taken(in_picker, &models.sections, &NO_DOCK)?;
                    AgentProfilesAction::FallbackModels(taken)
                }
                None => {
                    let rule = self.rule(now)?;
                    AgentProfilesAction::Picker(taken(in_picker, &rule.sections, &rule.dock)?)
                }
            },
        })
    }
}

impl Model for Settings<'_> {
    fn shown(&mut self) -> Option<Refresh> {
        self.model.shown()
    }

    fn models_listed(&mut self, asked: Refresh, lists: Vec<ProviderModelsView>) -> Option<Refresh> {
        self.model.models_listed(asked, lists)
    }

    fn act(&mut self, step: &Step, now: Timestamp) -> Result<Option<Refresh>, String> {
        let action = self.action(step, now)?;
        let in_a_rule = self.rule(now).is_ok();
        let reaction = self.model.act(action);
        self.edit(reaction.edits)?;
        if in_a_rule && matches!(step, Step::EnterInSearch {}) {
            let closed = self.model.act(AgentProfilesAction::Close);
            self.edit(closed.edits)?;
        }
        Ok(reaction.ask)
    }

    fn observe(&mut self, step: &Step, now: Timestamp) -> Outcome {
        match step {
            Step::ModelsOpen { open } => {
                let is_open = self.rule(now).is_ok() || self.models_to_add(now).is_some();
                same(&is_open, open)
            }
            Step::LeadSays { words } => same(&self.model.lead(), words),
            Step::AgentProfilesShow { agent_profiles } => {
                let shown = self
                    .model
                    .agent_profiles()
                    .into_iter()
                    .map(shown_agent_profile);
                same(&shown.collect(), agent_profiles)
            }
            Step::AgentProfileShows(stated) => {
                let mut rows = self.model.agent_profiles().into_iter();
                let row = rows.find(|row| row.name == stated.name);
                same(
                    &shown_agent_profile(row.ok_or("no such agent profile")?),
                    stated,
                )
            }
            Step::RuleShows(stated) => {
                let rule = self.rule(now)?;
                let yaml = rule
                    .yaml
                    .iter()
                    .map(|(key, value)| format!("{key}: {value}"));
                let shown = ShownRule {
                    title: rule.title.clone(),
                    tab: rule.tab.label().to_owned(),
                    yaml: yaml.collect::<Vec<_>>().join(" "),
                    follow_latest: rule.follow_latest.clone(),
                };
                same(&shown, stated)
            }
            Step::CheckedSays { words } => same(&self.rule(now)?.checked, words),
            Step::FallbacksShow(stated) => {
                let list = self.fallbacks(now)?;
                let rows = |rows: Vec<FallbackRow>| rows.into_iter().map(shown_fallback).collect();
                let shown = ShownFallbacks {
                    title: list.title,
                    entries: rows(list.entries),
                    moves: list.moves,
                    empty: list.empty,
                    add: list.add.to_owned(),
                    others: rows(list.others),
                    foot: FALLBACKS_IN_ORDER.to_owned(),
                };
                same(&shown, stated)
            }
            Step::CanSave { can } => same(&self.model.can_save(), can),
            Step::EditsMade { edits } => same(&std::mem::take(&mut self.edits), edits),
            in_picker => match self.models_to_add(now) {
                Some(models) => shows(in_picker, &models.sections, models.no_match, &NO_DOCK),
                None => {
                    let rule = self.rule(now)?;
                    shows(in_picker, &rule.sections, rule.no_match, &rule.dock)
                }
            },
        }
    }

    fn finish(&self) -> Outcome {
        same(&self.edits, &Vec::new())
    }
}

fn shown_agent_profile(row: AgentProfileRow) -> ShownAgentProfile {
    let (today, newer) = match row.model.as_ref().and_then(|model| model.state.clone()) {
        Some(RuleState::Today(words)) => (Some(words), None),
        Some(RuleState::NewerIsOut(words)) => (None, Some(words)),
        None => (None, None),
    };
    let (model, provider) = (row.model.map(|model| (model.label, model.provider))).unzip();
    ShownAgentProfile {
        name: row.name,
        model,
        provider,
        today,
        newer,
        fallbacks: row.fallbacks,
        inherited: row.inherited,
        named_by: row.named_by,
        problem: row.problem,
    }
}

fn shown_fallback(row: FallbackRow) -> ShownFallback {
    ShownFallback {
        name: (row.kind == FallbackKind::AgentProfile).then_some(row.name),
        model: row.model.map(|model| model.label),
        problem: row.problem,
    }
}

/// Whether an open picker shows what `step` states of its rows and its dock.
fn shows<P>(
    step: &Step,
    sections: &[Section<P>],
    no_match: Option<String>,
    dock: &Dock,
) -> Outcome {
    match step {
        Step::ModelsShow(stated) => {
            let shown = ShownList {
                sections: sections.iter().map(shown_section).collect(),
                no_match,
            };
            same(&shown, stated)
        }
        Step::PickedModelIs { provider, model } => {
            let stated = vec![(provider.clone(), model.clone())];
            same(&picked_rows(sections), &stated)
        }
        Step::DockShows(stated) => same(&shown_dock(dock), stated),
        other => Err(format!("the driver does not run {other:?}")),
    }
}

/// What `step`, one a person takes in an open picker, is for its model.
fn taken<P: Clone>(
    step: &Step,
    sections: &[Section<P>],
    dock: &Dock,
) -> Result<PickerAction<P>, String> {
    Ok(match step {
        Step::PickModel { provider, model } => {
            PickerAction::Pick(row_called(sections, provider, model)?)
        }
        Step::FoldOlder { provider } => {
            let section = section_called(sections, provider)?;
            section.older.as_ref().ok_or("it has no older versions")?;
            PickerAction::FoldOlder(section.provider.clone())
        }
        Step::TakeEffort { level } => PickerAction::TakeEffort(level_called(dock, level)?),
        Step::TakeOwnEffort {} => {
            shown_dock(dock).action.ok_or("nothing offers it")?;
            PickerAction::TakeOwnEffort
        }
        Step::SearchModels { text } => PickerAction::Search(text.clone()),
        Step::NextModel {} => PickerAction::PickNext,
        Step::PreviousModel {} => PickerAction::PickPrevious,
        Step::EnterInSearch {} => PickerAction::TakeFirstMatch,
        Step::RaiseEffort {} => PickerAction::RaiseEffort,
        Step::LowerEffort {} => PickerAction::LowerEffort,
        Step::LookForModels {} => PickerAction::LookForNew,
        other => return Err(format!("no person takes {other:?} in the picker")),
    })
}
