//! Only the creation target establishes the origin of a run. A later reference can name
//! the same run in another tool and must never transfer the right to read it.
//!
//! Workspace runs point to their work record. A plain installation has no such record, so
//! its admission pins a private account and source record before the first event is visible.
//! A retry can reuse that record without rewriting the identity of a run it joins.

use serde::{Deserialize, Serialize};
use yunta_domain::event::EventBody;
use yunta_domain::id::{BridgeName, Digest, RunId};
use yunta_domain::ingestion::{Facts, WorkItemEnvelope};
use yunta_domain::workspaces::Access;
use yunta_protocol::error::{ErrorCode, ProtocolError};

use super::super::bridges::calling_bridge;
use super::super::work::Caller;
use super::super::workspaces::{denied, permitted, storage_error, Catalog};
use super::{store_err, AuthContext, Dispatcher};

const PLAIN_ORIGIN: &str = "connector-origin:";

#[derive(Serialize, Deserialize)]
struct PlainOrigin {
    bridge: BridgeName,
    account: String,
    subject: String,
    facts: Facts,
}

impl Dispatcher {
    pub(in crate::dispatch) fn pin_plain_origin(
        &self,
        envelope: &mut WorkItemEnvelope,
        subject: &str,
    ) -> Result<(), ProtocolError> {
        let origin = PlainOrigin {
            bridge: envelope.source.bridge().ok_or_else(denied)?.clone(),
            account: envelope.trigger_actor.external_account_id.clone(),
            subject: subject.to_owned(),
            facts: envelope.payload.facts.clone(),
        };
        let digest = Digest::of_bytes(&serde_json::to_vec(&origin).map_err(storage_error)?);
        let stream = format!("{PLAIN_ORIGIN}{}", digest.hex());
        match self.append_record(&stream, 1, &origin) {
            Ok(()) => {}
            Err(error) if error.code == ErrorCode::Conflict => {
                self.plain_origin(&stream)?;
            }
            Err(error) => return Err(error),
        }
        envelope.target.work_item = Some(stream);
        Ok(())
    }

    fn plain_origin(&self, stream: &str) -> Result<PlainOrigin, ProtocolError> {
        let (_, body) = self
            .engine
            .store_arc()
            .workspace_head(stream)
            .map_err(store_err)?
            .ok_or_else(denied)?;
        let digest = Digest::of_bytes(body.as_bytes());
        if stream.strip_prefix(PLAIN_ORIGIN) != Some(digest.hex()) {
            return Err(denied());
        }
        serde_json::from_str(&body).map_err(storage_error)
    }

    /// A managed read requires both the original grant and the caller's current grant in
    /// this workspace. The listener itself can deliver updates under the original grant.
    /// Ordinary runs keep the normal project checks for external bridges.
    pub(in crate::dispatch) fn connector_run_project(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        id: &RunId,
        level: Access,
    ) -> Result<Option<String>, ProtocolError> {
        let bridge = match &auth.relayed {
            Some(by) => by.bridge.clone(),
            None => match calling_bridge(auth)? {
                Some(name) => name,
                None => return Ok(None),
            },
        };
        let routing = self.connectors.routing(&bridge)?;
        let ordinary = || {
            if routing.is_none() {
                Ok(None)
            } else {
                Err(denied())
            }
        };
        let (events, _) = self.engine.events_for_run_page(id, 0, Some(1))?;
        let Some(created) = events.into_iter().next() else {
            return ordinary();
        };
        let EventBody::RunCreated {
            target: Some(target),
            ..
        } = created.body
        else {
            return ordinary();
        };
        let no_origin = || {
            if let Some(name) = &created.actor.relayed_by {
                let name = BridgeName::parse(name).map_err(|_| denied())?;
                if self.connectors.managed(&name)? {
                    return Err(denied());
                }
            }
            ordinary()
        };
        let Some(item) = target.work_item.as_deref() else {
            return no_origin();
        };
        let project = &target.project_id;
        let targets = if let Some(workspace) = target.workspace.as_deref() {
            let Some(record) = self.record(item)? else {
                return no_origin();
            };
            if record.connector_account.is_some()
                && record.item.source.as_ref().and_then(|s| s.bridge()) != Some(&bridge)
            {
                return Err(denied());
            }
            let Some(targets) = record.live_connector_targets(self, catalog)? else {
                return ordinary();
            };
            // The consumer never receives the private run of the operation's owner.
            if record
                .handoff
                .as_ref()
                .is_some_and(|h| h.workspace == workspace && h.project == *project)
                && !(Caller {
                    auth,
                    workspace: Some(workspace),
                })
                .approves(catalog, &record)
            {
                return Err(denied());
            }
            if auth.relayed.is_some()
                && !permitted(
                    catalog.get(workspace)?,
                    auth,
                    project,
                    level.max(Access::Run),
                )
            {
                return Err(denied());
            }
            targets
        } else if item.starts_with(PLAIN_ORIGIN) {
            let origin = self.plain_origin(item)?;
            if origin.bridge != bridge
                || created.actor.id != origin.subject
                || created.actor.relayed_by.as_deref() != Some(bridge.as_str())
            {
                return Err(denied());
            }
            self.confirmed_targets(
                catalog,
                &bridge,
                &origin.account,
                &origin.subject,
                &origin.facts,
            )?
        } else {
            return no_origin();
        };
        let routing = routing.as_ref().ok_or_else(denied)?;
        if let Some(by) = &auth.relayed {
            catalog.check_connector_user(routing, &auth.actor_id)?;
            if self.engine.linked_subject(&bridge, &by.account)?.as_ref() != Some(&auth.actor_id) {
                return Err(denied());
            }
        }
        targets.check_listener(auth)?;
        if !targets.allows(target.workspace.as_deref(), project)
            || auth.project.as_ref().is_some_and(|bound| bound != project)
        {
            return Err(denied());
        }
        Ok(Some(target.project_id))
    }
}
