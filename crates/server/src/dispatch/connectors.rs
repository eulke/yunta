//! Only an unscoped host administrator installs programs. Each connection
//! belongs to one directory owner, and exposes only actions the viewer may take.

use super::connector_routes::resolve_scope;
use super::workspaces::{denied, Catalog};
use super::*;
use crate::auth::Transport;
use crate::connectors::{Completion, Connection, Registry};
use yunta_domain::id::BridgeName;
use yunta_protocol::connectors::*;

fn private_params<T: DeserializeOwned>(params: Value) -> Result<T, ProtocolError> {
    serde_json::from_value(params).map_err(|_| {
        ProtocolError::invalid(
            "connector_settings",
            "Check the connector fields and try again.",
        )
    })
}

impl Dispatcher {
    fn external_bridges(&self) -> Result<BTreeSet<BridgeName>, ProtocolError> {
        let now = now_epoch_ms();
        let mut external: BTreeSet<_> = self.known_bridges()?.1.into_keys().collect();
        for token in self.tokens.list()? {
            if token.role == Role::BridgeRelay
                && !token.revoked
                && token.expires_at_ms.is_none_or(|t| t > now)
            {
                if let Ok(name) = BridgeName::parse(&token.name) {
                    external.insert(name);
                }
            }
        }
        Ok(external)
    }

    fn connector_catalog_visible(
        &self,
        auth: &AuthContext,
        catalog: &Catalog,
        registry: &Registry,
        organization: Option<&str>,
    ) -> bool {
        catalog.connector_owner(auth, organization)
            || registry.entries.values().any(|entry| {
                entry.organization.as_deref() == organization
                    && catalog.connector_permissions(auth, entry).is_some()
            })
    }

    async fn connector_list(
        &self,
        auth: &AuthContext,
        scope: ConnectorListParams,
    ) -> Result<Answer, ProtocolError> {
        let service = &self.connectors;
        let supported = service.enabled();
        let can_install =
            supported && auth.transport == Transport::Protected && workspaces::manager(auth);
        let directory = self.catalog()?;
        let registry = service.registry()?;
        let visible = |organization| {
            supported && self.connector_catalog_visible(auth, &directory, &registry, organization)
        };
        let organizations: Vec<_> = directory
            .organizations
            .iter()
            .filter(|o| visible(Some(o.id.as_str())))
            .map(|o| ConnectorOrganization {
                id: o.id.clone(),
                name: o.name.clone(),
            })
            .collect();
        let organization = scope.organization.or_else(|| {
            if visible(None) {
                None
            } else {
                organizations.first().map(|o| o.id.clone())
            }
        });
        let owner = organization.as_deref();
        let show = visible(owner);
        if !show && owner.is_some() {
            return Err(denied());
        }
        let can_manage = supported && directory.connector_owner(auth, owner);
        let mut items = service.programs(&registry, &self.external_bridges()?, owner, can_install);
        if show {
            for entry in registry
                .entries
                .values()
                .filter(|e| e.organization == organization)
            {
                let Some(permissions) = directory.connector_permissions(auth, entry) else {
                    continue;
                };
                if let Some(item) = items
                    .iter_mut()
                    .find(|p| p.description.name == entry.provider)
                {
                    item.connections
                        .push(service.settings(entry, permissions).await?);
                }
            }
        }
        let limits = service.limits();
        to_val(ConnectorListResult {
            items,
            can_install,
            can_manage,
            supported,
            remote: self.is_remote_mode(),
            catalog: if show {
                self.connector_catalog(owner)?
            } else {
                ConnectorCatalog::default()
            },
            store: if show {
                service.store_name(owner).into()
            } else {
                String::new()
            },
            organizations,
            organization,
            requires_approval: show && limits.require_approval,
            allows_all: !limits.forbid_all_projects,
            consent_redirect: show.then(|| service.consent_redirect()).flatten(),
        })
    }

    fn edit_connection(
        &self,
        auth: &AuthContext,
        id: &BridgeName,
        revision: u64,
        edit: impl FnOnce(&mut Connection, ConnectorPermissions, &Catalog) -> Result<(), ProtocolError>,
    ) -> Result<(), ProtocolError> {
        self.write_connectors(|registry| {
            let directory = self.catalog()?;
            let entry = registry.entries.get_mut(id).ok_or_else(denied)?;
            let permissions = directory
                .connector_permissions(auth, entry)
                .ok_or_else(denied)?;
            entry.at(revision)?;
            edit(entry, permissions, &directory)
        })
    }

    pub(super) async fn connector_method(
        &self,
        method: &str,
        params: Value,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let service = &self.connectors;
        if method == "connector.list" {
            let request = private_params(params)?;
            return self.connector_list(auth, request).await;
        }
        if method == "connector.project_sources" {
            return self.project_sources(auth, private_params(params)?).await;
        }
        if auth.transport != Transport::Protected || auth.project.is_some() {
            return Err(denied());
        }
        service.require_leader()?;
        let changed = match method {
            "connector.install" if workspaces::manager(auth) => {
                let change: ConnectorChange = private_params(params)?;
                let external = self.external_bridges()?.contains(&change.name);
                service.install(change, external).await?;
                None
            }
            "connector.remove" if workspaces::manager(auth) => {
                service.remove(private_params(params)?).await?;
                None
            }
            "connector.authorize" => {
                return to_val(
                    service
                        .authorize(auth, private_params(params)?, false)
                        .await?,
                )
            }
            "connector.complete" => {
                return match service.complete(auth, private_params(params)?)? {
                    Completion::Ready(request) => {
                        to_val(service.authorize(auth, request, true).await?)
                    }
                    Completion::Reply(reply) => to_val(reply),
                }
            }
            "connector.set_project_sources" => {
                let p: SetProjectSourcesParams = private_params(params)?;
                self.edit_connection(
                    auth,
                    &p.connection,
                    p.revision,
                    |entry, rights, directory| {
                        self.set_project_sources(
                            auth, entry, rights, directory, p.target, p.sources,
                        )
                    },
                )?;
                Some(p.connection)
            }
            "connector.configure" => {
                let p: ConnectorConfigureParams = private_params(params)?;
                self.edit_connection(auth, &p.connection, p.revision, |entry, rights, _| {
                    if (p.routes.is_some() && !rights.edit_routes)
                        || (p.options.is_some() && !rights.manage)
                        || entry.removing()
                        || !service.allowed(&entry.provider, entry.organization.as_deref())
                    {
                        return Err(denied());
                    }
                    let catalog = self.connector_catalog(entry.organization.as_deref())?;
                    service.configure(entry, &auth.actor_id, p.routes, p.options, &catalog)
                })?;
                Some(p.connection)
            }
            "connector.access" => {
                let p: ConnectorAccessParams = private_params(params)?;
                self.edit_connection(
                    auth,
                    &p.connection,
                    p.revision,
                    |entry, rights, directory| {
                        if !rights.delegate || entry.removing() {
                            return Err(denied());
                        }
                        directory
                            .check_connector_access(&p.access, entry.organization.as_deref())?;
                        service.delegate(entry, &auth.actor_id, p.access)
                    },
                )?;
                Some(p.connection)
            }
            "connector.control" => {
                let p: ConnectorControlParams = private_params(params)?;
                if p.action == ConnectorAction::Refresh {
                    let registry = service.registry()?;
                    let entry = registry.get(&p.connection)?;
                    if !self
                        .catalog()?
                        .connector_permissions(auth, entry)
                        .is_some_and(|p| p.edit_routes)
                    {
                        return Err(denied());
                    }
                    entry.at(p.revision)?;
                    let found = service.refresh(entry).await?;
                    self.edit_connection(auth, &p.connection, p.revision, |entry, rights, _| {
                        if !rights.edit_routes || entry.removing() {
                            return Err(denied());
                        }
                        if entry.policy.sources != found.sources {
                            entry.account_label = found.account_label;
                            entry.policy.sources = found.sources;
                            entry.bindings.retain(|s, _| {
                                s.is_empty()
                                    || entry.policy.sources.iter().any(|source| source.id == *s)
                            });
                            entry.propose(&auth.actor_id, &service.limits())?;
                            entry.bump()?;
                        }
                        Ok(())
                    })?;
                } else {
                    self.edit_connection(auth, &p.connection, p.revision, |entry, rights, _| {
                        service.control(entry, &auth.actor_id, rights, p.action)
                    })?;
                }
                Some(p.connection)
            }
            "connector.preview" => {
                let p: ConnectorPreviewParams = private_params(params)?;
                let owner = p.organization.as_deref();
                if !self.connector_catalog_visible(
                    auth,
                    &self.catalog()?,
                    &service.registry()?,
                    owner,
                ) {
                    return Err(denied());
                }
                let targets = resolve_scope(&self.connector_catalog(owner)?, &p.scope)?;
                return to_val(ConnectorPreviewResult { targets });
            }
            _ => return Err(denied()),
        };
        if let Some(id) = changed {
            service.changed(&id).await?;
        }
        to_val(AckResult {
            ok: true,
            detail: None,
        })
    }
}
