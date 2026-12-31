//! Access and project grants take effect only after any required second review.
//! Revocation first fences the account, then retries provider and store cleanup in order.

use std::collections::BTreeMap;

use yunta_domain::id::BridgeName;
use yunta_domain::settings::SettingsOwner;
use yunta_protocol::connectors::exchange::Grant;
use yunta_protocol::connectors::{
    ConnectorAccess, ConnectorAction, ConnectorAudit, ConnectorCatalog, ConnectorListener,
    ConnectorMode, ConnectorOptions, ConnectorPermissions, ConnectorScope, ConnectorSettings,
    ConnectorState, ProposedDelivery,
};
use yunta_protocol::error::ProtocolError;

use super::records::{Retirement, Stage};
use super::selection::{DeliveryProposal, ProjectGrant};
use super::{blocked, invalid, now_ms, Connection, Connectors, Registry, Review, Status};
use crate::dispatch::connector_routes::resolve_scope;

impl Connection {
    fn withdraw_project(&mut self, owner: &SettingsOwner, project: &str) -> bool {
        let mut changed = self.projects.for_owner_mut(owner).remove(project).is_some();
        if let Review::Pending { delivery, .. } = &mut self.review {
            if let Some(proposal) =
                delivery.take_if(|p| p.project == project && p.owner.as_ref() == Some(owner))
            {
                if let Some(by) = proposal.previous_approval {
                    self.review = Review::Approved { by };
                }
                changed = true;
            }
        }
        changed
    }

    fn enable_project(
        &mut self,
        actor: &str,
        owner: &SettingsOwner,
        project: &str,
        grant: ProjectGrant,
        requires_approval: bool,
    ) -> Result<(), ProtocolError> {
        if requires_approval {
            let Review::Approved { by } = &self.review else {
                return Err(blocked());
            };
            self.review = Review::Pending {
                by: actor.to_owned(),
                access: None,
                delivery: Some(Box::new(DeliveryProposal {
                    owner: Some(owner.clone()),
                    project: project.to_owned(),
                    grant,
                    previous_approval: Some(by.clone()),
                })),
            };
        } else {
            self.projects
                .for_owner_mut(owner)
                .insert(project.to_owned(), grant);
        }
        Ok(())
    }
}

impl Connectors {
    /// A replacement retires only this provider's previous grant. An explicit
    /// withdrawal covers the owner's other providers, including dormant grants.
    pub(crate) fn set_project_grant(
        &self,
        book: &mut Registry,
        owner: &SettingsOwner,
        project: &str,
        actor: &str,
        replacement: Option<(&BridgeName, ProjectGrant)>,
    ) -> Result<Vec<BridgeName>, ProtocolError> {
        let provider = match &replacement {
            Some((id, _)) => {
                let selected = book.get(id)?;
                if selected.organization.as_deref() != owner.organization() {
                    return Err(blocked());
                }
                Some(selected.provider.clone())
            }
            None => None,
        };
        let mut listeners = Vec::new();
        for entry in book.entries.values_mut().filter(|entry| {
            entry.organization.as_deref() == owner.organization()
                && provider.as_ref().is_none_or(|name| name == &entry.provider)
        }) {
            let selected = replacement.as_ref().filter(|(id, _)| *id == &entry.id);
            if selected.is_some_and(|(_, grant)| {
                entry.projects.for_owner(owner).get(project) == Some(grant)
            }) {
                continue;
            }
            let removed = entry.withdraw_project(owner, project);
            if let Some((_, grant)) = selected {
                entry.enable_project(
                    actor,
                    owner,
                    project,
                    grant.clone(),
                    self.limits().require_approval,
                )?;
            } else if !removed {
                continue;
            }
            entry.bump()?;
            // A missing package cannot block withdrawal. Keep only the ports still in use.
            if selected.is_none() && !self.programs.contains_key(&entry.provider) {
                entry.bindings.retain(|source, _| {
                    entry.policy.routes.contains_key(source)
                        || entry.projects.values().any(|grant| &grant.source == source)
                });
                continue;
            }
            self.rebind(entry)?;
            if !entry.removing() {
                listeners.push(entry.id.clone());
            }
        }
        Ok(listeners)
    }

    /// Consent is already committed. Refresh live listeners outside the writer
    /// lock, even when a different account in the same edit is unavailable.
    pub(crate) async fn refresh_delivery_listeners(&self, ids: Vec<BridgeName>) {
        if ids.is_empty() {
            return;
        }
        let (Ok(daemon), Ok(book)) = (self.require_leader(), self.registry()) else {
            return;
        };
        for id in ids {
            let Ok(entry) = book.get(&id) else { continue };
            if let Ok(program) = self.program(&entry.provider) {
                program.reconcile(&daemon, entry).await;
            }
        }
    }

    pub(crate) async fn state_and_listeners(
        &self,
        entry: &Connection,
    ) -> Result<(ConnectorState, Vec<ConnectorListener>), ProtocolError> {
        let program = self.program(&entry.provider)?;
        let (listeners, locked) = program.listeners(entry).await;
        let now = now_ms();
        let limits = self.limits();
        let state = match &entry.status {
            Status::Revoking | Status::Retiring => ConnectorState::Revoking,
            _ if entry.requester().is_some() => ConnectorState::AwaitingApproval,
            Status::Suspended => ConnectorState::Suspended,
            Status::Reconnect => ConnectorState::Reconnect,
            Status::Active
                if locked || self.store_name(entry.organization.as_deref()) == "Unavailable" =>
            {
                ConnectorState::Locked
            }
            Status::Active if !entry.within_limits(&limits, now) || now >= entry.expires_at_ms => {
                ConnectorState::Reconnect
            }
            Status::Active if entry.requires_review(&limits) => ConnectorState::Suspended,
            Status::Active if listeners.is_empty() => ConnectorState::Paused,
            Status::Active if self.permits(entry) && listeners.iter().all(|l| l.running) => {
                ConnectorState::Running
            }
            Status::Active => ConnectorState::Stopped,
        };
        Ok((state, listeners))
    }

    /// A pending proposal can outlive a project move or a change of host mode.
    /// Its destination belongs only to the owner that requested approval.
    fn proposal_owner<'a>(
        &self,
        proposal: &'a DeliveryProposal,
        organization: Option<&str>,
    ) -> Result<&'a SettingsOwner, ProtocolError> {
        let owner = proposal.owner.as_ref().ok_or_else(blocked)?;
        if owner.organization() != organization
            || self.require_leader()?.delivery_owner(&proposal.project)? != *owner
        {
            return Err(blocked());
        }
        Ok(owner)
    }

    pub(crate) async fn settings(
        &self,
        entry: &Connection,
        permissions: ConnectorPermissions,
    ) -> Result<ConnectorSettings, ProtocolError> {
        let (state, listeners) = self.state_and_listeners(entry).await?;
        let proposed_access = match &entry.review {
            Review::Pending { access, .. } if permissions.delegate || permissions.approve => {
                access.as_deref().cloned()
            }
            _ => None,
        };
        let proposed_delivery = entry
            .proposed_delivery()
            .filter(|_| permissions.delegate || permissions.approve)
            .filter(|p| {
                self.proposal_owner(p, entry.organization.as_deref())
                    .is_ok()
            })
            .map(|proposal| ProposedDelivery {
                project: proposal.project.clone(),
                repository: proposal.grant.repository.name.clone(),
            });
        Ok(ConnectorSettings {
            id: entry.id.clone(),
            revision: entry.revision,
            account: entry.display_account().to_owned(),
            state,
            policy: entry.policy.clone(),
            options: entry.options.clone(),
            listeners,
            access: (permissions.delegate || proposed_access.is_some())
                .then(|| entry.access.clone()),
            proposed_access,
            proposed_delivery,
            permissions,
            authentication: entry.authentication,
            authorized_at_ms: entry.authorized_at_ms,
            expires_at_ms: entry.expires_at_ms,
            requested_by: entry.requester().map(str::to_owned),
        })
    }

    pub(crate) fn configure(
        &self,
        entry: &mut Connection,
        actor: &str,
        routes: Option<BTreeMap<String, ConnectorScope>>,
        options: Option<ConnectorOptions>,
        catalog: &ConnectorCatalog,
    ) -> Result<(), ProtocolError> {
        let limits = self.limits();
        let program = self.program(&entry.provider)?;
        if entry.approval != program.approval() {
            return Err(blocked());
        }
        if routes.is_none() && options.is_none() {
            return Err(invalid("Supply links or connector settings."));
        }
        let declarations = &program.manifest.description.options;
        if let Some(values) = &options {
            if declarations.len() != values.len()
                || !declarations
                    .iter()
                    .all(|o| values.get(&o.key).is_some_and(|v| o.control.accepts(v)))
            {
                return Err(invalid(
                    "Choose one of the available values for each connector setting.",
                ));
            }
        }
        for (id, scope) in routes.iter().flatten() {
            if !entry.policy.sources.iter().any(|s| &s.id == id) {
                return Err(invalid(
                    "This source is unavailable. Refresh the connection and try again.",
                ));
            }
            if program.manifest.description.mode == ConnectorMode::Links
                && !matches!(scope, ConnectorScope::Projects(_))
            {
                return Err(invalid("Choose the projects for this source."));
            }
            if limits.forbid_all_projects && matches!(scope, ConnectorScope::All) {
                return Err(invalid(
                    "Organization policy requires specific projects or teams.",
                ));
            }
            if resolve_scope(catalog, scope)?.is_empty() {
                return Err(invalid(
                    "Choose at least one project for each source or remove the source.",
                ));
            }
        }
        if routes.as_ref().is_none_or(|v| v == &entry.policy.routes)
            && options.as_ref().is_none_or(|v| v == &entry.options)
        {
            return Ok(());
        }
        entry.bump()?;
        if let Some(routes) = routes {
            entry.policy.routes = routes;
        }
        if let Some(values) = options {
            entry.options = values;
        }
        entry.propose(actor, &limits)
    }

    pub(crate) fn delegate(
        &self,
        entry: &mut Connection,
        actor: &str,
        access: ConnectorAccess,
    ) -> Result<(), ProtocolError> {
        let effective = match &entry.review {
            Review::Pending {
                access: Some(held), ..
            } => held.as_ref(),
            _ => &entry.access,
        };
        if effective == &access {
            return Ok(());
        }
        entry.propose(actor, &self.limits())?;
        if let Review::Pending {
            access: proposed, ..
        } = &mut entry.review
        {
            *proposed = Some(Box::new(access));
        } else {
            entry.access = access;
        }
        entry.bump()
    }

    pub(crate) fn control(
        &self,
        entry: &mut Connection,
        actor: &str,
        permissions: ConnectorPermissions,
        action: ConnectorAction,
    ) -> Result<(), ProtocolError> {
        let limits = self.limits();
        match action {
            ConnectorAction::Suspend if permissions.manage && entry.status == Status::Active => {
                entry.status = Status::Suspended;
                entry.review = Review::Unreviewed;
            }
            ConnectorAction::Resume
                if permissions.manage
                    && entry.requester().is_none()
                    && (entry.status == Status::Suspended
                        || (entry.status == Status::Active && entry.requires_review(&limits))) =>
            {
                if !entry.within_limits(&limits, now_ms()) {
                    return Err(invalid(
                        "Update this connection to meet organization policy.",
                    ));
                }
                entry.status = Status::Active;
                entry.propose(actor, &limits)?;
            }
            ConnectorAction::Approve if permissions.approve => {
                if !entry.within_limits(&limits, now_ms()) {
                    return Err(invalid(
                        "Update this connection to meet organization policy.",
                    ));
                }
                let Review::Pending {
                    by,
                    access,
                    delivery,
                } = &mut entry.review
                else {
                    return Err(blocked());
                };
                if by == actor {
                    return Err(blocked());
                }
                if let Some(proposed) = access.take() {
                    entry.access = *proposed;
                }
                if let Some(proposed) = delivery.take() {
                    let owner = self.proposal_owner(&proposed, entry.organization.as_deref())?;
                    entry
                        .projects
                        .for_owner_mut(owner)
                        .insert(proposed.project, proposed.grant);
                }
                entry.review = Review::Approved {
                    by: actor.to_owned(),
                };
            }
            ConnectorAction::Reject if permissions.approve => {
                if entry.status == Status::Active {
                    entry.status = Status::Suspended;
                }
                entry.review = Review::Unreviewed;
            }
            ConnectorAction::Revoke if permissions.manage => {
                entry.review = Review::Unreviewed;
                if entry.removing() {
                    return Ok(());
                }
                entry.status = Status::Revoking;
            }
            _ => return Err(blocked()),
        }
        entry.bump()
    }

    pub(crate) async fn refresh(
        &self,
        entry: &Connection,
    ) -> Result<yunta_protocol::connectors::ConnectorDiscovery, ProtocolError> {
        if !self.allowed(&entry.provider, entry.organization.as_deref())
            || entry.removing()
            || !entry.within_limits(&self.limits(), now_ms())
        {
            return Err(blocked());
        }
        let grant = self.read_grant(&entry.secret()).await?;
        let found = self.program(&entry.provider)?.discover(&grant).await?;
        if found.account != entry.account {
            return Err(invalid("Reconnect to confirm the account change."));
        }
        Ok(found)
    }

    pub(crate) async fn changed(&self, id: &BridgeName) -> Result<(), ProtocolError> {
        let daemon = self.require_leader()?;
        let book = self.registry()?;
        let entry = book.get(id)?;
        let program = self.program(&entry.provider)?;
        if entry.removing() {
            program.stop(entry).await;
            self.finish_removal(entry).await?;
        } else {
            program.reconcile(&daemon, entry).await;
        }
        Ok(())
    }

    pub(super) async fn finish_removal(&self, entry: &Connection) -> Result<(), ProtocolError> {
        let program = self.program(&entry.provider)?;
        let _writer = program.writer.lock().await;
        let Some(current) = self.registry()?.entries.get(&entry.id).cloned() else {
            return Ok(());
        };
        if !current.removing() {
            return Err(blocked());
        }
        let secret = current.secret();
        if current.status == Status::Revoking {
            self.require_leader()?;
            let grant = self.read_grant(&secret).await?;
            program.revoke(&grant).await?;
            self.update(|registry| {
                let e = registry.entries.get_mut(&entry.id).ok_or_else(blocked)?;
                e.at(current.revision)?;
                e.status = Status::Retiring;
                Ok(())
            })?;
        }
        self.require_leader()?;
        self.retire(&secret).await?;
        self.update(|registry| {
            let stored = registry.get(&entry.id)?;
            if stored.status != Status::Retiring || stored.credential != secret.reference {
                return Err(blocked());
            }
            registry.entries.remove(&entry.id);
            registry.abandon(&entry.id);
            Ok(())
        })?;
        Ok(())
    }

    async fn revoke_unused(
        &self,
        provider: &BridgeName,
        active: Option<&Connection>,
        grant: &Grant,
    ) -> Result<(), ProtocolError> {
        let current = match active {
            Some(entry) => Some(self.read_grant(&entry.secret()).await?),
            None => None,
        };
        self.require_leader()?;
        self.program(provider)?
            .revoke_if_distinct(grant, current.as_ref())
            .await
    }

    pub(super) async fn discard_unsaved(
        &self,
        stage: &Stage,
        grant: &Grant,
    ) -> Result<(), ProtocolError> {
        let registry = self.registry()?;
        let secret = &stage.secret;
        let active = registry.entries.get(&secret.connection);
        let result = self
            .revoke_unused(&stage.secret.provider, active, grant)
            .await;
        let event = ConnectorAudit {
            provider: stage.secret.provider.clone(),
            organization: secret.organization.clone(),
            connection: Some(secret.connection.clone()),
            revision: active.map_or(0, |entry| entry.revision),
            action: "discard_grant".into(),
        };
        self.system_audit(event, result.as_ref().err()).await;
        result
    }

    async fn retire_previous(&self, item: &Retirement) -> Result<(), ProtocolError> {
        let program = self.program(&item.secret.provider)?;
        let _writer = program.writer.lock().await;
        self.require_leader()?;
        let registry = self.registry()?;
        if !registry.retired.contains(item) {
            return Ok(());
        }
        let secret = &item.secret;
        if item.revoke {
            match self.read_grant(secret).await {
                Ok(grant) if now_ms() < grant.expires_at_ms => {
                    self.revoke_unused(
                        &item.secret.provider,
                        registry.entries.get(&secret.connection),
                        &grant,
                    )
                    .await?;
                }
                Ok(_) => {}
                Err(error) if error.rule.as_deref() == Some(super::vault::MISSING) => {}
                Err(error) => return Err(error),
            }
            self.update(|book| {
                let pending = book
                    .retired
                    .iter_mut()
                    .find(|other| other.secret == *secret)
                    .ok_or_else(blocked)?;
                pending.revoke = false;
                Ok(())
            })?;
        }
        self.require_leader()?;
        self.retire(secret).await?;
        self.update(|book| {
            book.retired.retain(|other| other.secret != *secret);
            Ok(())
        })
    }

    pub(super) async fn cleanup(&self) {
        let Ok(registry) = self.registry() else {
            return;
        };
        for item in registry.retired {
            if self.require_leader().is_err() {
                return;
            }
            let result = self.retire_previous(&item).await;
            let event = ConnectorAudit {
                provider: item.secret.provider,
                organization: item.secret.organization,
                connection: Some(item.secret.connection),
                revision: item.revision,
                action: "retire_generation".into(),
            };
            self.system_audit(event, result.as_ref().err()).await;
        }
    }
}
