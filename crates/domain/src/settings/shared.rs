//! A registered project has one owner even when several workspaces include it.
//! The directory and the owner's defaults share a snapshot. A workflow never
//! chooses an owner, and no request inherits a caller's private credentials.

use std::collections::{BTreeMap, BTreeSet};

use crate::organizations::Organization;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Who shares defaults. A local socket on a server still uses its server settings.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SettingsOwner {
    Personal {},
    Server {},
    Organization { id: String },
}

impl SettingsOwner {
    #[must_use]
    pub const fn standalone(remote: bool) -> Self {
        if remote {
            Self::Server {}
        } else {
            Self::Personal {}
        }
    }

    #[must_use]
    pub fn for_project(organizations: &[Organization], project: &str, remote: bool) -> Self {
        owning_organization(organizations, project).map_or_else(
            || Self::standalone(remote),
            |org| Self::Organization { id: org.id.clone() },
        )
    }

    #[must_use]
    pub fn organization(&self) -> Option<&str> {
        match self {
            Self::Organization { id } => Some(id),
            Self::Personal {} | Self::Server {} => None,
        }
    }
}

/// Registration names distinguish projects that happen to share a checkout.
#[must_use]
pub fn owning_organization<'a>(
    organizations: &'a [Organization],
    project: &str,
) -> Option<&'a Organization> {
    organizations
        .iter()
        .find(|org| org.projects.iter().any(|p| p == project))
}

/// A launch takes both values from the same directory read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectDefaults {
    pub owner: SettingsOwner,
    pub generation: Option<u64>,
    pub source: String,
}

/// Private part of the directory. Editing organization membership never replaces these documents.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SharedSettings {
    personal: String,
    server: String,
    organizations: BTreeMap<String, String>,
    generations: BTreeMap<String, u64>,
}

impl SharedSettings {
    #[must_use]
    pub fn source(&self, owner: &SettingsOwner) -> &str {
        match owner {
            SettingsOwner::Personal {} => &self.personal,
            SettingsOwner::Server {} => &self.server,
            SettingsOwner::Organization { id } => {
                self.organizations.get(id).map_or("", String::as_str)
            }
        }
    }

    pub fn set(&mut self, owner: SettingsOwner, source: String) {
        match owner {
            SettingsOwner::Personal {} => self.personal = source,
            SettingsOwner::Server {} => self.server = source,
            SettingsOwner::Organization { id } => {
                if source.is_empty() {
                    self.organizations.remove(&id);
                } else {
                    self.organizations.insert(id, source);
                }
            }
        }
    }

    /// The creation revision stays stable when the owner changes its name or members.
    pub fn register(&mut self, organization: &Organization) {
        self.generations
            .insert(organization.id.clone(), organization.revision);
    }

    pub fn forget(&mut self, organization: &str) {
        self.generations.remove(organization);
        self.organizations.remove(organization);
    }

    #[must_use]
    pub fn for_project(
        &self,
        organizations: &[Organization],
        project: &str,
        remote: bool,
    ) -> ProjectDefaults {
        let owner = SettingsOwner::for_project(organizations, project, remote);
        let generation = owner
            .organization()
            .and_then(|id| self.generations.get(id).copied());
        ProjectDefaults {
            source: self.source(&owner).to_owned(),
            owner,
            generation,
        }
    }

    /// A damaged owner directory must never fall through to a standalone account.
    pub fn validate_directory(&self, organizations: &[Organization]) -> Result<(), &'static str> {
        let mut ids = BTreeSet::new();
        let mut projects = BTreeSet::new();
        for org in organizations {
            if !crate::organizations::is_valid_slug(&org.id)
                || !ids.insert(&org.id)
                || org.projects.iter().any(|project| !projects.insert(project))
            {
                return Err("Project ownership is ambiguous.");
            }
        }
        if !self
            .organizations
            .keys()
            .chain(self.generations.keys())
            .all(|id| ids.contains(id))
        {
            return Err("Settings reference a missing organization.");
        }
        Ok(())
    }
}

/// Validate every route an owner introduces, including indirect fallback models.
/// Private profiles and project files cannot supply missing dependencies.
pub fn validate_shared(
    source: &str,
    mut layers: Vec<crate::config::ConfigLayer>,
    policy: Option<&crate::policy::OrgPolicy>,
) -> Result<(), String> {
    use crate::config::{resolve_layers, ConfigScope};

    let (_, layer) = super::apply(source, ConfigScope::Shared, &[])?;
    let Some(shared) = layer else { return Ok(()) };
    let chat = shared.config.host.side_chat.agent_profile.iter();
    let assigned = shared
        .config
        .run
        .assignments
        .values()
        .map(|a| &a.agent_profile);
    let names = shared
        .config
        .run
        .agent_profiles
        .keys()
        .chain(chat)
        .chain(assigned);
    let roots = names.cloned().collect::<BTreeSet<_>>();
    layers.push(shared);
    let resolved = resolve_layers(&layers);
    for assignment in resolved.run.assignments.values() {
        if let Some(problem) = &assignment.problem {
            return Err(problem.clone());
        }
    }
    if let Some(missing) = roots
        .iter()
        .find(|name| !resolved.run.agent_profiles.contains_key(*name))
    {
        return Err(format!("Agent profile `{missing}` is unavailable."));
    }
    for (name, profile) in resolved.run.agent_profiles_from(&roots) {
        if let Some((message, _)) = profile.level_mistakes(&resolved.host.providers).next() {
            return Err(format!("Agent profile `{name}` cannot run. {message}"));
        }
        if let Some(missing) = profile
            .fallback_agent_profiles()
            .find(|next| !resolved.run.agent_profiles.contains_key(*next))
        {
            return Err(format!(
                "Agent profile `{name}` names unknown fallback `{missing}`."
            ));
        }
        let primary = (&profile.provider, profile.model.as_deref());
        let alternatives = profile
            .fallback_models()
            .map(|m| (&m.provider, Some(m.model.as_str())));
        for (provider, model) in std::iter::once(primary).chain(alternatives) {
            let bound = resolved
                .host
                .resolve_provider_config(provider)
                .map_err(|e| e.to_string())?;
            if let Some(policy) = policy {
                let id = bound.map_or(provider, |(id, _)| id);
                policy
                    .check_provider_and_model(id.as_str(), resolved.host.cli_of(id), model)
                    .map_err(|(_, problem)| problem)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
