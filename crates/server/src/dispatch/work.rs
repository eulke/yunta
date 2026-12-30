//! Persist the requested destination before launching. A handoff exposes only its outcome
//! to the requester. Each side confirms its own run under its current grants.

use super::bridges::own_reference;
use super::connector_routes::ConnectorTargets;
use super::initiative_ops::{
    read_initiative_binding, save_initiative_binding, stage_reservation_key, DirectHandoffOutcome,
};
use super::routing::ResolvedWorkSubmit;
use super::workspaces::{conflict, denied, permitted, storage_error, Catalog};
use super::*;
use serde::{Deserialize, Serialize};
use yunta_domain::event::RunStatus;
use yunta_domain::id::Digest;
use yunta_domain::ingestion::{
    ContentTrust, Destination, IngestionInputBindings, WorkItemEnvelope, WorkItemPayload,
    WorkItemSource, WorkItemTarget,
};
use yunta_domain::initiative::{
    InitiativeSpec, InitiativeState, InitiativeView, FIRST_STAGE_VISIT,
};
use yunta_domain::workspaces::*;
use yunta_engine::engine::{OperationContractCheck, WorkToAdmit};
use yunta_protocol::methods::Role;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HistoryAudience {
    Shared,
    Requester,
    Owner,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredHistoryEvent {
    pub(super) revision: u64,
    #[serde(default)]
    pub(super) at_ms: Option<i64>,
    pub(super) status: WorkStatus,
    pub(super) kind: String,
    pub(super) audience: HistoryAudience,
    #[serde(default)]
    pub(super) actor: Option<String>,
    #[serde(default)]
    pub(super) summary: Option<String>,
    #[serde(default)]
    pub(super) project: Option<String>,
    #[serde(default)]
    pub(super) workflow: Option<String>,
    #[serde(default)]
    pub(super) operation: Option<String>,
    #[serde(default)]
    pub(super) stage_id: Option<String>,
    #[serde(default, alias = "attempt")]
    pub(super) visit: Option<u32>,
    #[serde(default)]
    pub(super) run_id: Option<RunId>,
    #[serde(default)]
    pub(super) initiative_id: Option<String>,
    #[serde(default)]
    pub(super) catalog_revision: Option<u64>,
}

pub(super) struct NewHistoryEvent {
    pub(super) at_ms: Option<i64>,
    pub(super) status: WorkStatus,
    pub(super) kind: &'static str,
    pub(super) audience: HistoryAudience,
    pub(super) actor: Option<String>,
    pub(super) summary: Option<String>,
    pub(super) project: Option<String>,
    pub(super) workflow: Option<String>,
    pub(super) operation: Option<String>,
    pub(super) stage_id: Option<String>,
    pub(super) visit: Option<u32>,
    pub(super) run_id: Option<RunId>,
    pub(super) initiative_id: Option<String>,
    pub(super) catalog_revision: i64,
}

impl NewHistoryEvent {
    pub(super) fn new(
        at_ms: i64,
        status: WorkStatus,
        kind: &'static str,
        audience: HistoryAudience,
        catalog_revision: i64,
    ) -> Self {
        Self {
            at_ms: Some(at_ms),
            status,
            kind,
            audience,
            actor: None,
            summary: None,
            project: None,
            workflow: None,
            operation: None,
            stage_id: None,
            visit: None,
            run_id: None,
            initiative_id: None,
            catalog_revision,
        }
    }
}

struct LaunchOptions<'a> {
    surface: Surface,
    record: &'a Record,
    input_map: &'a BTreeMap<String, String>,
    /// Only an operation runs for another team. It receives the contract inputs alone.
    visit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RelatedRunLink {
    pub(super) run_id: RunId,
    pub(super) project: String,
    pub(super) workflow: String,
    pub(super) relation: String,
    #[serde(default)]
    pub(super) stage_id: Option<String>,
    #[serde(default, alias = "attempt")]
    pub(super) visit: Option<u32>,
    pub(super) audience: HistoryAudience,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Handoff {
    pub(super) workspace: String,
    pub(super) project: String,
    pub(super) workflow: String,
    pub(super) responder: Option<String>,
    pub(super) run: Option<RunId>,
    #[serde(default)]
    pub(super) inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) declared_outputs: Vec<String>,
    #[serde(default)]
    pub(super) outputs: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) initiative_id: Option<String>,
    #[serde(default)]
    pub(super) stage_id: Option<String>,
    #[serde(default, alias = "attempt")]
    pub(super) visit: u32,
}

#[derive(Serialize, Deserialize)]
pub(super) struct InitiativeAdmission {
    pub(super) spec: Digest,
    pub(super) principal: AuthContext,
    pub(super) workspaces: BTreeMap<String, String>,
    pub(super) reserved: BTreeMap<String, RunId>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    /// The account of a managed connector. Its link and source scope must still hold at launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) connector_account: Option<String>,
    #[serde(default)]
    pub(super) initiative: Option<InitiativeAdmission>,
    pub(super) revision: i64,
    pub(super) catalog_revision: i64,
    pub(super) submitted: WorkSubmitParams,
    pub(super) item: WorkItem,
    pub(super) handoff: Option<Handoff>,
    #[serde(default)]
    pub(super) admission: Option<Digest>,
    #[serde(default)]
    pub(super) events: Vec<StoredHistoryEvent>,
    #[serde(default)]
    pub(super) related_runs: Vec<RelatedRunLink>,
}

/// Whoever asks about work items, in one workspace or in all of theirs.
#[derive(Clone, Copy)]
pub(super) struct Caller<'a> {
    pub(super) auth: &'a AuthContext,
    pub(super) workspace: Option<&'a str>,
}

impl Caller<'_> {
    fn is_requester(&self, record: &Record) -> bool {
        let item = &record.item;
        self.auth.actor_id == item.actor && self.workspace.is_none_or(|id| id == item.workspace)
    }

    pub(super) fn approves(&self, catalog: &Catalog, record: &Record) -> bool {
        let Some(h) = &record.handoff else {
            return false;
        };
        if self.auth.actor_id == record.item.actor
            || self.workspace.is_some_and(|id| id != h.workspace)
            || !matches!(self.auth.role, Role::Admin | Role::Approver)
        {
            return false;
        }
        let Ok((w, op)) = catalog.operation(
            &record.item.workspace,
            record.item.operation.as_deref().unwrap_or_default(),
        ) else {
            return false;
        };
        w.id == h.workspace
            && op.project == h.project
            && op.workflow == h.workflow
            && permitted(w, self.auth, &h.project, Access::Approve)
    }
}

impl Record {
    fn stream(&self) -> String {
        format!("item:{}", self.item.id)
    }

    pub(super) fn push_event(&mut self, event: NewHistoryEvent) {
        let next_rev = self.revision.saturating_add(1).unsigned_abs().max(1);
        self.events.push(StoredHistoryEvent {
            revision: next_rev,
            at_ms: event.at_ms,
            status: event.status,
            kind: event.kind.to_string(),
            audience: event.audience,
            actor: event.actor,
            summary: event.summary,
            project: event.project,
            workflow: event.workflow,
            operation: event.operation,
            stage_id: event.stage_id,
            visit: event.visit,
            run_id: event.run_id,
            initiative_id: event.initiative_id,
            catalog_revision: Some(event.catalog_revision.unsigned_abs()),
        });
    }

    pub(super) fn has_event_identity(&self, event: &NewHistoryEvent) -> bool {
        let target_visit = event.visit.unwrap_or(FIRST_STAGE_VISIT);
        self.events.iter().any(|existing| {
            existing.audience == event.audience
                && existing.kind == event.kind
                && existing.stage_id == event.stage_id
                && existing.operation == event.operation
                && existing.run_id == event.run_id
                && existing.initiative_id == event.initiative_id
                && existing.visit.unwrap_or(FIRST_STAGE_VISIT) == target_visit
        })
    }

    pub(super) fn push_event_once(&mut self, event: NewHistoryEvent) -> bool {
        if self.has_event_identity(&event) {
            return false;
        }
        self.push_event(event);
        true
    }

    pub(super) fn push_related_run_once(&mut self, link: RelatedRunLink) -> bool {
        if self
            .related_runs
            .iter()
            .any(|existing| existing.run_id == link.run_id)
        {
            return false;
        }
        self.related_runs.push(link);
        true
    }

    pub(super) fn has_terminal_operation_event(&self) -> bool {
        self.events.iter().any(|ev| {
            matches!(
                ev.kind.as_str(),
                "operation_succeeded"
                    | "operation_failed"
                    | "operation_revoked"
                    | "operation_declined"
            )
        })
    }

    pub(super) fn legacy_initial_events(&self) -> Vec<StoredHistoryEvent> {
        let mut out = Vec::new();
        let catalog_revision = Some(self.catalog_revision.unsigned_abs());
        let workflow = (!self.item.workflow.is_empty()).then(|| self.item.workflow.clone());
        let requester = if self.admission.is_some() {
            StoredHistoryEvent {
                revision: 1,
                at_ms: None,
                status: WorkStatus::Running,
                kind: "run_started".to_string(),
                audience: HistoryAudience::Requester,
                actor: Some(self.item.actor.clone()),
                summary: Some("Started direct workspace run.".to_string()),
                project: self.item.project.clone(),
                workflow,
                operation: None,
                stage_id: None,
                visit: None,
                run_id: self.item.run_id.clone(),
                initiative_id: None,
                catalog_revision,
            }
        } else if self.initiative.is_some() && self.submitted.idempotency_key.is_empty() {
            StoredHistoryEvent {
                revision: 1,
                at_ms: None,
                status: WorkStatus::Running,
                kind: "initiative_started".to_string(),
                audience: HistoryAudience::Requester,
                actor: Some(self.item.actor.clone()),
                summary: self
                    .item
                    .initiative_id
                    .as_ref()
                    .map(|id| format!("Started initiative `{id}`.")),
                project: None,
                workflow: None,
                operation: None,
                stage_id: None,
                visit: None,
                run_id: None,
                initiative_id: self.item.initiative_id.clone(),
                catalog_revision,
            }
        } else if self.submitted.idempotency_key.is_empty() && self.item.run_id.is_some() {
            StoredHistoryEvent {
                revision: 1,
                at_ms: None,
                status: WorkStatus::Running,
                kind: "ingested".to_string(),
                audience: HistoryAudience::Requester,
                actor: Some(self.item.actor.clone()),
                summary: self
                    .item
                    .source
                    .as_ref()
                    .map(|src| format!("Ingested from {src}.")),
                project: self.item.project.clone(),
                workflow,
                operation: None,
                stage_id: None,
                visit: None,
                run_id: self.item.run_id.clone(),
                initiative_id: None,
                catalog_revision,
            }
        } else {
            let selected_after_submit = self.events.iter().any(|ev| ev.kind == "project_selected")
                || (self.events.is_empty()
                    && self.revision == 2
                    && self.submitted.project.is_none()
                    && self.item.project.is_some()
                    && ((self.handoff.is_none() && self.item.status == WorkStatus::Ready)
                        || (self.handoff.is_some() && self.item.status == WorkStatus::Requested)));
            let initial_needs_selection =
                self.item.status == WorkStatus::NeedsSelection || selected_after_submit;
            let (status, project, summary) = if initial_needs_selection {
                (
                    WorkStatus::NeedsSelection,
                    None,
                    Some("Submitted request awaiting project selection.".to_string()),
                )
            } else if self.handoff.is_some() {
                (
                    WorkStatus::Requested,
                    self.submitted
                        .project
                        .clone()
                        .or_else(|| self.item.project.clone()),
                    Some(format!(
                        "Submitted request for published operation `{}`.",
                        self.item.operation.as_deref().unwrap_or_default()
                    )),
                )
            } else {
                (
                    WorkStatus::Ready,
                    self.submitted
                        .project
                        .clone()
                        .or_else(|| self.item.project.clone()),
                    Some("Submitted request ready to start.".to_string()),
                )
            };
            StoredHistoryEvent {
                revision: 1,
                at_ms: None,
                status,
                kind: "submitted".to_string(),
                audience: HistoryAudience::Requester,
                actor: Some(self.item.actor.clone()),
                summary,
                project,
                workflow,
                operation: self.item.operation.clone(),
                stage_id: None,
                visit: None,
                run_id: None,
                initiative_id: None,
                catalog_revision,
            }
        };
        out.push(requester);
        if let Some(h) = self.handoff.as_ref() {
            out.push(StoredHistoryEvent {
                revision: 1,
                at_ms: None,
                status: WorkStatus::Requested,
                kind: "operation_requested".to_string(),
                audience: HistoryAudience::Owner,
                actor: Some(self.item.actor.clone()),
                summary: Some(format!(
                    "Published operation `{}` requested from workspace `{}`.",
                    self.item.operation.as_deref().unwrap_or_default(),
                    self.item.workspace
                )),
                project: Some(h.project.clone()),
                workflow: Some(h.workflow.clone()),
                operation: self.item.operation.clone(),
                stage_id: None,
                visit: Some(h.visit.max(FIRST_STAGE_VISIT)),
                run_id: None,
                initiative_id: None,
                catalog_revision,
            });
        }
        out
    }

    pub(super) fn seed_legacy_initial_events(&mut self) {
        if self.revision <= 0 {
            return;
        }
        let mut to_prepend = Vec::new();
        for ev in self.legacy_initial_events() {
            let has_rev1 = self.events.iter().any(|existing| {
                existing.revision == 1
                    && (existing.audience == ev.audience
                        || existing.audience == HistoryAudience::Shared)
            });
            if !has_rev1 {
                to_prepend.push(ev);
            }
        }
        if !to_prepend.is_empty() {
            to_prepend.extend(std::mem::take(&mut self.events));
            self.events = to_prepend;
        }
    }

    pub(super) fn save(&mut self, d: &Dispatcher) -> Result<(), ProtocolError> {
        self.item.operation_inputs.clear();
        self.revision += 1;
        d.append_record(&self.stream(), self.revision, self)
    }

    /// Confirmation and recovery use the saved account even when the caller is in Yunta.
    /// A missing account cannot turn work from a reserved bridge into ordinary work.
    pub(super) fn live_connector_targets(
        &self,
        d: &Dispatcher,
        catalog: &Catalog,
    ) -> Result<Option<ConnectorTargets>, ProtocolError> {
        let item = &self.item;
        let parent = if let Some(id) = self
            .handoff
            .as_ref()
            .and_then(|h| h.initiative_id.as_deref())
        {
            let parent = d
                .record(&d.initiative_work_item_id(id)?)?
                .ok_or_else(denied)?;
            if parent.connector_account != self.connector_account
                || (self.connector_account.is_some()
                    && (parent.item.source != item.source
                        || parent.item.actor != item.actor
                        || parent.submitted.facts != self.submitted.facts))
            {
                return Err(denied());
            }
            Some(parent)
        } else {
            None
        };
        let origin = parent.as_ref().unwrap_or(self);
        let bridge = origin.item.source.as_ref().and_then(WorkItemSource::bridge);
        let Some(account) = &origin.connector_account else {
            if let Some(bridge) = bridge {
                if d.connectors.managed(bridge)? {
                    return Err(denied());
                }
            }
            return Ok(None);
        };
        let targets = d.confirmed_targets(
            catalog,
            bridge.ok_or_else(denied)?,
            account,
            &origin.item.actor,
            &origin.submitted.facts,
        )?;
        let workspace = catalog.get(&item.workspace)?;
        let allowed = |project: &str| {
            targets.allows_requester(catalog, &item.actor, &item.workspace, project)
        };
        if !item
            .project
            .as_deref()
            .map_or_else(|| workspace.projects.iter().any(|p| allowed(p)), allowed)
            || self
                .handoff
                .as_ref()
                .is_some_and(|h| !targets.allows(Some(&h.workspace), &h.project))
            || origin.initiative.as_ref().is_some_and(|admission| {
                admission.workspaces.iter().any(|(project, workspace)| {
                    !targets.allows_requester(catalog, &item.actor, workspace, project)
                })
            })
        {
            return Err(denied());
        }
        Ok(Some(targets))
    }

    fn restrict_connector_item(
        &self,
        d: &Dispatcher,
        catalog: &Catalog,
        caller: Caller<'_>,
        item: &mut WorkItem,
    ) -> Option<()> {
        let targets = self.live_connector_targets(d, catalog).ok()?;
        if let Some(by) = &caller.auth.relayed {
            match &targets {
                Some(targets) => {
                    if item.source.as_ref()?.bridge()? != &by.bridge {
                        return None;
                    }
                    if caller.is_requester(self) {
                        if self.connector_account.as_ref() != Some(&by.account) {
                            return None;
                        }
                    } else {
                        // An approver acts through a different linked account. Both links
                        // must still hold after the launch checks yield.
                        d.confirmed_targets(
                            catalog,
                            &by.bridge,
                            &by.account,
                            &caller.auth.actor_id,
                            &self.submitted.facts,
                        )
                        .ok()?;
                    }
                    targets.check_listener(caller.auth).ok()?;
                }
                None if d.connectors.managed(&by.bridge).ok()? => return None,
                None => {}
            }
        }
        if let Some(targets) = targets {
            item.choices.retain(|p| {
                targets.allows_requester(catalog, &item.actor, &item.workspace, p)
                    && d.workflow_available(p, &item.workflow).unwrap_or(false)
            });
        }
        Some(())
    }

    fn view(&self, d: &Dispatcher, catalog: &Catalog, caller: Caller<'_>) -> Option<WorkItem> {
        let owner =
            self.item.status != WorkStatus::NeedsSelection && caller.approves(catalog, self);
        if !owner && self.initiative.is_none() && !caller.is_requester(self) {
            return None;
        }
        let mut item = self.item.clone();
        item.operation_inputs.clear();
        item.history.clear();
        item.runs.clear();
        item.explanation = None;
        if self.admission.is_some() && d.engine.get_run(item.run_id.as_ref()?).is_err() {
            return None;
        }
        self.restrict_connector_item(d, catalog, caller, &mut item)?;
        if owner {
            let h = self.handoff.as_ref()?;
            item.workspace = h.workspace.clone();
            item.workflow = h.workflow.clone();
            item.project = Some(h.project.clone());
            item.initiative_id = None;
            item.external_ref = None;
            item.choices.clear();
            item.run_id = h.run.clone();
            item.operation_inputs = h.inputs.clone();
            item.outputs = h.outputs.clone();
            item.status = if let Some(id) = &h.run {
                d.work_status(id)
            } else if matches!(item.status, WorkStatus::Declined | WorkStatus::Closed) {
                item.status
            } else {
                WorkStatus::Requested
            };
            item.can_respond = item.status == WorkStatus::Requested
                && h.responder
                    .as_ref()
                    .is_none_or(|id| id == &caller.auth.actor_id);
            return Some(item);
        }
        if let Some(admission) = &self.initiative {
            let id = item.initiative_id.as_deref()?;
            if caller.auth.actor_id != item.actor
                || !d.initiative_visible(catalog, caller.auth, id, Access::Read)
            {
                return None;
            }
            if let Some(w) = caller.workspace {
                if !admission.workspaces.values().any(|id| id == w) {
                    return None;
                }
                item.workspace = w.to_owned();
            }
            let view = d.engine.initiative_get(id).ok()?;
            item.status = match view.state {
                InitiativeState::Completed => WorkStatus::Finished,
                InitiativeState::Failed | InitiativeState::Aborted => WorkStatus::Closed,
                InitiativeState::Paused => WorkStatus::Stopped,
                InitiativeState::Running => WorkStatus::Running,
                InitiativeState::Defined => return None,
            };
            item.can_respond = false;
            return Some(item);
        }
        let w = catalog.get(&item.workspace).ok()?;
        let allowed = |p: &str| permitted(w, caller.auth, p, Access::Read);
        if !item
            .project
            .as_deref()
            .map_or_else(|| w.projects.iter().any(|p| allowed(p)), allowed)
        {
            return None;
        }
        item.choices
            .retain(|p| permitted(w, caller.auth, p, Access::Run));
        item.suggest();
        let is_initiative_handoff = self
            .handoff
            .as_ref()
            .is_some_and(|h| h.initiative_id.is_some());
        if let Some(id) = &item.run_id {
            item.status = d.work_status(id);
        } else if let Some(h) = self.handoff.as_ref() {
            if is_initiative_handoff {
                if let Some(id) = h.run.as_ref() {
                    item.status = d.work_status(id);
                    if item.status == WorkStatus::Finished && !h.outputs.is_empty() {
                        item.outputs = h.outputs.clone();
                    }
                }
            } else {
                match d.evaluate_direct_handoff_outcome(self, catalog, !caller.auth.remote) {
                    Some(DirectHandoffOutcome::Succeeded { outputs, .. }) => {
                        item.outputs = outputs;
                        item.status = if item.project.is_some() {
                            WorkStatus::Ready
                        } else {
                            WorkStatus::Finished
                        };
                    }
                    Some(
                        DirectHandoffOutcome::Failed { .. } | DirectHandoffOutcome::Revoked { .. },
                    ) => {
                        item.outputs.clear();
                        item.status = WorkStatus::Closed;
                    }
                    None => {
                        if let Some(id) = h.run.as_ref() {
                            item.status = d.work_status(id);
                        }
                    }
                }
            }
        }
        item.can_respond = !is_initiative_handoff
            && caller.auth.role != Role::Viewer
            && match item.status {
                WorkStatus::NeedsSelection => !item.choices.is_empty(),
                WorkStatus::Ready => item
                    .project
                    .as_deref()
                    .is_some_and(|p| permitted(w, caller.auth, p, Access::Run)),
                _ => false,
            };
        Some(item)
    }
}

impl Dispatcher {
    pub(super) fn reserve_workspace_run(
        &self,
        catalog: &Catalog,
        actor: &str,
        params: &mut RunStartParams,
    ) -> Result<Option<RunId>, ProtocolError> {
        let req = &mut params.run;
        let Some(workspace) = req.workspace.clone() else {
            return Ok(None);
        };
        let run_id = self.engine.allocate_run_id();
        let key = req
            .idempotency_key
            .as_deref()
            .unwrap_or_else(|| run_id.as_str());
        let id = Digest::of_bytes(
            &serde_json::to_vec(&("direct", actor, &workspace, &req.project, key))
                .map_err(storage_error)?,
        )
        .hex()
        .to_string();
        // Ordinary retries must match persisted signatures. A run that follows another also binds
        // that one. When to return the response has no bearing on either request.
        let signed = match &params.follows {
            Some(earlier) => serde_json::to_vec(&(&*req, earlier)),
            None => serde_json::to_vec(req),
        }
        .map_err(storage_error)?;
        let signature = Digest::of_bytes(&signed);
        if req
            .idempotency_key
            .as_deref()
            .is_some_and(|key| key.starts_with(yunta_engine::engine::INTERNAL_IDEMPOTENCY_PREFIX))
        {
            return Err(ProtocolError::invalid(
                "reserved_idempotency_key",
                "Choose an external idempotency key.",
            ));
        }
        req.work_item = Some(id.clone());
        req.idempotency_key = None;
        let submitted = WorkSubmitParams {
            workspace: Some(workspace.clone()),
            project: req.project.clone(),
            request: req.request.clone().unwrap_or_default(),
            workflow: req.workflow.clone(),
            ..Default::default()
        };
        let item = WorkItem {
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: Some(WorkItemSource::Workspace),
            external_ref: None,
            id: id.clone(),
            workspace,
            project: req.project.clone(),
            request: submitted.request.clone(),
            workflow: req.workflow.clone(),
            actor: actor.into(),
            status: WorkStatus::Running,
            choices: vec![],
            run_id: Some(run_id.clone()),
            operation: None,
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: None,
        };
        let related_runs = req
            .project
            .clone()
            .map(|project| {
                vec![RelatedRunLink {
                    run_id: run_id.clone(),
                    project,
                    workflow: req.workflow.clone(),
                    relation: "primary".to_string(),
                    stage_id: None,
                    visit: Some(FIRST_STAGE_VISIT),
                    audience: HistoryAudience::Requester,
                }]
            })
            .unwrap_or_default();
        let mut record = Record {
            connector_account: None,
            initiative: None,
            revision: 0,
            catalog_revision: catalog.revision,
            submitted,
            item,
            handoff: None,
            admission: Some(signature.clone()),
            events: vec![],
            related_runs,
        };
        record.push_event(NewHistoryEvent {
            actor: Some(actor.to_string()),
            summary: Some("Started direct workspace run.".to_string()),
            project: req.project.clone(),
            workflow: Some(req.workflow.clone()),
            run_id: Some(run_id.clone()),
            ..NewHistoryEvent::new(
                self.engine.initiative_now_ms(),
                WorkStatus::Running,
                "run_started",
                HistoryAudience::Requester,
                catalog.revision,
            )
        });
        match record.save(self) {
            Ok(()) => Ok(Some(run_id)),
            Err(e) if e.code == ErrorCode::Conflict => {
                let existing = self.record(&id)?.ok_or_else(conflict)?;
                if existing.admission.as_ref() != Some(&signature) {
                    return Err(conflict());
                }
                existing.item.run_id.map(Some).ok_or_else(conflict)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn initiative_work_item_id(
        &self,
        initiative_id: &str,
    ) -> Result<String, ProtocolError> {
        Ok(read_initiative_binding(self, initiative_id)?
            .unwrap_or_else(|| initiative_key(initiative_id)))
    }

    pub(super) fn admit_initiative(
        &self,
        spec: &InitiativeSpec,
        auth: &AuthContext,
        requested: Option<&str>,
        work_item: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let mut catalog = self.catalog()?;
        if catalog.revision == 0 && requested.is_none() && work_item.is_none() {
            return Ok(());
        }
        let existing_work = if let Some(wid) = work_item {
            let rec = self.record(wid)?.ok_or_else(denied)?;
            if rec.item.actor != auth.actor_id || rec.handoff.is_some() {
                return Err(denied());
            }
            if requested.is_some_and(|w| w != rec.item.workspace) {
                return Err(denied());
            }
            Some(rec)
        } else {
            None
        };
        let targets = existing_work
            .as_ref()
            .map(|record| record.live_connector_targets(self, &catalog))
            .transpose()?
            .flatten();
        if let Some(targets) = &targets {
            targets.restrict(&mut catalog);
        }
        let preferred_ws =
            requested.or_else(|| existing_work.as_ref().map(|r| r.item.workspace.as_str()));
        let mut workspaces = BTreeMap::new();
        for stage in &spec.stages {
            let project = &stage.project_id;
            let workspace = if let Some(id) = requested {
                if !permitted(catalog.get(id)?, auth, project, Access::Run) {
                    return Err(denied());
                }
                id.to_string()
            } else if let Some(pref) = preferred_ws.filter(|w_id| {
                catalog
                    .get(w_id)
                    .is_ok_and(|w| permitted(w, auth, project, Access::Run))
            }) {
                pref.to_string()
            } else {
                self.resolve_stage_workspace(
                    &catalog,
                    auth,
                    project,
                    stage.operation.as_deref(),
                    None,
                    Access::Run,
                )?
            };
            if let Some(targets) = &targets {
                if !targets.allows_requester(&catalog, &auth.actor_id, &workspace, project) {
                    return Err(denied());
                }
                if let Some(name) = &stage.operation {
                    catalog.operation(&workspace, name)?;
                }
            }
            workspaces.insert(project.clone(), workspace);
        }
        let signature = Digest::of_bytes(&serde_json::to_vec(spec).map_err(storage_error)?);
        let now_ms = self.engine.initiative_now_ms();
        if let Some(mut rec) = existing_work {
            let wid = rec.item.id.clone();
            if let Some(existing) = rec.initiative.as_ref() {
                if existing.spec != signature
                    || existing.principal.actor_id != auth.actor_id
                    || existing.workspaces != workspaces
                    || rec.item.initiative_id.as_deref() != Some(spec.id.as_str())
                {
                    return Err(conflict());
                }
                save_initiative_binding(self, &spec.id, &wid)?;
                return Ok(());
            }
            if !workspaces.values().any(|w| w == &rec.item.workspace) {
                return Err(denied());
            }
            save_initiative_binding(self, &spec.id, &wid)?;
            let reserved = spec
                .stages
                .iter()
                .filter(|s| s.operation.is_none())
                .map(|s| (s.id.clone(), self.engine.allocate_run_id()))
                .collect();
            rec.seed_legacy_initial_events();
            rec.item.initiative_id = Some(spec.id.clone());
            rec.item.status = WorkStatus::Running;
            rec.initiative = Some(InitiativeAdmission {
                spec: signature,
                principal: auth.clone(),
                workspaces,
                reserved,
            });
            rec.push_event_once(NewHistoryEvent {
                actor: Some(auth.actor_id.clone()),
                summary: Some(format!(
                    "Continued work item into initiative `{}`.",
                    spec.id
                )),
                project: rec.item.project.clone(),
                initiative_id: Some(spec.id.clone()),
                ..NewHistoryEvent::new(
                    now_ms,
                    WorkStatus::Running,
                    "initiative_started",
                    HistoryAudience::Requester,
                    catalog.revision,
                )
            });
            return rec.save(self);
        }

        let id = self.initiative_work_item_id(&spec.id)?;
        if let Some(record) = self.record(&id)? {
            record.live_connector_targets(self, &catalog)?;
            let existing = record.initiative.ok_or_else(conflict)?;
            if existing.spec != signature
                || existing.principal.actor_id != auth.actor_id
                || existing.workspaces != workspaces
            {
                return Err(conflict());
            }
            return Ok(());
        }
        save_initiative_binding(self, &spec.id, &id)?;
        let workspace = workspaces.values().next().ok_or_else(denied)?.clone();
        let reserved = spec
            .stages
            .iter()
            .filter(|s| s.operation.is_none())
            .map(|s| (s.id.clone(), self.engine.allocate_run_id()))
            .collect();
        let item = WorkItem {
            suggested_project: None,
            preview: None,
            id,
            workspace,
            initiative_id: Some(spec.id.clone()),
            source: Some(WorkItemSource::Workspace),
            external_ref: None,
            project: None,
            request: spec.description.clone(),
            workflow: spec.id.clone(),
            actor: auth.actor_id.clone(),
            status: WorkStatus::Running,
            choices: vec![],
            run_id: None,
            operation: None,
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: None,
        };
        let initiative = Some(InitiativeAdmission {
            spec: signature,
            principal: auth.clone(),
            workspaces,
            reserved,
        });
        let mut record = Record {
            connector_account: None,
            revision: 0,
            catalog_revision: catalog.revision,
            submitted: WorkSubmitParams::default(),
            item,
            handoff: None,
            admission: None,
            initiative,
            events: vec![],
            related_runs: vec![],
        };
        record.push_event(NewHistoryEvent {
            actor: Some(auth.actor_id.clone()),
            summary: Some(format!("Started initiative `{}`.", spec.id)),
            initiative_id: Some(spec.id.clone()),
            ..NewHistoryEvent::new(
                now_ms,
                WorkStatus::Running,
                "initiative_started",
                HistoryAudience::Requester,
                catalog.revision,
            )
        });
        record.save(self)
    }

    pub(super) fn stage_admission(
        &self,
        spec: &InitiativeSpec,
        stage: &str,
        visit: u32,
        req: &mut RunRequest,
        actor: &mut Actor,
    ) -> Result<Option<RunId>, ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return Ok(None);
        }
        let id = self.initiative_work_item_id(&spec.id)?;
        let record = self.record(&id)?.ok_or_else(denied)?;
        record.live_connector_targets(self, &catalog)?;
        let admission = record.initiative.ok_or_else(denied)?;
        if admission.spec != Digest::of_bytes(&serde_json::to_vec(spec).map_err(storage_error)?) {
            return Err(conflict());
        }
        let project = req.project.as_deref().ok_or_else(denied)?;
        let workspace = admission.workspaces.get(project).ok_or_else(denied)?;
        if !permitted(
            catalog.get(workspace)?,
            &admission.principal,
            project,
            Access::Run,
        ) {
            return Err(denied());
        }
        *actor = Actor::person(&admission.principal.actor_id, actor.via);
        req.workspace = Some(workspace.clone());
        req.work_item = Some(id);
        req.idempotency_key = None;
        let key = stage_reservation_key(stage, visit);
        admission
            .reserved
            .get(&key)
            .cloned()
            .map(Some)
            .ok_or_else(conflict)
    }

    pub(super) fn link_ingestion(
        &self,
        catalog: &Catalog,
        envelope: &WorkItemEnvelope,
        workspace: &str,
        run_id: &RunId,
        connector_account: Option<String>,
    ) -> Result<(), ProtocolError> {
        let run = self.engine.get_run(run_id)?;
        let target = run.target.ok_or_else(denied)?;
        let id = target.work_item.as_ref().ok_or_else(denied)?;
        if target.workspace.as_deref() != Some(workspace) {
            return Err(denied());
        }
        let actor = self.resolve_run_starter(run_id)?.ok_or_else(denied)?;
        let item = WorkItem {
            id: id.clone(),
            initiative_id: None,
            workspace: workspace.to_owned(),
            source: Some(envelope.source.clone()),
            external_ref: Some(envelope.fingerprint.clone()),
            project: Some(target.project_id.clone()),
            request: envelope.payload.title.clone(),
            workflow: run.workflow.clone(),
            actor: actor.clone(),
            status: WorkStatus::Running,
            choices: vec![],
            run_id: Some(run_id.clone()),
            operation: None,
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            suggested_project: None,
            preview: None,
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: None,
        };
        let mut submitted = WorkSubmitParams::default();
        if connector_account.is_some() {
            submitted.facts.clone_from(&envelope.payload.facts);
        }
        let mut record = Record {
            connector_account,
            revision: 0,
            catalog_revision: catalog.revision,
            submitted,
            item,
            handoff: None,
            admission: None,
            initiative: None,
            events: vec![],
            related_runs: vec![RelatedRunLink {
                run_id: run_id.clone(),
                project: target.project_id.clone(),
                workflow: run.workflow.clone(),
                relation: "primary".to_string(),
                stage_id: None,
                visit: Some(FIRST_STAGE_VISIT),
                audience: HistoryAudience::Requester,
            }],
        };
        record.push_event(NewHistoryEvent {
            actor: Some(actor),
            summary: Some(format!("Ingested from {}.", envelope.source)),
            project: Some(target.project_id),
            workflow: Some(run.workflow),
            run_id: Some(run_id.clone()),
            ..NewHistoryEvent::new(
                self.engine.initiative_now_ms(),
                WorkStatus::Running,
                "ingested",
                HistoryAudience::Requester,
                catalog.revision,
            )
        });
        match record.save(self) {
            Err(e) if e.code == ErrorCode::Conflict => {
                let existing = self.record(id)?.ok_or_else(conflict)?;
                if existing.item.run_id.as_ref() != Some(run_id) {
                    return Err(conflict());
                }
                Ok(())
            }
            res => res,
        }
    }

    fn work_status(&self, id: &RunId) -> WorkStatus {
        match self.engine.get_run(id).map(|r| r.status) {
            Ok(RunStatus::Finished) => WorkStatus::Finished,
            Ok(RunStatus::Stopped) => WorkStatus::Stopped,
            Ok(RunStatus::Running | RunStatus::Waiting | RunStatus::Held) => WorkStatus::Running,
            Ok(RunStatus::Closed) | Err(_) => WorkStatus::Closed,
        }
    }

    pub(super) fn record(&self, id: &str) -> Result<Option<Record>, ProtocolError> {
        self.engine
            .store_arc()
            .workspace_head(&format!("item:{id}"))
            .map_err(store_err)?
            .map(|(_, body)| serde_json::from_str(&body).map_err(storage_error))
            .transpose()
    }

    fn handoff_entry_gate_access(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        eng: &yunta_engine::engine::Engine,
        run_id: &RunId,
        decision: &yunta_protocol::views::DecisionView,
    ) -> Result<HandoffEntryGateAccess, ProtocolError> {
        if catalog.revision == 0
            || decision.kind != yunta_domain::event::DecisionKind::Gate
            || decision.node.as_str() != yunta_domain::ingestion::UNTRUSTED_ENTRY_NODE_PATH
            || !decision
                .menu
                .iter()
                .any(|entry| entry.option.as_str() == "approve-run")
        {
            return Ok(HandoffEntryGateAccess::NotApplicable);
        }
        if !eng.is_synthetic_untrusted_entry_decision(run_id, &decision.id)? {
            return Ok(HandoffEntryGateAccess::NotApplicable);
        }
        let run = eng.get_run(run_id)?;
        let Some(target) = run.target.as_ref() else {
            return Ok(HandoffEntryGateAccess::NotApplicable);
        };
        let Some(work_item_id) = target.work_item.as_deref() else {
            return Ok(HandoffEntryGateAccess::NotApplicable);
        };
        let Some(record) = self.record(work_item_id)? else {
            return Ok(HandoffEntryGateAccess::NotApplicable);
        };
        let Some(h) = record.handoff.as_ref() else {
            return Ok(HandoffEntryGateAccess::NotApplicable);
        };
        let matches_handoff_target = target.project_id == h.project
            && target.workspace.as_deref() == Some(h.workspace.as_str())
            && run.workflow == h.workflow;
        if h.run.as_ref() != Some(&run.id) {
            if h.run.is_none()
                && record.item.run_id.as_ref() != Some(&run.id)
                && matches_handoff_target
            {
                return Ok(HandoffEntryGateAccess::Denied {
                    reason: HANDOFF_APPROVAL_UNAVAILABLE_REASON,
                });
            }
            return Ok(HandoffEntryGateAccess::NotApplicable);
        }
        let authorized = matches_handoff_target
            && record.live_connector_targets(self, catalog).is_ok()
            && Caller {
                auth,
                workspace: None,
            }
            .approves(catalog, &record);
        if authorized {
            Ok(HandoffEntryGateAccess::Authorized {
                inputs: h.inputs.clone(),
            })
        } else {
            Ok(HandoffEntryGateAccess::Denied {
                reason: HANDOFF_APPROVAL_UNAVAILABLE_REASON,
            })
        }
    }

    pub(super) fn project_handoff_entry_gate_decision(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        eng: &yunta_engine::engine::Engine,
        run_id: &RunId,
        decision: &mut yunta_protocol::views::DecisionView,
    ) -> Result<(), ProtocolError> {
        decision.operation_inputs.clear();
        match self.handoff_entry_gate_access(catalog, auth, eng, run_id, decision)? {
            HandoffEntryGateAccess::NotApplicable => {}
            HandoffEntryGateAccess::Authorized { inputs } => {
                decision.operation_inputs = inputs;
            }
            HandoffEntryGateAccess::Denied { reason } => {
                for entry in &mut decision.menu {
                    if entry.option.as_str() == "approve-run" {
                        entry.offered = false;
                        entry.recommended = false;
                        entry.not_offered_reason = Some(reason.to_string());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn authorize_handoff_entry_gate_resolve(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        eng: &yunta_engine::engine::Engine,
        params: &yunta_protocol::methods::DecisionResolveParams,
    ) -> Result<(), ProtocolError> {
        if catalog.revision == 0 || params.option.as_str() != "approve-run" {
            return Ok(());
        }
        let decision = eng.get_decision(&params.run_id, &params.decision_id)?;
        match self.handoff_entry_gate_access(catalog, auth, eng, &params.run_id, &decision)? {
            HandoffEntryGateAccess::NotApplicable | HandoffEntryGateAccess::Authorized { .. } => {
                Ok(())
            }
            HandoffEntryGateAccess::Denied { reason } => Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("operation_approval_forbidden"),
                reason,
            )),
        }
    }

    pub(super) fn work_list(
        &self,
        p: WorkListParams,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return to_val(Page::<WorkItem> {
                items: vec![],
                next_cursor: None,
            });
        }
        let caller = Caller {
            auth,
            workspace: p.workspace.as_deref(),
        };
        // Whoever asks for one of their items by name is about to act on it.
        let named = p.target.is_some() || !p.external_refs.is_empty();
        let mut items = Vec::new();
        for body in self
            .engine
            .store_arc()
            .workspace_items()
            .map_err(store_err)?
        {
            let record: Record = serde_json::from_str(&body).map_err(storage_error)?;
            let referred = |refs: &[String]| {
                let known = record.item.external_ref.as_ref();
                refs.is_empty() || known.is_some_and(|known| refs.contains(known))
            };
            if !referred(&p.external_refs)
                || !p
                    .target
                    .as_ref()
                    .is_none_or(|id| self.is_about(&record, id))
            {
                continue;
            }
            let Some(mut item) = record.view(self, &catalog, caller) else {
                continue;
            };
            if let Some(target) = &p.target {
                self.enrich_work_detail(&record, &catalog, caller, &mut item);
                let visible_match = item.id == *target
                    || item.run_id.as_ref().is_some_and(|id| id.as_str() == target)
                    || (record.initiative.is_some()
                        && item.initiative_id.as_deref() == Some(target.as_str()))
                    || item.runs.iter().any(|r| r.run_id.as_str() == target);
                if !visible_match {
                    continue;
                }
            }
            if named {
                if let Err(error) = self.preview_work(&mut item) {
                    // best-effort: a project that does not open hides its preview, not the item.
                    tracing::debug!(item = %item.id, %error, "no preview of a work item");
                }
            }
            items.push(item);
        }
        to_val(Page {
            items,
            next_cursor: None,
        })
    }

    /// Whether `target` is the id of the item of `record`, of a run of it or of its initiative.
    fn is_about(&self, record: &Record, target: &str) -> bool {
        let is = |run: Option<&RunId>| run.is_some_and(|id| id.as_str() == target);
        record.item.id == target
            || is(record.item.run_id.as_ref())
            || is(record.handoff.as_ref().and_then(|h| h.run.as_ref()))
            || record.related_runs.iter().any(|r| is(Some(&r.run_id)))
            || (record.initiative.is_some()
                && record.item.initiative_id.as_deref().is_some_and(|id| {
                    let stage_of = |view: InitiativeView| {
                        let mut stages = view.stages.iter();
                        stages.any(|s| s.run_id.as_deref() == Some(target))
                    };
                    id == target || self.engine.initiative_get(id).is_ok_and(stage_of)
                }))
    }

    fn preview_work(&self, item: &mut WorkItem) -> Result<(), ProtocolError> {
        if item.can_respond && item.status == WorkStatus::Ready {
            let project = item.project.as_deref().ok_or_else(denied)?;
            let target = self.engine_for_project(project)?;
            let request = RunRequest {
                project: item.project.clone(),
                workspace: Some(item.workspace.clone()),
                work_item: Some(item.id.clone()),
                workflow: item.workflow.clone(),
                request: Some(item.request.clone()),
                ..Default::default()
            };
            item.preview = target.preflight_for_caller(&request, false, true)?.target;
        }
        Ok(())
    }

    fn work_response(&self, mut item: WorkItem) -> Result<Answer, ProtocolError> {
        self.preview_work(&mut item)?;
        to_val(item)
    }

    pub(super) fn work_submit(
        &self,
        p: WorkSubmitParams,
        auth: &AuthContext,
    ) -> Result<Answer, ProtocolError> {
        let routed = self.routing_catalog(auth, &p.facts)?;
        let catalog = &routed.catalog;
        let connector_account = routed.account;
        if p.request.trim().is_empty() || p.idempotency_key.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "work_request",
                "Provide a request and idempotency key.",
            ));
        }
        if let Some(external_ref) = &p.external_ref {
            own_reference(auth.relayed.as_ref().map(|by| &by.bridge), external_ref)?;
        }
        let caller = Caller {
            auth,
            workspace: p.workspace.as_deref(),
        };
        let actor = &auth.actor_id;
        // Found again before the rules say where the request goes: they can say another place by
        // the time it is sent again, and it is still the same request.
        let requester = match connector_account {
            Some(account) => serde_json::json!({ "account": account }),
            None => serde_json::json!(actor),
        };
        let key = serde_json::to_vec(&(requester, &p.workspace, auth.source(), &p.idempotency_key))
            .map_err(storage_error)?;
        let id = Digest::of_bytes(&key).hex().to_string();
        let replay = |r: Record| {
            if &r.item.actor != actor {
                return Err(denied());
            }
            if r.submitted != p || r.connector_account.as_deref() != connector_account {
                return Err(conflict());
            }
            self.work_response(r.view(self, catalog, caller).ok_or_else(denied)?)
        };
        if let Some(r) = self.record(&id)? {
            return replay(r);
        }
        let (w, resolved) = self.resolve_work_submit(&routed, auth, &p)?;
        let handoff = p
            .operation
            .as_deref()
            .map(|name| {
                if p.inputs.get("request").is_some_and(|req| req != &p.request) {
                    return Err(ProtocolError::invalid(
                        "operation_contract",
                        "Structured `inputs.request` must match `request`.",
                    ));
                }
                let (owner, op) = catalog.operation(&w.id, name)?;
                let owner_engine = self.engine_for_project(&op.project)?;
                let mut supplied_buf;
                let supplied = if op.inputs.iter().any(|k| k == "request")
                    && !p.inputs.contains_key("request")
                {
                    supplied_buf = p.inputs.clone();
                    supplied_buf.insert("request".to_string(), p.request.clone());
                    &supplied_buf
                } else {
                    &p.inputs
                };
                let validated_inputs = owner_engine
                    .validate_operation_contract(OperationContractCheck {
                        operation_name: name,
                        workflow: &op.workflow,
                        allowed_inputs: &op.inputs,
                        declared_outputs: &op.outputs,
                        supplied,
                        allow_person: !auth.remote,
                    })
                    .map_err(|msg| ProtocolError::invalid("operation_contract", msg))?;
                Ok::<_, ProtocolError>(Handoff {
                    workspace: owner.id.clone(),
                    project: op.project.clone(),
                    workflow: op.workflow.clone(),
                    responder: None,
                    run: None,
                    inputs: validated_inputs,
                    declared_outputs: op.outputs.clone(),
                    outputs: BTreeMap::new(),
                    initiative_id: None,
                    stage_id: None,
                    visit: FIRST_STAGE_VISIT,
                })
            })
            .transpose()?;
        if p.operation.is_none() && !p.inputs.is_empty() {
            return Err(ProtocolError::invalid(
                "work_inputs",
                "Structured `inputs` are supported only when targeting a published operation.",
            ));
        }
        let ResolvedWorkSubmit {
            workflow,
            project,
            choices,
            status,
            rules,
        } = resolved;
        let item = WorkItem {
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: Some(auth.source()),
            external_ref: p.external_ref.clone(),
            id: id.clone(),
            workspace: w.id.clone(),
            request: p.request.clone(),
            workflow: workflow.clone(),
            project: project.clone(),
            operation: p.operation.clone(),
            choices,
            actor: actor.clone(),
            status,
            run_id: None,
            can_respond: false,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: vec![],
            runs: vec![],
            explanation: None,
        };
        let now_ms = self.engine.initiative_now_ms();
        let owner_handoff_meta = handoff
            .as_ref()
            .map(|h| (h.project.clone(), h.workflow.clone()));
        let mut r = Record {
            connector_account: connector_account.map(str::to_owned),
            initiative: None,
            revision: 0,
            catalog_revision: catalog.revision,
            submitted: p.clone(),
            item,
            handoff,
            admission: None,
            events: vec![],
            related_runs: vec![],
        };
        r.push_event(NewHistoryEvent {
            actor: Some(actor.clone()),
            summary: Some(match status {
                WorkStatus::NeedsSelection => {
                    "Submitted request awaiting project selection.".to_string()
                }
                WorkStatus::Requested => format!(
                    "Submitted request for published operation `{}`.",
                    p.operation.as_deref().unwrap_or_default()
                ),
                _ if rules.is_empty() => "Submitted request ready to start.".to_string(),
                _ => format!(
                    "Submitted request ready to start via automation rule `{}`.",
                    rules.join(",")
                ),
            }),
            project,
            workflow: (!workflow.is_empty()).then_some(workflow),
            operation: p.operation.clone(),
            ..NewHistoryEvent::new(
                now_ms,
                status,
                "submitted",
                HistoryAudience::Requester,
                catalog.revision,
            )
        });
        if let Some((owner_project, owner_workflow)) = owner_handoff_meta {
            r.push_event(NewHistoryEvent {
                actor: Some(actor.clone()),
                summary: Some(format!(
                    "Published operation `{}` requested from workspace `{}`.",
                    p.operation.as_deref().unwrap_or_default(),
                    w.id
                )),
                project: Some(owner_project),
                workflow: Some(owner_workflow),
                operation: p.operation.clone(),
                visit: Some(FIRST_STAGE_VISIT),
                ..NewHistoryEvent::new(
                    now_ms,
                    WorkStatus::Requested,
                    "operation_requested",
                    HistoryAudience::Owner,
                    catalog.revision,
                )
            });
        }
        match r.save(self) {
            Ok(()) => replay(r),
            Err(e) if e.code == ErrorCode::Conflict => {
                replay(self.record(&id)?.ok_or_else(conflict)?)
            }
            Err(e) => Err(e),
        }
    }

    pub(super) async fn work_respond(
        &self,
        p: WorkRespondParams,
        auth: &AuthContext,
        surface: Surface,
    ) -> Result<Answer, ProtocolError> {
        if matches!(p.action, WorkAction::Accept | WorkAction::Decline) {
            auth.authorize_approval()?;
        }
        let catalog = self.managed_catalog()?;
        let caller = Caller {
            auth,
            workspace: None,
        };
        let mut r = self.record(&p.id)?.ok_or_else(denied)?;
        let view = r.view(self, &catalog, caller).ok_or_else(denied)?;
        if r.initiative.is_some() {
            return Err(denied());
        }
        let owner = caller.approves(&catalog, &r);
        if p.action != WorkAction::Select && p.project.is_some() {
            return Err(denied());
        }
        let now_ms = self.engine.initiative_now_ms();
        match p.action {
            WorkAction::Select if !owner && view.status == WorkStatus::NeedsSelection => {
                let project = p.project.ok_or_else(denied)?;
                if !view.choices.contains(&project) {
                    return Err(denied());
                }
                r.seed_legacy_initial_events();
                r.item.project = Some(project.clone());
                r.item.choices.clear();
                r.item.status = if r.handoff.is_some() {
                    WorkStatus::Requested
                } else {
                    WorkStatus::Ready
                };
                r.push_event_once(NewHistoryEvent {
                    actor: Some(auth.actor_id.clone()),
                    summary: Some(format!("Selected destination project `{project}`.")),
                    project: Some(project),
                    workflow: (!r.item.workflow.is_empty()).then(|| r.item.workflow.clone()),
                    operation: r.item.operation.clone(),
                    initiative_id: r.item.initiative_id.clone(),
                    ..NewHistoryEvent::new(
                        now_ms,
                        r.item.status,
                        "project_selected",
                        HistoryAudience::Requester,
                        catalog.revision,
                    )
                });
            }
            WorkAction::Decline if owner && view.can_respond => {
                r.seed_legacy_initial_events();
                let (owner_project, owner_workflow, stage_id, visit) = {
                    let h = r.handoff.as_mut().ok_or_else(denied)?;
                    if h.responder.is_some() {
                        return Err(conflict());
                    }
                    h.responder = Some(auth.actor_id.clone());
                    (
                        h.project.clone(),
                        h.workflow.clone(),
                        h.stage_id.clone(),
                        h.visit.max(FIRST_STAGE_VISIT),
                    )
                };
                r.item.status = WorkStatus::Declined;
                r.push_event_once(NewHistoryEvent {
                    summary: Some(format!(
                        "Published operation `{}` was declined.",
                        r.item.operation.as_deref().unwrap_or_default()
                    )),
                    project: r.item.project.clone(),
                    operation: r.item.operation.clone(),
                    stage_id,
                    visit: Some(visit),
                    initiative_id: r.item.initiative_id.clone(),
                    ..NewHistoryEvent::new(
                        now_ms,
                        WorkStatus::Declined,
                        "operation_declined",
                        HistoryAudience::Requester,
                        catalog.revision,
                    )
                });
                r.push_event_once(NewHistoryEvent {
                    actor: Some(auth.actor_id.clone()),
                    summary: Some("Declined published operation request.".to_string()),
                    project: Some(owner_project),
                    workflow: Some(owner_workflow),
                    operation: r.item.operation.clone(),
                    visit: Some(visit),
                    ..NewHistoryEvent::new(
                        now_ms,
                        WorkStatus::Declined,
                        "operation_declined",
                        HistoryAudience::Owner,
                        catalog.revision,
                    )
                });
            }
            WorkAction::Accept if owner && view.can_respond => {
                let op_name = r.item.operation.as_deref().ok_or_else(denied)?;
                let (owner_ws, live_op) = catalog.operation(&r.item.workspace, op_name)?;
                let (handoff_inputs, visit) = {
                    let h = r.handoff.as_ref().ok_or_else(denied)?;
                    if owner_ws.id != h.workspace
                        || live_op.project != h.project
                        || live_op.workflow != h.workflow
                    {
                        return Err(denied());
                    }
                    if !h
                        .declared_outputs
                        .iter()
                        .all(|k| live_op.outputs.iter().any(|live| live == k))
                    {
                        return Err(ProtocolError::invalid(
                            "operation_contract",
                            format!(
                                "published operation `{op_name}` output contract changed before acceptance"
                            ),
                        ));
                    }
                    if h.inputs
                        .get("request")
                        .is_some_and(|req| req != &r.item.request)
                    {
                        return Err(ProtocolError::invalid(
                            "operation_contract",
                            format!(
                                "published operation `{op_name}` input `request` does not match request"
                            ),
                        ));
                    }
                    let owner_engine = self.engine_for_project(&h.project)?;
                    let validated_inputs = owner_engine
                        .validate_operation_contract(OperationContractCheck {
                            operation_name: op_name,
                            workflow: &live_op.workflow,
                            allowed_inputs: &live_op.inputs,
                            declared_outputs: &live_op.outputs,
                            supplied: &h.inputs,
                            allow_person: !auth.remote,
                        })
                        .map_err(|msg| ProtocolError::invalid("operation_contract", msg))?;
                    (validated_inputs, h.visit.max(FIRST_STAGE_VISIT))
                };
                r.seed_legacy_initial_events();
                {
                    let h = r.handoff.as_mut().ok_or_else(denied)?;
                    if h.responder.is_none() {
                        h.responder = Some(auth.actor_id.clone());
                        r.save(self)?;
                    }
                }
                let run = self
                    .launch_item(
                        &view,
                        auth,
                        LaunchOptions {
                            surface,
                            record: &r,
                            input_map: &handoff_inputs,
                            visit: Some(visit),
                        },
                    )
                    .await?;
                let (owner_project, owner_workflow, stage_id) = {
                    let h = r.handoff.as_mut().ok_or_else(denied)?;
                    h.run = Some(run.clone());
                    (h.project.clone(), h.workflow.clone(), h.stage_id.clone())
                };
                r.item.status = WorkStatus::Running;
                r.push_related_run_once(RelatedRunLink {
                    run_id: run.clone(),
                    project: owner_project.clone(),
                    workflow: owner_workflow.clone(),
                    relation: "handoff".to_string(),
                    stage_id: None,
                    visit: Some(visit),
                    audience: HistoryAudience::Owner,
                });
                r.push_event_once(NewHistoryEvent {
                    summary: Some(format!(
                        "Published operation `{}` was accepted and is running.",
                        r.item.operation.as_deref().unwrap_or_default()
                    )),
                    project: r.item.project.clone(),
                    operation: r.item.operation.clone(),
                    stage_id,
                    visit: Some(visit),
                    initiative_id: r.item.initiative_id.clone(),
                    ..NewHistoryEvent::new(
                        now_ms,
                        WorkStatus::Running,
                        "operation_accepted",
                        HistoryAudience::Requester,
                        catalog.revision,
                    )
                });
                r.push_event_once(NewHistoryEvent {
                    actor: Some(auth.actor_id.clone()),
                    summary: Some(format!("Accepted and started run in `{owner_project}`.")),
                    project: Some(owner_project),
                    workflow: Some(owner_workflow),
                    operation: r.item.operation.clone(),
                    visit: Some(visit),
                    run_id: Some(run),
                    ..NewHistoryEvent::new(
                        now_ms,
                        WorkStatus::Running,
                        "operation_accepted",
                        HistoryAudience::Owner,
                        catalog.revision,
                    )
                });
            }
            WorkAction::Start if !owner && view.status == WorkStatus::Ready && view.can_respond => {
                let direct_handoff_completion = if r
                    .handoff
                    .as_ref()
                    .is_some_and(|h| h.initiative_id.is_none())
                {
                    if r.has_terminal_operation_event() {
                        if !r.events.iter().any(|ev| ev.kind == "operation_succeeded") {
                            return Err(denied());
                        }
                        None
                    } else {
                        match self.evaluate_direct_handoff_outcome(&r, &catalog, !auth.remote) {
                            Some(DirectHandoffOutcome::Succeeded { outputs, at_ms }) => {
                                Some((outputs, at_ms))
                            }
                            _ => return Err(denied()),
                        }
                    }
                } else {
                    None
                };
                let empty_inputs = BTreeMap::new();
                let run = self
                    .launch_item(
                        &view,
                        auth,
                        LaunchOptions {
                            surface,
                            record: &r,
                            input_map: &empty_inputs,
                            visit: None,
                        },
                    )
                    .await?;
                r.seed_legacy_initial_events();
                if let Some((outputs, finished_at_ms)) = direct_handoff_completion {
                    let op_name = r
                        .item
                        .operation
                        .as_deref()
                        .unwrap_or("operation")
                        .to_string();
                    let op_at_ms = finished_at_ms.map(|t| t.min(now_ms)).unwrap_or(now_ms);
                    let exported_summary = if outputs.is_empty() {
                        format!("Published operation `{op_name}` succeeded.")
                    } else {
                        let keys: Vec<&str> = outputs.keys().map(String::as_str).collect();
                        format!(
                            "Published operation `{op_name}` succeeded with declared outputs: {}.",
                            keys.join(", ")
                        )
                    };
                    let owner_meta = r.handoff.as_mut().map(|h| {
                        h.outputs = outputs.clone();
                        (
                            h.responder.clone(),
                            h.project.clone(),
                            h.workflow.clone(),
                            h.run.clone(),
                            h.visit.max(FIRST_STAGE_VISIT),
                        )
                    });
                    r.item.outputs = outputs;
                    let visit = owner_meta
                        .as_ref()
                        .map(|(_, _, _, _, a)| *a)
                        .unwrap_or(FIRST_STAGE_VISIT);
                    r.push_event_once(NewHistoryEvent {
                        summary: Some(exported_summary.clone()),
                        project: r.item.project.clone(),
                        operation: Some(op_name.clone()),
                        visit: Some(visit),
                        ..NewHistoryEvent::new(
                            op_at_ms,
                            WorkStatus::Ready,
                            "operation_succeeded",
                            HistoryAudience::Requester,
                            catalog.revision,
                        )
                    });
                    if let Some((responder, owner_project, owner_workflow, owner_run, visit)) =
                        owner_meta
                    {
                        r.push_event_once(NewHistoryEvent {
                            actor: responder,
                            summary: Some(exported_summary),
                            project: Some(owner_project),
                            workflow: Some(owner_workflow),
                            operation: Some(op_name),
                            visit: Some(visit),
                            run_id: owner_run,
                            ..NewHistoryEvent::new(
                                op_at_ms,
                                WorkStatus::Finished,
                                "operation_succeeded",
                                HistoryAudience::Owner,
                                catalog.revision,
                            )
                        });
                    }
                }
                r.item.run_id = Some(run.clone());
                r.item.status = WorkStatus::Running;
                if let Some(project) = r.item.project.clone() {
                    r.push_related_run_once(RelatedRunLink {
                        run_id: run.clone(),
                        project: project.clone(),
                        workflow: r.item.workflow.clone(),
                        relation: "primary".to_string(),
                        stage_id: None,
                        visit: Some(FIRST_STAGE_VISIT),
                        audience: HistoryAudience::Requester,
                    });
                    r.push_event_once(NewHistoryEvent {
                        actor: Some(auth.actor_id.clone()),
                        summary: Some(format!("Confirmed and started run in `{project}`.")),
                        project: Some(project),
                        workflow: Some(r.item.workflow.clone()),
                        operation: r.item.operation.clone(),
                        run_id: Some(run),
                        initiative_id: r.item.initiative_id.clone(),
                        ..NewHistoryEvent::new(
                            now_ms,
                            WorkStatus::Running,
                            "run_started",
                            HistoryAudience::Requester,
                            catalog.revision,
                        )
                    });
                }
            }
            WorkAction::Start if !owner && r.item.run_id.is_some() => return to_val(view),
            WorkAction::Accept if owner && view.run_id.is_some() => return to_val(view),
            WorkAction::Decline if owner && view.status == WorkStatus::Declined => {
                return to_val(view)
            }
            WorkAction::Select if !owner && p.project.is_some() && p.project == view.project => {
                return to_val(view)
            }
            _ => return Err(denied()),
        }
        r.save(self)?;
        self.sync_initiative_after_handoff_response(&r, catalog.revision)
            .await?;
        self.work_response(r.view(self, &catalog, caller).ok_or_else(denied)?)
    }

    /// Starts the run of `item` for whoever confirms it and answers with its id once it exists: the
    /// run goes on in a task of its own.
    ///
    /// Words that came through a bridge are not to be trusted, also when the person confirms them
    /// in Yunta.
    async fn launch_item(
        &self,
        item: &WorkItem,
        auth: &AuthContext,
        opts: LaunchOptions<'_>,
    ) -> Result<RunId, ProtocolError> {
        let LaunchOptions {
            surface,
            record,
            input_map,
            visit,
        } = opts;
        let submitted = visit.is_none().then_some(&record.submitted);
        let project = item.project.as_deref().ok_or_else(denied)?;
        let target = self.engine_for_project(project)?;
        let report = target.validate_config_for_start(false, true)?;
        let launched = RunRequest {
            workflow: item.workflow.clone(),
            ..RunRequest::default()
        };
        self.check_unattended_start(
            project,
            &target,
            &report.effective,
            &launched,
            false,
            auth.remote,
        )
        .await?;
        if record.connector_account.is_some() {
            let caller = Caller {
                auth,
                workspace: None,
            };
            let current = record
                .view(self, &self.managed_catalog()?, caller)
                .ok_or_else(denied)?;
            if !current.can_respond
                || current.workspace != item.workspace
                || current.project != item.project
            {
                return Err(denied());
            }
        }
        let actor = auth.actor(surface);
        let source = item.source.clone().unwrap_or(WorkItemSource::Workspace);
        let external = submitted.is_none() || source.bridge().is_some();
        // The key says `attempt`, as every daemon wrote it, so what an older one launched is found
        // and not launched again.
        let key = match visit {
            Some(visit) if visit > FIRST_STAGE_VISIT => {
                format!("workspace:{}:{}:attempt:{visit}", item.id, item.workspace)
            }
            _ => format!("workspace:{}:{}", item.id, item.workspace),
        };
        let envelope = WorkItemEnvelope {
            source,
            external_id: item.id.clone(),
            fingerprint: key.clone(),
            idempotency_key: key,
            target: WorkItemTarget {
                project_id: project.to_owned(),
                workflow: item.workflow.clone(),
                priority: Default::default(),
                workspace: Some(item.workspace.clone()),
                work_item: Some(item.id.clone()),
            },
            trigger_actor: Default::default(),
            content_trust: if external {
                ContentTrust::ExternalUntrusted
            } else {
                ContentTrust::Internal
            },
            payload: WorkItemPayload {
                title: item.request.clone(),
                labels: submitted.map(|p| p.labels.clone()).unwrap_or_default(),
                facts: submitted.map(|p| p.facts.clone()).unwrap_or_default(),
                ..Default::default()
            },
            asked: None,
            before: None,
        };
        let policy = target
            .active_policy()
            .or_else(|| self.policy.active_policy());
        let destination = Destination {
            inputs: IngestionInputBindings::Literals(input_map.clone()),
            ..Destination::of_target(&envelope.target)
        };
        let work = WorkToAdmit {
            external_ref: submitted.and_then(|p| p.external_ref.clone()),
            ..WorkToAdmit::new(envelope, destination)
        };
        let admitted = target
            .admit_work_item(
                &work,
                policy.as_ref(),
                &actor,
                Some(yunta_engine::engine::PreloadedStartConfig {
                    config: report.effective,
                    revision: report.revision,
                    project_raw_bytes: report.project_raw_bytes,
                }),
                None,
                false,
            )
            .await?;
        let id = admitted.run.run_id;
        let run = match &admitted.to_drive {
            Some(run_id) => {
                self.drive_on(&target, run_id, actor, auth.remote, true)
                    .await?
            }
            None => target.get_run(&id)?,
        };
        if run.target.as_ref().and_then(|t| t.work_item.as_ref()) != Some(&item.id) {
            return Err(conflict());
        }
        self.outbox.notify_deliveries();
        self.publish_run_change(&run);
        Ok(id)
    }
}

const HANDOFF_APPROVAL_UNAVAILABLE_REASON: &str =
    "Only a distinct current owner approver for the live published operation can approve this run.";

enum HandoffEntryGateAccess {
    NotApplicable,
    Authorized { inputs: BTreeMap<String, String> },
    Denied { reason: &'static str },
}

fn initiative_key(id: &str) -> String {
    Digest::of_bytes(format!("initiative:{id}").as_bytes())
        .hex()
        .to_string()
}
