//! Intersect the authenticated role and token scope with live project grants.
//! Aggregate reads filter rows. A single-project request reuses the existing scoped
//! dispatcher so downstream code sees the same boundary as a project-bound token.

use super::routing::workspace_required;
use super::workspaces::{denied, manager, permitted, Catalog};
use super::*;
use yunta_domain::workspaces::{Access, Workspace};
use yunta_engine::engine::Engine;
use yunta_engine::side_chat::{Person, Reader};
use yunta_engine::thread::RunReader;
use yunta_protocol::bridges::BridgeUse;
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::views::{DecisionView, RunView, SubscriptionEvent};

impl Catalog {
    pub fn restricted(&self, auth: &AuthContext) -> bool {
        self.revision > 0 && !manager(auth) && !matches!(auth.role, Role::Worker | Role::Deployer)
    }

    /// Even a server with no workspaces separates the runs of its connections.
    pub(super) fn filters_runs(&self, auth: &AuthContext) -> bool {
        self.restricted(auth) || auth.role == Role::BridgeRelay || auth.relayed.is_some()
    }

    pub fn scope_request(
        &self,
        d: &Dispatcher,
        auth: &AuthContext,
        method: &str,
        params: &Value,
    ) -> Result<Option<AuthContext>, ProtocolError> {
        if !self.filters_runs(auth) {
            return Ok(None);
        }
        let rpc = Method::parse(method).ok_or_else(denied)?;
        let grants = rpc == Method::RunResume && {
            let submitted: ResumeSubmission = parse_params(params.clone())?;
            submitted.resume.grant.is_some()
        };
        let level = if grants {
            access_of(Method::RunGrant)
        } else {
            access_of(rpc)
        };
        let run_id = params.get("run_id").and_then(Value::as_str);
        let scoped = |project| {
            let mut scoped = auth.clone();
            scoped.project = Some(project);
            scoped.authorize(rpc)?;
            Ok(Some(scoped))
        };
        // A full run id skips suffix resolution. Parse a note the same way as its handler,
        // which selects the batch even when there is also a top-level run id.
        let run = if rpc == Method::DecisionNote {
            match parse_params(params.clone())? {
                DecisionNoteRequest::Batch { batch } => batch.into_iter().next().map(|p| p.run_id),
                DecisionNoteRequest::Single(p) => Some(p.run_id),
            }
        } else {
            run_id.map(RunId::parse).transpose().map_err(|_| denied())?
        };
        if let Some(id) = &run {
            if let Some(project) = d.connector_run_project(self, auth, id, level)? {
                return scoped(project);
            }
        }
        if !self.restricted(auth) {
            return Ok(None);
        }
        match method {
            "initialize" | "subscribe" | "unsubscribe" | "project.list" | "run.list"
            | "initiative.list" | "daemon.status" | "policy.status" | "provider.list"
            | "provider.models" | "provider.status" | "events.since" | "events.ack" => {
                return Ok(None)
            }
            "decision.list" if run_id.is_none() => return Ok(None),
            "provider.prices" | "provider.quotas"
                if params.get("project").is_none_or(Value::is_null) =>
            {
                return Ok(None);
            }
            "initiative.define" | "initiative.check" => {
                let p: InitiativeDefineParams = parse_params(params.clone())?;
                if p.spec
                    .stages
                    .iter()
                    .any(|s| !self.accessible(auth, &s.project_id, level))
                {
                    return Err(denied());
                }
                return Ok(None);
            }
            m if m.starts_with("initiative.") => {
                let p: InitiativeIdParams = parse_params(params.clone())?;
                if !d.initiative_visible(self, auth, &p.id, level) {
                    return Err(denied());
                }
                return Ok(None);
            }
            _ => {}
        }
        let place = match rpc {
            Method::WorkflowGet | Method::WorkflowSave => params
                .get("place")
                .filter(|p| !p.is_null())
                .cloned()
                .map(parse_params::<WorkflowPlace>)
                .transpose()?,
            _ => None,
        };
        let requested = match &place {
            Some(WorkflowPlace::OtherProject { project }) => Some(project.as_str()),
            _ => params
                .get("project")
                .or_else(|| params.get("project_id"))
                .or_else(|| {
                    (method == "project.get")
                        .then(|| params.get("name"))
                        .flatten()
                })
                .and_then(Value::as_str),
        }
        .map(str::trim)
        .filter(|s| !s.is_empty());
        let project = if let Some(id) = &run {
            d.resolve_run_spend_project(id).ok_or_else(denied)?
        } else if let Some(id) = requested.or(auth.project.as_deref()) {
            id.to_string()
        } else {
            let choices = self
                .items
                .iter()
                .flat_map(|w| &w.projects)
                .filter(|p| self.accessible(auth, p, level))
                .collect::<BTreeSet<_>>();
            if choices.len() != 1 {
                return Err(denied());
            }
            choices.first().ok_or_else(denied)?.to_string()
        };
        if !self.accessible(auth, &project, level) {
            return Err(denied());
        }
        scoped(project)
    }

    pub fn check_launch(
        &self,
        auth: &AuthContext,
        project: &str,
        run: &mut RunRequest,
    ) -> Result<(), ProtocolError> {
        if run.work_item.is_some() {
            return Err(denied());
        }
        if let Some(id) = &run.workspace {
            if !permitted(self.get(id)?, auth, project, Access::Run) {
                return Err(denied());
            }
        } else if self.restricted(auth) {
            run.workspace = Some(self.single_workspace(auth, project)?);
        }
        Ok(())
    }

    pub fn single_workspace(
        &self,
        auth: &AuthContext,
        project: &str,
    ) -> Result<String, ProtocolError> {
        let runs_it = |w: &&Workspace| permitted(w, auth, project, Access::Run);
        let eligible: Vec<&Workspace> = self.items.iter().filter(runs_it).collect();
        match eligible.as_slice() {
            [] => Err(denied()),
            [only] => Ok(only.id.clone()),
            several => Err(workspace_required(several.iter().map(|w| w.id.as_str()))),
        }
    }

    pub fn source_visible(&self, auth: &AuthContext, source: &str) -> bool {
        !self.restricted(auth)
            || auth.project.as_ref().is_some_and(|p| {
                self.items.iter().any(|w| {
                    permitted(w, auth, p, Access::Read) && w.knowledge.iter().any(|s| s == source)
                })
            })
    }
}

fn access_of(method: Method) -> Access {
    match method.min_role() {
        Role::Viewer => Access::Read,
        Role::Runner => Access::Run,
        _ => Access::Approve,
    }
}

impl Dispatcher {
    /// Whether whoever calls could call `method` on this run, by the rules that request meets. For a
    /// bridge it is about what it does by itself, and not about what it brings for people.
    pub(super) fn may(&self, c: &Catalog, auth: &AuthContext, run: &RunId, method: Method) -> bool {
        let by_itself = || method.for_bridges().is_some_and(BridgeUse::by_itself);
        (auth.role != Role::BridgeRelay || by_itself())
            && auth.authorize(method).is_ok()
            && self.run_accessible(c, auth, run, access_of(method))
    }

    /// Whether whoever calls may answer the decisions of this run, before what each gate says of
    /// its own approvers.
    pub(super) fn may_answer(&self, c: &Catalog, auth: &AuthContext, run: &RunId) -> bool {
        self.may(c, auth, run, Method::DecisionResolve)
            && self
                .resolve_run_starter(run)
                .and_then(|starter| {
                    self.policy
                        .check_decision_approver(starter.as_deref(), &auth.actor_id)
                })
                .is_ok()
    }

    pub(super) fn run_reader(&self, c: &Catalog, auth: &AuthContext, run: &RunId) -> RunReader {
        RunReader {
            actor: auth.actor_id.clone(),
            names: self.names_of(auth),
            groups: auth.groups.clone(),
            remote: auth.remote,
            prices: self.policy.prices(),
            may_answer: self.may_answer(c, auth, run),
            may_message: self.may(c, auth, run, Method::SessionSteer),
            may_start: self.may(c, auth, run, Method::RunStart),
        }
    }

    /// Whose side chat a request reads: whoever this daemon authenticated, never somebody the
    /// request names.
    pub(super) fn side_chat_reader(&self, c: &Catalog, auth: &AuthContext, run: &RunId) -> Reader {
        Reader {
            person: if auth.remote {
                Person::Named(auth.actor_id.trim().to_string())
            } else {
                Person::Local
            },
            of_run: self.run_reader(c, auth, run),
            can_ask: self.may(c, auth, run, Method::SideChatAsk),
        }
    }

    /// A decision as whoever calls reads it: projected again from events redacted for somebody on
    /// another machine, in words with no dollars for somebody who may not see prices and, when it
    /// has a plan, with `your` where they wrote the note.
    pub(super) fn decision_for_reader(
        &self,
        c: &Catalog,
        auth: &AuthContext,
        eng: &Engine,
        mut view: DecisionView,
    ) -> Result<DecisionView, ProtocolError> {
        let hides_prices = self.policy.prices() == Prices::Hidden;
        if auth.remote || hides_prices || view.card.is_some() {
            let nothing_drafted = yunta_engine::notes::AnswerDraft::default();
            let reader = self.run_reader(c, auth, &view.run);
            view = eng.get_decision_for_reader(&view.run, &view.id, &nothing_drafted, &reader)?;
        }
        self.show_what_is_theirs(auth, &mut view)?;
        Ok(view)
    }

    /// Fills in what of a decision is about whoever reads it: the notes they wrote, and the places
    /// of its evidence they opened.
    pub(super) fn show_what_is_theirs(
        &self,
        auth: &AuthContext,
        decision: &mut DecisionView,
    ) -> Result<(), ProtocolError> {
        let reader = self.canonical_actor_key(auth);
        let opened = self.opened_places_for_actor(&reader, &decision.id, None)?;
        decision.opened_places = opened.into_iter().collect();
        let names = self.names_of(auth);
        let before = decision.previous_round.iter_mut();
        let before = before.flat_map(|round| &mut round.notes);
        for note in decision.notes.iter_mut().chain(before) {
            note.mine = names.contains(&note.author);
        }
        Ok(())
    }

    /// Every name the log may hold what whoever calls did under.
    fn names_of(&self, auth: &AuthContext) -> BTreeSet<String> {
        [auth.actor_id.clone(), self.canonical_actor_key(auth)].into()
    }

    /// The runs of `runs` that whoever calls may read, of `project` alone when there is one. Fails
    /// when the store does not say whose a run is, because a list that misses a run reads as if the
    /// run were gone.
    pub(super) fn readable_runs(
        &self,
        c: &Catalog,
        auth: &AuthContext,
        project: Option<&str>,
        runs: Vec<RunView>,
    ) -> Result<Vec<RunView>, ProtocolError> {
        let restricted = c.restricted(auth);
        if !c.filters_runs(auth) && project.is_none() {
            return Ok(runs);
        }
        let mut readable = Vec::with_capacity(runs.len());
        for run in runs {
            match self.connector_run_project(c, auth, &run.id, Access::Read) {
                Ok(Some(of)) => {
                    if project.is_none_or(|project| project == of) {
                        readable.push(run);
                    }
                    continue;
                }
                Ok(None) => {}
                Err(error) if matches!(error.code, ErrorCode::Forbidden | ErrorCode::NotFound) => {
                    continue
                }
                Err(error) => return Err(error),
            }
            if !restricted && project.is_none() {
                readable.push(run);
                continue;
            }
            let Some(of) = self.project_of_run(&run.id)? else {
                continue;
            };
            let may_read = !restricted || c.accessible(auth, &of, Access::Read);
            if may_read && project.is_none_or(|project| project == of) {
                readable.push(run);
            }
        }
        Ok(readable)
    }

    pub(super) fn run_visible(&self, c: &Catalog, auth: &AuthContext, id: &RunId) -> bool {
        self.run_accessible(c, auth, id, Access::Read)
    }

    pub(super) fn run_accessible(
        &self,
        c: &Catalog,
        auth: &AuthContext,
        id: &RunId,
        level: Access,
    ) -> bool {
        if !c.filters_runs(auth) {
            return true;
        }
        match self.connector_run_project(c, auth, id, level) {
            Ok(Some(_)) => true,
            Ok(None) if !c.restricted(auth) => auth
                .project
                .as_deref()
                .is_none_or(|project| self.run_belongs_to_project(id, project)),
            Ok(None) => self
                .resolve_run_spend_project(id)
                .is_some_and(|project| c.accessible(auth, &project, level)),
            Err(_) => false,
        }
    }

    pub(super) fn initiative_visible(
        &self,
        c: &Catalog,
        auth: &AuthContext,
        id: &str,
        level: Access,
    ) -> bool {
        !c.restricted(auth)
            || self.engine.store_arc().get_initiative(id).is_ok_and(|row| {
                row.is_some_and(|(spec, _)| {
                    !spec.stages.is_empty()
                        && spec
                            .stages
                            .iter()
                            .all(|s| c.accessible(auth, &s.project_id, level))
                })
            })
    }

    pub(super) fn filter_managed(
        &self,
        c: &Catalog,
        auth: &AuthContext,
        notif: RpcNotification,
    ) -> Option<RpcNotification> {
        let event: SubscriptionEvent = serde_json::from_value(notif.params.clone()).ok()?;
        let managed = if let Some(bridge) = calling_bridge(auth).ok()? {
            self.connectors
                .admit(auth, Method::Subscribe, &Value::Null)
                .ok()?;
            self.connectors.managed(&bridge).ok()?
        } else {
            false
        };
        let can_read = |p: &str| {
            !managed
                && auth.project.as_deref().is_none_or(|project| p == project)
                && c.accessible(auth, p, Access::Read)
        };
        let visible = match event {
            SubscriptionEvent::RunChanged { change, .. } => {
                self.run_visible(c, auth, &change.run_id)
            }
            SubscriptionEvent::RunVoice { run_id, .. }
            | SubscriptionEvent::DecisionsChanged { run_id, .. } => {
                self.run_visible(c, auth, &run_id)
            }
            SubscriptionEvent::RunDeleted { project_id, .. } => {
                project_id.as_deref().is_some_and(can_read)
            }
            SubscriptionEvent::InitiativesChanged { initiative_id, .. } => {
                !managed
                    && self.initiative_visible(c, auth, &initiative_id, Access::Read)
                    && auth
                        .project
                        .as_deref()
                        .is_none_or(|p| self.initiative_belongs_to_project(&initiative_id, p))
            }
            SubscriptionEvent::ResyncRequired { .. } => true,
            SubscriptionEvent::MergeQueueChanged {
                topic,
                project_id,
                mut status,
            } => {
                status.items.retain(|i| can_read(&i.project_id));
                let project_id = project_id.filter(|p| can_read(p));
                if project_id.is_none() && status.items.is_empty() {
                    return None;
                }
                return Some(
                    SubscriptionEvent::MergeQueueChanged {
                        topic,
                        project_id,
                        status,
                    }
                    .into_notification(),
                );
            }
        };
        visible.then_some(notif)
    }
}
