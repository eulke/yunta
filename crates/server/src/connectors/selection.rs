//! The owner chooses a provider. For each project the manager names an account,
//! pinned to the canonical checkout, Git origin and discovered source. A listener
//! and its incoming routes have no part in either decision.
//!
//! Provider choices require an authorized repository account, independent of Git.
//! Project settings and each operation resolve only the selected provider’s live grant.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use yunta_domain::config::ForgeConfig;
use yunta_domain::id::{BridgeName, Digest, ProjectId};
use yunta_domain::settings::SettingsOwner;
use yunta_engine::engine::{Engine, ProjectForge};
use yunta_protocol::connectors::{
    ConnectorProgram, ConnectorSource, DeliveryAccount, DeliveryProject, DeliverySource,
};
use yunta_protocol::error::ProtocolError;

use super::{Connection, Connectors, Dispatcher, Program, Registry, Review};

/// Changing host mode never gives the server a personal choice or vice versa.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct DeliveryChoices {
    personal: Option<Choice>,
    server: Option<Choice>,
    organizations: BTreeMap<String, Choice>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Disabled,
    Selected(BridgeName),
}

pub(crate) struct DeliverySelection {
    pub provider: Option<BridgeName>,
    pub source: DeliverySource,
    pub link: DeliveryLink,
    pub project: DeliveryProject,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryLink {
    NoRepository,
    Unlinked,
    Ambiguous,
    Available,
    PendingApproval,
    Connected { account: String },
}

impl Registry {
    pub(crate) fn set_delivery(&mut self, owner: &SettingsOwner, provider: Option<BridgeName>) {
        let choice = provider.map_or(Choice::Disabled, Choice::Selected);
        match owner {
            SettingsOwner::Personal {} => self.delivery.personal = Some(choice),
            SettingsOwner::Server {} => self.delivery.server = Some(choice),
            SettingsOwner::Organization { id } => {
                self.delivery.organizations.insert(id.clone(), choice);
            }
        }
    }

    pub(crate) fn selection(
        &self,
        owner: &SettingsOwner,
        config: Option<&ProjectForge>,
    ) -> (Option<BridgeName>, DeliverySource) {
        let choice = match owner {
            SettingsOwner::Personal {} => self.delivery.personal.as_ref(),
            SettingsOwner::Server {} => self.delivery.server.as_ref(),
            SettingsOwner::Organization { id } => self.delivery.organizations.get(id),
        };
        let (provider, source) = match choice {
            Some(Choice::Disabled) => (None, DeliverySource::Disabled),
            Some(Choice::Selected(name)) => (Some(name.clone()), DeliverySource::Selected),
            None => (None, DeliverySource::Unset),
        };
        if config.is_some_and(|c| c.project_disabled) {
            return (provider, DeliverySource::ProjectDisabled);
        }
        if let Some(config) =
            config.filter(|c| owner.organization().is_none() && c.trusted_explicit)
        {
            return match &config.config.connector {
                Some(name) => (Some(name.clone()), DeliverySource::Trusted),
                None => (None, DeliverySource::TrustedDisabled),
            };
        }
        (provider, source)
    }

    pub(super) fn delivery_provider(
        &self,
        owner: &SettingsOwner,
        config: &ProjectForge,
    ) -> Option<BridgeName> {
        let (provider, source) = self.selection(owner, Some(config));
        provider.filter(|_| source != DeliverySource::ProjectDisabled)
    }
}

/// A local path never leaves the host or enters the shared registry.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProjectRepository {
    root: Digest,
    id: ProjectId,
    pub name: String,
}

impl ProjectRepository {
    pub(crate) fn new(canonical_root: &Path, (id, name): (ProjectId, String)) -> Self {
        Self {
            root: Digest::of_bytes(canonical_root.as_os_str().as_encoded_bytes()),
            id,
            name,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProjectGrant {
    pub repository: ProjectRepository,
    pub source: String,
}

/// One connection can use a configured credential store in both host modes.
/// A grant without a host mode is only identifiable on an organization account.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ProjectGrants {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    projects: BTreeMap<String, ProjectGrant>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    personal_projects: BTreeMap<String, ProjectGrant>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    server_projects: BTreeMap<String, ProjectGrant>,
}

impl ProjectGrants {
    pub(super) fn for_owner(&self, owner: &SettingsOwner) -> &BTreeMap<String, ProjectGrant> {
        match owner {
            SettingsOwner::Personal {} => &self.personal_projects,
            SettingsOwner::Server {} => &self.server_projects,
            SettingsOwner::Organization { .. } => &self.projects,
        }
    }

    pub(super) fn for_owner_mut(
        &mut self,
        owner: &SettingsOwner,
    ) -> &mut BTreeMap<String, ProjectGrant> {
        match owner {
            SettingsOwner::Personal {} => &mut self.personal_projects,
            SettingsOwner::Server {} => &mut self.server_projects,
            SettingsOwner::Organization { .. } => &mut self.projects,
        }
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &ProjectGrant> {
        self.projects
            .values()
            .chain(self.personal_projects.values())
            .chain(self.server_projects.values())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.values().next().is_none()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeliveryProposal {
    pub owner: Option<SettingsOwner>,
    pub project: String,
    pub grant: ProjectGrant,
    /// Withdrawing just this proposal restores the account's approval.
    pub previous_approval: Option<String>,
}

impl Connection {
    pub(super) fn proposed_delivery(&self) -> Option<&DeliveryProposal> {
        match &self.review {
            Review::Pending { delivery, .. } => delivery.as_deref(),
            _ => None,
        }
    }
}

impl Registry {
    pub(crate) fn delivery_projects<'a>(
        &'a self,
        owner: &'a SettingsOwner,
    ) -> impl Iterator<Item = &'a str> {
        self.entries
            .values()
            .filter(|entry| entry.organization.as_deref() == owner.organization())
            .flat_map(|entry| {
                let pending = entry
                    .proposed_delivery()
                    .filter(|p| p.owner.as_ref() == Some(owner))
                    .map(|p| p.project.as_str());
                entry
                    .projects
                    .for_owner(owner)
                    .keys()
                    .map(String::as_str)
                    .chain(pending)
            })
    }

    fn project_grant(
        &self,
        owner: &SettingsOwner,
        provider: &BridgeName,
        project: &str,
    ) -> Option<(&Connection, &ProjectGrant)> {
        let mut grants = self.entries.values().filter_map(|entry| {
            if entry.organization.as_deref() != owner.organization() || &entry.provider != provider
            {
                return None;
            }
            Some((entry, entry.projects.for_owner(owner).get(project)?))
        });
        let grant = grants.next()?;
        grants.next().is_none().then_some(grant)
    }

    /// A port follows token renewals but never switches to another account or source.
    pub(super) fn grant_id(
        &self,
        owner: &SettingsOwner,
        provider: &BridgeName,
        project: &str,
    ) -> Option<Digest> {
        let (entry, grant) = self.project_grant(owner, provider, project)?;
        Some(Digest::of_bytes(
            &serde_json::to_vec(&(owner, &entry.id, grant)).ok()?,
        ))
    }
}

struct Repository<'a> {
    host: &'a str,
    name: &'a str,
    case_insensitive: bool,
}

impl<'a> Repository<'a> {
    fn from_source(source: &'a ConnectorSource, fact: &str) -> Option<Self> {
        Some(Self {
            host: source.repository_host.as_deref()?,
            name: source.facts.get(fact)?,
            case_insensitive: source.repository_case_insensitive,
        })
    }

    fn matches(&self, id: &ProjectId, name: &str) -> bool {
        // Only the path can vary in case. Rebuild the full identity from the
        // authorized host and Git's spelling, never from a submitted host.
        (self.name == name || self.case_insensitive && self.name.eq_ignore_ascii_case(name))
            && ForgeConfig::repository_id(self.host, name).as_ref() == Some(id)
    }
}

impl Connectors {
    /// Discovery can suggest a match before a route or a grant exists.
    pub(crate) fn source_matches_remote(
        &self,
        entry: &Connection,
        source: &ConnectorSource,
        remote: &(ProjectId, String),
    ) -> bool {
        self.program(&entry.provider)
            .ok()
            .and_then(|program| program.manifest.binding.as_ref())
            .and_then(|binding| Repository::from_source(source, &binding.fact))
            .is_some_and(|repo| repo.matches(&remote.0, &remote.1))
    }

    /// An account offers one choice only when discovery identifies a unique
    /// source. Neither the route map nor its listener bindings restrict this list.
    fn repository_match<'a>(
        &self,
        entry: &'a Connection,
        target: Option<&ProjectRepository>,
    ) -> Option<RepositoryMatch<'a>> {
        if !self.permits_account(entry) {
            return None;
        }
        self.program(&entry.provider)
            .ok()?
            .repository_match(entry, target)
    }
}

impl Program {
    /// A refreshed account can lose a source or find a different repository under its ID.
    pub(super) fn has_notice_grant(&self, entry: &Connection, source: &str) -> bool {
        entry.projects.values().any(|grant| {
            grant.source == source
                && matches!(self.repository_match(entry, Some(&grant.repository)),
                    Some(RepositoryMatch::Unique(found)) if found.source == source)
        })
    }

    fn repository_match<'a>(
        &self,
        entry: &'a Connection,
        target: Option<&ProjectRepository>,
    ) -> Option<RepositoryMatch<'a>> {
        let manifest = &self.manifest;
        let fact = &manifest.binding.as_ref()?.fact;
        if !manifest.forge || !manifest.per_source || entry.access.users.is_some() {
            return None;
        }
        let mut found = None;
        for source in &entry.policy.sources {
            let Some(repo) = Repository::from_source(source, fact) else {
                continue;
            };
            if !target.is_some_and(|t| repo.matches(&t.id, &t.name)) {
                if found.is_none() && ForgeConfig::repository_id(repo.host, repo.name).is_some() {
                    found = Some(RepositoryMatch::Unlinked);
                }
                continue;
            }
            if matches!(found, Some(RepositoryMatch::Unique(_)))
                || entry
                    .policy
                    .sources
                    .iter()
                    .filter(|s| s.id == source.id)
                    .count()
                    != 1
            {
                return Some(RepositoryMatch::Ambiguous);
            }
            found = Some(RepositoryMatch::Unique(MatchedSource {
                entry,
                source: &source.id,
                repository: repo.name,
            }));
        }
        found
    }
}

impl Connectors {
    pub(crate) fn project_grant(
        &self,
        entry: &Connection,
        target: &ProjectRepository,
    ) -> Option<ProjectGrant> {
        let RepositoryMatch::Unique(account) = self.repository_match(entry, Some(target))? else {
            return None;
        };
        Some(ProjectGrant {
            repository: target.clone(),
            source: account.source.to_owned(),
        })
    }

    pub(super) fn granted_source<'a>(
        &self,
        book: &'a Registry,
        owner: &SettingsOwner,
        provider: &BridgeName,
        project: &str,
        target: &ProjectRepository,
    ) -> Option<MatchedSource<'a>> {
        let (entry, grant) = book.project_grant(owner, provider, project)?;
        if &grant.repository != target {
            return None;
        }
        let RepositoryMatch::Unique(account) = self.repository_match(entry, Some(target))? else {
            return None;
        };
        (account.source == grant.source).then_some(account)
    }

    /// Organization IDs can be reused. Clear the dormant choice before a
    /// new owner can receive that ID, under the same directory writer lock.
    /// A host without an installer can still see a previous leader's choice.
    pub(crate) fn forget_delivery(&self, organization: &str) -> Result<(), ProtocolError> {
        if !self
            .registry()?
            .delivery
            .organizations
            .contains_key(organization)
        {
            return Ok(());
        }
        self.update(|book| {
            book.delivery.organizations.remove(organization);
            Ok(())
        })
    }
}

enum RepositoryMatch<'a> {
    Unlinked,
    Ambiguous,
    Unique(MatchedSource<'a>),
}

pub(super) struct MatchedSource<'a> {
    pub entry: &'a Connection,
    pub source: &'a str,
    pub repository: &'a str,
}

#[derive(Default)]
struct Options {
    accounts: Vec<DeliveryAccount>,
    duplicate: bool,
    pending: bool,
}

impl Options {
    fn unconfirmed(&self) -> DeliveryLink {
        match self.accounts.len() {
            1 => DeliveryLink::Available,
            0 if !self.duplicate => DeliveryLink::Unlinked,
            _ => DeliveryLink::Ambiguous,
        }
    }
}

impl Connectors {
    pub(crate) fn delivery_choices(
        &self,
        book: &Registry,
        owner: &SettingsOwner,
    ) -> Vec<ConnectorProgram> {
        book.entries
            .values()
            .filter(|entry| entry.organization.as_deref() == owner.organization())
            .filter(|entry| self.repository_match(entry, None).is_some())
            .map(|entry| entry.provider.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|provider| self.connector_program(provider))
            .collect()
    }
}

impl Dispatcher {
    pub(crate) fn delivery_selection(
        &self,
        book: &Registry,
        project: &str,
        owner: &SettingsOwner,
        config: &ProjectForge,
        repository: Option<&ProjectRepository>,
    ) -> DeliverySelection {
        let (provider, source) = book.selection(owner, Some(config));
        let selected = provider
            .as_ref()
            .filter(|_| source != DeliverySource::ProjectDisabled);
        let service = &self.connectors;
        let mut options = Options::default();
        let mut granted = false;
        for entry in book
            .entries
            .values()
            .filter(|e| e.organization.as_deref() == owner.organization())
        {
            let proposal = entry
                .proposed_delivery()
                .filter(|p| p.project == project && p.owner.as_ref() == Some(owner));
            granted |= proposal.is_some() || entry.projects.for_owner(owner).contains_key(project);
            if selected != Some(&entry.provider) {
                continue;
            }
            options.pending |= proposal.is_some_and(|p| Some(&p.grant.repository) == repository);
            match service.repository_match(entry, repository) {
                None | Some(RepositoryMatch::Unlinked) => {}
                Some(RepositoryMatch::Ambiguous) => options.duplicate = true,
                Some(RepositoryMatch::Unique(_)) => options.accounts.push(DeliveryAccount {
                    connection: entry.id.clone(),
                    account: entry.display_account().to_owned(),
                }),
            }
        }
        let link = match (repository, selected) {
            (None, _) => DeliveryLink::NoRepository,
            (_, None) => DeliveryLink::Unlinked,
            _ if options.pending => DeliveryLink::PendingApproval,
            (Some(repo), Some(name)) => {
                match service.granted_source(book, owner, name, project, repo) {
                    Some(grant) => DeliveryLink::Connected {
                        account: grant.entry.display_account().to_owned(),
                    },
                    None => options.unconfirmed(),
                }
            }
        };
        DeliverySelection {
            provider,
            source,
            link,
            project: DeliveryProject {
                accounts: options.accounts,
                requires_approval: service.limits().require_approval,
                granted,
            },
        }
    }

    /// A cached engine can outlive changes on another replica. Reuse it only
    /// for the same owner, provider and repository. Grant checks stay live.
    pub(crate) fn forge_selection_current(&self, project: &str, engine: &Engine) -> bool {
        if !self.connectors.enabled() {
            return true;
        }
        let port = engine.forge_port();
        let (Ok(owner), Ok(config), Ok(book)) = (
            self.delivery_owner(project),
            engine.read_project_forge_at(engine.project_root()),
            self.connectors.registry(),
        ) else {
            return port.connector().is_none();
        };
        let provider = book.delivery_provider(&owner, &config);
        match port.connector() {
            Some((name, repository)) => {
                port.organization() == owner.organization()
                    && provider.as_ref() == Some(name)
                    && port.grant_id() == book.grant_id(&owner, name, project).as_ref()
                    && engine
                        .cached_repository_origin(&config.config)
                        .is_some_and(|(id, path)| {
                            port.repository_id() == Some(&id) && path == repository
                        })
            }
            None => provider.is_none() || engine.cached_repository_origin(&config.config).is_none(),
        }
    }
}
