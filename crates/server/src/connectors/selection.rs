//! Delivery has two independent decisions. The owner selects one program, while
//! a project needs exactly one authorized source for its repository. Losing a
//! source can block delivery, but can never elect a replacement program.
//!
//! Settings and the operation pipe use the same live grants. Neither an
//! individual credential nor a listener alone can authorize unattended work.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use yunta_domain::config::ForgeConfig;
use yunta_domain::id::{BridgeName, ProjectId};
use yunta_engine::engine::{Engine, ProjectForge};
use yunta_protocol::connectors::{
    ConnectorCatalog, ConnectorScope, ConnectorSource, DeliverySource,
};
use yunta_protocol::error::ProtocolError;

use super::{Connection, Connectors, Dispatcher, Registry};
use crate::dispatch::connector_routes::resolve_scope;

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
    Automatic(BridgeName),
    Selected(BridgeName),
}

pub(crate) struct DeliverySelection {
    pub provider: Option<BridgeName>,
    pub source: DeliverySource,
    pub choices: BTreeMap<BridgeName, DeliveryLink>,
    pub link: DeliveryLink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryLink {
    NoRepository,
    Unlinked,
    Ambiguous,
    Connected { account: String },
}

impl Registry {
    fn choice(&self, organization: Option<&str>) -> Option<&Choice> {
        let choices = self.delivery.as_ref()?;
        match organization {
            None => choices.standalone.as_ref(),
            Some(id) => choices.organizations.get(id),
        }
    }

    fn remember(&mut self, organization: Option<&str>, choice: Choice) {
        let choices = self.delivery.get_or_insert_with(DeliveryChoices::default);
        match organization {
            None => choices.standalone = Some(choice),
            Some(id) => {
                choices.organizations.insert(id.to_owned(), choice);
            }
        }
    }

    pub(crate) fn set_delivery(
        &mut self,
        organization: Option<&str>,
        provider: Option<BridgeName>,
    ) {
        self.remember(
            organization,
            provider.map_or(Choice::Disabled, Choice::Selected),
        );
    }

    fn selection(
        &self,
        organization: Option<&str>,
        config: &ProjectForge,
    ) -> (Option<BridgeName>, DeliverySource) {
        let (provider, source) = match self.choice(organization) {
            Some(Choice::Disabled) => (None, DeliverySource::Disabled),
            Some(Choice::Automatic(name)) => (Some(name.clone()), DeliverySource::Automatic),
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

type ActiveLinks = BTreeMap<(BridgeName, String), (ProjectId, ConnectorScope)>;

struct RepositoryLink<'a> {
    source: &'a str,
    id: ProjectId,
    repository: Repository<'a>,
    scope: &'a ConnectorScope,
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

    fn repository_fact(&self, entry: &Connection) -> Option<&str> {
        let manifest = &self.program(&entry.provider).ok()?.manifest;
        let binding = manifest.binding.as_ref()?;
        (manifest.forge
            && manifest.per_source
            && entry.access.users.is_none()
            && self.permits(entry))
        .then_some(binding.fact.as_str())
    }

    /// A listener can continue routing work without a host declaration. Pull
    /// request access requires the same Git authority and repository path.
    fn repositories<'a>(
        &'a self,
        entry: &'a Connection,
    ) -> impl Iterator<Item = RepositoryLink<'a>> {
        let fact = self.repository_fact(entry);
        entry.policy.sources.iter().filter_map(move |source| {
            let scope = entry.policy.routes.get(&source.id)?;
            entry.bindings.get(&source.id)?;
            let repository = Repository::from_source(source, fact?)?;
            let id = ForgeConfig::repository_id(repository.host, repository.name)?;
            Some(RepositoryLink {
                source: &source.id,
                id,
                repository,
                scope,
            })
        })
    }

    /// A token rotation or unrelated edit also bumps the connection revision.
    /// Only newly usable links can trigger an automatic choice.
    pub(super) fn undecided_links(&self, book: &Registry) -> ActiveLinks {
        let mut links = BTreeMap::new();
        for entry in book
            .entries
            .values()
            .filter(|entry| book.choice(entry.organization.as_deref()).is_none())
        {
            for link in self.repositories(entry) {
                links.insert(
                    (entry.id.clone(), link.source.to_owned()),
                    (link.id, link.scope.clone()),
                );
            }
        }
        links
    }

    /// Organization IDs can be reused. Clear the dormant choice before a
    /// new owner can receive that ID, under the same directory writer lock.
    pub(crate) fn forget_delivery(&self, organization: &str) -> Result<(), ProtocolError> {
        if !self.enabled() || self.registry()?.choice(Some(organization)).is_none() {
            return Ok(());
        }
        self.update(|book| {
            if let Some(choices) = &mut book.delivery {
                choices.organizations.remove(organization);
            }
            Ok(())
        })
    }
}

pub(super) struct RepositoryTarget<'a> {
    /// Settings previews every program. A retained port is pinned to one.
    pub provider: Option<&'a BridgeName>,
    pub project: &'a str,
    pub id: &'a ProjectId,
    pub name: &'a str,
}

pub(super) struct AuthorizedSource<'a> {
    pub entry: &'a Connection,
    pub source: &'a str,
    pub repository: &'a str,
    pub matches: bool,
}

impl Dispatcher {
    /// Store the first unambiguous provider in the same append as its link.
    /// A revocation or suspension must not turn another program on.
    pub(super) fn select_initial_delivery(&self, book: &mut Registry, previous: &ActiveLinks) {
        book.delivery.get_or_insert_with(DeliveryChoices::default);
        let changed: BTreeSet<_> = self
            .connectors
            .undecided_links(book)
            .into_iter()
            .filter_map(|(key, value)| (previous.get(&key) != Some(&value)).then_some(key.0))
            .collect();
        let owners: BTreeSet<_> = changed
            .iter()
            .filter_map(|id| book.entries.get(id))
            .map(|entry| entry.organization.clone())
            .collect();
        for owner in owners {
            let organization = owner.as_deref();
            let Ok(catalog) = self.connector_catalog(organization) else {
                // A missing catalog cannot authorize a link or block its removal.
                continue;
            };
            let grants = self.delivery_grants(book, organization, &catalog, None);
            let Some(changed) = grants
                .iter()
                .map(|grant| grant.entry)
                .find(|entry| changed.contains(&entry.id))
            else {
                continue;
            };
            if grants
                .iter()
                .all(|grant| grant.entry.provider == changed.provider)
            {
                book.remember(organization, Choice::Automatic(changed.provider.clone()));
            }
        }
    }

    pub(crate) fn delivery_selection(
        &self,
        book: &Registry,
        project: &str,
        organization: Option<&str>,
        config: &ProjectForge,
        repository: Option<(&ProjectId, &str)>,
    ) -> Result<DeliverySelection, ProtocolError> {
        let (provider, source) = book.selection(organization, config);
        let catalog = self.connector_catalog(organization)?;
        let target = repository.map(|(id, name)| RepositoryTarget {
            provider: None,
            project,
            id,
            name,
        });
        let missing = if repository.is_some() {
            DeliveryLink::Unlinked
        } else {
            DeliveryLink::NoRepository
        };
        let mut choices = BTreeMap::new();
        for grant in self.delivery_grants(book, organization, &catalog, target) {
            let entry = grant.entry;
            let link = choices
                .entry(entry.provider.clone())
                .or_insert_with(|| missing.clone());
            if grant.matches {
                *link = match link {
                    DeliveryLink::Unlinked => DeliveryLink::Connected {
                        account: entry.display_account().to_owned(),
                    },
                    _ => DeliveryLink::Ambiguous,
                };
            }
        }
        let link = provider
            .as_ref()
            .and_then(|name| choices.get(name))
            .cloned()
            .unwrap_or(missing);
        Ok(DeliverySelection {
            provider,
            source,
            choices,
            link,
        })
    }

    /// For the picker, one live source is enough to offer a connection. For
    /// operations, count each exact source once even across several workspaces.
    pub(super) fn delivery_grants<'a>(
        &'a self,
        book: &'a Registry,
        organization: Option<&str>,
        catalog: &ConnectorCatalog,
        target: Option<RepositoryTarget<'_>>,
    ) -> Vec<AuthorizedSource<'a>> {
        let mut grants = Vec::new();
        let mut stale = BTreeSet::new();
        let only = target.as_ref().and_then(|repo| repo.provider);
        for entry in book.entries.values().filter(|entry| {
            entry.organization.as_deref() == organization
                && only.is_none_or(|provider| provider == &entry.provider)
        }) {
            for link in self.connectors.repositories(entry) {
                let selected = target
                    .as_ref()
                    .filter(|repo| link.repository.matches(repo.id, repo.name));
                if only.is_some() && selected.is_none() {
                    continue;
                }
                let targets = match resolve_scope(catalog, link.scope) {
                    Ok(targets) if !targets.is_empty() => targets,
                    Err(_) if selected.is_some() => {
                        stale.insert(&entry.provider);
                        continue;
                    }
                    _ => continue,
                };
                let matches = selected.is_some_and(|repo| {
                    targets.iter().any(|target| target.project == repo.project)
                });
                if only.is_none() || matches {
                    grants.push(AuthorizedSource {
                        entry,
                        source: link.source,
                        repository: link.repository.name,
                        matches,
                    });
                }
                if target.is_none() {
                    break;
                }
            }
        }
        // If a matching route loses a project or team, neither Settings nor
        // an operation can fall through to a different account for that repo.
        for grant in &mut grants {
            if stale.contains(&grant.entry.provider) {
                grant.matches = false;
            }
        }
        grants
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
