//! Connector mappings limit where a request can go. They grant no access and start no work.
//! Settings and intake resolve the same workspace-qualified projects from the live directory.
//! Intake narrows its own catalog before asking the normal routing and grant checks for choices.
//! Confirmation reads the original source and account again, even when it comes from Yunta.

use std::collections::BTreeSet;

use serde_json::Value;
use yunta_domain::id::{BridgeName, Digest};
use yunta_domain::ingestion::{Fact, Facts};
use yunta_domain::workspaces::Access;
use yunta_protocol::connectors::{
    ConnectorCatalog, ConnectorChoicesParams, ConnectorChoicesResult, ConnectorPolicy,
    ConnectorScope, ConnectorTarget, ConnectorTeam,
};
use yunta_protocol::error::ProtocolError;

use super::routing::{project_required, trim_non_empty};
use super::workspaces::{denied, effective_access, Catalog};
use super::{parse_params, store_err, to_val, Answer, AuthContext, Dispatcher};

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
) -> Result<&'a ConnectorScope, ProtocolError> {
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
    policy.routes.get(&source.id).ok_or_else(denied)
}

/// The projects one source may reach, before applying the requester's grants.
pub(super) struct ConnectorTargets(Vec<ConnectorTarget>);

impl ConnectorTargets {
    fn permitted<'a>(
        &'a self,
        catalog: &'a Catalog,
        auth: &'a AuthContext,
    ) -> impl Iterator<Item = &'a ConnectorTarget> {
        self.0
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
        self.0
            .iter()
            .any(|target| target.workspace.as_deref() == workspace && target.project == project)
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

impl Dispatcher {
    pub(crate) fn connector_catalog(&self) -> Result<ConnectorCatalog, ProtocolError> {
        self.connector_catalog_for(&self.catalog()?)
    }

    fn connector_catalog_for(&self, catalog: &Catalog) -> Result<ConnectorCatalog, ProtocolError> {
        let registered = self.engine.store_arc().list_projects().map_err(store_err)?;
        let mut projects: BTreeSet<_> = registered.into_iter().map(|(id, _)| id).collect();
        projects.insert("default".to_owned());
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
    pub(super) fn connector_targets(
        &self,
        catalog: &Catalog,
        bridge: &BridgeName,
        facts: &Facts,
    ) -> Result<Option<ConnectorTargets>, ProtocolError> {
        let Some(scope) = self
            .connectors
            .read_policy(bridge, |policy| scope_of(policy, facts).cloned())?
        else {
            return Ok(None);
        };
        let targets = live_scope(&self.connector_catalog_for(catalog)?, &scope);
        Ok(Some(ConnectorTargets(targets)))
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
        if self.engine.linked_subject(bridge, account)?.as_deref() != Some(subject) {
            return Err(denied());
        }
        self.connector_targets(catalog, bridge, facts)?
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
        let allowed = self
            .connector_targets(&catalog, &by.bridge, &facts)?
            .ok_or_else(denied)?;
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
    ) -> Result<(Catalog, Option<&'a str>), ProtocolError> {
        let mut catalog = self.managed_catalog()?;
        if let Some(by) = &auth.relayed {
            if let Some(targets) = self.connector_targets(&catalog, &by.bridge, facts)? {
                targets.restrict(&mut catalog);
                return Ok((catalog, Some(&by.account)));
            }
        }
        Ok((catalog, None))
    }
}
