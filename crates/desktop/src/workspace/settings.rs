//! The directory says which projects a person may open. The owner's source
//! carries its own list for reviewing a change, which may include other projects.
//! All settings windows share one owner. A switch parks unsaved work under that
//! owner's identity and invalidates reads still in flight.

use super::*;
use yunta_domain::settings::SettingsOwner;
use yunta_protocol::settings::{SettingsDirectory, SettingsGroup, SharedSettingsSource};

#[derive(Default)]
pub(crate) struct Owners {
    pub delivery: delivery::Panel,
    pub groups: Vec<SettingsGroup>,
    active: Option<SettingsOwner>,
    pub error: Option<String>,
    pub loading: bool,
    pub loaded: bool,
    pub sequence: u64,
    pub(super) drafts: BTreeMap<String, ConfigScopeEditorState>,
}

impl Owners {
    pub fn current(&self) -> Option<&SettingsGroup> {
        let owner = self.active.as_ref()?;
        self.groups.iter().find(|group| &group.owner == owner)
    }

    pub fn managed(&self) -> Option<&SettingsOwner> {
        self.current()
            .filter(|group| group.can_manage)
            .map(|group| &group.owner)
    }

    /// The text editor keys all its drafts by layer and target.
    pub fn key(&self) -> Option<String> {
        self.active.as_ref().map(owner_key)
    }
}

fn owner_key(owner: &SettingsOwner) -> String {
    match owner {
        SettingsOwner::Personal {} => "personal".into(),
        SettingsOwner::Server {} => "server".into(),
        SettingsOwner::Organization { id } => format!("organization/{id}"),
    }
}

impl DesktopStore {
    pub(crate) fn install_directory(&mut self, directory: SettingsDirectory) {
        self.owners.loaded = true;
        let groups = directory.items;
        let selected = groups
            .iter()
            .find(|g| Some(&g.owner) == self.owners.active.as_ref());
        let selected = selected.or_else(|| {
            let project = self.config_project_name()?;
            groups.iter().find(|g| {
                self.active_settings_scope == ConfigScope::Project
                    && g.projects.iter().any(|name| name == project)
            })
        });
        let next = selected
            .or_else(|| groups.iter().find(|g| g.can_manage))
            .or_else(|| groups.first())
            .map(|group| group.owner.clone());
        self.owners.drafts.retain(|key, _| {
            groups
                .iter()
                .any(|group| group.can_manage && &owner_key(&group.owner) == key)
        });
        self.owners.groups = groups;
        self.owners.error = None;
        self.activate_owner(next);
    }

    pub(crate) fn select_owner(&mut self, owner: SettingsOwner) {
        if self.owners.groups.iter().any(|group| group.owner == owner) {
            self.activate_owner(Some(owner));
        }
    }

    /// A denied read or write withdraws access immediately, including a parked draft.
    pub(crate) fn deny_defaults(&mut self, owner: &str) {
        self.owners.drafts.remove(owner);
        if let Some(group) = self
            .owners
            .groups
            .iter_mut()
            .find(|g| owner_key(&g.owner) == owner)
        {
            group.can_manage = false;
        }
        if self.owners.key().as_deref() == Some(owner) {
            self.owners.delivery.close();
            self.bump_config_scope_seq(ConfigScope::Shared);
            self.config_editors.remove(&ConfigScope::Shared);
        }
    }

    fn activate_owner(&mut self, next: Option<SettingsOwner>) {
        let scope = ConfigScope::Shared;
        if next == self.owners.active && self.owners.managed().is_some() {
            return;
        }
        self.owners.delivery.close();
        self.bump_config_scope_seq(scope);
        if let Some(editor) = self.config_editors.remove(&scope) {
            if let Some(owner) = self.owners.managed() {
                if editor.is_dirty() || editor.saving || editor.conflict_notice.is_some() {
                    self.owners.drafts.insert(owner_key(owner), editor);
                }
            }
        }
        self.owners.active = next;
        self.owners.error = None;
        if let Some(key) = self.owners.key() {
            if let Some(editor) = self.owners.drafts.remove(&key) {
                self.config_editors.insert(scope, editor);
            }
        }
    }

    pub(crate) fn install_defaults(&mut self, source: SharedSettingsSource) {
        let scope = ConfigScope::Shared;
        if self.owners.managed() != Some(&source.owner) {
            return;
        }
        let mut editor = ConfigScopeEditorState::from_source_view(
            scope,
            ConfigSourceView {
                scope: scope.api_scope().into(),
                source: source.source,
                revision: Some(source.revision.to_string()),
            },
        );
        editor.affected_projects = source.projects;
        self.config_editors.insert(scope, editor);
        self.owners.error = None;
    }

    pub(super) fn preview_settings_owners(&mut self) {
        let Some(org) = self.workspace_admin.organizations.first() else {
            return;
        };
        let owner = SettingsOwner::Organization { id: org.id.clone() };
        let projects = org.projects.clone();
        self.install_directory(SettingsDirectory {
            items: vec![SettingsGroup {
                owner: owner.clone(),
                label: org.name.clone(),
                can_manage: true,
                projects: projects.clone(),
            }],
        });
        self.install_defaults(SharedSettingsSource {
            owner,
            projects,
            source: String::new(),
            revision: yunta_domain::id::Digest::example(),
        });
    }
}
