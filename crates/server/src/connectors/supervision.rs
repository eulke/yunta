//! The active host owns token refresh. A new leader can publish a completed
//! rotation from its sealed generation. It never retries an uncertain single-use grant.

use std::sync::Arc;
use std::time::Duration;

use yunta_domain::event::Surface;
use yunta_protocol::connectors::{ConnectorAudit, ConnectorAuthentication};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{AuditRecord, Role};

use super::records::{Intent, Stage};
use super::{blocked, now_ms, Connection, Connectors, Dispatcher, Status};
use yunta_protocol::connectors::exchange::Grant;

/// Renew with enough time for a slow vault and a restarted listener.
const REFRESH_WINDOW_MS: u64 = 5 * 60 * 1_000;

impl Connection {
    pub(crate) fn audit(&self, action: impl Into<String>) -> ConnectorAudit {
        ConnectorAudit {
            provider: self.provider.clone(),
            organization: self.organization.clone(),
            connection: Some(self.id.clone()),
            revision: self.revision,
            action: action.into(),
        }
    }
}

impl Connectors {
    pub(super) async fn system_audit(
        &self,
        connector: ConnectorAudit,
        failure: Option<&ProtocolError>,
    ) {
        let Ok(daemon) = self.require_leader() else {
            return;
        };
        let record = AuditRecord {
            seq: 0,
            timestamp_ms: jiff::Timestamp::now().as_millisecond(),
            actor_id: "engine".into(),
            relayed_by: None,
            role: Role::Admin,
            surface: Surface::Engine,
            method: format!("connector.{}", connector.action),
            allowed: failure.is_none(),
            error_code: failure.map(|e| e.code),
            rule: failure.and_then(|e| e.rule.as_deref().map(str::to_owned)),
            workspace: None,
            project: None,
            workflow: None,
            connector: Some(connector),
        };
        if !daemon.audit().record(record).await {
            tracing::warn!("Failed to record a connector maintenance operation");
        }
    }

    fn promote(&self, stage: &Stage, grant: &Grant) -> Result<(), ProtocolError> {
        self.update(|registry| {
            let mut current = registry.get(&stage.secret.connection)?.clone();
            if current.removing()
                || current.identity != grant.identity
                || current.application != grant.application
                || current.authentication
                    != self
                        .program(&current.provider)?
                        .manifest
                        .description
                        .authentication
            {
                return Err(blocked());
            }
            current.bump()?;
            current.expires_at_ms = grant.expires_at_ms;
            current.credential = stage.secret.reference.clone();
            registry.publish(current)
        })
    }

    fn interrupted(&self, stage: &Stage) -> Result<(), ProtocolError> {
        self.update(|registry| {
            let id = &stage.secret.connection;
            if registry
                .staged
                .get(id)
                .is_none_or(|s| s.secret != stage.secret)
            {
                return Err(blocked());
            }
            if stage.kind == Intent::Renew {
                if let Some(entry) = registry.entries.get_mut(id) {
                    if entry.authentication == ConnectorAuthentication::AuthorizationCode
                        && !entry.removing()
                    {
                        entry.status = Status::Reconnect;
                        entry.bump()?;
                    }
                }
            }
            registry.abandon(id);
            Ok(())
        })
    }

    async fn recover(&self, stage: &Stage) -> Result<(), ProtocolError> {
        // The program lock covers every live exchange. Once it is free, even a
        // cancelled task on this host leaves a recoverable journal entry.
        let program = self.program(&stage.secret.provider)?;
        let Ok(_writer) = program.writer.try_lock() else {
            return Ok(());
        };
        let registry = self.registry()?;
        if registry
            .staged
            .get(&stage.secret.connection)
            .is_none_or(|s| s.secret != stage.secret)
        {
            return Ok(());
        }
        if stage.kind == Intent::Renew {
            match self.read_grant(&stage.secret).await {
                Ok(grant) => return self.promote(stage, &grant),
                Err(error) if error.rule.as_deref() == Some(super::vault::MISSING) => {}
                Err(error) => return Err(error),
            }
        }
        self.interrupted(stage)
    }

    async fn renew(&self, entry: &Connection, now: u64) -> Result<(), ProtocolError> {
        let program = self.program(&entry.provider)?;
        let Ok(_writer) = program.writer.try_lock() else {
            return Ok(());
        };
        let grant = self.read_grant(&entry.secret()).await?;
        let stage = self.stage(
            &entry.id,
            &entry.provider,
            entry.organization.as_deref(),
            Some(entry.revision),
            Intent::Renew,
        )?;
        let renewed = match program.renew(&grant, now).await {
            Ok(grant) => grant,
            Err(error) => {
                self.interrupted(&stage)?;
                return Err(error);
            }
        };
        // A write can succeed even when its acknowledgement gets lost. Leave
        // the staged reference intact until recovery can read the new grant.
        self.protect(&stage, &renewed).await?;
        self.promote(&stage, &renewed)
    }

    pub(super) async fn reconcile_all(
        &self,
        daemon: &Arc<Dispatcher>,
        now: u64,
    ) -> Result<(), ProtocolError> {
        self.consent.expire(now);
        self.require_leader()?;
        let registry = self.registry()?;
        // An existing host can have links but no persisted choice yet. Initialize
        // once on the leader, even if nobody edits those links after startup.
        if registry.delivery.is_none() && !registry.entries.is_empty() {
            daemon.write_connectors(|_| Ok(()))?;
        }
        for stage in registry.staged.values() {
            if let Err(error) = self.recover(stage).await {
                let event = ConnectorAudit {
                    provider: stage.secret.provider.clone(),
                    organization: stage.secret.organization.clone(),
                    connection: Some(stage.secret.connection.clone()),
                    revision: registry
                        .entries
                        .get(&stage.secret.connection)
                        .map_or(0, |e| e.revision),
                    action: "recover".into(),
                };
                self.system_audit(event, Some(&error)).await;
            }
        }
        let registry = if registry.staged.is_empty() {
            registry
        } else {
            self.registry()?
        };
        for entry in registry.entries.values() {
            let program = self.program(&entry.provider)?;
            if entry.removing() {
                program.stop(&entry.id).await;
                let result = self.finish_removal(entry).await;
                self.system_audit(entry.audit("retire"), result.as_ref().err())
                    .await;
                continue;
            }
            if entry.status == Status::Active
                && !entry.requires_review(&self.limits())
                && program.installed()
                && !registry.staged.contains_key(&entry.id)
                && self.allowed(&entry.provider, entry.organization.as_deref())
                && entry.within_limits(&self.limits(), now)
                && entry.expires_at_ms <= now.saturating_add(REFRESH_WINDOW_MS)
            {
                let result = self.renew(entry, now).await;
                self.system_audit(entry.audit("renew"), result.as_ref().err())
                    .await;
            }
        }
        let latest = self.registry()?;
        for program in self.programs.values() {
            let mut live = program.children.lock().await;
            live.retain(|id, _| latest.entries.contains_key(id));
        }
        for entry in latest.entries.values() {
            self.program(&entry.provider)?
                .reconcile(daemon, entry)
                .await;
        }
        self.cleanup().await;
        Ok(())
    }

    async fn stop_all(&self) {
        for program in self.programs.values() {
            program.stop_all().await;
        }
    }
}

pub(crate) fn supervise(daemon: &Arc<Dispatcher>) -> tokio::task::JoinHandle<()> {
    let mut stop = daemon.subscribe_shutdown();
    let weak = Arc::downgrade(daemon);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = stop.recv() => break,
                _ = tick.tick() => {}
            }
            let Some(daemon) = weak.upgrade() else { return };
            if daemon
                .connectors
                .reconcile_all(&daemon, now_ms())
                .await
                .is_err()
            {
                daemon.connectors.stop_all().await;
            }
        }
        if let Some(daemon) = weak.upgrade() {
            daemon.connectors.stop_all().await;
        }
    })
}
