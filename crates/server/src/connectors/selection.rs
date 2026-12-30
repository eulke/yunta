//! The owner chooses a provider. For each project the manager names an account,
//! pinned to the canonical checkout, Git origin and discovered source. A listener
//! and its incoming routes have no part in either decision.
//!
//! Settings and each operation resolve the same live grant. Only the editor can
//! suggest a provider, and only an explicit confirmation can persist it.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use yunta_domain::config::ForgeConfig;
use yunta_domain::id::{BridgeName, Digest, ProjectId};
use yunta_engine::engine::{Engine, ProjectForge};
use yunta_protocol::connectors::{
    ConnectorSource, DeliveryAccount, DeliveryProject, DeliverySource,
};
use yunta_protocol::error::ProtocolError;

use super::{Connection, Connectors, Dispatcher, Program, Registry, Review};

/// Separate slots prevent an organization ID from aliasing standalone settings.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct DeliveryChoices {
    standalone: Option<Choice>,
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
    pub choices: BTreeMap<BridgeName, DeliveryLink>,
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
    fn choice(&self, organization: Option<&str>) -> Option<&Choice> {
        match organization {
            None => self.delivery.standalone.as_ref(),
            Some(id) => self.delivery.organizations.get(id),
        }
    }

    pub(crate) fn set_delivery(
        &mut self,
        organization: Option<&str>,
        provider: Option<BridgeName>,
    ) {
        let choice = provider.map_or(Choice::Disabled, Choice::Selected);
        match organization {
            None => self.delivery.standalone = Some(choice),
            Some(id) => {
                self.delivery.organizations.insert(id.to_owned(), choice);
            }
        }
    }

    fn selection(
        &self,
        organization: Option<&str>,
        config: &ProjectForge,
    ) -> (Option<BridgeName>, DeliverySource) {
        let (provider, source) = match self.choice(organization) {
            Some(Choice::Disabled) => (None, DeliverySource::Disabled),
            Some(Choice::Selected(name)) => (Some(name.clone()), DeliverySource::Selected),
            None => (None, DeliverySource::Unset),
        };
        if config.project_disabled {
            return (provider, DeliverySource::ProjectDisabled);
        }
        if organization.is_none() && config.trusted_explicit {
            return match &config.config.connector {
                Some(name) => (Some(name.clone()), DeliverySource::Trusted),
                None => (None, DeliverySource::TrustedDisabled),
            };
        }
        (provider, source)
    }

    pub(super) fn delivery_provider(
        &self,
        organization: Option<&str>,
        config: &ProjectForge,
    ) -> Option<BridgeName> {
        let (provider, source) = self.selection(organization, config);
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeliveryProposal {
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
    fn project_grant(
        &self,
        organization: Option<&str>,
        provider: &BridgeName,
        project: &str,
    ) -> Option<(&Connection, &ProjectGrant)> {
        let mut grants = self.entries.values().filter_map(|entry| {
            if entry.organization.as_deref() != organization || &entry.provider != provider {
                return None;
            }
            Some((entry, entry.projects.get(project)?))
        });
        let grant = grants.next()?;
        grants.next().is_none().then_some(grant)
    }

    /// A port follows token renewals but never switches to another account or source.
    pub(super) fn grant_id(
        &self,
        organization: Option<&str>,
        provider: &BridgeName,
        project: &str,
    ) -> Option<Digest> {
        let (entry, grant) = self.project_grant(organization, provider, project)?;
        Some(Digest::of_bytes(
            &serde_json::to_vec(&(&entry.id, grant)).ok()?,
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
        organization: Option<&str>,
        provider: &BridgeName,
        project: &str,
        target: &ProjectRepository,
    ) -> Option<MatchedSource<'a>> {
        let (entry, grant) = book.project_grant(organization, provider, project)?;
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
    pub(crate) fn forget_delivery(&self, organization: &str) -> Result<(), ProtocolError> {
        if !self.enabled() || self.registry()?.choice(Some(organization)).is_none() {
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

impl Dispatcher {
    pub(crate) fn delivery_selection(
        &self,
        book: &Registry,
        project: &str,
        organization: Option<&str>,
        config: &ProjectForge,
        repository: Option<&ProjectRepository>,
    ) -> DeliverySelection {
        let (provider, source) = book.selection(organization, config);
        let service = &self.connectors;
        let mut available = BTreeMap::<BridgeName, Options>::new();
        let mut granted = false;
        for entry in book
            .entries
            .values()
            .filter(|e| e.organization.as_deref() == organization)
        {
            let proposal = entry.proposed_delivery().filter(|p| p.project == project);
            granted |= proposal.is_some() || entry.projects.contains_key(project);
            if proposal.is_some_and(|p| Some(&p.grant.repository) == repository) {
                available.entry(entry.provider.clone()).or_default().pending = true;
            }
            let Some(found) = service.repository_match(entry, repository) else {
                continue;
            };
            let options = available.entry(entry.provider.clone()).or_default();
            match found {
                RepositoryMatch::Unlinked => {}
                RepositoryMatch::Ambiguous => options.duplicate = true,
                RepositoryMatch::Unique(_) => options.accounts.push(DeliveryAccount {
                    connection: entry.id.clone(),
                    account: entry.display_account().to_owned(),
                }),
            }
        }

        let choices: BTreeMap<_, _> = available
            .iter()
            .map(|(name, options)| {
                let link = match repository {
                    None => DeliveryLink::NoRepository,
                    Some(_) if options.pending => DeliveryLink::PendingApproval,
                    Some(repo) => {
                        match service.granted_source(book, organization, name, project, repo) {
                            Some(grant) => DeliveryLink::Connected {
                                account: grant.entry.display_account().to_owned(),
                            },
                            None => options.unconfirmed(),
                        }
                    }
                };
                (name.clone(), link)
            })
            .collect();
        let missing = if repository.is_some() {
            DeliveryLink::Unlinked
        } else {
            DeliveryLink::NoRepository
        };
        let (chosen, link) = match source {
            DeliverySource::Unset => {
                // Removing a trusted selection can leave an explicit grant dormant.
                // A suggestion alone never makes that account active.
                let mut candidates = available.iter().filter(|(_, v)| !v.accounts.is_empty());
                match (candidates.next(), candidates.next()) {
                    (Some((name, options)), None) => (Some(name.clone()), options.unconfirmed()),
                    (None, _) if !available.values().any(|v| v.duplicate) => (None, missing),
                    _ => (None, DeliveryLink::Ambiguous),
                }
            }
            DeliverySource::Disabled
            | DeliverySource::ProjectDisabled
            | DeliverySource::TrustedDisabled => (None, missing),
            DeliverySource::Selected | DeliverySource::Trusted => {
                let link = provider
                    .as_ref()
                    .and_then(|name| choices.get(name))
                    .cloned()
                    .unwrap_or(missing);
                (provider.clone(), link)
            }
        };
        let accounts = chosen
            .as_ref()
            .and_then(|name| available.remove(name))
            .map(|options| options.accounts)
            .unwrap_or_default();
        DeliverySelection {
            provider,
            source,
            choices,
            link,
            project: DeliveryProject {
                provider: chosen.map(|name| service.connector_program(name)),
                accounts,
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
        let provider = book.delivery_provider(owner.as_deref(), &config);
        match port.connector() {
            Some((name, repository)) => {
                port.organization() == owner.as_deref()
                    && provider.as_ref() == Some(name)
                    && port.grant_id() == book.grant_id(owner.as_deref(), name, project).as_ref()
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
