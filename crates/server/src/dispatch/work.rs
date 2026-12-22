//! Persist the requested destination before launching. A handoff exposes only its outcome
//! to the requester. Each side confirms its own run under its current grants.

use super::workspaces::{conflict, denied, permitted, storage_error, Catalog};
use super::*;
use serde::{Deserialize, Serialize};
use yunta_domain::event::RunStatus;
use yunta_domain::id::Digest;
use yunta_domain::ingestion::{
    ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemSource, WorkItemTarget,
};
use yunta_domain::initiative::{InitiativeSpec, InitiativeState};
use yunta_domain::workspaces::*;
use yunta_protocol::methods::Role;

#[derive(Serialize, Deserialize)]
struct Handoff {
    workspace: String,
    project: String,
    workflow: String,
    responder: Option<String>,
    run: Option<RunId>,
}

#[derive(Serialize, Deserialize)]
struct InitiativeAdmission {
    spec: Digest,
    principal: AuthContext,
    workspaces: BTreeMap<String, String>,
    reserved: BTreeMap<String, RunId>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    initiative: Option<InitiativeAdmission>,
    revision: i64,
    catalog_revision: i64,
    submitted: WorkSubmitParams,
    item: WorkItem,
    handoff: Option<Handoff>,
    #[serde(default)]
    admission: Option<Digest>,
}

struct Caller {
    auth: AuthContext,
    channel: Option<Channel>,
    workspace: Option<String>,
}

impl Caller {
    fn resolve(
        catalog: &Catalog,
        auth: &AuthContext,
        slack: Option<&SlackOrigin>,
        workspace: Option<&str>,
    ) -> Result<Self, ProtocolError> {
        if catalog.revision == 0 {
            return Err(ProtocolError::refused(
                "workspace_unconfigured",
                "No workspace catalog is configured.",
            ));
        }
        if auth.role != Role::BridgeRelay {
            if slack.is_some() {
                return Err(denied());
            }
            return Ok(Self {
                auth: auth.clone(),
                channel: None,
                workspace: workspace.map(str::to_owned),
            });
        }
        let s = slack.ok_or_else(denied)?;
        if [&s.team_id, &s.channel_id, &s.user_id, &s.trigger_id]
            .iter()
            .any(|x| x.trim().is_empty())
        {
            return Err(denied());
        }
        let (w, c) = catalog
            .items
            .iter()
            .find_map(|w| {
                w.channels
                    .iter()
                    .find(|c| c.team_id == s.team_id && c.channel_id == s.channel_id)
                    .map(|c| (w, c))
            })
            .ok_or_else(denied)?;
        if workspace.is_some_and(|id| id != w.id) {
            return Err(denied());
        }
        let identity = w
            .members
            .iter()
            .find(|m| m.slack_user_id.as_ref() == Some(&s.user_id))
            .ok_or_else(denied)?;
        let principal = AuthContext::remote_principal(
            identity.subject.clone(),
            Role::Runner,
            auth.project.clone(),
        );
        Ok(Self {
            auth: principal,
            channel: Some(c.clone()),
            workspace: Some(w.id.clone()),
        })
    }

    fn is_requester(&self, record: &Record) -> bool {
        self.auth.actor_id == record.item.actor
            && self
                .workspace
                .as_ref()
                .is_none_or(|id| id == &record.item.workspace)
            && self.channel.as_ref().is_none_or(|c| {
                record
                    .submitted
                    .slack
                    .as_ref()
                    .is_some_and(|s| s.team_id == c.team_id && s.channel_id == c.channel_id)
            })
    }

    fn approves(&self, catalog: &Catalog, record: &Record) -> bool {
        let Some(h) = &record.handoff else {
            return false;
        };
        if self.channel.is_some()
            || self.auth.actor_id == record.item.actor
            || self.workspace.as_ref().is_some_and(|id| id != &h.workspace)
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
            && permitted(w, &self.auth, &h.project, Access::Approve)
    }
}

impl Record {
    fn stream(&self) -> String {
        format!("item:{}", self.item.id)
    }
    fn save(&mut self, d: &Dispatcher) -> Result<(), ProtocolError> {
        self.revision += 1;
        d.append_record(&self.stream(), self.revision, self)
    }

    fn view(&self, d: &Dispatcher, catalog: &Catalog, caller: &Caller) -> Option<WorkItem> {
        let mut item = self.item.clone();
        if self.admission.is_some() && d.engine.get_run(item.run_id.as_ref()?).is_err() {
            return None;
        }
        if caller.approves(catalog, self) && item.status != WorkStatus::NeedsSelection {
            let h = self.handoff.as_ref()?;
            item.workspace = h.workspace.clone();
            item.workflow = h.workflow.clone();
            item.project = Some(h.project.clone());
            item.choices.clear();
            item.run_id = h.run.clone();
            item.status = if let Some(id) = &h.run {
                d.work_status(id)
            } else if item.status == WorkStatus::Declined {
                WorkStatus::Declined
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
            if caller.channel.is_some()
                || caller.auth.actor_id != item.actor
                || !d.initiative_visible(catalog, &caller.auth, id, Access::Read)
            {
                return None;
            }
            if let Some(w) = &caller.workspace {
                if !admission.workspaces.values().any(|id| id == w) {
                    return None;
                }
                item.workspace = w.clone();
            }
            let view = d.engine.initiative_get(id).ok()?;
            item.status = match view.state {
                InitiativeState::Completed => WorkStatus::Finished,
                InitiativeState::Failed | InitiativeState::Aborted => WorkStatus::Closed,
                InitiativeState::Paused => WorkStatus::Stopped,
                InitiativeState::Running => WorkStatus::Running,
                InitiativeState::Defined => return None,
            };
            return Some(item);
        }
        if !caller.is_requester(self) {
            return None;
        }
        let w = catalog.get(&item.workspace).ok()?;
        let allowed = |p: &str| permitted(w, &caller.auth, p, Access::Read);
        if !item
            .project
            .as_deref()
            .map_or_else(|| w.projects.iter().any(|p| allowed(p)), allowed)
        {
            return None;
        }
        item.choices
            .retain(|p| permitted(w, &caller.auth, p, Access::Run));
        item.suggest();
        if let Some(id) = &item.run_id {
            item.status = d.work_status(id);
        } else if let Some(id) = self.handoff.as_ref().and_then(|h| h.run.as_ref()) {
            item.status = d.work_status(id);
            if item.status == WorkStatus::Finished && item.project.is_some() {
                item.status = WorkStatus::Ready;
            }
        }
        item.can_respond = caller.auth.role != Role::Viewer
            && match item.status {
                WorkStatus::NeedsSelection => !item.choices.is_empty(),
                WorkStatus::Ready => item
                    .project
                    .as_deref()
                    .is_some_and(|p| permitted(w, &caller.auth, p, Access::Run)),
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
        req: &mut RunRequest,
    ) -> Result<Option<RunId>, ProtocolError> {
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
        let signature = Digest::of_bytes(&serde_json::to_vec(req).map_err(storage_error)?);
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
        };
        let mut record = Record {
            initiative: None,
            revision: 0,
            catalog_revision: catalog.revision,
            submitted,
            item,
            handoff: None,
            admission: Some(signature.clone()),
        };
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

    pub(super) fn admit_initiative(
        &self,
        spec: &InitiativeSpec,
        auth: &AuthContext,
        requested: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 && requested.is_none() {
            return Ok(());
        }
        let mut workspaces = BTreeMap::new();
        for stage in &spec.stages {
            let project = &stage.project_id;
            let workspace = if let Some(id) = requested {
                if !permitted(catalog.get(id)?, auth, project, Access::Run) {
                    return Err(denied());
                }
                id.to_string()
            } else {
                catalog.single_workspace(auth, project)?
            };
            workspaces.insert(project.clone(), workspace);
        }
        let id = initiative_key(&spec.id);
        let signature = Digest::of_bytes(&serde_json::to_vec(spec).map_err(storage_error)?);
        if let Some(record) = self.record(&id)? {
            let existing = record.initiative.ok_or_else(conflict)?;
            if existing.spec != signature
                || existing.principal.actor_id != auth.actor_id
                || existing.workspaces != workspaces
            {
                return Err(conflict());
            }
            return Ok(());
        }
        let workspace = workspaces.values().next().ok_or_else(denied)?.clone();
        let reserved = spec
            .stages
            .iter()
            .map(|s| (s.id.clone(), self.engine.allocate_run_id()))
            .collect();
        let item = WorkItem {
            suggested_project: None,
            preview: None,
            id,
            workspace,
            initiative_id: Some(spec.id.clone()),
            source: Some(WorkItemSource::Workspace),
            project: None,
            request: spec.description.clone(),
            workflow: spec.id.clone(),
            actor: auth.actor_id.clone(),
            status: WorkStatus::Running,
            choices: vec![],
            run_id: None,
            operation: None,
            can_respond: false,
        };
        let initiative = Some(InitiativeAdmission {
            spec: signature,
            principal: auth.clone(),
            workspaces,
            reserved,
        });
        Record {
            revision: 0,
            catalog_revision: catalog.revision,
            submitted: WorkSubmitParams::default(),
            item,
            handoff: None,
            admission: None,
            initiative,
        }
        .save(self)
    }

    pub(super) fn stage_admission(
        &self,
        spec: &InitiativeSpec,
        stage: &str,
        req: &mut RunRequest,
        actor: &mut Actor,
    ) -> Result<Option<RunId>, ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return Ok(None);
        }
        let id = initiative_key(&spec.id);
        let record = self.record(&id)?.ok_or_else(denied)?;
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
        admission
            .reserved
            .get(stage)
            .cloned()
            .map(Some)
            .ok_or_else(conflict)
    }

    pub(super) fn link_ingestion(
        &self,
        catalog: &Catalog,
        envelope: &WorkItemEnvelope,
        run_id: &RunId,
    ) -> Result<(), ProtocolError> {
        let Some(workspace) = &envelope.target.workspace else {
            return Ok(());
        };
        let run = self.engine.get_run(run_id)?;
        let target = run.target.ok_or_else(denied)?;
        let id = target.work_item.as_ref().ok_or_else(denied)?;
        if target.workspace.as_ref() != Some(workspace) {
            return Err(denied());
        }
        let actor = self.resolve_run_starter(run_id)?.ok_or_else(denied)?;
        let item = WorkItem {
            id: id.clone(),
            initiative_id: None,
            workspace: workspace.clone(),
            source: Some(envelope.source),
            project: Some(target.project_id),
            request: envelope.payload.title.clone(),
            workflow: run.workflow,
            actor,
            status: WorkStatus::Running,
            choices: vec![],
            run_id: Some(run_id.clone()),
            operation: None,
            can_respond: false,
            suggested_project: None,
            preview: None,
        };
        let mut record = Record {
            revision: 0,
            catalog_revision: catalog.revision,
            submitted: WorkSubmitParams::default(),
            item,
            handoff: None,
            admission: None,
            initiative: None,
        };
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
            Ok(RunStatus::Running | RunStatus::Waiting) => WorkStatus::Running,
            Ok(RunStatus::Closed) | Err(_) => WorkStatus::Closed,
        }
    }

    fn record(&self, id: &str) -> Result<Option<Record>, ProtocolError> {
        self.engine
            .store_arc()
            .workspace_head(&format!("item:{id}"))
            .map_err(store_err)?
            .map(|(_, body)| serde_json::from_str(&body).map_err(storage_error))
            .transpose()
    }

    pub(super) fn work_list(
        &self,
        p: WorkListParams,
        auth: &AuthContext,
    ) -> Result<Value, ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return to_val(Page::<WorkItem> {
                items: vec![],
                next_cursor: None,
            });
        }
        let caller = Caller::resolve(&catalog, auth, p.slack.as_ref(), p.workspace.as_deref())?;
        let mut items = Vec::new();
        for body in self
            .engine
            .store_arc()
            .workspace_items()
            .map_err(store_err)?
        {
            let record: Record = serde_json::from_str(&body).map_err(storage_error)?;
            if let Some(target) = &p.target {
                if &record.item.id != target
                    && !record
                        .item
                        .run_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == target)
                {
                    continue;
                }
            } else if let Some(thread) = p.slack.as_ref().and_then(|s| s.thread_ts.as_ref()) {
                if record
                    .submitted
                    .slack
                    .as_ref()
                    .and_then(|s| s.thread_ts.as_ref())
                    != Some(thread)
                {
                    continue;
                }
            }
            if let Some(mut item) = record.view(self, &catalog, &caller) {
                if caller.channel.is_some() && p.target.is_some() {
                    self.preview_work(&mut item)?;
                }
                items.push(item);
            }
        }
        if caller.channel.is_some() && p.target.is_none() {
            if let [only] = items.as_mut_slice() {
                self.preview_work(only)?;
            }
        }
        to_val(Page {
            items,
            next_cursor: None,
        })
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

    fn work_response(&self, mut item: WorkItem) -> Result<Value, ProtocolError> {
        self.preview_work(&mut item)?;
        to_val(item)
    }

    pub(super) fn work_submit(
        &self,
        p: WorkSubmitParams,
        auth: &AuthContext,
    ) -> Result<Value, ProtocolError> {
        let catalog = self.catalog()?;
        let caller = Caller::resolve(&catalog, auth, p.slack.as_ref(), p.workspace.as_deref())?;
        let w = catalog.get(caller.workspace.as_deref().ok_or_else(denied)?)?;
        if p.request.trim().is_empty() || p.idempotency_key.trim().is_empty() {
            return Err(ProtocolError::invalid(
                "work_request",
                "Provide a request and idempotency key.",
            ));
        }
        let actor = &caller.auth.actor_id;
        let key = serde_json::to_vec(&(actor, &w.id, &p.slack, &p.idempotency_key))
            .map_err(storage_error)?;
        let id = Digest::of_bytes(&key).hex().to_string();
        let replay = |r: Record| {
            if r.submitted != p {
                return Err(conflict());
            }
            self.work_response(r.view(self, &catalog, &caller).ok_or_else(denied)?)
        };
        if let Some(r) = self.record(&id)? {
            return replay(r);
        }
        let mut eligible = Vec::new();
        let standalone = p.operation.is_some() && p.workflow.is_empty() && p.project.is_none();
        for project in &w.projects {
            if permitted(w, &caller.auth, project, Access::Run)
                && (standalone
                    || self
                        .workflow_available(project, &p.workflow)
                        .unwrap_or(false))
            {
                eligible.push(project.clone());
            }
        }
        if eligible.is_empty() {
            return Err(denied());
        }
        let handoff = p
            .operation
            .as_deref()
            .map(|name| {
                let (owner, op) = catalog.operation(&w.id, name)?;
                Ok::<_, ProtocolError>(Handoff {
                    workspace: owner.id.clone(),
                    project: op.project.clone(),
                    workflow: op.workflow.clone(),
                    responder: None,
                    run: None,
                })
            })
            .transpose()?;
        let default = caller.channel.as_ref().and_then(|c| c.project.as_deref());
        let (project, choices, status) = if standalone {
            (None, vec![], WorkStatus::Requested)
        } else {
            match resolve_target(eligible, p.project.as_deref(), default) {
                Resolution::Unavailable => return Err(denied()),
                Resolution::NeedsSelection { projects } => {
                    (None, projects, WorkStatus::NeedsSelection)
                }
                Resolution::Ready { project } => (
                    Some(project),
                    vec![],
                    if handoff.is_some() {
                        WorkStatus::Requested
                    } else {
                        WorkStatus::Ready
                    },
                ),
            }
        };
        let item = WorkItem {
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: Some(if p.slack.is_some() {
                WorkItemSource::Slack
            } else {
                WorkItemSource::Workspace
            }),
            id: id.clone(),
            workspace: w.id.clone(),
            request: p.request.clone(),
            workflow: p.workflow.clone(),
            project,
            operation: p.operation.clone(),
            choices,
            actor: actor.clone(),
            status,
            run_id: None,
            can_respond: false,
        };
        let mut r = Record {
            initiative: None,
            revision: 0,
            catalog_revision: catalog.revision,
            submitted: p.clone(),
            item,
            handoff,
            admission: None,
        };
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
    ) -> Result<Value, ProtocolError> {
        let catalog = self.catalog()?;
        let caller = Caller::resolve(&catalog, auth, p.slack.as_ref(), None)?;
        let mut r = self.record(&p.id)?.ok_or_else(denied)?;
        let view = r.view(self, &catalog, &caller).ok_or_else(denied)?;
        let owner = caller.approves(&catalog, &r);
        if p.action != WorkAction::Select && p.project.is_some() {
            return Err(denied());
        }
        match p.action {
            WorkAction::Select if !owner && view.status == WorkStatus::NeedsSelection => {
                let project = p.project.ok_or_else(denied)?;
                if !view.choices.contains(&project) {
                    return Err(denied());
                }
                r.item.project = Some(project);
                r.item.choices.clear();
                r.item.status = if r.handoff.is_some() {
                    WorkStatus::Requested
                } else {
                    WorkStatus::Ready
                };
            }
            WorkAction::Decline if owner && view.can_respond => {
                let h = r.handoff.as_mut().ok_or_else(denied)?;
                if h.responder.is_some() {
                    return Err(conflict());
                }
                h.responder = Some(caller.auth.actor_id.clone());
                r.item.status = WorkStatus::Declined;
            }
            WorkAction::Accept if owner && view.can_respond => {
                let h = r.handoff.as_mut().ok_or_else(denied)?;
                if h.responder.is_none() {
                    h.responder = Some(caller.auth.actor_id.clone());
                    r.save(self)?;
                }
                let run = self
                    .launch_item(&view, &caller, auth, surface, true)
                    .await?;
                r.handoff.as_mut().ok_or_else(denied)?.run = Some(run);
                r.item.status = WorkStatus::Running;
            }
            WorkAction::Start if !owner && view.status == WorkStatus::Ready && view.can_respond => {
                let run = self
                    .launch_item(&view, &caller, auth, surface, r.submitted.slack.is_some())
                    .await?;
                r.item.run_id = Some(run);
                r.item.status = WorkStatus::Running;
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
        self.work_response(r.view(self, &catalog, &caller).ok_or_else(denied)?)
    }

    async fn launch_item(
        &self,
        item: &WorkItem,
        caller: &Caller,
        auth: &AuthContext,
        surface: Surface,
        external: bool,
    ) -> Result<RunId, ProtocolError> {
        let project = item.project.as_deref().ok_or_else(denied)?;
        let target = self.engine_for_project(project)?;
        let report = target.validate_config_for_start(false, true)?;
        let runners =
            self.referenced_runners_for_workflow(&target, &item.workflow, &report.effective, false);
        self.policy.check_run_start_for_project_with_runners(
            project,
            &report.effective,
            runners.as_deref(),
            auth.remote,
            now_epoch_ms(),
        )?;
        let mut actor = Actor::person(&caller.auth.actor_id, surface);
        if caller.channel.is_some() {
            actor.relayed_by = Some(auth.actor_id.clone());
        }
        let key = format!("workspace:{}:{}", item.id, item.workspace);
        let envelope = WorkItemEnvelope {
            source: if caller.channel.is_some() {
                WorkItemSource::Slack
            } else {
                WorkItemSource::Workspace
            },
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
                ..Default::default()
            },
            callback: None,
        };
        let policy = target
            .active_policy()
            .or_else(|| self.policy.active_policy());
        let route = yunta_engine::engine::ResolvedIngestionRoute {
            project_id: project.to_owned(),
            workflow: item.workflow.clone(),
            input_map: BTreeMap::new(),
        };
        let (result, _) = target
            .ingest_work_item_with_resolved_route(
                &IngestionSubmitParams {
                    envelope,
                    cooldown_ms: None,
                },
                policy.as_ref(),
                actor,
                Some((report.effective, report.revision)),
                Some(route),
                None,
                false,
            )
            .await?;
        let id = result.run_id.ok_or_else(conflict)?;
        let run = target.get_run(&id)?;
        if run.target.as_ref().and_then(|t| t.work_item.as_ref()) != Some(&item.id) {
            return Err(conflict());
        }
        self.outbox.notify_deliveries();
        self.publish_run_change(&run);
        Ok(id)
    }
}

fn initiative_key(id: &str) -> String {
    Digest::of_bytes(format!("initiative:{id}").as_bytes())
        .hex()
        .to_string()
}
