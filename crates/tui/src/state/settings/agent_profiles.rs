//! The agent profiles of the layer on display in Settings: the lines they take among its fields, where
//! the keys are in them, and what a key does.
//!
//! [`AgentProfileSettings`] has the rules, and each layer keeps its own. An agent profile is one line of the
//! list of fields, so the cursor and the search reach it as any other, but no value of the form
//! stands behind that line: [`agent_profile_line`] says which agent profile it is, and the painter reads it from
//! [`AgentProfileSettings::agent_profiles`]. What a person does goes through [`TuiApp::act_on_agent_profiles`], which
//! gives its edits to the draft the way every other edit gets there.

use surco_tty::{KeyCode, KeyEvent};
use yunta_domain::id::Timestamp;
use yunta_domain::settings::{form, ConfigEdit, ConfigField};
use yunta_render::agent_profile_settings::{
    AgentProfileRef, AgentProfileRow, AgentProfileSettings, AgentProfilesAction, FallbackList,
    OpenView, ProviderRule, RulePicker, Tab, ADD_AGENT_PROFILE, SEARCH_OR_TYPE,
};

use super::super::model_lists::ask;
use super::super::model_picker::{ModelKeys, OpenModels, Step};
use super::super::{ScreenId, SettingsScope, TuiApp, UpdateOutcome};
use super::fallbacks::FallbackKeys;
use super::{field, layer, Edit, Edited, Fields};
use crate::intent::Effect;
use yunta_render::model_picker::PickerAction;

/// The key of the configuration that holds the agent profiles.
pub(super) const AGENT_PROFILES: &str = "agent_profiles";

/// The title of the agent profile table, including when it has no named rows.
pub(crate) const SECTION: &str = "Agent profiles";

/// The kind of the fields that stand for a line of the table.
const LINE: &str = "agent_profile";

/// A line of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentProfileLine {
    AgentProfile(AgentProfileRef),
    /// The last one, which starts an agent profile.
    Add,
}

/// What of an agent profile the keys are on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Part {
    /// Of the agent profile being added alone: any other keeps its name.
    Name,
    #[default]
    Model,
    /// The one being added has none until it exists.
    Fallbacks,
}

/// A person chooses who takes over from an agent profile, from the window of a run where another model came
/// in for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChoosingTakeover {
    /// The layer they choose in.
    scope: SettingsScope,
    /// The agent profile whose list opens once that layer has it on display. `None` when it has opened.
    waits_for: Option<String>,
}

/// The agent profiles of one layer, with where the keys are.
#[derive(Debug, Clone, Default)]
pub(crate) struct AgentProfiles {
    pub(crate) settings: AgentProfileSettings,
    part: Part,
    /// Where the keys are in the open rule.
    pub(crate) keys: ModelKeys,
    /// Where the keys are in the open fallbacks.
    pub(crate) fallbacks: FallbackKeys,
}

/// The line of the table `field` stands for, or `None` for a field of the form.
pub(crate) fn agent_profile_line(field: &ConfigField) -> Option<AgentProfileLine> {
    let name = field.path.get(1).filter(|_| field.kind == LINE);
    match name.map(String::as_str) {
        None if field.kind == LINE => Some(AgentProfileLine::Add),
        None => None,
        Some("") => Some(AgentProfileLine::AgentProfile(AgentProfileRef::New)),
        Some(name) => Some(AgentProfileLine::AgentProfile(AgentProfileRef::Named(
            name.to_owned(),
        ))),
    }
}

/// Where the line of `agent_profile` is in the form. No agent profile has an empty name, so that is the one
/// being added.
fn path_of(agent_profile: &AgentProfileRef) -> Vec<String> {
    let name = match agent_profile {
        AgentProfileRef::Named(name) => name.clone(),
        AgentProfileRef::New => String::new(),
    };
    vec![AGENT_PROFILES.to_owned(), name]
}

impl AgentProfiles {
    pub(crate) fn row(&self, agent_profile: &AgentProfileRef) -> Option<AgentProfileRow> {
        let mut rows = self.settings.agent_profiles().into_iter();
        rows.find(|row| row.agent_profile == *agent_profile)
    }

    /// What the keys are on in the line of `agent_profile`.
    pub(crate) const fn part_of(&self, agent_profile: &AgentProfileRef) -> Part {
        match (agent_profile, self.part) {
            (AgentProfileRef::Named(_), Part::Name) | (AgentProfileRef::New, Part::Fallbacks) => {
                Part::Model
            }
            (_, part) => part,
        }
    }

    fn lines(&self) -> Vec<ConfigField> {
        let rows = self.settings.agent_profiles().into_iter();
        let line = |path: Vec<String>, label: &str| field(path, SECTION, label, LINE);
        let mut lines: Vec<ConfigField> = rows
            .map(|row| line(path_of(&row.agent_profile), &row.name))
            .collect();
        lines.push(line(vec![AGENT_PROFILES.to_owned()], ADD_AGENT_PROFILE));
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
    /// Focuses the profiles immediately or when the layer first arrives.
    pub(crate) fn show_agent_profiles(&mut self) {
        self.advanced = false;
        self.focus_agent_profiles = true;
        self.place_agent_profiles();
    }

    /// Lists the agent profiles again, after the general fields, with the cursor on what it was on.
    pub(super) fn place_agent_profiles(&mut self) {
        let selected = self.selected().map(|field| field.path.clone());
        self.list_agent_profiles(selected.as_deref());
    }

    /// Lists the agent profiles in a form, with the cursor on the field of `selected` if it is there and
    /// else where it was.
    pub(super) fn list_agent_profiles(&mut self, selected: Option<&[String]>) {
        let mut lines = self.agent_profiles.lines();
        let Some(form) = &mut self.form else {
            return;
        };
        form.fields.retain(|field| {
            field.kind != LINE && field.section != super::role_assignments::SECTION
        });
        lines.extend(super::role_assignments::fields(form));
        let mut add = field(
            vec![super::role_assignments::KEY.into(), String::new()],
            super::role_assignments::SECTION,
            "Assign role",
            "add_assignment",
        );
        add.description = super::role_assignments::GUIDE.into();
        lines.push(add);
        let general = form.fields.iter();
        let at = general
            .take_while(|field| field.section == "General")
            .count();
        form.fields.splice(at..at, lines);
        let last = form.fields.len().saturating_sub(1);
        self.cursor = self.cursor.min(last);
        if std::mem::take(&mut self.focus_agent_profiles) {
            self.cursor = at;
        } else if let Some(path) = selected {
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
    /// The agent profiles on display.
    fn agent_profiles_on_display(&self) -> Option<&AgentProfiles> {
        let fields = &self.config_state(self.settings_scope).fields;
        let shows = self.screen == ScreenId::Settings
            && self.owners.menu.is_none()
            && self.settings_scope != SettingsScope::Organization
            && fields.form.is_some()
            && !fields.advanced;
        shows.then_some(&fields.agent_profiles)
    }

    fn agent_profiles_mut(&mut self) -> &mut AgentProfiles {
        &mut self
            .config_state_mut(self.settings_scope)
            .fields
            .agent_profiles
    }

    /// The rule or the fallbacks open over the table, painted at `now`.
    pub(crate) fn open_agent_profile_view(&self, now: Timestamp) -> Option<OpenView> {
        self.agent_profiles_on_display()?.settings.open_view(now)
    }

    /// Whether the rule or the fallbacks of an agent profile take the keys.
    pub(crate) fn chooses_for_an_agent_profile(&self) -> bool {
        self.open_agent_profile_view(Timestamp(0)).is_some()
    }

    /// Asks for the lists of models, once the agent profiles of another layer come on display.
    pub(crate) fn follow_agent_profiles(&mut self) -> Option<Effect> {
        let shown = self
            .agent_profiles_on_display()
            .map(|_| self.settings_scope);
        if self.agent_profiles_shown == shown {
            return None;
        }
        self.agent_profiles_shown = shown;
        shown?;
        self.agent_profiles_mut().settings.shown().map(ask)
    }

    /// Does `action` and gives what it writes to the draft.
    pub(super) fn act_on_agent_profiles(&mut self, action: AgentProfilesAction) -> Vec<Effect> {
        let reaction = self.agent_profiles_mut().settings.act(action);
        let mut effects: Vec<Effect> = reaction.ask.map(ask).into_iter().collect();
        if !reaction.edits.is_empty() {
            match self.draft_agent_profiles(&reaction.edits) {
                Ok(drafted) => effects.extend(drafted),
                Err(error) => {
                    // The draft keeps what it had, so the table goes back to it.
                    let fields = &mut self.config_state_mut(self.settings_scope).fields;
                    if let Some(form) = &fields.form {
                        fields.agent_profiles.settings.form_read(form);
                    }
                    fields.error = Some(error);
                }
            }
        }
        let scope = self.settings_scope;
        self.config_state_mut(scope).fields.place_agent_profiles();
        effects
    }

    fn draft_agent_profiles(&mut self, edits: &[ConfigEdit]) -> Edited {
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

    /// Opens the run's project exceptions. For a different registration the directory supplies
    /// the owner, including when both registrations point to one checkout.
    pub(crate) fn choose_who_takes_over(&mut self, agent_profile: String) -> UpdateOutcome {
        let project = self.shown_run().and_then(|run| run.project);
        let another = project.filter(|name| Some(name.as_str()) != self.new_runs.opened_name());
        let scope = if another.is_some() {
            SettingsScope::Registration
        } else {
            SettingsScope::Project
        };
        self.choosing_takeover = Some(ChoosingTakeover {
            scope,
            waits_for: Some(agent_profile),
        });
        if let Some(name) = another {
            return self.open_run_project(name);
        }
        self.open_settings_scope(scope)
    }

    /// Opens the list a person came to Settings for, once `scope` shows its agent profile. An agent profile of
    /// another layer shows up when the daemon has `resolved` them all, so only then is it missing.
    pub(crate) fn open_awaited_list(
        &mut self,
        scope: SettingsScope,
        resolved: bool,
    ) -> Vec<Effect> {
        let on_display = self.agent_profiles_on_display().is_some() && self.settings_scope == scope;
        let choosing = self.choosing_takeover.as_mut();
        let Some(choosing) = choosing.filter(|it| on_display && it.scope == scope) else {
            return Vec::new();
        };
        let Some(name) = choosing.waits_for.take() else {
            return Vec::new();
        };
        let agent_profile = AgentProfileRef::Named(name.clone());
        let fields = &mut self.config_state_mut(scope).fields;
        if fields.agent_profiles.row(&agent_profile).is_some() {
            fields.focus(&path_of(&agent_profile));
            fields.agent_profiles.part = Part::Fallbacks;
            fields.agent_profiles.fallbacks = FallbackKeys::default();
            return self.act_on_agent_profiles(AgentProfilesAction::OpenFallbacks(name));
        }
        if resolved {
            self.notice = Some(format!("These settings have no agent profile {name}."));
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

    /// Goes to the part of the selected agent profile at the left or at the right. Says whether an agent profile
    /// is selected.
    pub(super) fn step_in_agent_profile(&mut self, forward: bool) -> bool {
        let fields = &self.config_state(self.settings_scope).fields;
        let line = fields.selected().and_then(agent_profile_line);
        let Some(AgentProfileLine::AgentProfile(agent_profile)) = line else {
            return false;
        };
        self.agent_profiles_mut().part = match (agent_profile, forward) {
            (AgentProfileRef::New, false) => Part::Name,
            (AgentProfileRef::Named(_), true) => Part::Fallbacks,
            _ => Part::Model,
        };
        true
    }

    /// Opens what the keys are on in `line`.
    pub(super) fn open_agent_profile_line(&mut self, line: AgentProfileLine) -> Edited {
        let agent_profile = match line {
            AgentProfileLine::Add => return self.add_agent_profile(),
            AgentProfileLine::AgentProfile(agent_profile) => agent_profile,
        };
        let part = self.agent_profiles_mut().part_of(&agent_profile);
        Ok(match (part, agent_profile) {
            (Part::Name, _) => {
                self.name_agent_profile();
                Vec::new()
            }
            (Part::Fallbacks, AgentProfileRef::Named(name)) => {
                self.agent_profiles_mut().fallbacks = FallbackKeys::default();
                self.act_on_agent_profiles(AgentProfilesAction::OpenFallbacks(name))
            }
            (_, agent_profile) => self.open_rule(agent_profile),
        })
    }

    fn open_rule(&mut self, agent_profile: AgentProfileRef) -> Vec<Effect> {
        let agent_profiles = self.agent_profiles_mut();
        agent_profiles.keys = ModelKeys::default();
        agent_profiles.part = Part::Model;
        self.act_on_agent_profiles(AgentProfilesAction::OpenModel(agent_profile))
    }

    /// Writes the agent profile being added when it is complete, or starts one.
    pub(super) fn add_agent_profile(&mut self) -> Edited {
        let new = path_of(&AgentProfileRef::New);
        if self
            .agent_profiles_mut()
            .row(&AgentProfileRef::New)
            .is_some()
        {
            let scope = self.settings_scope;
            self.config_state_mut(scope).fields.focus(&new);
            return self.write_new_agent_profile();
        }
        let effects = self.act_on_agent_profiles(AgentProfilesAction::AddAgentProfile);
        self.config_state_mut(self.settings_scope)
            .fields
            .focus(&new);
        self.name_agent_profile();
        Ok(effects)
    }

    /// Writes the agent profile being added, if there is one, or says what it lacks.
    pub(crate) fn write_new_agent_profile(&mut self) -> Edited {
        let Some(new) = self.agent_profiles_mut().row(&AgentProfileRef::New) else {
            return Ok(Vec::new());
        };
        if !self.agent_profiles_mut().settings.can_save() {
            let lacks = match new.problem {
                Some(problem) => problem,
                None if new.name.trim().is_empty() => {
                    "The new agent profile has no name.".to_owned()
                }
                None => format!("Choose a model for {}.", new.name.trim()),
            };
            return Err(format!("{lacks} x cancels it."));
        }
        let effects = self.act_on_agent_profiles(AgentProfilesAction::CreateAgentProfile);
        let written = path_of(&AgentProfileRef::Named(new.name.trim().to_owned()));
        let scope = self.settings_scope;
        self.config_state_mut(scope).fields.focus(&written);
        Ok(effects)
    }

    /// Writes the name of the agent profile being added.
    fn name_agent_profile(&mut self) {
        let row = self.agent_profiles_mut().row(&AgentProfileRef::New);
        self.agent_profiles_mut().part = Part::Name;
        self.open_setting(
            Edit::Name(AGENT_PROFILES),
            row.map(|row| row.name).unwrap_or_default(),
        );
    }

    /// The person wrote in the name of the agent profile being added.
    pub(super) fn agent_profile_name_changed(&mut self) {
        let name = self.settings_edit_line.as_str().to_owned();
        self.act_on_agent_profiles(AgentProfilesAction::NameAgentProfile(name));
    }

    /// Enter in the name of the agent profile being added goes on to its model.
    pub(super) fn keep_agent_profile_name(&mut self) -> Edited {
        let Some(new) = self.agent_profiles_mut().row(&AgentProfileRef::New) else {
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
        self.agent_profiles_mut().part = Part::Model;
        Ok(match new.model {
            None => self.open_rule(AgentProfileRef::New),
            Some(_) => Vec::new(),
        })
    }

    /// Esc in the name of the agent profile being added, which drops one that has no model yet.
    pub(super) fn leave_agent_profile_name(&mut self) {
        self.close_setting();
        let new = self.agent_profiles_mut().row(&AgentProfileRef::New);
        if new.is_some_and(|new| new.model.is_none()) {
            self.act_on_agent_profiles(AgentProfilesAction::CancelAgentProfile);
        }
    }

    /// Asks before it takes the entry of `line` out of this layer.
    pub(super) fn remove_agent_profile_line(&mut self, line: AgentProfileLine) -> Edited {
        let agent_profile = match line {
            AgentProfileLine::Add => return Ok(Vec::new()),
            AgentProfileLine::AgentProfile(agent_profile) => agent_profile,
        };
        let Some(row) = self.agent_profiles_mut().row(&agent_profile) else {
            return Ok(Vec::new());
        };
        if agent_profile == AgentProfileRef::New {
            return Ok(self.act_on_agent_profiles(AgentProfilesAction::CancelAgentProfile));
        }
        if row.inherited {
            return Err(
                "Another layer writes this agent profile. There is nothing here to remove.".into(),
            );
        }
        let remove = Edit::Remove {
            path: path_of(&agent_profile),
            says: row.named_by,
        };
        self.open_setting(remove, String::new());
        Ok(Vec::new())
    }

    pub(crate) fn handle_agent_profile_view_key(&mut self, key: KeyEvent) -> UpdateOutcome {
        let effects = match self.open_agent_profile_view(Timestamp(0)) {
            Some(OpenView::Rule(rule)) => self.press_in_rule(key, &rule),
            Some(OpenView::Fallbacks(list)) => self.press_in_fallbacks(key, &list),
            None => return UpdateOutcome::ignored(),
        };
        UpdateOutcome::handled(effects)
    }

    pub(crate) fn paste_in_agent_profile_view(&mut self, raw: &str) -> UpdateOutcome {
        let effects = match self.open_agent_profile_view(Timestamp(0)) {
            Some(OpenView::Rule(rule)) => {
                let step = self.agent_profiles_mut().keys.paste(raw, &as_open(&rule));
                self.step_in_rule(step)
            }
            Some(OpenView::Fallbacks(list)) => {
                let action = self.agent_profiles_mut().fallbacks.paste(raw, &list);
                action.map_or_else(Vec::new, |action| self.act_on_agent_profiles(action))
            }
            None => return UpdateOutcome::ignored(),
        };
        UpdateOutcome::handled(effects)
    }

    /// Closes the rule or the fallbacks. Says whether they were open.
    pub(crate) fn close_agent_profile_view(&mut self) -> bool {
        let open = self.chooses_for_an_agent_profile();
        if open {
            self.act_on_agent_profiles(AgentProfilesAction::Close);
        }
        open
    }

    /// Tab changes the tab here, so Shift+Tab alone walks the parts of the picker, and the links
    /// of its dock have a letter each.
    fn press_in_rule(&mut self, key: KeyEvent, rule: &RulePicker) -> Vec<Effect> {
        let open = as_open(rule);
        let keys = &mut self.agent_profiles_mut().keys;
        let is_command = key.modifiers.is_empty() && !keys.writes(&open);
        let step = match key.code {
            KeyCode::Tab => {
                *keys = ModelKeys::default();
                let other = match rule.tab {
                    Tab::Latest => Tab::Fixed,
                    Tab::Fixed => Tab::Latest,
                };
                return self.act_on_agent_profiles(AgentProfilesAction::ShowTab(other));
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
            Step::Act(action) => self.act_on_agent_profiles(AgentProfilesAction::Picker(action)),
            Step::FollowLatest => self.act_on_agent_profiles(AgentProfilesAction::FollowLatest),
            Step::Done | Step::Back => self.act_on_agent_profiles(AgentProfilesAction::Close),
            Step::TakeFirstMatch => {
                let take = AgentProfilesAction::Picker(PickerAction::TakeFirstMatch);
                let mut effects = self.act_on_agent_profiles(take);
                effects.extend(self.act_on_agent_profiles(AgentProfilesAction::Close));
                effects
            }
        }
    }

    fn press_in_fallbacks(&mut self, key: KeyEvent, list: &FallbackList) -> Vec<Effect> {
        let action = self.agent_profiles_mut().fallbacks.press(key, list);
        action.map_or_else(Vec::new, |action| self.act_in_fallbacks(action, list))
    }

    /// Does `action` in the open `list`. The keys go to the entry it adds, which a person can move
    /// next.
    fn act_in_fallbacks(
        &mut self,
        action: AgentProfilesAction,
        list: &FallbackList,
    ) -> Vec<Effect> {
        let effects = self.act_on_agent_profiles(action);
        if let Some(OpenView::Fallbacks(now)) = self.open_agent_profile_view(Timestamp(0)) {
            if now.entries.len() > list.entries.len() {
                self.agent_profiles_mut().fallbacks.go_to_added(&now);
            }
        }
        effects
    }
}
