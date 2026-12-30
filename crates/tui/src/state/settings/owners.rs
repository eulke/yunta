//! Agents and Delivery start from the caller's directory, including owners with no projects.
//! The same fields edit the owner's defaults and a named project's exceptions. Parked drafts
//! keep their own revisions and cursors. A late reply must match the destination and request.

use std::collections::BTreeMap;
use yunta_domain::breakdown::counted;

use serde_json::Value;
use yunta_domain::settings::{ConfigForm, SettingsOwner};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::AckResult;
use yunta_protocol::settings::{SettingsDirectory, SettingsGroup, SharedSettingsSource};
use yunta_protocol::views::ConfigSourceView;
use yunta_render::agent_profile_settings::AgentProfileRef;

use super::delivery::Delivery;
use super::{KeyCode, KeyEvent};
use crate::editor::{EditorOutcome, EditorTarget};
use crate::intent::{Effect, SettingsScope};
use crate::settings_calls::{SettingsCall, Target};
use crate::state::{LifecycleConfirm, ScopeConfigState, ScreenId, TuiApp, UpdateOutcome};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    Agents,
    Delivery,
    Projects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Menu {
    Owners(Section),
    Projects,
    Delivery(Target),
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Owners {
    pub menu: Option<Menu>,
    pub groups: Vec<SettingsGroup>,
    pub selected: Option<SettingsOwner>,
    pub cursor: usize,
    pub loading: bool,
    pub message: Option<String>,
    pub delivery: Option<Delivery>,
    pub draft: ScopeConfigState,
    pub impact: Vec<String>,
    parked: BTreeMap<Target, (ScopeConfigState, Vec<String>)>,
    ticket: u64,
    requested_project: Option<String>,
}

impl ScopeConfigState {
    /// The name of a new profile is already a draft while its model is still being picked.
    pub(crate) fn has_settings_edits(&self) -> bool {
        self.dirty
            || self
                .fields
                .agent_profiles
                .row(&AgentProfileRef::New)
                .is_some()
    }
}

impl Owners {
    pub(crate) fn has_drafts(&self) -> bool {
        !self.parked.is_empty() || self.draft.has_settings_edits()
    }

    pub(crate) fn drafts_mut(&mut self) -> impl Iterator<Item = &mut ScopeConfigState> {
        std::iter::once(&mut self.draft).chain(self.parked.values_mut().map(|(draft, _)| draft))
    }

    pub fn group(&self) -> Option<&SettingsGroup> {
        self.groups
            .iter()
            .find(|group| Some(&group.owner) == self.selected.as_ref())
    }

    pub fn label(&self) -> String {
        self.group().map_or_else(String::new, group_label)
    }

    fn target(&self) -> Option<Target> {
        let group = self.group()?;
        Some(Target::Project {
            owner: group.owner.clone(),
            name: group.projects.get(self.cursor)?.clone(),
        })
    }

    fn count(&self) -> usize {
        match &self.menu {
            Some(Menu::Owners(_)) => self.groups.len(),
            Some(Menu::Projects) => self.group().map_or(0, |g| g.projects.len()),
            Some(Menu::Delivery(_)) => self.delivery.as_ref().map_or(0, |d| d.options.len()),
            None => 0,
        }
    }

    fn section(&self) -> Section {
        match &self.menu {
            Some(Menu::Owners(section)) => *section,
            Some(Menu::Projects | Menu::Delivery(Target::Project { .. })) => Section::Projects,
            Some(Menu::Delivery(Target::Owner(_))) => Section::Delivery,
            None => match self.draft.target {
                Some(Target::Project { .. }) => Section::Projects,
                _ => Section::Agents,
            },
        }
    }
}

pub(crate) fn group_label(group: &SettingsGroup) -> String {
    match &group.owner {
        SettingsOwner::Organization { id } => format!("{} ({id})", group.label),
        _ => group.label.clone(),
    }
}

impl TuiApp {
    pub(crate) fn can_edit_settings(&self) -> bool {
        match self.settings_scope {
            SettingsScope::Shared => self.owners.group().is_some_and(|group| {
                group.can_manage
                    && self
                        .owners
                        .draft
                        .target
                        .as_ref()
                        .is_some_and(|t| t.owner() == &group.owner)
            }),
            SettingsScope::Organization => false,
            _ => self.is_admin(),
        }
    }

    pub(crate) fn open_owner_section(&mut self, section: Section) -> UpdateOutcome {
        if !self.navigate_to_settings() {
            return UpdateOutcome::handled(Vec::new());
        }
        self.owner_picker(section);
        self.owners.loading = true;
        self.owners.groups.clear();
        self.next_config_req_id += 1;
        self.owners.ticket = self.next_config_req_id;
        UpdateOutcome::handled(vec![Effect::Settings(SettingsCall::List(
            self.owners.ticket,
        ))])
    }

    pub(super) fn open_run_project(&mut self, name: String) -> UpdateOutcome {
        let result = self.open_owner_section(Section::Projects);
        self.owners.requested_project = Some(name);
        result
    }

    fn owner_picker(&mut self, section: Section) {
        self.notice = None;
        self.owners.requested_project = None;
        self.owners.menu = Some(Menu::Owners(section));
        self.owners.cursor = self
            .owners
            .groups
            .iter()
            .position(|g| Some(&g.owner) == self.owners.selected.as_ref())
            .unwrap_or_default();
        self.owners.message = None;
        self.owners.loading = false;
        self.owners.delivery = None;
        self.settings_scroll = 0;
    }

    fn show_projects(&mut self) {
        self.notice = None;
        let name = match &self.owners.menu {
            Some(Menu::Delivery(Target::Project { name, .. })) => Some(name),
            None => match self.owners.draft.target.as_ref() {
                Some(Target::Project { name, .. }) => Some(name),
                _ => None,
            },
            _ => None,
        };
        self.owners.cursor = self
            .owners
            .group()
            .and_then(|g| g.projects.iter().position(|p| Some(p) == name))
            .unwrap_or_default();
        self.owners.menu = Some(Menu::Projects);
        self.owners.loading = false;
        self.owners.message = None;
        self.owners.delivery = None;
        self.settings_scroll = 0;
    }

    fn open_group(&mut self, section: Section) -> Vec<Effect> {
        let Some(group) = self.owners.groups.get(self.owners.cursor) else {
            return Vec::new();
        };
        self.owners.selected = Some(group.owner.clone());
        if !group.can_manage && section != Section::Projects {
            self.owners.message =
                Some("Read-only. Open Projects to see the settings you can access.".into());
            return Vec::new();
        }
        let target = Target::Owner(group.owner.clone());
        match section {
            Section::Agents => self.edit_named_settings(target),
            Section::Delivery => self.open_delivery(target),
            Section::Projects => {
                self.show_projects();
                Vec::new()
            }
        }
    }

    fn edit_named_settings(&mut self, target: Target) -> Vec<Effect> {
        self.owners.menu = None;
        self.settings_scroll = 0;
        self.settings_scope = target.scope();
        if self.owners.draft.target.as_ref() != Some(&target) {
            let former = std::mem::take(&mut self.owners.draft);
            let impact = std::mem::take(&mut self.owners.impact);
            if let Some(previous) = former
                .target
                .clone()
                .filter(|_| former.has_settings_edits())
            {
                self.owners.parked.insert(previous, (former, impact));
            }
            (self.owners.draft, self.owners.impact) =
                self.owners.parked.remove(&target).unwrap_or_default();
            self.owners.draft.target = Some(target);
            self.owners
                .draft
                .fields
                .agent_profiles
                .settings
                .providers_read(&self.providers);
        }
        vec![self.read_settings_draft()]
    }

    pub(crate) fn read_settings_draft(&mut self) -> Effect {
        let draft = &self.owners.draft;
        if draft.has_settings_edits() {
            return draft.preview(self.settings_scope, None);
        }
        let Some(target) = draft.target.clone() else {
            return Effect::Settings(SettingsCall::List(self.owners.ticket));
        };
        self.next_config_req_id += 1;
        self.owners.draft.latest_req_id = self.next_config_req_id;
        self.owners.draft.loaded = false;
        Effect::Settings(SettingsCall::Read {
            target,
            id: self.next_config_req_id,
        })
    }

    pub(crate) fn settings_access_changed(&mut self) -> Vec<Effect> {
        let active = self.screen == ScreenId::Settings
            && (self.owners.menu.is_some() || self.settings_scope.named());
        let section = self.owners.section();
        if active {
            self.close_setting();
            self.lifecycle_confirm = None;
        }
        self.owners = Owners::default();
        if active && self.connected_role.is_some() {
            self.open_owner_section(section).effects
        } else {
            Vec::new()
        }
    }

    pub(crate) fn refresh_owner_settings(&mut self) -> Vec<Effect> {
        self.open_owner_section(self.owners.section()).effects
    }

    fn save_settings_draft(&mut self) -> Vec<Effect> {
        if !self.can_edit_settings() || !self.owners.draft.loaded || self.is_in_maintenance() {
            self.notice = Some("These settings are read-only.".into());
            return Vec::new();
        }
        if let Some(reason) = self.leeway_lacks() {
            self.notice = Some(reason);
            return Vec::new();
        }
        let effects = match self.write_new_agent_profile() {
            Ok(effects) => effects,
            Err(error) => {
                self.notice = Some(error);
                return Vec::new();
            }
        };
        let draft = &self.owners.draft;
        let Some(target) = draft.target.clone() else {
            return effects;
        };
        if !draft.dirty {
            self.notice = Some("No changes to save.".into());
            return effects;
        }
        let (title, consequence) = match &target {
            Target::Owner(_) => (
                format!("Save defaults for {}", self.owners.label()),
                format!(
                    "Applies to {} and new registrations. Project overrides still apply.",
                    counted(self.owners.impact.len(), "project", "projects")
                ),
            ),
            Target::Project { name, .. } => (
                format!("Save exceptions for {name}"),
                "Updates .yunta/config.yaml for every registration using this checkout.".into(),
            ),
        };
        self.lifecycle_confirm = Some(LifecycleConfirm {
            title,
            consequence,
            effect: Effect::Settings(SettingsCall::Save {
                target,
                revision: draft.revision.clone(),
                source: draft.source.clone(),
            }),
        });
        effects
    }

    pub(crate) fn confirm_settings(&mut self, call: SettingsCall) -> UpdateOutcome {
        let owners = &mut self.owners;
        let valid = match &call {
            SettingsCall::Save {
                target,
                revision,
                source,
            } => {
                owners.draft.target.as_ref() == Some(target)
                    && owners.draft.revision == *revision
                    && owners.draft.source == *source
                    && self.can_edit_settings()
            }
            SettingsCall::Choose {
                target, expected, ..
            } => {
                owners.menu == Some(Menu::Delivery(target.clone()))
                    && owners
                        .delivery
                        .as_ref()
                        .is_some_and(|d| d.revision.as_ref() == Some(expected))
            }
            SettingsCall::Read { target, .. } if owners.draft.target.as_ref() == Some(target) => {
                self.notice = Some("Draft discarded.".into());
                owners.draft.dirty = false;
                owners.draft.fields = super::Fields::default();
                owners
                    .draft
                    .fields
                    .agent_profiles
                    .settings
                    .providers_read(&self.providers);
                return UpdateOutcome::handled(vec![self.read_settings_draft()]);
            }
            _ => false,
        };
        if !valid || self.is_in_maintenance() {
            self.notice = Some("Settings changed. Reload and review the change again.".into());
            return UpdateOutcome::handled(Vec::new());
        }
        self.owners.draft.saving = true;
        UpdateOutcome::handled(vec![Effect::Settings(call)])
    }

    pub(crate) fn accept_settings_source(
        &mut self,
        outcome: &EditorOutcome,
    ) -> Option<Vec<Effect>> {
        let (target, source, expected, error) = match outcome {
            EditorOutcome::Edited {
                target,
                source,
                expected_revision,
                ..
            } => (target, source, expected_revision, None),
            EditorOutcome::Failed {
                target,
                source,
                message,
                expected_revision,
                ..
            } => (target, source, expected_revision, Some(message.clone())),
            _ => return None,
        };
        let EditorTarget::Config { scope } = target else {
            return None;
        };
        if !scope.named() {
            return None;
        }
        if *scope != self.settings_scope
            || self.owners.menu.is_some()
            || self.owners.draft.revision != *expected
            || !self.can_edit_settings()
        {
            return Some(Vec::new());
        }
        let draft = &mut self.owners.draft;
        draft.source.clone_from(source);
        draft.dirty = true;
        self.notice = error.or_else(|| Some("Draft updated. Press w to review and save.".into()));
        Some(draft.rebuild_fields(*scope, None).into_iter().collect())
    }

    pub(crate) fn owner_settings_key(&mut self, key: KeyEvent) -> Option<UpdateOutcome> {
        if self.editing_settings {
            return None;
        }
        let code = key.code;
        let owners = &self.owners;
        let menu = owners.menu.clone();
        let named = self.settings_scope.named();
        if owners.draft.saving && (named || menu.is_some()) {
            self.notice = Some("Saving settings…".into());
            return Some(UpdateOutcome::handled(Vec::new()));
        }
        match code {
            KeyCode::Char('A') => return Some(self.open_owner_section(Section::Agents)),
            KeyCode::Char('D') => return Some(self.open_owner_section(Section::Delivery)),
            KeyCode::Char('P') => return Some(self.open_owner_section(Section::Projects)),
            KeyCode::Char('H') => return Some(self.open_settings_scope(SettingsScope::Person)),
            KeyCode::Char('O') => {
                return Some(self.open_settings_scope(SettingsScope::Organization))
            }
            _ if menu.is_none() && !named => return None,
            _ => {}
        }
        if matches!(
            code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Char('k' | 'j' | 'g' | 'G')
        ) && menu.is_some()
        {
            self.settings_scroll = 0;
        }
        let mut effects = Vec::new();
        match code {
            KeyCode::Char('q') | KeyCode::Esc
                if code == KeyCode::Char('q')
                    || matches!(menu, Some(Menu::Owners(_)))
                    || self.choosing_takeover.is_some() =>
            {
                self.owners.menu = None;
                return None;
            }
            KeyCode::Esc => match menu {
                Some(Menu::Delivery(Target::Project { .. })) => self.show_projects(),
                None if self.settings_scope == SettingsScope::Registration => self.show_projects(),
                _ => self.owner_picker(self.owners.section()),
            },
            KeyCode::Tab | KeyCode::BackTab => self.owner_picker(self.owners.section()),
            KeyCode::Char('r') if menu.is_some() => {
                effects = if let Some(Menu::Delivery(target)) = menu {
                    self.open_delivery(target)
                } else {
                    self.refresh_owner_settings()
                };
            }
            KeyCode::Char('r') => {
                if let Some(target) = self
                    .owners
                    .draft
                    .target
                    .clone()
                    .filter(|_| self.owners.draft.has_settings_edits())
                {
                    self.lifecycle_confirm = Some(LifecycleConfirm {
                        title: "Discard this draft?".into(),
                        consequence: "Reloads only these settings and loses your unsaved edits."
                            .into(),
                        effect: Effect::Settings(SettingsCall::Read { target, id: 0 }),
                    });
                } else {
                    effects.push(self.read_settings_draft());
                }
            }
            KeyCode::Char('w') if menu.is_none() => effects = self.save_settings_draft(),
            KeyCode::Char('I' | 'M') if menu.is_none() => {
                self.notice =
                    Some("Use the current project's settings for setup and migrations.".into());
            }
            _ if menu.is_none() => return None,
            KeyCode::Char('d') if !matches!(menu, Some(Menu::Projects)) => {}
            KeyCode::Enter | KeyCode::Char('d') if !owners.loading => match menu? {
                Menu::Owners(section) => effects = self.open_group(section),
                Menu::Projects => {
                    if let Some(target) = owners.target() {
                        effects = if code == KeyCode::Char('d') {
                            self.open_delivery(target)
                        } else {
                            self.edit_named_settings(target)
                        };
                    }
                }
                Menu::Delivery(_) => self.review_delivery(),
            },
            KeyCode::Up | KeyCode::Char('k') => {
                self.owners.cursor = owners.cursor.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.owners.cursor = (owners.cursor + 1).min(owners.count().saturating_sub(1))
            }
            KeyCode::Home | KeyCode::Char('g') => self.owners.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => {
                self.owners.cursor = owners.count().saturating_sub(1)
            }
            KeyCode::PageUp => self.settings_scroll = self.settings_scroll.saturating_sub(8),
            KeyCode::PageDown => self.settings_scroll = self.settings_scroll.saturating_add(8),
            KeyCode::Char(c @ '1'..='8') => return Some(self.jump_cockpit_screen(c)),
            _ => {}
        }
        Some(UpdateOutcome::handled(effects))
    }

    pub(crate) fn settings_answer(
        &mut self,
        call: SettingsCall,
        answer: Result<Value, ProtocolError>,
    ) -> Vec<Effect> {
        let failure =
            |error: ProtocolError| yunta_render::views::present_error(&error).inline_text();
        let owners = &mut self.owners;
        match call {
            SettingsCall::List(id) if id == owners.ticket => {
                let Some(Menu::Owners(section)) = owners.menu else {
                    return Vec::new();
                };
                owners.loading = false;
                let directory = match decode::<SettingsDirectory>(answer) {
                    Ok(value) => value,
                    Err(err) => {
                        owners.message = Some(failure(err));
                        return Vec::new();
                    }
                };
                owners.groups = directory.items;
                if let Some(name) = owners.requested_project.take() {
                    let Some(group) = owners
                        .groups
                        .iter()
                        .find(|group| group.projects.contains(&name))
                    else {
                        owners.message = Some(format!("No access to settings for {name}."));
                        return Vec::new();
                    };
                    let owner = group.owner.clone();
                    owners.selected = Some(owner.clone());
                    return self.edit_named_settings(Target::Project { owner, name });
                }
                let chosen = owners
                    .groups
                    .iter()
                    .position(|g| Some(&g.owner) == owners.selected.as_ref());
                if owners.groups.len() == 1 || chosen.is_some() {
                    owners.cursor = chosen.unwrap_or_default();
                    return self.open_group(section);
                }
                owners.selected = None;
                owners.cursor = 0;
            }
            SettingsCall::Read { target, id }
                if owners.draft.target.as_ref() == Some(&target)
                    && owners.draft.latest_req_id == id
                    && !owners.draft.dirty =>
            {
                let loaded = match &target {
                    Target::Owner(owner) => {
                        decode::<SharedSettingsSource>(answer).and_then(|source| {
                            if owner != &source.owner {
                                return Err(wrong_target());
                            }
                            owners.impact = source.projects;
                            Ok((source.source, Some(source.revision.to_string())))
                        })
                    }
                    Target::Project { .. } => {
                        decode::<ConfigSourceView>(answer).and_then(|source| {
                            if source.scope != "project" {
                                return Err(wrong_target());
                            }
                            Ok((source.source, source.revision))
                        })
                    }
                };
                let draft = &mut owners.draft;
                let (source, revision) = match loaded {
                    Ok(loaded) => loaded,
                    Err(err) => {
                        draft.fields.error = Some(failure(err));
                        draft.loaded = false;
                        return Vec::new();
                    }
                };
                draft.source = source;
                draft.revision = revision;
                draft.loaded = true;
                if matches!(target, Target::Owner(_)) {
                    draft.fields.show_agent_profiles();
                }
                let mut effects: Vec<_> = draft
                    .rebuild_fields(target.scope(), None)
                    .into_iter()
                    .collect();
                effects.extend(self.open_awaited_list(target.scope(), false));
                return effects;
            }
            SettingsCall::Preview {
                target,
                source,
                generation,
            } if owners.draft.target.as_ref() == Some(&target)
                && owners.draft.fields.generation == generation
                && owners.draft.source == source =>
            {
                match decode::<ConfigForm>(answer) {
                    Ok(form) if form.source == source => {
                        owners.draft.fields.resolve(form);
                        return self.open_awaited_list(target.scope(), true);
                    }
                    Err(err) => owners.draft.fields.preview_error = Some(failure(err)),
                    _ => {}
                }
            }
            SettingsCall::Save {
                target,
                source,
                revision,
            } if owners.draft.target.as_ref() == Some(&target)
                && owners.draft.saving
                && owners.draft.revision == revision
                && owners.draft.source == source =>
            {
                owners.draft.saving = false;
                match acknowledged(answer) {
                    Ok(()) => {
                        owners.draft.dirty = false;
                        self.notice = Some("Saved. Reloading these settings.".into());
                        return vec![self.read_settings_draft()];
                    }
                    Err(err) => {
                        let message = if err.code == ErrorCode::Conflict {
                            "Settings changed. Your draft is intact. Press r to review a reload."
                                .into()
                        } else {
                            failure(err)
                        };
                        owners.draft.fields.error = Some(message);
                    }
                }
            }
            SettingsCall::Delivery { target, id }
                if id == owners.ticket && owners.menu == Some(Menu::Delivery(target.clone())) =>
            {
                owners.loading = false;
                match Delivery::read(&target, answer) {
                    Ok(delivery) => owners.delivery = Some(delivery),
                    Err(err) => owners.message = Some(failure(err)),
                }
            }
            SettingsCall::Choose {
                target, expected, ..
            } if owners.draft.saving
                && owners.menu == Some(Menu::Delivery(target.clone()))
                && owners
                    .delivery
                    .as_ref()
                    .is_some_and(|d| d.revision.as_ref() == Some(&expected)) =>
            {
                owners.draft.saving = false;
                match acknowledged(answer) {
                    Ok(()) => {
                        self.notice = Some("Delivery updated.".into());
                        return self.open_delivery(target);
                    }
                    Err(err) => {
                        owners.delivery = None;
                        owners.message = Some(format!("{} Press r to reload.", failure(err)));
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn open_delivery(&mut self, target: Target) -> Vec<Effect> {
        self.next_config_req_id += 1;
        let owners = &mut self.owners;
        owners.ticket = self.next_config_req_id;
        owners.menu = Some(Menu::Delivery(target.clone()));
        owners.loading = true;
        owners.delivery = None;
        owners.message = None;
        owners.cursor = 0;
        self.settings_scroll = 0;
        vec![Effect::Settings(SettingsCall::Delivery {
            target,
            id: owners.ticket,
        })]
    }

    fn review_delivery(&mut self) {
        let Some(Menu::Delivery(target)) = &self.owners.menu else {
            return;
        };
        let Some(delivery) = &self.owners.delivery else {
            return;
        };
        let Some(option) = delivery.options.get(self.owners.cursor) else {
            return;
        };
        let Some(expected) = &delivery.revision else {
            return;
        };
        if self.is_in_maintenance() {
            return;
        }
        let name = match target {
            Target::Owner(_) => self.owners.label(),
            Target::Project { name, .. } => name.clone(),
        };
        self.lifecycle_confirm = Some(LifecycleConfirm {
            title: format!("{} · {name}", option.title),
            consequence: option.consequence.clone(),
            effect: Effect::Settings(SettingsCall::Choose {
                target: target.clone(),
                expected: expected.clone(),
                choice: option.choice.clone(),
            }),
        });
    }
}

impl Target {
    fn scope(&self) -> SettingsScope {
        match self {
            Self::Owner(_) => SettingsScope::Shared,
            Self::Project { .. } => SettingsScope::Registration,
        }
    }
}

fn acknowledged(answer: Result<Value, ProtocolError>) -> Result<(), ProtocolError> {
    if decode::<AckResult>(answer)?.ok {
        Ok(())
    } else {
        Err(ProtocolError::internal(
            "The daemon has not confirmed this change. Review it before retrying.",
        ))
    }
}

pub(super) fn wrong_target() -> ProtocolError {
    ProtocolError::internal("The reply doesn't match these settings. Reload before editing.")
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(
    answer: Result<Value, ProtocolError>,
) -> Result<T, ProtocolError> {
    serde_json::from_value(answer?).map_err(|_| wrong_target())
}
