//! One confirmed destination goes through the same admission path as a single request.
//! Only a ready workspace item for the exact reviewed project can take the start action.
//! An operation goes to its owner for approval. Even a ready followup only gets a receipt.

use yunta_bridge::domain::id::Digest;
use yunta_bridge::domain::ingestion::{AskedWork, WorkItemPayload, WorkItemTriggerActor};
use yunta_bridge::domain::workspaces::{
    WorkAction, WorkItem, WorkRespondParams, WorkStatus, WorkSubmitParams,
};
use yunta_bridge::protocol::connectors::ConnectorTarget;
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::{Bridge, DefaultPlace, Person};

use super::{target_key, Destination, Request};

fn unavailable() -> ProtocolError {
    ProtocolError::refused(
        "slack_destination",
        "This destination cannot take the request.",
    )
}

impl Request {
    pub(super) async fn send(
        &self,
        bridge: &Bridge,
        id: &Digest,
        target: &Destination,
        recovering: bool,
    ) -> Result<String, ProtocolError> {
        let key = target_key(id, target);
        let person = self.person(bridge);
        let (workspace, project) = match target {
            Destination::Workspace(workspace) => (workspace, None),
            Destination::Project(ConnectorTarget {
                workspace: Some(workspace),
                project,
            }) => (workspace, Some(project)),
            Destination::Project(ConnectorTarget {
                workspace: None,
                project,
            }) => {
                return self.ingest(&person, &key, project, recovering).await;
            }
        };
        let wanted = WorkSubmitParams {
            idempotency_key: bridge.reference(key.hex()),
            workspace: Some(workspace.clone()),
            project: project.cloned(),
            ..self.work.clone()
        };
        let mut item: WorkItem = person.call("work.submit", &wanted).await?;
        if item.workspace != *workspace
            || item.project != wanted.project
            || (!wanted.workflow.is_empty() && item.workflow != wanted.workflow)
        {
            return Err(unavailable());
        }
        if wanted.operation.is_some() {
            return Ok(item.id);
        }
        if item.status == WorkStatus::Ready && item.can_respond && item.run_id.is_none() {
            let start = WorkRespondParams {
                id: item.id,
                action: WorkAction::Start,
                project: None,
            };
            item = person.call("work.respond", &start).await?;
        }
        item.run_id
            .map(|run| run.to_string())
            .ok_or_else(unavailable)
    }

    async fn ingest(
        &self,
        person: &Person,
        key: &Digest,
        project: &str,
        recovering: bool,
    ) -> Result<String, ProtocolError> {
        let bridge = person.bridge();
        let work = &self.work;
        let asked = AskedWork {
            project: Some(project.to_owned()),
            workflow: (!work.workflow.is_empty()).then(|| work.workflow.clone()),
            words: Some(work.request.clone()),
            ..AskedWork::default()
        };
        let defaults = DefaultPlace {
            project: asked.project.clone(),
            workflow: asked.workflow.clone(),
        };
        let thing = format!("{}/{}", self.place.named(&self.delivery), key.hex());
        let payload = WorkItemPayload {
            title: work.request.clone(),
            facts: self.place.facts(),
            ..WorkItemPayload::default()
        };
        let mut envelope = bridge.work_item(thing, Some(key.hex()), &defaults, payload);
        envelope.trigger_actor = WorkItemTriggerActor {
            external_account_id: person.account().to_owned(),
            trusted: false,
        };
        envelope.asked = Some(asked);
        if recovering {
            let prior = person.runs_of([envelope.fingerprint.clone()]).await?;
            if let Some(run) = prior.first() {
                return Ok(run.id.to_string());
            }
        }
        let answer = bridge.submit(envelope).await?;
        let [run] = answer.runs.as_slice() else {
            return Err(answer
                .refused
                .into_iter()
                .next()
                .map_or_else(unavailable, |refused| refused.error));
        };
        if run.project != project || run.workspace.is_some() {
            return Err(unavailable());
        }
        Ok(run.run_id.to_string())
    }
}
