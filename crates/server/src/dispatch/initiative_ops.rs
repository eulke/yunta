//! Audience-filtered work detail projection (`history`, `runs`, `explanation`) and
//! first-class published-operation stages inside multi-repository `Initiative` DAGs.
//!
//! Operation stages run in the owner's workspace under owner approval with untrusted
//! external inputs, export only declared safe scalar outputs back to downstream stages,
//! and never expose owner workspace, project, workflow, actor, run ID, or private
//! artifacts to the consumer audience.

use super::routing::workspace_required;
use super::work::{
    Caller, Handoff, HistoryAudience, NewHistoryEvent, Record, RelatedRunLink, StoredHistoryEvent,
};
use super::workspaces::{conflict, denied, effective_access, permitted, storage_error, Catalog};
use super::*;
use serde::Deserialize;
use std::sync::OnceLock;
use yunta_domain::event::{CriterionVerdict, DecisionKind, EventBody, RunStatus};
use yunta_domain::id::Digest;
use yunta_domain::ingestion::WorkItemSource;
use yunta_domain::initiative::{
    extract_stage_refs, render_stage_inputs, InitiativeSpec, InitiativeStageRuntime,
    InitiativeStageSpec, InitiativeStageStatus, InitiativeView, FIRST_STAGE_VISIT,
};
use yunta_domain::mark::Marked;
use yunta_domain::visits::visited_again;
use yunta_domain::workspaces::*;
use yunta_engine::engine::{OperationContractCheck, StageCompletion};

/// Maximum compare-and-swap retry attempts when merging concurrent updates to one work record.
const MAX_WORK_RECORD_CAS_RETRIES: usize = 8;

type InitiativeLockMap = Mutex<BTreeMap<(PathBuf, String), Arc<tokio::sync::Mutex<()>>>>;

/// Requester-audience milestone appended to a parent initiative work record with CAS retry.
pub(super) struct ParentInitiativeEvent {
    pub(super) status: WorkStatus,
    pub(super) kind: &'static str,
    pub(super) stage_id: Option<String>,
    pub(super) visit: Option<u32>,
    pub(super) operation: Option<String>,
    pub(super) run_link: Option<RelatedRunLink>,
    pub(super) summary: Option<String>,
    pub(super) catalog_revision: i64,
}

struct FailedOperationHandoff<'a> {
    spec: &'a InitiativeSpec,
    stage_spec: &'a InitiativeStageSpec,
    visit: u32,
    op_name: &'a str,
    owner_run_id: &'a RunId,
    reason: &'a str,
    owner_summary: &'a str,
    catalog_revision: i64,
}

/// Terminal outcome derived from the owner run and live catalog for a direct non-initiative handoff.
pub(super) enum DirectHandoffOutcome {
    Succeeded {
        outputs: BTreeMap<String, String>,
        at_ms: Option<i64>,
    },
    Failed {
        reason: String,
        at_ms: Option<i64>,
    },
    Revoked {
        reason: String,
    },
}

/// Computes a deterministic work-item identifier for one `(initiative, stage, visit)` operation
/// handoff so ticks, retries, and daemon restarts never duplicate owner requests.
pub(super) fn initiative_operation_work_id(
    initiative_id: &str,
    stage_id: &str,
    visit: u32,
) -> Result<String, ProtocolError> {
    let bytes = serde_json::to_vec(&("initiative_op", initiative_id, stage_id, visit))
        .map_err(storage_error)?;
    Ok(Digest::of_bytes(&bytes).hex().to_string())
}

/// Computes the storage key inside `InitiativeAdmission.reserved` for one stage visit.
pub(super) fn stage_reservation_key(stage_id: &str, visit: u32) -> String {
    if visit <= FIRST_STAGE_VISIT {
        stage_id.to_string()
    } else {
        format!("{stage_id}#{visit}")
    }
}

/// ` (2nd visit)`, after what a stage did, once the initiative came back to the stage.
pub(super) fn in_visit(visit: u32) -> String {
    visited_again(visit).map_or_else(String::new, |again| format!(" ({again})"))
}

fn operation_succeeded_summary(op_name: &str, outputs: &BTreeMap<String, String>) -> String {
    if outputs.is_empty() {
        format!("Published operation `{op_name}` succeeded.")
    } else {
        let keys: Vec<&str> = outputs.keys().map(String::as_str).collect();
        format!(
            "Published operation `{op_name}` succeeded with declared outputs: {}.",
            keys.join(", ")
        )
    }
}

fn history_entry_from_stored(ev: &StoredHistoryEvent, owner_view: bool) -> WorkHistoryEntry {
    WorkHistoryEntry {
        revision: ev.revision,
        status: ev.status,
        kind: ev.kind.clone(),
        at_ms: ev.at_ms,
        actor: ev.actor.clone(),
        summary: ev.summary.clone(),
        project: ev.project.clone(),
        workflow: ev.workflow.clone(),
        operation: ev.operation.clone(),
        stage_id: ev.stage_id.clone(),
        run_id: ev.run_id.clone(),
        initiative_id: if owner_view {
            None
        } else {
            ev.initiative_id.clone()
        },
        catalog_revision: ev.catalog_revision,
    }
}

impl Dispatcher {
    /// Returns a process-local async mutex scoped to `(data_dir, initiative_id)` so concurrent
    /// ticks, handoff responses, and resumes serialize state transitions for the same initiative.
    pub(super) fn initiative_mutex(&self, initiative_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        static LOCKS: OnceLock<InitiativeLockMap> = OnceLock::new();
        let map = LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
        let key = (
            self.engine.data_dir().to_path_buf(),
            initiative_id.to_string(),
        );
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn update_record_with_retry<F>(
        &self,
        record_id: &str,
        mut apply: F,
    ) -> Result<Option<Record>, ProtocolError>
    where
        F: FnMut(&mut Record) -> Result<bool, ProtocolError>,
    {
        for _ in 0..MAX_WORK_RECORD_CAS_RETRIES {
            let Some(mut record) = self.record(record_id)? else {
                return Ok(None);
            };
            record.seed_legacy_initial_events();
            let changed = apply(&mut record)?;
            if !changed {
                return Ok(Some(record));
            }
            match record.save(self) {
                Ok(()) => return Ok(Some(record)),
                Err(err) if err.code == ErrorCode::Conflict => continue,
                Err(err) => return Err(err),
            }
        }
        Err(conflict())
    }

    /// Evaluates the live terminal outcome of a direct non-initiative operation handoff.
    pub(super) fn evaluate_direct_handoff_outcome(
        &self,
        record: &Record,
        catalog: &Catalog,
        allow_person: bool,
    ) -> Option<DirectHandoffOutcome> {
        let h = record.handoff.as_ref()?;
        if h.initiative_id.is_some()
            || record.item.status == WorkStatus::Declined
            || record.has_terminal_operation_event()
        {
            return None;
        }
        let op_name = record.item.operation.as_deref().unwrap_or("operation");
        let live_op = catalog
            .operation(&record.item.workspace, op_name)
            .ok()
            .filter(|(owner, op)| {
                owner.id == h.workspace && op.project == h.project && op.workflow == h.workflow
            });
        if live_op.is_none() && record.item.run_id.is_none() {
            return Some(DirectHandoffOutcome::Revoked {
                reason: format!("Published operation `{op_name}` was revoked."),
            });
        }
        let owner_run_id = h.run.as_ref()?;
        let owner_engine = self
            .engine_for_project(&h.project)
            .unwrap_or_else(|_| Arc::clone(&self.engine));
        let owner_status = owner_engine
            .get_run(owner_run_id)
            .or_else(|_| self.engine.get_run(owner_run_id))
            .map(|r| r.status)
            .unwrap_or(RunStatus::Closed);
        let owner_events = owner_engine
            .events_for_run(owner_run_id)
            .or_else(|_| self.engine.events_for_run(owner_run_id))
            .unwrap_or_default();
        match owner_status {
            RunStatus::Closed => {
                let at_ms = owner_events.iter().rev().find_map(|ev| match &ev.body {
                    EventBody::RunClosed => Some(ev.at.as_millis()),
                    _ => None,
                });
                Some(DirectHandoffOutcome::Failed {
                    reason: format!("Published operation `{op_name}` closed before completing."),
                    at_ms,
                })
            }
            RunStatus::Finished => {
                let at_ms = owner_events.iter().rev().find_map(|ev| match &ev.body {
                    EventBody::RunFinished { .. } => Some(ev.at.as_millis()),
                    _ => None,
                });
                let Some((_, live_op)) = live_op else {
                    return Some(DirectHandoffOutcome::Succeeded {
                        outputs: h.outputs.clone(),
                        at_ms,
                    });
                };
                let allowed_outputs: Vec<String> = h
                    .declared_outputs
                    .iter()
                    .filter(|k| live_op.outputs.iter().any(|live| live == *k))
                    .cloned()
                    .collect();
                if allowed_outputs.len() != h.declared_outputs.len() {
                    return Some(DirectHandoffOutcome::Failed {
                        reason: format!(
                            "Published operation `{op_name}` output contract changed before completion."
                        ),
                        at_ms,
                    });
                }
                if allowed_outputs.is_empty() {
                    return Some(DirectHandoffOutcome::Succeeded {
                        outputs: BTreeMap::new(),
                        at_ms,
                    });
                }
                if !h.outputs.is_empty()
                    && allowed_outputs
                        .iter()
                        .all(|key| h.outputs.contains_key(key))
                {
                    return Some(DirectHandoffOutcome::Succeeded {
                        outputs: h.outputs.clone(),
                        at_ms,
                    });
                }
                match owner_engine.evaluate_declared_outputs(
                    owner_run_id,
                    &allowed_outputs,
                    allow_person,
                ) {
                    Ok(outputs) => Some(DirectHandoffOutcome::Succeeded { outputs, at_ms }),
                    Err(_) => Some(DirectHandoffOutcome::Failed {
                        reason: format!(
                            "Published operation `{op_name}` did not produce declared outputs."
                        ),
                        at_ms,
                    }),
                }
            }
            RunStatus::Running | RunStatus::Waiting | RunStatus::Held | RunStatus::Stopped => None,
        }
    }

    /// Resolves the consumer workspace for one stage under `auth` and optional explicit `requested`
    /// workspace, ensuring the caller holds at least `level` on `stage.project_id`.
    pub(super) fn resolve_stage_workspace(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        project: &str,
        operation: Option<&str>,
        requested: Option<&str>,
        level: Access,
    ) -> Result<String, ProtocolError> {
        if let Some(id) = requested {
            let ws = catalog.get(id)?;
            if !permitted(ws, auth, project, level) {
                return Err(denied());
            }
            return Ok(ws.id.clone());
        }
        let mut eligible: Vec<&Workspace> = catalog
            .items
            .iter()
            .filter(|w| permitted(w, auth, project, level))
            .collect();
        if let Some(op_name) = operation {
            let with_op: Vec<&Workspace> = eligible
                .iter()
                .copied()
                .filter(|w| catalog.operation(&w.id, op_name).is_ok())
                .collect();
            if !with_op.is_empty() {
                eligible = with_op;
            }
        }
        match eligible.as_slice() {
            [] => Err(denied()),
            [only] => Ok(only.id.clone()),
            several => Err(workspace_required(several.iter().map(|w| w.id.as_str()))),
        }
    }

    /// Validates all published-operation stages in `spec` against the live workspace catalog
    /// and owner workflows, returning audience-safe errors that never reveal private owner names.
    pub(super) fn validate_initiative_operations(
        &self,
        catalog: &Catalog,
        auth: &AuthContext,
        spec: &InitiativeSpec,
        requested_workspace: Option<&str>,
        access: Access,
    ) -> Result<Vec<String>, ProtocolError> {
        let has_ops = spec.stages.iter().any(|s| s.operation.is_some());
        if !has_ops {
            return Ok(Vec::new());
        }
        if catalog.revision == 0 {
            return Ok(vec![
                "published operation stages require a configured workspace catalog".to_string(),
            ]);
        }
        let mut errors = Vec::new();
        let allow_person = !auth.remote;
        for stage in &spec.stages {
            let Some(op_name) = stage.operation.as_deref() else {
                continue;
            };
            let consumer_ws = match self.resolve_stage_workspace(
                catalog,
                auth,
                &stage.project_id,
                Some(op_name),
                requested_workspace,
                access,
            ) {
                Ok(ws) => ws,
                Err(err) => {
                    errors.push(format!(
                        "stage `{}` cannot resolve an authorized consumer workspace for `{}`: {}",
                        stage.id, stage.project_id, err.problem
                    ));
                    continue;
                }
            };
            let Ok((_, op)) = catalog.operation(&consumer_ws, op_name) else {
                errors.push(format!(
                    "stage `{}` references unavailable published operation `{op_name}`",
                    stage.id
                ));
                continue;
            };
            let Ok(owner_engine) = self.engine_for_project(&op.project) else {
                errors.push(format!(
                    "published operation `{op_name}` is currently unavailable"
                ));
                continue;
            };
            if let Err(msg) =
                owner_engine.validate_operation_contract_plan(OperationContractCheck {
                    operation_name: op_name,
                    workflow: &op.workflow,
                    allowed_inputs: &op.inputs,
                    declared_outputs: &op.outputs,
                    supplied: &stage.inputs,
                    allow_person,
                })
            {
                errors.push(format!("stage `{}`: {msg}", stage.id));
            }
            for downstream in &spec.stages {
                for raw in downstream.inputs.values() {
                    for (ref_stage, ref_field) in extract_stage_refs(raw) {
                        if ref_stage != stage.id {
                            continue;
                        }
                        if let Some(out_key) = ref_field.strip_prefix("outputs.") {
                            if !op.outputs.iter().any(|declared| declared == out_key) {
                                errors.push(format!(
                                    "stage `{}` references undeclared output `{out_key}` on operation stage `{}`",
                                    downstream.id, stage.id
                                ));
                            }
                        }
                    }
                }
            }
        }
        Ok(errors)
    }

    /// Dispatches one ready published-operation stage in an initiative by creating (or
    /// idempotently reusing) its deterministic owner handoff record.
    pub(super) fn dispatch_initiative_operation_stage(
        &self,
        spec: &InitiativeSpec,
        view: &mut InitiativeView,
        stage_spec: &InitiativeStageSpec,
        remote: bool,
    ) -> Result<(), ProtocolError> {
        let Some(op_name) = stage_spec.operation.as_deref() else {
            return Ok(());
        };
        let Some(stage_rt) = view.stages.iter().find(|s| s.id == stage_spec.id).cloned() else {
            return Ok(());
        };
        if stage_rt.work_item_id.is_some() {
            return Ok(());
        }
        let visit = stage_rt.visit.max(FIRST_STAGE_VISIT);
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return Err(denied());
        }
        let parent_id = self.initiative_work_item_id(&spec.id)?;
        let parent_record = self.record(&parent_id)?.ok_or_else(denied)?;
        let targets = parent_record.live_connector_targets(self, &catalog)?;
        let admission = parent_record.initiative.as_ref().ok_or_else(denied)?;
        if admission.spec != Digest::of_bytes(&serde_json::to_vec(spec).map_err(storage_error)?) {
            return Err(conflict());
        }
        let consumer_ws = admission
            .workspaces
            .get(&stage_spec.project_id)
            .ok_or_else(denied)?;
        if !permitted(
            catalog.get(consumer_ws)?,
            &admission.principal,
            &stage_spec.project_id,
            Access::Run,
        ) {
            return Err(denied());
        }
        let Ok((owner_ws, op)) = catalog.operation(consumer_ws, op_name) else {
            let reason = format!("published operation `{op_name}` is no longer available");
            self.append_parent_initiative_event(
                &spec.id,
                ParentInitiativeEvent {
                    status: WorkStatus::Closed,
                    kind: "operation_revoked",
                    stage_id: Some(stage_spec.id.clone()),
                    visit: Some(visit),
                    operation: Some(op_name.to_string()),
                    run_link: None,
                    summary: Some(reason.clone()),
                    catalog_revision: catalog.revision,
                },
            )?;
            let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
            completion.expected_visit = Some(visit);
            completion.operation_status = Some(WorkStatus::Closed);
            completion.failure_reason = Some(reason);
            let updated =
                self.engine
                    .initiative_complete_stage(&spec.id, &stage_spec.id, completion)?;
            *view = updated;
            return Ok(());
        };
        if targets
            .as_ref()
            .is_some_and(|targets| !targets.allows(Some(&owner_ws.id), &op.project))
        {
            return Err(denied());
        }
        let rendered_inputs = render_stage_inputs(stage_spec, view)
            .map_err(|e| ProtocolError::invalid("initiative_inputs", e))?;
        // Whoever asks never learns the name of the project that is not there.
        let owner_engine = self.engine_for_project(&op.project).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("operation_unavailable"),
                format!("published operation `{op_name}` is currently unavailable"),
            )
        })?;
        let validated_inputs = owner_engine
            .validate_operation_contract(OperationContractCheck {
                operation_name: op_name,
                workflow: &op.workflow,
                allowed_inputs: &op.inputs,
                declared_outputs: &op.outputs,
                supplied: &rendered_inputs,
                allow_person: !remote,
            })
            .map_err(|msg| ProtocolError::invalid("operation_contract", msg))?;
        let request_text = rendered_inputs
            .get("request")
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if spec.description.trim().is_empty() {
                    format!(
                        "Published operation `{op_name}` for stage `{}`",
                        stage_spec.id
                    )
                } else {
                    format!("{} (stage `{}`)", spec.description, stage_spec.id)
                }
            });
        let handoff_id = initiative_operation_work_id(&spec.id, &stage_spec.id, visit)?;
        let now_ms = self.engine.initiative_now_ms();
        let matches_handoff = |existing: &Record| {
            existing.item.operation.as_deref() == Some(op_name)
                && existing.handoff.as_ref().is_some_and(|h| {
                    h.initiative_id.as_deref() == Some(spec.id.as_str())
                        && h.stage_id.as_deref() == Some(stage_spec.id.as_str())
                        && h.visit == visit
                })
        };
        if let Some(existing) = self.record(&handoff_id)? {
            if !matches_handoff(&existing) {
                return Err(conflict());
            }
        } else {
            let item = WorkItem {
                id: handoff_id.clone(),
                suggested_project: None,
                preview: None,
                initiative_id: Some(spec.id.clone()),
                source: if targets.is_some() {
                    parent_record.item.source.clone()
                } else {
                    Some(WorkItemSource::Workspace)
                },
                external_ref: None,
                workspace: consumer_ws.clone(),
                request: request_text.clone(),
                workflow: String::new(),
                project: Some(stage_spec.project_id.clone()),
                operation: Some(op_name.to_string()),
                choices: vec![],
                actor: admission.principal.actor_id.clone(),
                status: WorkStatus::Requested,
                run_id: None,
                can_respond: false,
                operation_inputs: BTreeMap::new(),
                outputs: BTreeMap::new(),
                history: vec![],
                runs: vec![],
                explanation: None,
            };
            let mut handoff_record = Record {
                connector_account: parent_record.connector_account.clone(),
                initiative: None,
                revision: 0,
                catalog_revision: catalog.revision,
                submitted: WorkSubmitParams {
                    workspace: Some(consumer_ws.clone()),
                    project: Some(stage_spec.project_id.clone()),
                    workflow: String::new(),
                    request: request_text,
                    idempotency_key: format!("initiative:{}:{}:{}", spec.id, stage_spec.id, visit),
                    operation: Some(op_name.to_string()),
                    inputs: validated_inputs.clone(),
                    facts: targets
                        .as_ref()
                        .map(|_| parent_record.submitted.facts.clone())
                        .unwrap_or_default(),
                    ..Default::default()
                },
                item,
                handoff: Some(Handoff {
                    workspace: owner_ws.id.clone(),
                    project: op.project.clone(),
                    workflow: op.workflow.clone(),
                    responder: None,
                    run: None,
                    inputs: validated_inputs,
                    declared_outputs: op.outputs.clone(),
                    outputs: BTreeMap::new(),
                    initiative_id: Some(spec.id.clone()),
                    stage_id: Some(stage_spec.id.clone()),
                    visit,
                }),
                admission: None,
                events: vec![],
                related_runs: vec![],
            };
            handoff_record.push_event(NewHistoryEvent {
                actor: Some(admission.principal.actor_id.clone()),
                summary: Some(format!(
                    "Requested published operation `{op_name}` for stage `{}`{}.",
                    stage_spec.id,
                    in_visit(visit)
                )),
                project: Some(stage_spec.project_id.clone()),
                operation: Some(op_name.to_string()),
                stage_id: Some(stage_spec.id.clone()),
                visit: Some(visit),
                initiative_id: Some(spec.id.clone()),
                ..NewHistoryEvent::new(
                    now_ms,
                    WorkStatus::Requested,
                    "operation_requested",
                    HistoryAudience::Requester,
                    catalog.revision,
                )
            });
            handoff_record.push_event(NewHistoryEvent {
                actor: Some(admission.principal.actor_id.clone()),
                summary: Some(format!(
                    "Published operation `{op_name}` requested from workspace `{consumer_ws}`."
                )),
                project: Some(op.project.clone()),
                workflow: Some(op.workflow.clone()),
                operation: Some(op_name.to_string()),
                visit: Some(visit),
                ..NewHistoryEvent::new(
                    now_ms,
                    WorkStatus::Requested,
                    "operation_requested",
                    HistoryAudience::Owner,
                    catalog.revision,
                )
            });
            match handoff_record.save(self) {
                Ok(()) => {}
                Err(e) if e.code == ErrorCode::Conflict => {
                    let existing = self.record(&handoff_id)?.ok_or_else(conflict)?;
                    if !matches_handoff(&existing) {
                        return Err(conflict());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        self.append_parent_initiative_event(
            &spec.id,
            ParentInitiativeEvent {
                status: WorkStatus::Running,
                kind: "operation_requested",
                stage_id: Some(stage_spec.id.clone()),
                visit: Some(visit),
                operation: Some(op_name.to_string()),
                run_link: None,
                summary: Some(format!(
                    "Stage `{}` requested published operation `{op_name}`{}.",
                    stage_spec.id,
                    in_visit(visit)
                )),
                catalog_revision: catalog.revision,
            },
        )?;
        *view = self.engine.initiative_set_stage_operation(
            &spec.id,
            &stage_spec.id,
            &handoff_id,
            WorkStatus::Requested,
        )?;
        Ok(())
    }

    fn persist_failed_operation_handoff(
        &self,
        handoff_id: &str,
        failure: FailedOperationHandoff<'_>,
    ) -> Result<(), ProtocolError> {
        let now_ms = self.engine.initiative_now_ms();
        self.update_record_with_retry(handoff_id, |record| {
            let mut changed = false;
            if record.item.status != WorkStatus::Closed {
                record.item.status = WorkStatus::Closed;
                changed = true;
            }
            changed |= record.push_event_once(NewHistoryEvent {
                summary: Some(failure.reason.to_string()),
                project: Some(failure.stage_spec.project_id.clone()),
                operation: Some(failure.op_name.to_string()),
                stage_id: Some(failure.stage_spec.id.clone()),
                visit: Some(failure.visit),
                initiative_id: Some(failure.spec.id.clone()),
                ..NewHistoryEvent::new(
                    now_ms,
                    WorkStatus::Closed,
                    "operation_failed",
                    HistoryAudience::Requester,
                    failure.catalog_revision,
                )
            });
            if let Some(h) = record.handoff.as_ref() {
                changed |= record.push_event_once(NewHistoryEvent {
                    summary: Some(failure.owner_summary.to_string()),
                    project: Some(h.project.clone()),
                    workflow: Some(h.workflow.clone()),
                    operation: Some(failure.op_name.to_string()),
                    visit: Some(failure.visit),
                    run_id: Some(failure.owner_run_id.clone()),
                    ..NewHistoryEvent::new(
                        now_ms,
                        WorkStatus::Closed,
                        "operation_failed",
                        HistoryAudience::Owner,
                        failure.catalog_revision,
                    )
                });
            }
            Ok(changed)
        })?;
        Ok(())
    }

    /// Advances one running published-operation stage inside `tick_initiatives`, handling
    /// owner decline, live revocation, owner run stop/close, safe declared-output export,
    /// and downstream stage unlocking.
    pub(super) async fn advance_initiative_operation_stage(
        &self,
        spec: &InitiativeSpec,
        stage_spec: &InitiativeStageSpec,
        stage_rt: &InitiativeStageRuntime,
        remote: bool,
    ) -> Result<Option<InitiativeView>, ProtocolError> {
        let Some(op_name) = stage_spec.operation.as_deref() else {
            return Ok(None);
        };
        let Some(handoff_id) = stage_rt.work_item_id.as_deref() else {
            return Ok(None);
        };
        let Some(record) = self.record(handoff_id)? else {
            return Ok(None);
        };
        let Some(handoff_snapshot) = record.handoff.as_ref().map(|h| {
            (
                h.workspace.clone(),
                h.project.clone(),
                h.workflow.clone(),
                h.run.clone(),
                h.declared_outputs.clone(),
            )
        }) else {
            return Ok(None);
        };
        let (handoff_ws, handoff_project, handoff_workflow, handoff_run, handoff_declared_outputs) =
            handoff_snapshot;
        let visit = stage_rt.visit.max(FIRST_STAGE_VISIT);
        let catalog = self.catalog()?;
        record.live_connector_targets(self, &catalog)?;
        let now_ms = self.engine.initiative_now_ms();

        if record.item.status == WorkStatus::Declined {
            let reason = format!("published operation `{op_name}` was declined");
            self.append_parent_initiative_event(
                &spec.id,
                ParentInitiativeEvent {
                    status: WorkStatus::Closed,
                    kind: "operation_declined",
                    stage_id: Some(stage_spec.id.clone()),
                    visit: Some(visit),
                    operation: Some(op_name.to_string()),
                    run_link: None,
                    summary: Some(reason.clone()),
                    catalog_revision: catalog.revision,
                },
            )?;
            let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
            completion.expected_visit = Some(visit);
            completion.operation_status = Some(WorkStatus::Declined);
            completion.failure_reason = Some(reason);
            let updated =
                self.engine
                    .initiative_complete_stage(&spec.id, &stage_spec.id, completion)?;
            return Ok(Some(updated));
        }

        let live_op = catalog
            .operation(&record.item.workspace, op_name)
            .ok()
            .filter(|(owner, op)| {
                owner.id == handoff_ws
                    && op.project == handoff_project
                    && op.workflow == handoff_workflow
            });
        let Some((_, live_op)) = live_op else {
            self.update_record_with_retry(handoff_id, |rec| {
                let mut changed = false;
                if rec.item.status != WorkStatus::Closed {
                    rec.item.status = WorkStatus::Closed;
                    changed = true;
                }
                changed |= rec.push_event_once(NewHistoryEvent {
                    summary: Some(format!("Published operation `{op_name}` was revoked.")),
                    operation: Some(op_name.to_string()),
                    visit: Some(visit),
                    ..NewHistoryEvent::new(
                        now_ms,
                        WorkStatus::Closed,
                        "operation_revoked",
                        HistoryAudience::Shared,
                        catalog.revision,
                    )
                });
                Ok(changed)
            })?;
            let reason = format!("published operation `{op_name}` was revoked");
            self.append_parent_initiative_event(
                &spec.id,
                ParentInitiativeEvent {
                    status: WorkStatus::Closed,
                    kind: "operation_revoked",
                    stage_id: Some(stage_spec.id.clone()),
                    visit: Some(visit),
                    operation: Some(op_name.to_string()),
                    run_link: None,
                    summary: Some(reason.clone()),
                    catalog_revision: catalog.revision,
                },
            )?;
            let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
            completion.expected_visit = Some(visit);
            completion.operation_status = Some(WorkStatus::Closed);
            completion.failure_reason = Some(reason);
            let updated =
                self.engine
                    .initiative_complete_stage(&spec.id, &stage_spec.id, completion)?;
            return Ok(Some(updated));
        };

        let Some(owner_run_id) = handoff_run else {
            self.engine.initiative_update_stage_operation_status(
                &spec.id,
                &stage_spec.id,
                WorkStatus::Requested,
            )?;
            return Ok(None);
        };

        let owner_engine = self.engine_for_project(&handoff_project)?;
        let owner_status = owner_engine
            .get_run(&owner_run_id)
            .map(|r| r.status)
            .unwrap_or(RunStatus::Closed);
        match owner_status {
            RunStatus::Running | RunStatus::Waiting | RunStatus::Held => {
                self.append_parent_initiative_event(
                    &spec.id,
                    ParentInitiativeEvent {
                        status: WorkStatus::Running,
                        kind: "operation_accepted",
                        stage_id: Some(stage_spec.id.clone()),
                        visit: Some(visit),
                        operation: Some(op_name.to_string()),
                        run_link: None,
                        summary: Some(format!(
                            "Published operation `{op_name}` for stage `{}` was accepted.",
                            stage_spec.id
                        )),
                        catalog_revision: catalog.revision,
                    },
                )?;
                self.engine.initiative_update_stage_operation_status(
                    &spec.id,
                    &stage_spec.id,
                    WorkStatus::Running,
                )?;
                Ok(None)
            }
            RunStatus::Stopped => {
                self.engine.initiative_update_stage_operation_status(
                    &spec.id,
                    &stage_spec.id,
                    WorkStatus::Stopped,
                )?;
                Ok(None)
            }
            RunStatus::Closed => {
                let reason = format!("published operation `{op_name}` closed before completing");
                let owner_summary = format!("Owner run for `{op_name}` closed without finishing.");
                self.persist_failed_operation_handoff(
                    handoff_id,
                    FailedOperationHandoff {
                        spec,
                        stage_spec,
                        visit,
                        op_name,
                        owner_run_id: &owner_run_id,
                        reason: &reason,
                        owner_summary: &owner_summary,
                        catalog_revision: catalog.revision,
                    },
                )?;
                self.append_parent_initiative_event(
                    &spec.id,
                    ParentInitiativeEvent {
                        status: WorkStatus::Closed,
                        kind: "operation_failed",
                        stage_id: Some(stage_spec.id.clone()),
                        visit: Some(visit),
                        operation: Some(op_name.to_string()),
                        run_link: None,
                        summary: Some(reason.clone()),
                        catalog_revision: catalog.revision,
                    },
                )?;
                let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
                completion.expected_visit = Some(visit);
                completion.operation_status = Some(WorkStatus::Closed);
                completion.failure_reason = Some(reason);
                let updated =
                    self.engine
                        .initiative_complete_stage(&spec.id, &stage_spec.id, completion)?;
                Ok(Some(updated))
            }
            RunStatus::Finished => {
                let allowed_outputs: Vec<String> = handoff_declared_outputs
                    .iter()
                    .filter(|k| live_op.outputs.iter().any(|live| live == *k))
                    .cloned()
                    .collect();
                if allowed_outputs.len() != handoff_declared_outputs.len() {
                    let reason = format!(
                        "published operation `{op_name}` output contract changed before completion"
                    );
                    self.persist_failed_operation_handoff(
                        handoff_id,
                        FailedOperationHandoff {
                            spec,
                            stage_spec,
                            visit,
                            op_name,
                            owner_run_id: &owner_run_id,
                            reason: &reason,
                            owner_summary: &reason,
                            catalog_revision: catalog.revision,
                        },
                    )?;
                    self.append_parent_initiative_event(
                        &spec.id,
                        ParentInitiativeEvent {
                            status: WorkStatus::Closed,
                            kind: "operation_failed",
                            stage_id: Some(stage_spec.id.clone()),
                            visit: Some(visit),
                            operation: Some(op_name.to_string()),
                            run_link: None,
                            summary: Some(reason.clone()),
                            catalog_revision: catalog.revision,
                        },
                    )?;
                    let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
                    completion.expected_visit = Some(visit);
                    completion.operation_status = Some(WorkStatus::Closed);
                    completion.failure_reason = Some(reason);
                    let updated = self.engine.initiative_complete_stage(
                        &spec.id,
                        &stage_spec.id,
                        completion,
                    )?;
                    return Ok(Some(updated));
                }
                let safe_outputs = match owner_engine.evaluate_declared_outputs(
                    &owner_run_id,
                    &allowed_outputs,
                    !remote,
                ) {
                    Ok(outs) => outs,
                    Err(_) => {
                        let reason = format!(
                            "published operation `{op_name}` did not produce declared outputs"
                        );
                        self.persist_failed_operation_handoff(
                            handoff_id,
                            FailedOperationHandoff {
                                spec,
                                stage_spec,
                                visit,
                                op_name,
                                owner_run_id: &owner_run_id,
                                reason: &reason,
                                owner_summary: &reason,
                                catalog_revision: catalog.revision,
                            },
                        )?;
                        self.append_parent_initiative_event(
                            &spec.id,
                            ParentInitiativeEvent {
                                status: WorkStatus::Closed,
                                kind: "operation_failed",
                                stage_id: Some(stage_spec.id.clone()),
                                visit: Some(visit),
                                operation: Some(op_name.to_string()),
                                run_link: None,
                                summary: Some(reason.clone()),
                                catalog_revision: catalog.revision,
                            },
                        )?;
                        let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
                        completion.expected_visit = Some(visit);
                        completion.operation_status = Some(WorkStatus::Closed);
                        completion.failure_reason = Some(reason);
                        let updated = self.engine.initiative_complete_stage(
                            &spec.id,
                            &stage_spec.id,
                            completion,
                        )?;
                        return Ok(Some(updated));
                    }
                };
                let exported_summary = operation_succeeded_summary(op_name, &safe_outputs);
                self.update_record_with_retry(handoff_id, |rec| {
                    let mut changed = false;
                    if let Some(h) = rec.handoff.as_mut() {
                        if h.outputs != safe_outputs {
                            h.outputs = safe_outputs.clone();
                            changed = true;
                        }
                    }
                    if rec.item.outputs != safe_outputs {
                        rec.item.outputs = safe_outputs.clone();
                        changed = true;
                    }
                    if rec.item.status != WorkStatus::Finished {
                        rec.item.status = WorkStatus::Finished;
                        changed = true;
                    }
                    changed |= rec.push_event_once(NewHistoryEvent {
                        summary: Some(exported_summary.clone()),
                        project: Some(stage_spec.project_id.clone()),
                        operation: Some(op_name.to_string()),
                        stage_id: Some(stage_spec.id.clone()),
                        visit: Some(visit),
                        initiative_id: Some(spec.id.clone()),
                        ..NewHistoryEvent::new(
                            now_ms,
                            WorkStatus::Finished,
                            "operation_succeeded",
                            HistoryAudience::Requester,
                            catalog.revision,
                        )
                    });
                    if let Some(h) = rec.handoff.as_ref() {
                        changed |= rec.push_event_once(NewHistoryEvent {
                            actor: h.responder.clone(),
                            summary: Some(exported_summary.clone()),
                            project: Some(h.project.clone()),
                            workflow: Some(h.workflow.clone()),
                            operation: Some(op_name.to_string()),
                            visit: Some(visit),
                            run_id: Some(owner_run_id.clone()),
                            ..NewHistoryEvent::new(
                                now_ms,
                                WorkStatus::Finished,
                                "operation_succeeded",
                                HistoryAudience::Owner,
                                catalog.revision,
                            )
                        });
                    }
                    Ok(changed)
                })?;
                self.append_parent_initiative_event(
                    &spec.id,
                    ParentInitiativeEvent {
                        status: WorkStatus::Running,
                        kind: "operation_succeeded",
                        stage_id: Some(stage_spec.id.clone()),
                        visit: Some(visit),
                        operation: Some(op_name.to_string()),
                        run_link: None,
                        summary: Some(exported_summary),
                        catalog_revision: catalog.revision,
                    },
                )?;
                let mut completion = StageCompletion::new(InitiativeStageStatus::Succeeded);
                completion.expected_visit = Some(visit);
                completion.outputs = safe_outputs;
                completion.operation_status = Some(WorkStatus::Finished);
                let updated =
                    self.engine
                        .initiative_complete_stage(&spec.id, &stage_spec.id, completion)?;
                Ok(Some(updated))
            }
        }
    }

    /// Synchronizes an initiative immediately when an owner accepts or declines an operation
    /// handoff through `work.respond`, without exposing owner identity to the initiative record.
    pub(super) async fn sync_initiative_after_handoff_response(
        &self,
        record: &Record,
        catalog_revision: i64,
    ) -> Result<(), ProtocolError> {
        let Some(handoff) = record.handoff.as_ref() else {
            return Ok(());
        };
        let (Some(init_id), Some(stage_id)) = (
            handoff.initiative_id.as_deref(),
            handoff.stage_id.as_deref(),
        ) else {
            return Ok(());
        };
        let lock = self.initiative_mutex(init_id);
        let _guard = lock.lock().await;
        let visit = handoff.visit.max(FIRST_STAGE_VISIT);
        let current = self.engine.initiative_get(init_id)?;
        let Some(stage_rt) = current.stages.iter().find(|s| s.id == stage_id) else {
            return Ok(());
        };
        if stage_rt.visit.max(FIRST_STAGE_VISIT) != visit
            || stage_rt.status != InitiativeStageStatus::Running
        {
            return Ok(());
        }
        let op_name = record.item.operation.as_deref().unwrap_or("operation");
        match record.item.status {
            WorkStatus::Declined => {
                let reason = format!("published operation `{op_name}` was declined");
                self.append_parent_initiative_event(
                    init_id,
                    ParentInitiativeEvent {
                        status: WorkStatus::Closed,
                        kind: "operation_declined",
                        stage_id: Some(stage_id.to_string()),
                        visit: Some(visit),
                        operation: Some(op_name.to_string()),
                        run_link: None,
                        summary: Some(reason.clone()),
                        catalog_revision,
                    },
                )?;
                let mut completion = StageCompletion::new(InitiativeStageStatus::Failed);
                completion.expected_visit = Some(visit);
                completion.operation_status = Some(WorkStatus::Declined);
                completion.failure_reason = Some(reason);
                let updated = self
                    .engine
                    .initiative_complete_stage(init_id, stage_id, completion)?;
                self.publish_initiative_change(&updated.id, updated.state);
            }
            WorkStatus::Running if handoff.run.is_some() => {
                self.append_parent_initiative_event(
                    init_id,
                    ParentInitiativeEvent {
                        status: WorkStatus::Running,
                        kind: "operation_accepted",
                        stage_id: Some(stage_id.to_string()),
                        visit: Some(visit),
                        operation: Some(op_name.to_string()),
                        run_link: None,
                        summary: Some(format!(
                            "Published operation `{op_name}` for stage `{stage_id}` was accepted."
                        )),
                        catalog_revision,
                    },
                )?;
                let updated = self.engine.initiative_update_stage_operation_status(
                    init_id,
                    stage_id,
                    WorkStatus::Running,
                )?;
                self.publish_initiative_change(&updated.id, updated.state);
            }
            _ => {}
        }
        Ok(())
    }

    /// Re-checks grants and live published operations before a failed initiative tries its failed
    /// stages again, allocating fresh reserved run IDs for those that are not operations without
    /// modifying already-completed stages.
    pub(super) fn prepare_initiative_resume(
        &self,
        spec: &InitiativeSpec,
        view: &InitiativeView,
        auth: &AuthContext,
    ) -> Result<(), ProtocolError> {
        let catalog = self.catalog()?;
        if catalog.revision == 0 {
            return Ok(());
        }
        let parent_id = self.initiative_work_item_id(&spec.id)?;
        let spec_digest = Digest::of_bytes(&serde_json::to_vec(spec).map_err(storage_error)?);
        let now_ms = self.engine.initiative_now_ms();
        let max_next_visit = view
            .stages
            .iter()
            .filter(|s| s.status == InitiativeStageStatus::Failed)
            .map(|s| s.visit.saturating_add(1))
            .max()
            .unwrap_or(FIRST_STAGE_VISIT.saturating_add(1));

        self.update_record_with_retry(&parent_id, |record| {
            let targets = record.live_connector_targets(self, &catalog)?;
            let Some(admission) = record.initiative.as_mut() else {
                return Err(conflict());
            };
            if admission.spec != spec_digest {
                return Err(conflict());
            }
            if admission.principal.actor_id != auth.actor_id
                && auth.role != yunta_protocol::methods::Role::Admin
            {
                return Err(denied());
            }
            let mut changed = false;
            for stage_rt in &view.stages {
                if stage_rt.status != InitiativeStageStatus::Failed {
                    continue;
                }
                let Some(stage_spec) = spec.stages.iter().find(|s| s.id == stage_rt.id) else {
                    continue;
                };
                let ws = admission
                    .workspaces
                    .get(&stage_spec.project_id)
                    .ok_or_else(denied)?;
                if !permitted(
                    catalog.get(ws)?,
                    &admission.principal,
                    &stage_spec.project_id,
                    Access::Run,
                ) {
                    return Err(denied());
                }
                if let Some(op_name) = stage_spec.operation.as_deref() {
                    let (owner, op) = catalog.operation(ws, op_name)?;
                    if targets
                        .as_ref()
                        .is_some_and(|targets| !targets.allows(Some(&owner.id), &op.project))
                    {
                        return Err(denied());
                    }
                    let owner_engine = self.engine_for_project(&op.project)?;
                    owner_engine
                        .validate_operation_contract_plan(OperationContractCheck {
                            operation_name: op_name,
                            workflow: &op.workflow,
                            allowed_inputs: &op.inputs,
                            declared_outputs: &op.outputs,
                            supplied: &stage_spec.inputs,
                            allow_person: !auth.remote,
                        })
                        .map_err(|msg| ProtocolError::invalid("operation_contract", msg))?;
                } else {
                    let next_visit = stage_rt.visit.saturating_add(1);
                    let key = stage_reservation_key(&stage_spec.id, next_visit);
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        admission.reserved.entry(key)
                    {
                        entry.insert(self.engine.allocate_run_id());
                        changed = true;
                    }
                }
            }
            changed |= record.push_event_once(NewHistoryEvent {
                actor: Some(auth.actor_id.clone()),
                summary: Some(format!("Resumed initiative `{}`.", spec.id)),
                visit: Some(max_next_visit),
                initiative_id: Some(spec.id.clone()),
                ..NewHistoryEvent::new(
                    now_ms,
                    WorkStatus::Running,
                    "initiative_resumed",
                    HistoryAudience::Requester,
                    catalog.revision,
                )
            });
            Ok(changed)
        })?;
        Ok(())
    }

    /// Appends a requester-audience transition to the parent initiative work item record and
    /// optionally tracks a newly spawned stage run, retrying CAS conflicts by re-reading and
    /// deduplicating on transition identity.
    pub(super) fn append_parent_initiative_event(
        &self,
        initiative_id: &str,
        event: ParentInitiativeEvent,
    ) -> Result<(), ProtocolError> {
        let parent_id = self.initiative_work_item_id(initiative_id)?;
        let now_ms = self.engine.initiative_now_ms();
        self.update_record_with_retry(&parent_id, |record| {
            let mut changed = false;
            let (project, workflow, run_id) = if let Some(link) = event.run_link.clone() {
                let p = Some(link.project.clone());
                let w = Some(link.workflow.clone());
                let r = Some(link.run_id.clone());
                changed |= record.push_related_run_once(link);
                (p, w, r)
            } else {
                (None, None, None)
            };
            changed |= record.push_event_once(NewHistoryEvent {
                summary: event.summary.clone(),
                project,
                workflow,
                operation: event.operation.clone(),
                stage_id: event.stage_id.clone(),
                visit: event.visit,
                run_id,
                initiative_id: Some(initiative_id.to_string()),
                ..NewHistoryEvent::new(
                    now_ms,
                    event.status,
                    event.kind,
                    HistoryAudience::Requester,
                    event.catalog_revision,
                )
            });
            Ok(changed)
        })?;
        Ok(())
    }

    /// Enriches a projected `WorkItem` with chronological `history`, audience-authorized `runs`
    /// (with PR, merge SHA, receipt, verification status, stage ID, and visit), and an
    /// audience-safe `explanation` grounded in live grants.
    pub(super) fn enrich_work_detail(
        &self,
        record: &Record,
        catalog: &Catalog,
        caller: Caller<'_>,
        item: &mut WorkItem,
    ) {
        let owner_view =
            caller.approves(catalog, record) && record.item.status != WorkStatus::NeedsSelection;
        let allowed_audience = if owner_view {
            HistoryAudience::Owner
        } else {
            HistoryAudience::Requester
        };

        let mut links: Vec<RelatedRunLink> = Vec::new();
        let mut push_link = |link: RelatedRunLink| {
            if link.audience != allowed_audience && link.audience != HistoryAudience::Shared {
                return;
            }
            if !links.iter().any(|existing| existing.run_id == link.run_id) {
                links.push(link);
            }
        };

        for link in &record.related_runs {
            push_link(link.clone());
        }
        if owner_view {
            if let Some(h) = record.handoff.as_ref() {
                if let Some(run_id) = h.run.clone() {
                    push_link(RelatedRunLink {
                        run_id,
                        project: h.project.clone(),
                        workflow: h.workflow.clone(),
                        relation: "handoff".to_string(),
                        stage_id: None,
                        visit: Some(h.visit.max(FIRST_STAGE_VISIT)),
                        audience: HistoryAudience::Owner,
                    });
                }
            }
        } else {
            if let Some(run_id) = record.item.run_id.clone() {
                if let Some(project) = record.item.project.clone() {
                    push_link(RelatedRunLink {
                        run_id,
                        project,
                        workflow: record.item.workflow.clone(),
                        relation: "primary".to_string(),
                        stage_id: None,
                        visit: Some(FIRST_STAGE_VISIT),
                        audience: HistoryAudience::Requester,
                    });
                }
            }
            if let Some(init_id) = record.item.initiative_id.as_deref() {
                if record.initiative.is_some() {
                    if let Ok(view) = self.engine.initiative_get(init_id) {
                        for stage in &view.stages {
                            if stage.operation.is_some() {
                                continue;
                            }
                            if let Some(raw_run) = stage.run_id.as_deref() {
                                if let Ok(run_id) = RunId::parse(raw_run) {
                                    push_link(RelatedRunLink {
                                        run_id,
                                        project: stage.project_id.clone(),
                                        workflow: stage.workflow.clone(),
                                        relation: "initiative_stage".to_string(),
                                        stage_id: Some(stage.id.clone()),
                                        visit: Some(stage.visit.max(FIRST_STAGE_VISIT)),
                                        audience: HistoryAudience::Requester,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut runs = Vec::new();
        let mut derived_events: Vec<WorkHistoryEntry> = Vec::new();
        let current_rev = record.revision.unsigned_abs().max(1);
        for link in links {
            if !self.run_visible(catalog, caller.auth, &link.run_id) {
                continue;
            }
            if let Some((summary, run_events)) = self.summarize_related_run(&link, current_rev) {
                runs.push(summary);
                derived_events.extend(run_events);
            }
        }
        item.runs = runs;

        let mut history: Vec<WorkHistoryEntry> = record
            .events
            .iter()
            .filter(|ev| ev.audience == HistoryAudience::Shared || ev.audience == allowed_audience)
            .map(|ev| history_entry_from_stored(ev, owner_view))
            .collect();
        if history.iter().all(|ev| ev.revision > 1) {
            let mut initial: Vec<WorkHistoryEntry> = record
                .legacy_initial_events()
                .iter()
                .filter(|ev| {
                    ev.audience == HistoryAudience::Shared || ev.audience == allowed_audience
                })
                .map(|ev| history_entry_from_stored(ev, owner_view))
                .collect();
            initial.extend(history);
            history = initial;
        }
        if let Some(derived_handoff) = self.derive_direct_handoff_history_entry(
            record,
            catalog,
            caller,
            &history,
            owner_view,
            current_rev,
        ) {
            if let Some(start_idx) = history.iter().position(|ev| ev.kind == "run_started") {
                history.insert(start_idx, derived_handoff);
            } else {
                history.push(derived_handoff);
            }
        }
        history.extend(derived_events);
        history.sort_by_key(|ev| (ev.at_ms.unwrap_or(0), ev.revision));
        item.history = history;

        item.explanation = Some(self.explain_work_item(record, catalog, caller, item, owner_view));
    }

    fn derive_direct_handoff_history_entry(
        &self,
        record: &Record,
        catalog: &Catalog,
        caller: Caller<'_>,
        history: &[WorkHistoryEntry],
        owner_view: bool,
        current_rev: u64,
    ) -> Option<WorkHistoryEntry> {
        let h = record.handoff.as_ref()?;
        let outcome = self.evaluate_direct_handoff_outcome(record, catalog, !caller.auth.remote)?;
        let op_name = record.item.operation.as_deref().unwrap_or("operation");
        let run_started_anchor = history
            .iter()
            .find(|ev| ev.kind == "run_started")
            .map(|ev| (ev.at_ms, ev.revision));
        let catalog_revision = Some(catalog.revision.unsigned_abs());

        match outcome {
            DirectHandoffOutcome::Succeeded { outputs, at_ms } => {
                let (effective_at_ms, revision) = match run_started_anchor {
                    Some((Some(start_ms), start_rev)) => (
                        Some(at_ms.map_or(start_ms, |t| t.min(start_ms))),
                        start_rev.saturating_sub(1).max(1),
                    ),
                    Some((None, start_rev)) => (at_ms, start_rev.saturating_sub(1).max(1)),
                    None => (at_ms, current_rev),
                };
                let summary = operation_succeeded_summary(op_name, &outputs);
                if owner_view {
                    Some(WorkHistoryEntry {
                        revision,
                        status: WorkStatus::Finished,
                        kind: "operation_succeeded".to_string(),
                        at_ms: effective_at_ms,
                        actor: h.responder.clone(),
                        summary: Some(summary),
                        project: Some(h.project.clone()),
                        workflow: Some(h.workflow.clone()),
                        operation: Some(op_name.to_string()),
                        stage_id: None,
                        run_id: h.run.clone(),
                        initiative_id: None,
                        catalog_revision,
                    })
                } else {
                    Some(WorkHistoryEntry {
                        revision,
                        status: if record.item.project.is_some() {
                            WorkStatus::Ready
                        } else {
                            WorkStatus::Finished
                        },
                        kind: "operation_succeeded".to_string(),
                        at_ms: effective_at_ms,
                        actor: None,
                        summary: Some(summary),
                        project: record.item.project.clone(),
                        workflow: None,
                        operation: Some(op_name.to_string()),
                        stage_id: None,
                        run_id: None,
                        initiative_id: None,
                        catalog_revision,
                    })
                }
            }
            DirectHandoffOutcome::Failed { reason, at_ms } => {
                if owner_view {
                    Some(WorkHistoryEntry {
                        revision: current_rev,
                        status: WorkStatus::Closed,
                        kind: "operation_failed".to_string(),
                        at_ms,
                        actor: None,
                        summary: Some(reason),
                        project: Some(h.project.clone()),
                        workflow: Some(h.workflow.clone()),
                        operation: Some(op_name.to_string()),
                        stage_id: None,
                        run_id: h.run.clone(),
                        initiative_id: None,
                        catalog_revision,
                    })
                } else {
                    Some(WorkHistoryEntry {
                        revision: current_rev,
                        status: WorkStatus::Closed,
                        kind: "operation_failed".to_string(),
                        at_ms,
                        actor: None,
                        summary: Some(reason),
                        project: record.item.project.clone(),
                        workflow: None,
                        operation: Some(op_name.to_string()),
                        stage_id: None,
                        run_id: None,
                        initiative_id: None,
                        catalog_revision,
                    })
                }
            }
            DirectHandoffOutcome::Revoked { reason } => Some(WorkHistoryEntry {
                revision: current_rev,
                status: WorkStatus::Closed,
                kind: "operation_revoked".to_string(),
                at_ms: history.iter().filter_map(|ev| ev.at_ms).max(),
                actor: None,
                summary: Some(reason),
                project: if owner_view {
                    Some(h.project.clone())
                } else {
                    record.item.project.clone()
                },
                workflow: owner_view.then(|| h.workflow.clone()),
                operation: Some(op_name.to_string()),
                stage_id: None,
                run_id: None,
                initiative_id: None,
                catalog_revision,
            }),
        }
    }

    fn summarize_related_run(
        &self,
        link: &RelatedRunLink,
        record_revision: u64,
    ) -> Option<(WorkRunSummary, Vec<WorkHistoryEntry>)> {
        let target_engine = self
            .engine_for_project(&link.project)
            .unwrap_or_else(|_| Arc::clone(&self.engine));
        let run_view = target_engine
            .get_run(&link.run_id)
            .or_else(|_| self.engine.get_run(&link.run_id))
            .ok()?;
        let events = target_engine
            .events_for_run(&link.run_id)
            .or_else(|_| self.engine.events_for_run(&link.run_id))
            .unwrap_or_default();
        let mut pr_url = run_view.pull_request.as_ref().map(|pr| pr.url.clone());
        let mut pr_number = run_view.pull_request.as_ref().map(|pr| pr.number);
        let verified = run_view.current_delivery().and_then(|check| {
            if !check.passed || check.failed_checks > 0 {
                Some(false)
            } else {
                (check.passed_checks > 0).then_some(true)
            }
        });
        let mut milestones = Vec::new();
        let mut observations = std::collections::BTreeSet::new();
        for ev in &events {
            let at_ms = Some(ev.at.as_millis());
            match &ev.body {
                EventBody::DecisionOpened {
                    decision_kind: DecisionKind::PullRequest,
                    decision,
                    ..
                } => {
                    observations.insert(decision);
                }
                EventBody::DecisionResolved { decision, .. } if observations.remove(decision) => {}
                EventBody::DecisionOpened { decision_kind, .. } => {
                    let kind_label = decision_kind_label(*decision_kind);
                    milestones.push(WorkHistoryEntry {
                        revision: record_revision,
                        status: WorkStatus::Running,
                        kind: "approval_requested".to_string(),
                        at_ms,
                        actor: None,
                        summary: Some(format!("Approval decision opened ({kind_label}).")),
                        project: Some(link.project.clone()),
                        workflow: Some(link.workflow.clone()),
                        operation: None,
                        stage_id: link.stage_id.clone(),
                        run_id: Some(link.run_id.clone()),
                        initiative_id: None,
                        catalog_revision: None,
                    });
                }
                EventBody::DecisionResolved { option, .. } => {
                    milestones.push(WorkHistoryEntry {
                        revision: record_revision,
                        status: WorkStatus::Running,
                        kind: "approval_resolved".to_string(),
                        at_ms,
                        actor: Some(ev.actor.id.clone()),
                        summary: Some(format!("Approval decision resolved with `{option}`.")),
                        project: Some(link.project.clone()),
                        workflow: Some(link.workflow.clone()),
                        operation: None,
                        stage_id: link.stage_id.clone(),
                        run_id: Some(link.run_id.clone()),
                        initiative_id: None,
                        catalog_revision: None,
                    });
                }
                EventBody::RunFollows { run: earlier, .. }
                    if run_view.follows.is_some()
                        && self.run_belongs_to_project(earlier, &link.project) =>
                {
                    milestones.push(WorkHistoryEntry {
                        revision: record_revision,
                        status: WorkStatus::Running,
                        kind: "run_follows".to_string(),
                        at_ms,
                        actor: Some(ev.actor.id.clone()),
                        summary: Some(format!("Follows run {}.", earlier.short_id())),
                        project: Some(link.project.clone()),
                        workflow: Some(link.workflow.clone()),
                        operation: None,
                        stage_id: link.stage_id.clone(),
                        run_id: Some(earlier.clone()),
                        initiative_id: None,
                        catalog_revision: None,
                    });
                }
                EventBody::DeliveryJudged {
                    commit, results, ..
                } => {
                    let summary = if results.iter().any(|r| {
                        matches!(
                            r.verdict,
                            CriterionVerdict::Red { .. } | CriterionVerdict::NoResult { .. }
                        )
                    }) {
                        format!("Delivery verification failed for {commit}.")
                    } else if results
                        .iter()
                        .any(|r| matches!(r.verdict, CriterionVerdict::Green))
                    {
                        format!("Delivery verification passed for {commit}.")
                    } else {
                        format!("No checks ran for {commit}.")
                    };
                    milestones.push(WorkHistoryEntry {
                        revision: record_revision,
                        status: WorkStatus::Running,
                        kind: "delivery_verified".to_string(),
                        at_ms,
                        actor: None,
                        summary: Some(summary),
                        project: Some(link.project.clone()),
                        workflow: Some(link.workflow.clone()),
                        operation: None,
                        stage_id: link.stage_id.clone(),
                        run_id: Some(link.run_id.clone()),
                        initiative_id: None,
                        catalog_revision: None,
                    });
                }
                EventBody::PullRequestOpened { number, url, .. } => {
                    pr_number = Some(*number);
                    pr_url = Some(url.clone());
                    milestones.push(WorkHistoryEntry {
                        revision: record_revision,
                        status: WorkStatus::Running,
                        kind: "pull_request_opened".to_string(),
                        at_ms,
                        actor: None,
                        summary: Some(format!("Opened pull request #{number}: {url}")),
                        project: Some(link.project.clone()),
                        workflow: Some(link.workflow.clone()),
                        operation: None,
                        stage_id: link.stage_id.clone(),
                        run_id: Some(link.run_id.clone()),
                        initiative_id: None,
                        catalog_revision: None,
                    });
                }
                EventBody::RunFinished { outcome, receipt } => {
                    let status = WorkStatus::Finished;
                    let summary = format!(
                        "Run finished ({}) with receipt {}.",
                        outcome.word(),
                        receipt.hex()
                    );
                    milestones.push(WorkHistoryEntry {
                        revision: record_revision,
                        status,
                        kind: "run_finished".to_string(),
                        at_ms,
                        actor: None,
                        summary: Some(summary),
                        project: Some(link.project.clone()),
                        workflow: Some(link.workflow.clone()),
                        operation: None,
                        stage_id: link.stage_id.clone(),
                        run_id: Some(link.run_id.clone()),
                        initiative_id: None,
                        catalog_revision: None,
                    });
                }
                _ => {}
            }
        }
        let merge_sha = self
            .engine
            .store_arc()
            .find_merge_queue_item_for_run_strict(&link.project, link.run_id.as_str(), pr_number)
            .ok()
            .flatten()
            .and_then(|item| {
                (item.state == yunta_domain::merge_queue::MergeQueueItemState::Merged)
                    .then_some(item.merge_sha)
                    .flatten()
            })
            .or_else(|| {
                self.engine
                    .store_arc()
                    .list_tracked_prs(Some(&link.project))
                    .ok()
                    .and_then(|prs| {
                        prs.into_iter()
                            .find(|p| {
                                p.run_id == link.run_id.as_str()
                                    && p.merge_sha.is_some()
                                    && pr_number.is_none_or(|num| p.pr_number == num)
                            })
                            .and_then(|p| p.merge_sha)
                    })
            });
        let summary = WorkRunSummary {
            run_id: link.run_id.clone(),
            project: link.project.clone(),
            workflow: run_view.workflow,
            status: run_view.status,
            outcome: run_view.outcome,
            relation: Some(link.relation.clone()),
            stage_id: link.stage_id.clone(),
            visit: link.visit,
            pr_url,
            pr_number,
            merge_sha,
            receipt: run_view.receipt,
            verified,
        };
        Some((summary, milestones))
    }

    fn explain_work_item(
        &self,
        record: &Record,
        catalog: &Catalog,
        caller: Caller<'_>,
        item: &WorkItem,
        owner_view: bool,
    ) -> WorkExplanation {
        let catalog_revision = Some(catalog.revision.unsigned_abs());
        let revision = Some(record.revision.unsigned_abs());
        if owner_view {
            let op_name = item.operation.as_deref().unwrap_or("operation");
            let owner_project = item.project.as_deref().unwrap_or_default();
            let current_access = catalog
                .get(&item.workspace)
                .ok()
                .and_then(|w| effective_access(w, caller.auth, owner_project));
            let origin = format!(
                "Published operation `{op_name}` requested from workspace `{}`.",
                record.item.workspace
            );
            let decision = match item.status {
                WorkStatus::Requested if item.can_respond => format!(
                    "Awaiting an authorized approver other than `{}` to accept or decline `{}` in `{owner_project}`.",
                    record.item.actor, item.workflow
                ),
                WorkStatus::Requested => {
                    "Awaiting completion of an existing approver response.".to_string()
                }
                WorkStatus::Running => {
                    format!(
                        "Accepted and running `{}` in `{owner_project}`.",
                        item.workflow
                    )
                }
                WorkStatus::Finished => {
                    format!("Completed `{}` in `{owner_project}`.", item.workflow)
                }
                WorkStatus::Declined => "Declined by an authorized owner approver.".to_string(),
                WorkStatus::Stopped => {
                    format!("Owner run in `{owner_project}` is stopped.")
                }
                WorkStatus::Closed => {
                    format!("Owner run in `{owner_project}` closed.")
                }
                WorkStatus::NeedsSelection | WorkStatus::Ready => {
                    format!("Prepared for `{owner_project}`.")
                }
            };
            return WorkExplanation {
                audience: "owner".to_string(),
                origin,
                decision,
                current_access,
                catalog_revision,
                revision,
                granted_projects: vec![owner_project.to_string()],
            };
        }

        let bridge = item.source.as_ref().and_then(WorkItemSource::bridge);
        let origin = if let Some(init_id) = item.initiative_id.as_deref() {
            format!(
                "Initiative `{init_id}` coordinated from workspace `{}`.",
                item.workspace
            )
        } else if let Some(bridge) = bridge {
            format!("From `{bridge}`, in workspace `{}`.", item.workspace)
        } else {
            format!("Workspace `{}` request.", item.workspace)
        };

        let mut granted_projects = Vec::new();
        let mut current_access = None;
        if let (Ok(w), Ok(targets)) = (
            catalog.get(&item.workspace),
            record.live_connector_targets(self, catalog),
        ) {
            for project in &w.projects {
                if targets.as_ref().is_some_and(|targets| {
                    !targets.allows_requester(catalog, &item.actor, &w.id, project)
                }) {
                    continue;
                }
                if effective_access(w, caller.auth, project).is_some() {
                    granted_projects.push(project.clone());
                }
            }
            current_access = item
                .project
                .as_deref()
                .and_then(|p| effective_access(w, caller.auth, p))
                .or_else(|| {
                    granted_projects
                        .iter()
                        .filter_map(|p| effective_access(w, caller.auth, p))
                        .max()
                });
        }

        let decision = if let Some(init_id) = item.initiative_id.as_deref() {
            if record.handoff.is_some() {
                let op_name = item.operation.as_deref().unwrap_or("operation");
                match item.status {
                    WorkStatus::Requested => format!(
                        "Published operation `{op_name}` for initiative `{init_id}` is awaiting owner approval."
                    ),
                    WorkStatus::Running => format!(
                        "Published operation `{op_name}` for initiative `{init_id}` is running."
                    ),
                    WorkStatus::Finished => format!(
                        "Published operation `{op_name}` for initiative `{init_id}` completed."
                    ),
                    WorkStatus::Declined => format!(
                        "Published operation `{op_name}` for initiative `{init_id}` was declined."
                    ),
                    WorkStatus::Stopped => format!(
                        "Published operation `{op_name}` for initiative `{init_id}` is stopped."
                    ),
                    _ => format!(
                        "Published operation `{op_name}` for initiative `{init_id}` is closed."
                    ),
                }
            } else {
                format!("Coordinating initiative `{init_id}` under your current workspace grants.")
            }
        } else if let Some(op_name) = item.operation.as_deref() {
            match item.status {
                WorkStatus::NeedsSelection => format!(
                    "Multiple projects match your run grants; select a destination before requesting `{op_name}`."
                ),
                WorkStatus::Requested => format!(
                    "Waiting for an authorized approver of published operation `{op_name}` to respond."
                ),
                WorkStatus::Running => {
                    if item.run_id.is_some() {
                        format!(
                            "Running destination project `{}` after published operation `{op_name}` succeeded.",
                            item.project.as_deref().unwrap_or_default()
                        )
                    } else {
                        format!("Published operation `{op_name}` is running.")
                    }
                }
                WorkStatus::Ready => format!(
                    "Published operation `{op_name}` succeeded; confirm to launch `{}`.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Declined => {
                    format!("Published operation `{op_name}` was declined.")
                }
                WorkStatus::Finished => {
                    format!("Completed request including published operation `{op_name}`.")
                }
                WorkStatus::Stopped => format!(
                    "Published operation `{op_name}` or its dependent run is stopped."
                ),
                WorkStatus::Closed => format!(
                    "Published operation `{op_name}` or its dependent run closed."
                ),
            }
        } else {
            match item.status {
                WorkStatus::NeedsSelection => {
                    "Multiple projects in this workspace match your live run grants; select a destination."
                        .to_string()
                }
                WorkStatus::Ready if item.can_respond => format!(
                    "Destination `{}` is authorized under your live grants; confirm to start.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Ready => format!(
                    "Destination `{}` is selected, but your current grants allow viewing only.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Running => format!(
                    "Running in authorized destination `{}`.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Finished => format!(
                    "Finished in `{}`.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Stopped => format!(
                    "Stopped in `{}`.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Closed => format!(
                    "Closed in `{}`.",
                    item.project.as_deref().unwrap_or_default()
                ),
                WorkStatus::Requested | WorkStatus::Declined => {
                    "Request state updated.".to_string()
                }
            }
        };

        WorkExplanation {
            audience: "requester".to_string(),
            origin,
            decision,
            current_access,
            catalog_revision,
            revision,
            granted_projects,
        }
    }
}

fn decision_kind_label(kind: DecisionKind) -> &'static str {
    match kind {
        DecisionKind::Gate => "gate",
        DecisionKind::PullRequest => "pull_request",
        DecisionKind::Questions => "questions",
        DecisionKind::OutsidePlan => "outside plan",
        DecisionKind::Contest => "contest",
        DecisionKind::JudgeChange => "judge change",
        DecisionKind::Failure => "failure",
        DecisionKind::Cap => "cap",
        DecisionKind::Reopen => "reopen",
        DecisionKind::StartStep => "start step",
        DecisionKind::StepDone => "step done",
    }
}

pub(super) fn initiative_binding_stream(initiative_id: &str) -> String {
    format!("init:{initiative_id}")
}

#[derive(Serialize, Deserialize)]
pub(super) struct InitiativeWorkBinding {
    pub(super) work_item: String,
}

pub(super) fn read_initiative_binding(
    d: &Dispatcher,
    initiative_id: &str,
) -> Result<Option<String>, ProtocolError> {
    let Some((_, body)) = d
        .engine
        .store_arc()
        .workspace_head(&initiative_binding_stream(initiative_id))
        .map_err(store_err)?
    else {
        return Ok(None);
    };
    let binding: InitiativeWorkBinding = serde_json::from_str(&body).map_err(storage_error)?;
    Ok(Some(binding.work_item))
}

pub(super) fn save_initiative_binding(
    d: &Dispatcher,
    initiative_id: &str,
    work_item: &str,
) -> Result<(), ProtocolError> {
    let stream = initiative_binding_stream(initiative_id);
    let binding = InitiativeWorkBinding {
        work_item: work_item.to_string(),
    };
    match d.append_record(&stream, 1, &binding) {
        Ok(()) => Ok(()),
        Err(e) if e.code == ErrorCode::Conflict => {
            let existing = read_initiative_binding(d, initiative_id)?;
            if existing.as_deref() == Some(work_item) {
                Ok(())
            } else {
                Err(conflict())
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use tempfile::TempDir;
    use yunta_domain::id::Timestamp;
    use yunta_engine::engine::Engine;
    use yunta_forge::port::InMemoryForge;

    /// Deterministic clock epoch for unit tests in milliseconds since Unix epoch.
    const UNIT_TEST_CLOCK_MS: i64 = 1_760_000_000_000;

    /// Parallel writers contending on the same parent record to exercise real SQLite CAS retries.
    const CONCURRENT_PARENT_WRITERS: usize = 6;

    /// An older daemon had the number of a visit under another name. A record that lost it would
    /// take the second visit of a stage for its first.
    /// Reached by: `crates/server/src/dispatch/work.rs`
    #[test]
    fn what_an_older_daemon_wrote_keeps_its_visit() -> Result<(), serde_json::Error> {
        let event: StoredHistoryEvent = serde_json::from_value(json!({
            "revision": 4, "at_ms": UNIT_TEST_CLOCK_MS, "status": "running",
            "kind": "stage_started", "audience": "requester", "attempt": 2,
        }))?;
        let link: RelatedRunLink = serde_json::from_value(json!({
            "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "project": "shop", "workflow": "review",
            "relation": "retry", "audience": "requester", "attempt": 2,
        }))?;
        let handoff: Handoff = serde_json::from_value(json!({
            "workspace": "checkout", "project": "shop", "workflow": "review",
            "responder": null, "run": null, "attempt": 2,
        }))?;
        let visits = (event.visit, link.visit, handoff.visit);
        assert_eq!(visits, (Some(2), Some(2), 2));
        Ok(())
    }

    #[test]
    fn concurrent_parent_events_recover_cas_conflicts_and_dedup_by_visit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let data = tmp.path().join("data");
        std::fs::create_dir_all(tmp.path().join("repo"))?;
        std::fs::create_dir_all(tmp.path().join("person"))?;
        let engine = Engine::open(
            tmp.path().join("repo"),
            tmp.path().join("person"),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(UNIT_TEST_CLOCK_MS)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )?;
        let dispatcher =
            Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into())?;

        let init_id = "cas-merge-init";
        let work_id = "cas-merge-work";
        save_initiative_binding(&dispatcher, init_id, work_id)?;
        let mut initial = Record {
            connector_account: None,
            initiative: None,
            revision: 0,
            catalog_revision: 1,
            submitted: WorkSubmitParams::default(),
            item: WorkItem {
                id: work_id.to_string(),
                suggested_project: None,
                preview: None,
                initiative_id: Some(init_id.to_string()),
                source: Some(WorkItemSource::Workspace),
                external_ref: None,
                workspace: "checkout".to_string(),
                request: "CAS test".to_string(),
                workflow: init_id.to_string(),
                project: None,
                operation: None,
                choices: vec![],
                actor: "alice".to_string(),
                status: WorkStatus::Running,
                run_id: None,
                can_respond: false,
                operation_inputs: BTreeMap::new(),
                outputs: BTreeMap::new(),
                history: vec![],
                runs: vec![],
                explanation: None,
            },
            handoff: None,
            admission: None,
            events: vec![],
            related_runs: vec![],
        };
        initial.push_event(NewHistoryEvent {
            actor: Some("alice".to_string()),
            initiative_id: Some(init_id.to_string()),
            ..NewHistoryEvent::new(
                UNIT_TEST_CLOCK_MS,
                WorkStatus::Running,
                "initiative_started",
                HistoryAudience::Requester,
                1,
            )
        });
        initial.save(&dispatcher)?;

        let run_ids: Vec<RunId> = (0..CONCURRENT_PARENT_WRITERS)
            .map(|_| dispatcher.engine.allocate_run_id())
            .collect();
        let barrier = Barrier::new(CONCURRENT_PARENT_WRITERS);

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (idx, run_id) in run_ids.iter().enumerate() {
                let d_ref = &dispatcher;
                let b_ref = &barrier;
                let rid = run_id.clone();
                handles.push(scope.spawn(move || {
                    b_ref.wait();
                    let stage = format!("stage-{idx}");
                    d_ref.append_parent_initiative_event(
                        init_id,
                        ParentInitiativeEvent {
                            status: WorkStatus::Running,
                            kind: "stage_started",
                            stage_id: Some(stage.clone()),
                            visit: Some(FIRST_STAGE_VISIT),
                            operation: None,
                            run_link: Some(RelatedRunLink {
                                run_id: rid,
                                project: "shop".to_string(),
                                workflow: "review".to_string(),
                                relation: "initiative_stage".to_string(),
                                stage_id: Some(stage),
                                visit: Some(FIRST_STAGE_VISIT),
                                audience: HistoryAudience::Requester,
                            }),
                            summary: Some(format!("Started stage-{idx}.")),
                            catalog_revision: 1,
                        },
                    )
                }));
            }
            for handle in handles {
                let res = handle
                    .join()
                    .map_err(|_| "worker thread panicked during CAS merge test")?;
                res?;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;

        // Replaying visit 1 deduplicates; visit 2 for the same stage is preserved as distinct.
        let Some(first_run) = run_ids.first().cloned() else {
            return Err("expected at least one run id".into());
        };
        dispatcher.append_parent_initiative_event(
            init_id,
            ParentInitiativeEvent {
                status: WorkStatus::Running,
                kind: "stage_started",
                stage_id: Some("stage-0".to_string()),
                visit: Some(FIRST_STAGE_VISIT),
                operation: None,
                run_link: Some(RelatedRunLink {
                    run_id: first_run,
                    project: "shop".to_string(),
                    workflow: "review".to_string(),
                    relation: "initiative_stage".to_string(),
                    stage_id: Some("stage-0".to_string()),
                    visit: Some(FIRST_STAGE_VISIT),
                    audience: HistoryAudience::Requester,
                }),
                summary: Some("Duplicate visit 1".to_string()),
                catalog_revision: 1,
            },
        )?;
        let retry_run = dispatcher.engine.allocate_run_id();
        dispatcher.append_parent_initiative_event(
            init_id,
            ParentInitiativeEvent {
                status: WorkStatus::Running,
                kind: "stage_started",
                stage_id: Some("stage-0".to_string()),
                visit: Some(FIRST_STAGE_VISIT + 1),
                operation: None,
                run_link: Some(RelatedRunLink {
                    run_id: retry_run.clone(),
                    project: "shop".to_string(),
                    workflow: "review".to_string(),
                    relation: "retry".to_string(),
                    stage_id: Some("stage-0".to_string()),
                    visit: Some(FIRST_STAGE_VISIT + 1),
                    audience: HistoryAudience::Requester,
                }),
                summary: Some("Retry visit 2".to_string()),
                catalog_revision: 1,
            },
        )?;

        let saved = dispatcher
            .record(work_id)?
            .ok_or("parent work record missing")?;
        let started_events: Vec<&StoredHistoryEvent> = saved
            .events
            .iter()
            .filter(|ev| ev.kind == "stage_started")
            .collect();
        assert_eq!(
            started_events.len(),
            CONCURRENT_PARENT_WRITERS + 1,
            "all concurrent stage milestones plus visit 2 retry must survive without drops or duplicates"
        );
        assert_eq!(saved.related_runs.len(), CONCURRENT_PARENT_WRITERS + 1);
        for run_id in &run_ids {
            assert!(saved.related_runs.iter().any(|r| &r.run_id == run_id));
        }
        assert!(saved.related_runs.iter().any(|r| r.run_id == retry_run));
        Ok(())
    }
}
