//! The runners of the layer on display in Settings: the lines they take among its fields, where
//! the keys are in them, and what a key does.
//!
//! [`RunnerSettings`] has the rules, and each layer keeps its own. A runner is one line of the
//! list of fields, so the cursor and the search reach it as any other, but no value of the form
//! stands behind that line: [`runner_line`] says which runner it is, and the painter reads it from
//! [`RunnerSettings::runners`]. What a person does goes through [`TuiApp::act_on_runners`], which
//! gives its edits to the draft the way every other edit gets there.

use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::id::Timestamp;
use yunta_domain::settings::{form, ConfigEdit, ConfigField};
use yunta_render::runner_settings::{
    FallbackList, OpenView, ProviderRule, RulePicker, RunnerRef, RunnerRow, RunnerSettings,
    RunnersAction, Tab, ADD_RUNNER, SEARCH_OR_TYPE,
};

use super::super::model_lists::ask;
use super::super::model_picker::{ModelKeys, OpenModels, Step};
use super::super::{ScreenId, SettingsScope, TuiApp, UpdateOutcome};
use super::fallbacks::FallbackKeys;
use super::{field, layer, Edit, Edited, Fields};
use crate::intent::Effect;
use yunta_render::model_picker::PickerAction;

/// The key of the configuration that holds the runners.
pub(super) const RUNNERS: &str = "runners";

/// The kind of the fields that stand for a line of the table.
const LINE: &str = "runner";

/// A line of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunnerLine {
    Runner(RunnerRef),
    /// The last one, which starts a runner.
    Add,
}

/// What of a runner the keys are on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Part {
    /// Of the runner being added alone: any other keeps its name.
    Name,
    #[default]
    Model,
    /// The one being added has none until it exists.
    Fallbacks,
}

/// A person chooses who takes over from a runner, from the window of a run where another model came
/// in for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChoosingTakeover {
    /// The layer they choose in.
    scope: SettingsScope,
    /// The runner whose list opens once that layer has it on display. `None` when it has opened.
    waits_for: Option<String>,
}

/// The runners of one layer, with where the keys are.
#[derive(Debug, Clone, Default)]
pub(crate) struct Runners {
    pub(crate) settings: RunnerSettings,
    part: Part,
    /// Where the keys are in the open rule.
    pub(crate) keys: ModelKeys,
    /// Where the keys are in the open fallbacks.
    pub(crate) fallbacks: FallbackKeys,
}

/// The line of the table `field` stands for, or `None` for a field of the form.
pub(crate) fn runner_line(field: &ConfigField) -> Option<RunnerLine> {
    let name = field.path.get(1).filter(|_| field.kind == LINE);
    match name.map(String::as_str) {
        None if field.kind == LINE => Some(RunnerLine::Add),
        None => None,
        Some("") => Some(RunnerLine::Runner(RunnerRef::New)),
        Some(name) => Some(RunnerLine::Runner(RunnerRef::Named(name.to_owned()))),
    }
}

/// Where the line of `runner` is in the form. No runner has an empty name, so that is the one
/// being added.
fn path_of(runner: &RunnerRef) -> Vec<String> {
    let name = match runner {
        RunnerRef::Named(name) => name.clone(),
        RunnerRef::New => String::new(),
    };
    vec![RUNNERS.to_owned(), name]
}

impl Runners {
    pub(crate) fn row(&self, runner: &RunnerRef) -> Option<RunnerRow> {
        let mut rows = self.settings.runners().into_iter();
        rows.find(|row| row.runner == *runner)
    }

    /// What the line of `runner` says, for the search.
    pub(super) fn said(&self, runner: &RunnerRef) -> String {
        let Some(row) = self.row(runner) else {
            return String::new();
        };
        let model = row
            .model
            .map(|model| format!("{} {}", model.provider, model.label));
        [model, row.fallbacks]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// What the keys are on in the line of `runner`.
    pub(crate) const fn part_of(&self, runner: &RunnerRef) -> Part {
        match (runner, self.part) {
            (RunnerRef::Named(_), Part::Name) | (RunnerRef::New, Part::Fallbacks) => Part::Model,
            (_, part) => part,
        }
    }

    fn lines(&self) -> Vec<ConfigField> {
        let rows = self.settings.runners().into_iter();
        let line = |path: Vec<String>, label: &str| field(path, "Runners", label, LINE);
        let mut lines: Vec<ConfigField> = rows
            .map(|row| line(path_of(&row.runner), &row.name))
            .collect();
        lines.push(line(vec![RUNNERS.to_owned()], ADD_RUNNER));
        lines
    }
}

/// The open rule as the keys and the painter of every picker read it.
pub(crate) fn as_open(rule: &RulePicker) -> OpenModels<'_, ProviderRule> {
    OpenModels {
        search: rule.search.as_ref().map(|_| SEARCH_OR_TYPE),
        sections: &rule.sections,
        no_match: rule.no_match.as_deref(),
        dock: &rule.dock,
        follow_latest: rule.follow_latest.as_deref(),
    }
}

impl Fields {
    /// Lists the runners again, after the general fields, with the cursor on what it was on.
    pub(super) fn place_runners(&mut self) {
        let selected = self.selected().map(|field| field.path.clone());
        self.list_runners(selected.as_deref());
    }

    /// Lists the runners in a form, with the cursor on the field of `selected` if it is there and
    /// else where it was.
    pub(super) fn list_runners(&mut self, selected: Option<&[String]>) {
        let lines = self.runners.lines();
        let Some(form) = &mut self.form else {
            return;
        };
        form.fields.retain(|field| field.kind != LINE);
        let general = form.fields.iter();
        let at = general
            .take_while(|field| field.section == "General")
            .count();
        form.fields.splice(at..at, lines);
        let last = form.fields.len().saturating_sub(1);
        self.cursor = self.cursor.min(last);
        if let Some(path) = selected {
            self.focus(path);
        }
    }

    /// Puts the cursor on the field of `path`, when there is one.
    pub(super) fn focus(&mut self, path: &[String]) {
        let mut fields = self.form.iter().flat_map(|form| &form.fields);
        if let Some(at) = fields.position(|field| field.path == path) {
            self.cursor = at;
        }
    }
}

impl TuiApp {
    /// The runners on display.
    fn runners_on_display(&self) -> Option<&Runners> {
        let fields = &self.config_state(self.settings_scope).fields;
        let shows = self.screen == ScreenId::Settings
            && self.settings_scope != SettingsScope::Organization
            && fields.form.is_some()
            && !fields.advanced;
        shows.then_some(&fields.runners)
    }

    fn runners_mut(&mut self) -> &mut Runners {
        &mut self.config_state_mut(self.settings_scope).fields.runners
    }

    /// The rule or the fallbacks open over the table, painted at `now`.
    pub(crate) fn open_runner_view(&self, now: Timestamp) -> Option<OpenView> {
        self.runners_on_display()?.settings.open_view(now)
    }

    /// Whether the rule or the fallbacks of a runner take the keys.
    pub(crate) fn chooses_for_a_runner(&self) -> bool {
        self.open_runner_view(Timestamp(0)).is_some()
    }

    /// Asks for the lists of models, once the runners of another layer come on display.
    pub(crate) fn follow_runners(&mut self) -> Option<Effect> {
        let shown = self.runners_on_display().map(|_| self.settings_scope);
        if self.runners_shown == shown {
            return None;
        }
        self.runners_shown = shown;
        shown?;
        self.runners_mut().settings.shown().map(ask)
    }

    /// Does `action` and gives what it writes to the draft.
    pub(super) fn act_on_runners(&mut self, action: RunnersAction) -> Vec<Effect> {
        let reaction = self.runners_mut().settings.act(action);
        let mut effects: Vec<Effect> = reaction.ask.map(ask).into_iter().collect();
        if !reaction.edits.is_empty() {
            match self.draft_runners(&reaction.edits) {
                Ok(drafted) => effects.extend(drafted),
                Err(error) => {
                    // The draft keeps what it had, so the table goes back to it.
                    let fields = &mut self.config_state_mut(self.settings_scope).fields;
                    if let Some(form) = &fields.form {
                        fields.runners.settings.form_read(form);
                    }
                    fields.error = Some(error);
                }
            }
        }
        let scope = self.settings_scope;
        self.config_state_mut(scope).fields.place_runners();
        effects
    }

    fn draft_runners(&mut self, edits: &[ConfigEdit]) -> Edited {
        let scope = self.settings_scope;
        let source = &self.config_state(scope).source;
        let draft = form(
            source,
            layer(scope).ok_or("Read-only settings.")?,
            edits,
            None,
        )?;
        self.keep_draft(draft, None)
    }

    /// Opens Settings on who takes over from `runner`, in the layer of the project of the run on
    /// display. The one of a project that is not open here is out of reach, so its runners are
    /// chosen for the person.
    pub(crate) fn choose_who_takes_over(&mut self, runner: String) -> UpdateOutcome {
        let run = self.shown_run();
        let project = run.as_ref().and_then(|run| run.project.as_deref());
        let opened = self.new_runs.opened_name();
        let is_another = project.zip(opened).is_some_and(|(of, opened)| of != opened);
        let scope = if is_another {
            SettingsScope::Person
        } else {
            SettingsScope::Project
        };
        self.choosing_takeover = Some(ChoosingTakeover {
            scope,
            waits_for: Some(runner),
        });
        self.open_settings_scope(scope)
    }

    /// Opens the list a person came to Settings for, once `scope` shows its runner. A runner of
    /// another layer shows up when the daemon has `resolved` them all, so only then is it missing.
    pub(crate) fn open_awaited_list(
        &mut self,
        scope: SettingsScope,
        resolved: bool,
    ) -> Vec<Effect> {
        let on_display = self.runners_on_display().is_some() && self.settings_scope == scope;
        let choosing = self.choosing_takeover.as_mut();
        let Some(choosing) = choosing.filter(|it| on_display && it.scope == scope) else {
            return Vec::new();
        };
        let Some(name) = choosing.waits_for.take() else {
            return Vec::new();
        };
        let runner = RunnerRef::Named(name.clone());
        let fields = &mut self.config_state_mut(scope).fields;
        if fields.runners.row(&runner).is_some() {
            fields.focus(&path_of(&runner));
            fields.runners.part = Part::Fallbacks;
            fields.runners.fallbacks = FallbackKeys::default();
            return self.act_on_runners(RunnersAction::OpenFallbacks(name));
        }
        if resolved {
            self.notice = Some(format!("These settings have no runner {name}."));
        } else if let Some(choosing) = &mut self.choosing_takeover {
            choosing.waits_for = Some(name);
        }
        Vec::new()
    }

    /// Takes a person who came to Settings from the window of a run back to it. What they saved
    /// can change what the run offers, so it is read again.
    pub(crate) fn back_from_choosing(&mut self) -> Option<Vec<Effect>> {
        let choosing = self.choosing_takeover.take()?;
        self.screen = ScreenId::Run;
        if self.config_state(choosing.scope).dirty {
            self.tell_the_shown_run("Draft preserved. Save it in Settings to use it.");
        }
        Some(self.come_back_to_the_run())
    }

    /// Goes to the part of the selected runner at the left or at the right. Says whether a runner
    /// is selected.
    pub(super) fn step_in_runner(&mut self, forward: bool) -> bool {
        let fields = &self.config_state(self.settings_scope).fields;
        let line = fields.selected().and_then(runner_line);
        let Some(RunnerLine::Runner(runner)) = line else {
            return false;
        };
        self.runners_mut().part = match (runner, forward) {
            (RunnerRef::New, false) => Part::Name,
            (RunnerRef::Named(_), true) => Part::Fallbacks,
            _ => Part::Model,
        };
        true
    }

    /// Opens what the keys are on in `line`.
    pub(super) fn open_runner_line(&mut self, line: RunnerLine) -> Edited {
        let runner = match line {
            RunnerLine::Add => return self.add_runner(),
            RunnerLine::Runner(runner) => runner,
        };
        let part = self.runners_mut().part_of(&runner);
        Ok(match (part, runner) {
            (Part::Name, _) => {
                self.name_runner();
                Vec::new()
            }
            (Part::Fallbacks, RunnerRef::Named(name)) => {
                self.runners_mut().fallbacks = FallbackKeys::default();
                self.act_on_runners(RunnersAction::OpenFallbacks(name))
            }
            (_, runner) => self.open_rule(runner),
        })
    }

    fn open_rule(&mut self, runner: RunnerRef) -> Vec<Effect> {
        let runners = self.runners_mut();
        runners.keys = ModelKeys::default();
        runners.part = Part::Model;
        self.act_on_runners(RunnersAction::OpenModel(runner))
    }

    /// Writes the runner being added when it is complete, or starts one.
    pub(super) fn add_runner(&mut self) -> Edited {
        let new = path_of(&RunnerRef::New);
        if self.runners_mut().row(&RunnerRef::New).is_some() {
            let scope = self.settings_scope;
            self.config_state_mut(scope).fields.focus(&new);
            return self.write_new_runner();
        }
        let effects = self.act_on_runners(RunnersAction::AddRunner);
        self.config_state_mut(self.settings_scope)
            .fields
            .focus(&new);
        self.name_runner();
        Ok(effects)
    }

    /// Writes the runner being added, if there is one, or says what it lacks.
    pub(crate) fn write_new_runner(&mut self) -> Edited {
        let Some(new) = self.runners_mut().row(&RunnerRef::New) else {
            return Ok(Vec::new());
        };
        if !self.runners_mut().settings.can_save() {
            let lacks = match new.problem {
                Some(problem) => problem,
                None if new.name.trim().is_empty() => "The new runner has no name.".to_owned(),
                None => format!("Choose a model for {}.", new.name.trim()),
            };
            return Err(format!("{lacks} x cancels it."));
        }
        let effects = self.act_on_runners(RunnersAction::CreateRunner);
        let written = path_of(&RunnerRef::Named(new.name.trim().to_owned()));
        let scope = self.settings_scope;
        self.config_state_mut(scope).fields.focus(&written);
        Ok(effects)
    }

    /// Writes the name of the runner being added.
    fn name_runner(&mut self) {
        let row = self.runners_mut().row(&RunnerRef::New);
        self.runners_mut().part = Part::Name;
        self.open_setting(
            Edit::Name(RUNNERS),
            row.map(|row| row.name).unwrap_or_default(),
        );
    }

    /// The person wrote in the name of the runner being added.
    pub(super) fn runner_name_changed(&mut self) {
        let name = self.settings_edit_line.as_str().to_owned();
        self.act_on_runners(RunnersAction::NameRunner(name));
    }

    /// Enter in the name of the runner being added goes on to its model.
    pub(super) fn keep_runner_name(&mut self) -> Edited {
        let Some(new) = self.runners_mut().row(&RunnerRef::New) else {
            self.close_setting();
            return Ok(Vec::new());
        };
        if let Some(problem) = new.problem {
            return Err(problem);
        }
        if new.name.trim().is_empty() {
            return Err("Write the name a workflow asks for, such as code-review.".into());
        }
        self.close_setting();
        self.runners_mut().part = Part::Model;
        Ok(match new.model {
            None => self.open_rule(RunnerRef::New),
            Some(_) => Vec::new(),
        })
    }

    /// Esc in the name of the runner being added, which drops one that has no model yet.
    pub(super) fn leave_runner_name(&mut self) {
        self.close_setting();
        let new = self.runners_mut().row(&RunnerRef::New);
        if new.is_some_and(|new| new.model.is_none()) {
            self.act_on_runners(RunnersAction::CancelRunner);
        }
    }

    /// Asks before it takes the entry of `line` out of this layer.
    pub(super) fn remove_runner_line(&mut self, line: RunnerLine) -> Edited {
        let runner = match line {
            RunnerLine::Add => return Ok(Vec::new()),
            RunnerLine::Runner(runner) => runner,
        };
        let Some(row) = self.runners_mut().row(&runner) else {
            return Ok(Vec::new());
        };
        if runner == RunnerRef::New {
            return Ok(self.act_on_runners(RunnersAction::CancelRunner));
        }
        if row.inherited {
            return Err(
                "Another layer writes this runner. There is nothing here to remove.".into(),
            );
        }
        let remove = Edit::Remove {
            path: path_of(&runner),
            says: row.named_by,
        };
        self.open_setting(remove, String::new());
        Ok(Vec::new())
    }

    pub(crate) fn handle_runner_view_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let effects = match self.open_runner_view(Timestamp(0)) {
            Some(OpenView::Rule(rule)) => self.press_in_rule(key, &rule),
            Some(OpenView::Fallbacks(list)) => self.press_in_fallbacks(key, &list),
            None => return UpdateOutcome::ignored(),
        };
        UpdateOutcome::handled(effects)
    }

    pub(crate) fn paste_in_runner_view(&mut self, raw: &str) -> UpdateOutcome {
        let effects = match self.open_runner_view(Timestamp(0)) {
            Some(OpenView::Rule(rule)) => {
                let step = self.runners_mut().keys.paste(raw, &as_open(&rule));
                self.step_in_rule(step)
            }
            Some(OpenView::Fallbacks(list)) => {
                let action = self.runners_mut().fallbacks.paste(raw, &list);
                action.map_or_else(Vec::new, |action| self.act_on_runners(action))
            }
            None => return UpdateOutcome::ignored(),
        };
        UpdateOutcome::handled(effects)
    }

    /// Closes the rule or the fallbacks. Says whether they were open.
    pub(crate) fn close_runner_view(&mut self) -> bool {
        let open = self.chooses_for_a_runner();
        if open {
            self.act_on_runners(RunnersAction::Close);
        }
        open
    }

    /// Tab changes the tab here, so Shift+Tab alone walks the parts of the picker, and the links
    /// of its dock have a letter each.
    fn press_in_rule(&mut self, key: KeyEvent, rule: &RulePicker) -> Vec<Effect> {
        let open = as_open(rule);
        let keys = &mut self.runners_mut().keys;
        let is_command = key.modifiers.is_empty() && !keys.writes(&open);
        let step = match key.code {
            KeyCode::Tab => {
                *keys = ModelKeys::default();
                let other = match rule.tab {
                    Tab::Latest => Tab::Fixed,
                    Tab::Fixed => Tab::Latest,
                };
                return self.act_on_runners(RunnersAction::ShowTab(other));
            }
            KeyCode::Char('f') if is_command && open.follow_latest.is_some() => Step::FollowLatest,
            KeyCode::Char('m') if is_command && open.own_effort().is_some() => {
                Step::Act(PickerAction::TakeOwnEffort)
            }
            _ => keys.press(key, &open),
        };
        self.step_in_rule(step)
    }

    fn step_in_rule(&mut self, step: Step<ProviderRule>) -> Vec<Effect> {
        match step {
            Step::Nothing => Vec::new(),
            Step::Act(action) => self.act_on_runners(RunnersAction::Picker(action)),
            Step::FollowLatest => self.act_on_runners(RunnersAction::FollowLatest),
            Step::Done | Step::Back => self.act_on_runners(RunnersAction::Close),
            Step::TakeFirstMatch => {
                let take = RunnersAction::Picker(PickerAction::TakeFirstMatch);
                let mut effects = self.act_on_runners(take);
                effects.extend(self.act_on_runners(RunnersAction::Close));
                effects
            }
        }
    }

    fn press_in_fallbacks(&mut self, key: KeyEvent, list: &FallbackList) -> Vec<Effect> {
        let action = self.runners_mut().fallbacks.press(key, list);
        action.map_or_else(Vec::new, |action| self.act_in_fallbacks(action, list))
    }

    /// Does `action` in the open `list`. The keys go to the entry it adds, which a person can move
    /// next.
    fn act_in_fallbacks(&mut self, action: RunnersAction, list: &FallbackList) -> Vec<Effect> {
        let effects = self.act_on_runners(action);
        if let Some(OpenView::Fallbacks(now)) = self.open_runner_view(Timestamp(0)) {
            if now.entries.len() > list.entries.len() {
                self.runners_mut().fallbacks.go_to_added(&now);
            }
        }
        effects
    }
}
