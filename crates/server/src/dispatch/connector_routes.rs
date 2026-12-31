//! Connector mappings limit where a request can go. They grant no access and start no work.
//! Settings and intake resolve the same workspace-qualified projects from the live directory.
//! Intake narrows its own catalog before asking the normal routing and grant checks for choices.
//! Confirmation reads the original source and account again, even when it comes from Yunta.
//! Rules name a provider. The connection name stays on every account, request and run.

use std::collections::BTreeSet;

use serde_json::Value;
use yunta_domain::id::{BridgeName, Digest};
use yunta_domain::ingestion::{Fact, Facts, WorkItemSource};
use yunta_domain::organizations::Principal;
use yunta_domain::workspaces::Access;
use yunta_protocol::connectors::{
    ConnectorCatalog, ConnectorChoicesParams, ConnectorChoicesResult, ConnectorPolicy,
    ConnectorScope, ConnectorTarget, ConnectorTeam,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Role;

use super::routing::{project_required, trim_non_empty};
use super::workspaces::{denied, effective_access, Catalog};
use super::{parse_params, store_err, to_val, Answer, AuthContext, Dispatcher};
use crate::auth::Transport;
use crate::connectors::Routing;

mod runs;

#[cfg(all(test, unix))]
mod tests;

/// Settings requires every selection to exist at save time.
pub(crate) fn resolve_scope(
    catalog: &ConnectorCatalog,
    scope: &ConnectorScope,
) -> Result<Vec<ConnectorTarget>, ProtocolError> {
    let current = match scope {
        ConnectorScope::All => true,
        ConnectorScope::Projects(projects) => projects.iter().all(|p| catalog.targets.contains(p)),
        ConnectorScope::Teams(ids) => ids
            .iter()
            .all(|id| catalog.teams.iter().any(|team| &team.id == id)),
    };
    if !current {
        return Err(ProtocolError::invalid(
            "connector_scope",
            "A selected team or project is unavailable. Refresh the destinations and try again.",
        ));
    }
    Ok(live_scope(catalog, scope))
}

/// Intake keeps the remaining destinations when a team or project disappears.
fn live_scope(catalog: &ConnectorCatalog, scope: &ConnectorScope) -> Vec<ConnectorTarget> {
    match scope {
        ConnectorScope::All => catalog.targets.clone(),
        ConnectorScope::Projects(projects) => catalog
            .targets
            .iter()
            .filter(|p| projects.contains(*p))
            .cloned()
            .collect(),
        ConnectorScope::Teams(ids) => catalog
            .teams
            .iter()
            .filter(|team| ids.contains(&team.id))
            .flat_map(|team| team.targets.iter())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect(),
    }
}

/// The facts of one provider source are exact scalar values. Routing globs and multi-valued
/// labels can describe an item but cannot identify where it comes from.
fn scope_of<'a>(
    policy: &'a ConnectorPolicy,
    facts: &Facts,
) -> Result<(&'a str, &'a ConnectorScope), ProtocolError> {
    let mut matching = policy.sources.iter().filter(|source| {
        !source.facts.is_empty()
            && source.facts.iter().all(|(wanted, value)| {
                facts.iter().any(|(name, fact)| {
                    name.as_str() == wanted && matches!(fact, Fact::One(given) if given == value)
                })
            })
    });
    let source = matching.next().ok_or_else(denied)?;
    if matching.next().is_some() {
        return Err(denied());
    }
    Ok((
        &source.id,
        policy.routes.get(&source.id).ok_or_else(denied)?,
    ))
}

/// A working copy for one request. Only rule matching uses `source`.
pub(super) struct RoutingCatalog<'a> {
    pub catalog: Catalog,
    pub source: WorkItemSource,
    pub account: Option<&'a str>,
}

/// The projects one source may reach, before applying the requester's grants.
pub(super) struct ConnectorTargets {
    pub provider: WorkItemSource,
    source: String,
    targets: Vec<ConnectorTarget>,
}

impl ConnectorTargets {
    fn permitted<'a>(
        &'a self,
        catalog: &'a Catalog,
        auth: &'a AuthContext,
    ) -> impl Iterator<Item = &'a ConnectorTarget> {
        self.targets
            .iter()
            .filter(|target| match target.workspace.as_deref() {
                None => auth
                    .project
                    .as_ref()
                    .is_none_or(|bound| bound == &target.project),
                Some(id) => catalog.get(id).is_ok_and(|workspace| {
                    effective_access(workspace, auth, &target.project)
                        .is_some_and(|access| access >= Access::Run)
                }),
            })
    }

    /// A command can omit its project when the source and grants leave exactly one.
    /// A program's fallback target cannot choose among the person's projects.
    pub(super) fn sole_project(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        workspace: Option<&str>,
    ) -> Result<String, ProtocolError> {
        let projects: BTreeSet<_> = self
            .permitted(catalog, auth)
            .filter(|target| workspace.is_none() || target.workspace.as_deref() == workspace)
            .map(|target| target.project.as_str())
            .collect();
        match projects.len() {
            0 => Err(denied()),
            1 => projects
                .first()
                .map(|id| (*id).to_owned())
                .ok_or_else(denied),
            _ => Err(project_required(projects)),
        }
    }

    pub(super) fn allows(&self, workspace: Option<&str>, project: &str) -> bool {
        self.targets
            .iter()
            .any(|target| target.workspace.as_deref() == workspace && target.project == project)
    }

    pub(super) fn allows_requester(
        &self,
        catalog: &Catalog,
        subject: &str,
        workspace: &str,
        project: &str,
    ) -> bool {
        let principal = Principal::Actor {
            id: subject,
            groups: &[],
        };
        self.allows(Some(workspace), project)
            && catalog.get(workspace).is_ok_and(|w| {
                w.grant(principal, project)
                    .is_some_and(|access| access >= Access::Run)
            })
    }

    /// A listener for a single source also stays within it on calls without facts.
    pub(super) fn check_listener(&self, auth: &AuthContext) -> Result<(), ProtocolError> {
        if let Transport::Connector {
            source: Some(id), ..
        } = &auth.transport
        {
            if *id != self.source {
                return Err(denied());
            }
        }
        Ok(())
    }

    pub(super) fn restrict(&self, catalog: &mut Catalog) {
        for workspace in &mut catalog.items {
            let allowed = |project: &str| self.allows(Some(&workspace.id), project);
            workspace.projects.retain(|project| allowed(project));
            workspace.operations.retain(|op| allowed(&op.project));
        }
        catalog
            .items
            .retain(|workspace| !workspace.projects.is_empty());
    }
}

impl Catalog {
    fn check_connector_owner(&self, organization: Option<&str>) -> Result<(), ProtocolError> {
        if organization.is_some_and(|id| !self.organizations.iter().any(|org| org.id == id)) {
            return Err(denied());
        }
        Ok(())
    }

    /// Linked accounts carry the Yunta subject alone, without any identity provider groups.
    pub(super) fn check_connector_user(
        &self,
        routing: &Routing,
        subject: &str,
    ) -> Result<(), ProtocolError> {
        let organization = routing.organization.as_deref();
        self.check_connector_owner(organization)?;
        let Some(users) = &routing.users else {
            return Ok(());
        };
        let person = AuthContext::remote_principal(subject.to_owned(), Role::Runner, None);
        let allowed = users.iter().any(|user| {
            self.connector_subject(user, organization) && self.subject_matches_auth(user, &person)
        });
        allowed.then_some(()).ok_or_else(denied)
    }
}

impl Dispatcher {
    pub(crate) fn connector_catalog(
        &self,
        organization: Option<&str>,
    ) -> Result<ConnectorCatalog, ProtocolError> {
        self.connector_catalog_for(&self.catalog()?, organization)
    }

    pub(super) fn connector_projects(
        &self,
        catalog: &Catalog,
        organization: Option<&str>,
    ) -> Result<BTreeSet<String>, ProtocolError> {
        catalog.check_connector_owner(organization)?;
        let registered = self.engine.store_arc().list_projects().map_err(store_err)?;
        Ok(registered
            .into_iter()
            .map(|(id, _)| id)
            // The host serves its default root even when no registration names it.
            .chain(std::iter::once("default".to_owned()))
            .filter(|id| catalog.owning_organization(id).map(|org| org.id.as_str()) == organization)
            .collect())
    }

    pub(super) fn connector_catalog_for(
        &self,
        catalog: &Catalog,
        organization: Option<&str>,
    ) -> Result<ConnectorCatalog, ProtocolError> {
        let projects = self.connector_projects(catalog, organization)?;
        let mut targets: Vec<_> = if catalog.revision == 0 {
            projects
                .into_iter()
                .map(|project| ConnectorTarget {
                    workspace: None,
                    project,
                })
                .collect()
        } else {
            catalog
                .items
                .iter()
                .filter(|workspace| workspace.organization.as_deref() == organization)
                .flat_map(|workspace| {
                    workspace
                        .projects
                        .iter()
                        .filter(|id| projects.contains(*id))
                        .map(|project| ConnectorTarget {
                            workspace: Some(workspace.id.clone()),
                            project: project.clone(),
                        })
                })
                .collect()
        };
        targets.sort();
        let teams = catalog
            .teams
            .iter()
            .filter(|team| Some(team.organization.as_str()) == organization)
            .map(|team| ConnectorTeam {
                id: team.id.clone(),
                name: team.name.clone(),
                targets: targets
                    .iter()
                    .filter(|target| team.projects.contains(&target.project))
                    .cloned()
                    .collect(),
            })
            .collect();
        Ok(ConnectorCatalog { targets, teams })
    }

    /// Only an external bridge has no policy. An unknown, paused or ambiguous source is refused.
    fn connector_targets(
        &self,
        catalog: &Catalog,
        bridge: &BridgeName,
        account: &str,
        subject: &str,
        facts: &Facts,
    ) -> Result<Option<ConnectorTargets>, ProtocolError> {
        let Some(routing) = self.connectors.routing(bridge)? else {
            return Ok(None);
        };
        if self.engine.linked_subject(bridge, account)?.as_deref() != Some(subject) {
            return Err(denied());
        }
        catalog.check_connector_user(&routing, subject)?;
        let (source, scope) = scope_of(&routing.policy, facts)?;
        let owned = self.connector_catalog_for(catalog, routing.organization.as_deref())?;
        Ok(Some(ConnectorTargets {
            provider: routing.provider.into(),
            source: source.to_owned(),
            targets: live_scope(&owned, scope),
        }))
    }

    /// A request from a managed bridge stays managed even if the operator removes the bridge.
    pub(super) fn confirmed_targets(
        &self,
        catalog: &Catalog,
        bridge: &BridgeName,
        account: &str,
        subject: &str,
        facts: &Facts,
    ) -> Result<ConnectorTargets, ProtocolError> {
        self.connector_targets(catalog, bridge, account, subject, facts)?
            .ok_or_else(denied)
    }

    /// A private view for a person asking through a managed bridge.
    pub(super) fn connector_choices(
        &self,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let ConnectorChoicesParams {
            facts,
            workflow,
            operation,
        } = parse_params(params)?;
        let by = auth.relayed.as_ref().ok_or_else(denied)?;
        let catalog = self.catalog()?;
        let allowed =
            self.confirmed_targets(&catalog, &by.bridge, &by.account, &auth.actor_id, &facts)?;
        allowed.check_listener(auth)?;
        let workflow = trim_non_empty(workflow.as_deref());
        let operation = trim_non_empty(operation.as_deref());
        let link = serde_json::json!([by.bridge, by.account, auth.actor_id]);
        let identity = Digest::of_bytes(link.to_string().as_bytes())
            .hex()
            .to_owned();
        let targets = allowed
            .permitted(&catalog, auth)
            .filter(|target| {
                operation.is_none_or(|name| {
                    target.workspace.as_deref().is_some_and(|workspace| {
                        catalog
                            .operation(workspace, name)
                            .is_ok_and(|(owner, op)| allowed.allows(Some(&owner.id), &op.project))
                    })
                })
            })
            .filter(|target| {
                workflow.is_none_or(|name| {
                    self.workflow_available(&target.project, name)
                        .unwrap_or(false)
                })
            })
            .cloned()
            .collect();
        to_val(ConnectorChoicesResult { identity, targets })
    }

    /// The working catalog for one workspace request, with the account to recheck on confirmation.
    pub(super) fn routing_catalog<'a>(
        &self,
        auth: &'a AuthContext,
        facts: &Facts,
    ) -> Result<RoutingCatalog<'a>, ProtocolError> {
        let mut catalog = self.managed_catalog()?;
        if let Some(by) = &auth.relayed {
            if let Some(targets) =
                self.connector_targets(&catalog, &by.bridge, &by.account, &auth.actor_id, facts)?
            {
                targets.check_listener(auth)?;
                targets.restrict(&mut catalog);
                return Ok(RoutingCatalog {
                    catalog,
                    source: targets.provider,
                    account: Some(&by.account),
                });
            }
        }
        Ok(RoutingCatalog {
            catalog,
            source: auth.source(),
            account: None,
        })
    }
}
