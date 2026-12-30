//! The shared control store contains routing metadata and opaque credential generations.
//! Staging precedes any irreversible exchange. A committed grant replaces its predecessor
//! and queues the old generation for retirement in the same conditional append.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use yunta_domain::id::BridgeName;
use yunta_domain::policy::ConnectorLimits;
use yunta_protocol::connectors::{
    ConnectorAccess, ConnectorAuthentication, ConnectorOptions, ConnectorPolicy, ConnectorScope,
};
use yunta_protocol::error::ProtocolError;
use zeroize::Zeroizing;

use super::selection::{DeliveryProposal, ProjectGrant};
use super::storage::Binding;
use super::vault::Reference;
use super::{blocked, conflict, random_id, storage_error, Connectors};
use yunta_protocol::connectors::exchange::Grant;

pub(super) const STREAM: &str = "connector-grants";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Registry {
    #[serde(skip)]
    revision: i64,
    #[serde(default)]
    pub(super) delivery: super::selection::DeliveryChoices,
    pub entries: BTreeMap<BridgeName, Connection>,
    pub staged: BTreeMap<BridgeName, Stage>,
    pub retired: Vec<Retirement>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Retirement {
    pub revoke: bool,
    pub secret: Secret,
    pub revision: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Connection {
    pub approval: Option<[u8; 32]>,
    pub id: BridgeName,
    pub provider: BridgeName,
    pub organization: Option<String>,
    pub revision: u64,
    pub account: String,
    pub account_label: Option<String>,
    pub authentication: ConnectorAuthentication,
    pub identity: String,
    /// A callback can represent several installations of one app.
    pub application: Option<String>,
    pub hook: String,
    pub authorized_at_ms: u64,
    pub expires_at_ms: u64,
    pub credential: Reference,
    pub policy: ConnectorPolicy,
    pub options: ConnectorOptions,
    pub access: ConnectorAccess,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, ProjectGrant>,
    pub bindings: BTreeMap<String, Binding>,
    pub status: Status,
    pub review: Review,
}

/// Only the effective access list authorizes a reviewer. A pending change cannot
/// appoint the person who approves it or grant early access to a credential.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Review {
    #[default]
    Unreviewed,
    Pending {
        by: String,
        access: Option<Box<ConnectorAccess>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<Box<DeliveryProposal>>,
    },
    Approved {
        by: String,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Active,
    Suspended,
    Reconnect,
    /// Stop admission before asking the provider to invalidate the token.
    Revoking,
    /// Remote revocation succeeds before local removal. A retry only removes the secret.
    Retiring,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Secret {
    pub provider: BridgeName,
    pub approval: Option<[u8; 32]>,
    pub organization: Option<String>,
    pub connection: BridgeName,
    pub reference: Reference,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Stage {
    pub secret: Secret,
    pub generation: String,
    pub kind: Intent,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Intent {
    Authorize,
    Renew,
}

impl Connection {
    pub(crate) fn display_account(&self) -> &str {
        self.account_label.as_deref().unwrap_or(&self.account)
    }

    pub fn secret(&self) -> Secret {
        Secret {
            provider: self.provider.clone(),
            approval: self.approval,
            connection: self.id.clone(),
            organization: self.organization.clone(),
            reference: self.credential.clone(),
        }
    }

    pub fn at(&self, revision: u64) -> Result<(), ProtocolError> {
        if self.revision == revision {
            Ok(())
        } else {
            Err(conflict())
        }
    }

    pub fn bump(&mut self) -> Result<(), ProtocolError> {
        self.revision = self.revision.checked_add(1).ok_or_else(storage_error)?;
        Ok(())
    }

    pub fn requester(&self) -> Option<&str> {
        match &self.review {
            Review::Pending { by, .. } => Some(by),
            _ => None,
        }
    }

    pub fn requires_review(&self, limits: &ConnectorLimits) -> bool {
        match self.review {
            Review::Unreviewed => limits.require_approval,
            Review::Pending { .. } => true,
            Review::Approved { .. } => false,
        }
    }

    pub fn propose(&mut self, actor: &str, limits: &ConnectorLimits) -> Result<(), ProtocolError> {
        if let Some(requester) = self.requester() {
            if requester != actor {
                return Err(super::invalid(
                    "Review the pending changes before editing this connection.",
                ));
            }
            if let Review::Pending {
                delivery: Some(proposed),
                ..
            } = &mut self.review
            {
                // Withdrawing the project proposal cannot approve a separate edit.
                proposed.previous_approval = None;
            }
        } else {
            self.review = if limits.require_approval {
                Review::Pending {
                    by: actor.to_owned(),
                    access: None,
                    delivery: None,
                }
            } else {
                Review::Unreviewed
            };
        }
        Ok(())
    }

    pub fn removing(&self) -> bool {
        matches!(self.status, Status::Revoking | Status::Retiring)
    }

    pub fn within_limits(&self, limits: &ConnectorLimits, now: u64) -> bool {
        limits.max_credential_age_days.is_none_or(|days| {
            now.saturating_sub(self.authorized_at_ms) < u64::from(days) * 86_400_000
        }) && (!limits.forbid_all_projects
            || !self
                .policy
                .routes
                .values()
                .any(|scope| matches!(scope, ConnectorScope::All)))
    }

    pub fn active(&self, limits: &ConnectorLimits, now: u64) -> bool {
        self.status == Status::Active
            && self.within_limits(limits, now)
            && now < self.expires_at_ms
            && !self.requires_review(limits)
    }
}

impl Registry {
    pub(crate) fn revision(&self) -> i64 {
        self.revision
    }

    pub fn get(&self, id: &BridgeName) -> Result<&Connection, ProtocolError> {
        self.entries.get(id).ok_or_else(blocked)
    }

    pub fn owns(&self, organization: &str) -> bool {
        self.entries
            .values()
            .any(|e| e.organization.as_deref() == Some(organization))
            || self
                .staged
                .values()
                .any(|s| s.secret.organization.as_deref() == Some(organization))
            || self
                .retired
                .iter()
                .any(|s| s.secret.organization.as_deref() == Some(organization))
    }

    fn packages(&self) -> impl Iterator<Item = (&BridgeName, Option<[u8; 32]>)> {
        let pending = self
            .staged
            .values()
            .map(|s| &s.secret)
            .chain(self.retired.iter().map(|r| &r.secret));
        self.entries
            .values()
            .map(|e| (&e.provider, e.approval))
            .chain(pending.map(|s| (&s.provider, s.approval)))
    }

    pub(super) fn accepts_package(
        &self,
        provider: &BridgeName,
        approval: Option<[u8; 32]>,
    ) -> bool {
        self.packages()
            .all(|(name, approved)| name != provider || approved == approval)
    }

    pub fn uses(&self, provider: &BridgeName) -> bool {
        self.packages().any(|(name, _)| name == provider)
    }

    pub fn abandon(&mut self, id: &BridgeName) {
        if let Some(stage) = self.staged.remove(id) {
            self.retired.push(Retirement {
                revoke: true,
                secret: stage.secret,
                revision: self.entries.get(id).map_or(0, |entry| entry.revision),
            });
        }
    }

    pub fn publish(&mut self, entry: Connection) -> Result<(), ProtocolError> {
        let stage = self.staged.remove(&entry.id).ok_or_else(conflict)?;
        if stage.secret != entry.secret() {
            return Err(conflict());
        }
        if let Some(previous) = self.entries.insert(entry.id.clone(), entry) {
            self.retired.push(Retirement {
                revoke: true,
                secret: previous.secret(),
                revision: previous.revision,
            });
        }
        Ok(())
    }
}

impl Connectors {
    pub(crate) fn registry(&self) -> Result<Registry, ProtocolError> {
        let head = self
            .store
            .workspace_head(STREAM)
            .map_err(|_| storage_error())?;
        let Some((revision, body)) = head else {
            return Ok(Registry::default());
        };
        let mut registry: Registry = serde_json::from_str(&body).map_err(|_| storage_error())?;
        registry.revision = revision;
        Ok(registry)
    }

    /// A new leader observes the predecessor's pending redemption before it can exchange a token.
    pub(crate) fn update<T>(
        &self,
        edit: impl FnOnce(&mut Registry) -> Result<T, ProtocolError>,
    ) -> Result<T, ProtocolError> {
        let _writer = self.changes.lock().map_err(|_| storage_error())?;
        let mut registry = self.registry()?;
        self.require_leader()?;
        let result = edit(&mut registry)?;
        let body = serde_json::to_string(&registry).map_err(|_| storage_error())?;
        let revision = registry.revision.checked_add(1).ok_or_else(storage_error)?;
        let status = self.require_leader()?.cluster_status();
        if status.leader_role != yunta_domain::cluster::LeaderRole::Active {
            return Err(blocked());
        }
        let term = status.leader_term.ok_or_else(blocked)?;
        if !self
            .store
            .append_leader_workspace_event(STREAM, revision, &body, &status.leader_id, term)
            .map_err(|_| storage_error())?
        {
            return Err(conflict());
        }
        Ok(result)
    }

    pub(super) fn stage(
        &self,
        id: &BridgeName,
        provider: &BridgeName,
        organization: Option<&str>,
        revision: Option<u64>,
        kind: Intent,
    ) -> Result<Stage, ProtocolError> {
        let generation = random_id()?;
        let stage = Stage {
            secret: Secret {
                provider: provider.clone(),
                approval: self.program(provider)?.approval(),
                organization: organization.map(str::to_owned),
                connection: id.clone(),
                reference: self
                    .credentials()?
                    .reference(organization, id.as_str(), &generation)?,
            },
            generation,
            kind,
        };
        self.update(|registry| {
            if !registry.accepts_package(provider, stage.secret.approval)
                || registry.entries.get(id).map(|e| e.revision) != revision
                || registry.staged.contains_key(id)
            {
                return Err(conflict());
            }
            registry.staged.insert(id.clone(), stage.clone());
            Ok(())
        })?;
        Ok(stage)
    }

    pub(super) async fn protect(&self, stage: &Stage, grant: &Grant) -> Result<(), ProtocolError> {
        let secret = &stage.secret;
        if self.credentials()?.reference(
            secret.organization.as_deref(),
            secret.connection.as_str(),
            &stage.generation,
        )? != secret.reference
        {
            return Err(storage_error());
        }
        let bytes = Zeroizing::new(serde_json::to_vec(grant).map_err(|_| storage_error())?);
        let write = self
            .credentials()?
            .put(
                secret.organization.as_deref(),
                secret.connection.as_str(),
                &stage.generation,
                &bytes,
            )
            .await;
        let reference = match write {
            Ok(reference) => reference,
            Err(error) => {
                // A lost acknowledgement can hide a successful renewal. Revoke only
                // when the grant cannot be promoted by a recovering leader.
                if stage.kind == Intent::Authorize
                    || self
                        .read_grant(secret)
                        .await
                        .is_err_and(|e| e.rule.as_deref() == Some(super::vault::MISSING))
                {
                    self.discard_unsaved(stage, grant).await?;
                }
                return Err(error);
            }
        };
        if reference != secret.reference {
            return Err(storage_error());
        }
        Ok(())
    }

    pub(super) async fn read_grant(&self, secret: &Secret) -> Result<Grant, ProtocolError> {
        if self.program(&secret.provider)?.approval() != secret.approval {
            return Err(blocked());
        }
        let bytes = self
            .credentials()?
            .read(
                secret.organization.as_deref(),
                secret.connection.as_str(),
                &secret.reference,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|_| storage_error())
    }

    pub(super) async fn retire(&self, secret: &Secret) -> Result<(), ProtocolError> {
        self.credentials()?
            .retire(
                secret.organization.as_deref(),
                secret.connection.as_str(),
                &secret.reference,
            )
            .await
    }
}
