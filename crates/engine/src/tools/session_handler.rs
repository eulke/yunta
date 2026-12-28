//! Stateful live-session [`RunToolHandler`] implementing all 17 Yunta run tools.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
use yunta_contract::tools::RunTool;
use yunta_domain::config::{AskPolicy, Config, ScopeRequestMode};
use yunta_domain::document::{
    DocumentKind, FindingItem, FindingLocation, FindingsDocument, QuestionsDocument,
    RecommendationDocument, SpecDocument, TaskCriterion,
};
use yunta_domain::event::{DecisionKind, DecisionOption, EventBody, NoteKey};
use yunta_domain::id::{
    CommandName, DecisionId, Digest, FindingId, GateId, NodePath, OptionId, OutputName, SessionId,
};
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::protected::OpenedSettings;
use yunta_domain::workflow::OutputType;
use yunta_store::traits::BlobStore;

use crate::exec_loop::confinement::rules_that_grant_scope;
use crate::knowledge::KnowledgeRegistry;
use crate::tools::validate::{
    self, apply_submission_patch, is_broad_or_leading_wildcard, is_hard_protected_path,
    is_safe_tree_relative_path, path_matches_pattern_list, validate_adoption_level_0_tasks,
    validate_recommendation, validate_spec_for_run, validate_tasks_static,
    validate_what_a_plan_says,
};
use crate::tools::{KnowledgeRunToolHandler, RunToolHandler};

/// Callback supplied by the engine to run a confined base/proof/head/check command synchronously
/// from inside a tool handler (such as `red-at-base`, `spec-red`, `finding-fails-now`, and `check`).
pub type CommandCheckFn = Arc<
    dyn Fn(&str, Option<&CommandName>, CommandEvalTarget) -> Result<CommandEvalOutcome, String>
        + Send
        + Sync,
>;

/// Target tree on which a criterion or check command should run.
#[derive(Debug, Clone)]
pub enum CommandEvalTarget {
    /// Clean tree at the run's base commit.
    Base,
    /// Clean tree at base commit with `files` overlaid for proof-phase checks.
    ProofOverBase { files: Vec<(String, String)> },
    /// Current live session worktree.
    CurrentTree,
}

/// Outcome of a synchronous confined criterion check invoked by a run tool.
#[derive(Debug, Clone)]
pub struct CommandEvalOutcome {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub distilled: String,
    pub output_digest: Option<Digest>,
}

/// Callback supplied by the engine to append an event to the run log from inside a tool call,
/// returning the assigned event sequence number.
pub type AppendEventFn = Arc<dyn Fn(EventBody) -> Result<u64, String> + Send + Sync>;

/// Callback supplied by the engine to run live closing judgment when the agent calls `check`.
pub type LiveCheckFn = Arc<dyn Fn(Option<&str>) -> Result<Value, ToolRefusal> + Send + Sync>;

/// Callback supplied by the engine to allocate deterministic decision ids.
pub type NextDecisionIdFn = Arc<dyn Fn() -> DecisionId + Send + Sync>;

/// Callback supplied by the engine to allocate monotonic, restart-safe finding ids.
pub type NextFindingIdFn = Arc<dyn Fn() -> FindingId + Send + Sync>;

/// Callback supplied by the engine to read current open/all findings on the run.
pub type ListFindingsFn = Arc<dyn Fn(bool) -> Vec<Value> + Send + Sync>;

/// Callback supplied by the engine to expand live write policy when `request_scope` is granted immediately.
pub type ExpandScopeFn = Arc<dyn Fn(&[String]) -> Result<(), String> + Send + Sync>;

/// Callback supplied by the engine to query a Control-Plane `kind: rag` source synchronously
/// from inside `search_knowledge` (returns `Ok(Some(json))` when `source_id` is a RAG source).
pub type RagSearchFn = Arc<dyn Fn(&str, &str) -> Result<Option<Value>, ToolRefusal> + Send + Sync>;

/// Carried person note presented to the session and tracked for `answer_note`.
#[derive(Debug, Clone)]
pub struct CarriedNoteInfo {
    pub index: usize,
    pub key: NoteKey,
    pub part: String,
    pub text: String,
    pub excerpt: Option<String>,
}

/// A previous publication of this output. Its content and digest come from
/// one verified blob, independent of the input plan used for proof checks.
#[derive(Debug)]
pub struct PlanDraft {
    pub output: String,
    pub digest: Digest,
    pub value: Value,
}

/// Mutable per-session tool state shared between the live MCP tool server and the engine visit loop.
#[derive(Debug, Default)]
pub struct SessionToolState {
    /// Accepted scalar or document outputs keyed by declared output name.
    pub accepted_outputs: BTreeMap<OutputName, Value>,
    /// Accepted `PlanDocument` (when planner or `plan: self` submits `tasks`).
    pub accepted_tasks: Option<PlanDocument>,
    /// Content digest of `accepted_tasks` when submitted during this session.
    pub accepted_tasks_digest: Option<Digest>,
    /// Sequence number of the `DocumentAccepted` event for `accepted_tasks`.
    pub accepted_tasks_origin: Option<u64>,
    /// Accepted `SpecDocument` (when spec writer submits `spec`).
    pub accepted_spec: Option<SpecDocument>,
    /// Content digest of `accepted_spec` when submitted during this session.
    pub accepted_spec_digest: Option<Digest>,
    /// Sequence number of the `DocumentAccepted` event for `accepted_spec`.
    pub accepted_spec_origin: Option<u64>,
    /// Last `(output_name, raw_value)` passed to `submit`, kept for `patch_submission`.
    pub last_submission: Option<(String, Value)>,
    /// Immutable source of a draft imported from an earlier completed visit.
    pub published_draft: Option<Arc<PlanDraft>>,
    /// Decision id currently parking this session (`ask`, `request_scope`, `contest`, `request_reopen`).
    pub parked_decision: Option<DecisionId>,
    /// Note keys already answered via `answer_note` during this visit.
    pub answered_notes: BTreeSet<NoteKey>,
    /// Finding ids posted during this session (eligible for `update_finding` / `withdraw_finding`).
    pub posted_findings: BTreeSet<FindingId>,
    /// Extra scope paths granted dynamically during this session.
    pub granted_extra_scope: Vec<String>,
    /// Number of `search_knowledge` / `read_knowledge` calls executed during this session.
    pub knowledge_calls: u32,
    /// Number of `contest` rounds opened during this session.
    pub contest_rounds: u32,
    /// One open or accepted exception per criterion in the current plan.
    pub contested: BTreeSet<String>,
    pub independent_review: bool,
}

/// Canonical label prefix on `DecisionKind::JudgeChange` approve options carrying
/// the exact comma-separated judge paths authorized by the person.
pub(crate) const JUDGE_CHANGE_APPROVE_PREFIX: &str = "Approve judge changes: ";

/// How the label starts of the option an agent asks a gate to change its answer to. The option
/// follows, then why.
pub(crate) const REOPEN_PREFIX: &str = "Reopen to `";

/// Immutable context describing the active node visit served by [`SessionRunToolHandler`].
pub struct SessionToolRuntime<B: BlobStore + Send + Sync + 'static> {
    pub session_id: SessionId,
    pub node: NodePath,
    pub visit: u32,
    pub tree: PathBuf,
    pub config: Config,
    pub max_object_bytes: u64,
    pub declared_outputs: BTreeMap<OutputName, OutputType>,
    pub plan_self: bool,
    pub current_task: Option<PlanStep>,
    pub accepted_plan: Option<PlanDocument>,
    pub accepted_plan_digest: Option<Digest>,
    pub accepted_plan_origin: Option<u64>,
    pub accepted_plan_session: Option<SessionId>,
    pub accepted_spec: Option<SpecDocument>,
    pub accepted_spec_digest: Option<Digest>,
    pub accepted_spec_origin: Option<u64>,
    pub accepted_spec_session: Option<SessionId>,
    pub recommended_gate_menus: BTreeMap<GateId, BTreeSet<OptionId>>,
    pub carried_notes: Vec<CarriedNoteInfo>,
    pub spec_protected_files: Vec<String>,
    pub approved_judge_paths: BTreeSet<String>,
    pub effective_level: Option<yunta_domain::ingestion::AdoptionLevel>,
    /// Whether the workflow of this step has a step that builds a plan.
    pub has_tasks_exec_node: bool,
    /// Whether the run builds a plan in any of its workflows. A planner in a called workflow
    /// writes for the step of the workflow that calls it.
    pub builds_a_plan: bool,
    pub is_merge_repair: bool,
    pub gate_approvers: BTreeMap<String, Vec<String>>,
    pub node_ask: Option<AskPolicy>,
    pub allows_protected_proposal: Vec<String>,
    pub contest_rounds_used: u32,
    pub blobs: Arc<B>,
    pub knowledge: Option<KnowledgeRunToolHandler>,
    pub rag_search: Option<RagSearchFn>,
    pub append_event: AppendEventFn,
    pub next_decision_id: NextDecisionIdFn,
    pub next_finding_id: NextFindingIdFn,
    pub eval_command: CommandCheckFn,
    pub live_check: LiveCheckFn,
    pub list_findings: ListFindingsFn,
    pub expand_scope: ExpandScopeFn,
    pub state: Arc<Mutex<SessionToolState>>,
}

/// Full 17-tool [`RunToolHandler`] wired into every real agent/tasks session.
pub struct SessionRunToolHandler<B: BlobStore + Send + Sync + 'static> {
    rt: SessionToolRuntime<B>,
    submissions: yunta_blocking::Mutex<()>,
}

impl<B: BlobStore + Send + Sync + 'static> SessionRunToolHandler<B> {
    /// Creates a live [`SessionRunToolHandler`] from `rt`.
    pub fn new(rt: SessionToolRuntime<B>) -> Self {
        Self {
            rt,
            submissions: yunta_blocking::Mutex::new(()),
        }
    }

    /// Creates a [`KnowledgeRunToolHandler`] helper for wiring `rt.knowledge`.
    pub fn knowledge_handler(
        registry: Arc<KnowledgeRegistry>,
        project_id: impl Into<String>,
        actor_groups: Vec<String>,
    ) -> KnowledgeRunToolHandler {
        KnowledgeRunToolHandler::new(registry, project_id, actor_groups)
    }

    fn emit(&self, body: EventBody) -> Result<u64, ToolRefusal> {
        (self.rt.append_event)(body).map_err(|e| ToolRefusal {
            rule: RuleId::Shape,
            why: format!("engine could not record event: {e}"),
            remedy: "retry the tool call".to_string(),
        })
    }

    fn put_blob(&self, bytes: &[u8]) -> Result<Digest, ToolRefusal> {
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > self.rt.max_object_bytes {
            return Err(refusal(
                RuleId::ObjectSize,
                Some(&format!(
                    "{} bytes exceeds limit {} bytes",
                    bytes.len(),
                    self.rt.max_object_bytes
                )),
            ));
        }
        self.rt
            .blobs
            .put(bytes, self.rt.max_object_bytes)
            .map_err(|e| refusal(RuleId::ObjectSize, Some(&e.to_string())))
    }

    fn contestable_ids(&self, task: &PlanStep) -> Vec<String> {
        use crate::exec_loop::closing::{task_check_specs, task_gone_specs};
        task_check_specs(task, &self.rt.config.run, self.rt.accepted_spec.as_ref())
            .into_iter()
            .filter(|check| !check.is_guard)
            .map(|check| check.id)
            .chain(task_gone_specs(task).into_iter().map(|check| check.0))
            .collect()
    }

    fn handle_task(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let Some(task) = &self.rt.current_task else {
            return Ok(json!({
                "node": self.rt.node.as_str(),
                "plan_self": self.rt.plan_self,
                "message": "No task selected yet; submit your `tasks` plan using `submit`."
            }));
        };
        let spec_files = self
            .rt
            .accepted_spec
            .as_ref()
            .and_then(|s| s.tasks.get(&task.id))
            .map(|ts| {
                ts.files
                    .iter()
                    .map(|f| f.path.clone())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        let notes: Vec<Value> = self
            .rt
            .carried_notes
            .iter()
            .map(|n| {
                json!({
                    "index": n.index,
                    "part": n.part,
                    "text": n.text,
                    "excerpt": n.excerpt,
                })
            })
            .collect();
        Ok(json!({
            "task": if args.get("include_contract").and_then(Value::as_bool)==Some(true) {json!(task)} else {json!({"id":task.id})},
            "spec_files": spec_files,
            "contestable_criteria": self.contestable_ids(task),
            "carried_notes": notes,
        }))
    }

    fn handle_check(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let criterion = args.get("criterion").and_then(Value::as_str);
        (self.rt.live_check)(criterion)
    }

    fn handle_submit(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let _submission = self
            .submissions
            .lock()
            .map_err(|_| refusal(RuleId::Shape, Some("submission lock poisoned")))?;
        let output_raw = args
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| refusal(RuleId::Shape, Some("`submit` requires string `output`")))?;
        let value = args
            .get("value")
            .or_else(|| args.get("document"))
            .cloned()
            .ok_or_else(|| refusal(RuleId::Shape, Some("`submit` requires `value`")))?;
        self.validate_and_accept_submission(output_raw, value)
    }

    fn handle_patch_submission(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let _submission = self
            .submissions
            .lock()
            .map_err(|_| refusal(RuleId::Shape, Some("submission lock poisoned")))?;
        let (last_output, last_val) = {
            let guard = self
                .rt
                .state
                .lock()
                .map_err(|_| refusal(RuleId::Shape, Some("session state lock poisoned")))?;
            if let Some(base) = args.get("base_digest").filter(|v| !v.is_null()) {
                let draft = guard.published_draft.as_deref()
                    .filter(|d| base.as_str() == Some(d.digest.as_str()))
                    .ok_or_else(|| refusal(RuleId::Shape, Some(
                        "draft base mismatch. Use the supplied base_digest only for the first edit of a completed plan"
                    )))?;
                (draft.output.clone(), draft.value.clone())
            } else {
                guard.last_submission.clone().ok_or_else(|| {
                    refusal(
                        RuleId::Shape,
                        Some("submit a document or supply the base_digest of the prior plan"),
                    )
                })?
            }
        };
        let output = args
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or(&last_output);
        if output != last_output
            || args.get("path").is_some_and(|v| !v.is_null())
                && args.get("step_id").is_some_and(|v| !v.is_null())
        {
            return Err(refusal(
                RuleId::Shape,
                Some("edit the same output using exactly one of `path` and `step_id`"),
            ));
        }
        let path = args.get("path").and_then(Value::as_str);
        let step_id = args.get("step_id").and_then(Value::as_str);
        let replacement = args
            .get("value")
            .cloned()
            .ok_or_else(|| refusal(RuleId::Shape, Some("`patch_submission` requires `value`")))?;
        let patched = apply_submission_patch(&last_val, path, step_id, replacement)?;
        self.validate_and_accept_submission(output, patched)
    }

    fn validate_and_accept_submission(
        &self,
        output_raw: &str,
        value: Value,
    ) -> Result<Value, ToolRefusal> {
        // Cache for `patch_submission` even if validation rejects this attempt.
        if let Ok(mut st) = self.rt.state.lock() {
            if st
                .published_draft
                .as_ref()
                .is_some_and(|draft| draft.output == output_raw)
            {
                st.published_draft = None;
            }
            st.last_submission = Some((output_raw.to_string(), value.clone()));
        }

        let out_name = OutputName::parse(output_raw)
            .map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;

        // Determine expected output type from declared outputs (or implicit `tasks` for `plan: self`).
        let expected_type = self
            .rt
            .declared_outputs
            .get(&out_name)
            .cloned()
            .or_else(|| {
                (self.rt.plan_self && out_name.as_str() == "tasks")
                    .then_some(OutputType::Document(DocumentKind::Tasks))
            })
            .ok_or_else(|| {
                refusal(
                    RuleId::Shape,
                    Some(&format!(
                        "output `{output_raw}` is not declared on node `{}`",
                        self.rt.node
                    )),
                )
            })?;

        let raw_bytes =
            serde_json::to_vec(&value).map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
        if u64::try_from(raw_bytes.len()).unwrap_or(u64::MAX) > self.rt.max_object_bytes {
            return Err(refusal(
                RuleId::ObjectSize,
                Some(&format!(
                    "submission size {} bytes exceeds `limits.object_size` ({} bytes)",
                    raw_bytes.len(),
                    self.rt.max_object_bytes
                )),
            ));
        }

        match expected_type {
            OutputType::Document(DocumentKind::Tasks) => {
                let doc: PlanDocument = serde_json::from_value(value.clone())
                    .map_err(|e| refusal(RuleId::Shape, Some(&format!("invalid `tasks`: {e}"))))?;
                let is_built = self.rt.plan_self || self.rt.builds_a_plan;
                validate_what_a_plan_says(&doc, &self.rt.tree, is_built)?;
                let static_res = validate_tasks_static(
                    &doc,
                    &value,
                    &self.rt.config,
                    self.rt.accepted_spec.as_ref(),
                    &self.rt.allows_protected_proposal,
                    is_built,
                )?;
                if let Some(level) = self.rt.effective_level {
                    if self.rt.plan_self || self.rt.has_tasks_exec_node {
                        validate_adoption_level_0_tasks(level, &doc, &self.rt.config.run)?;
                    }
                    yunta_domain::ingestion::validate_adoption_level_2_tasks(
                        level,
                        &doc,
                        self.rt.is_merge_repair,
                    )
                    .map_err(|errs| refusal(RuleId::UnprovenDeclared, Some(&errs.join("; "))))?;
                }
                self.validate_tasks_at_base(&doc)?;

                // If scope touches configured `judges` paths not yet approved by a person,
                // park on `DecisionKind::JudgeChange` BEFORE emitting `DocumentAccepted` so a denied
                // plan never enters the durable log and a revised plan touching a new judge path
                // opens a fresh approval decision.
                let unapproved_judges: Vec<String> = static_res
                    .touched_judges
                    .iter()
                    .map(|p| p.trim().trim_start_matches("./").to_string())
                    .filter(|p| !self.rt.approved_judge_paths.contains(p.as_str()))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                if !unapproved_judges.is_empty() {
                    let dec_id = (self.rt.next_decision_id)();
                    let menu = vec![
                        DecisionOption {
                            id: OptionId::parse("approve").unwrap_or_else(|_| OptionId::example()),
                            label: format!(
                                "{JUDGE_CHANGE_APPROVE_PREFIX}{}",
                                unapproved_judges.join(", ")
                            ),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        },
                        DecisionOption {
                            id: OptionId::parse("deny").unwrap_or_else(|_| OptionId::example()),
                            label: "Deny".to_string(),
                            offered: true,
                            withheld_reason: None,
                            to: None,
                        },
                    ];
                    self.emit(EventBody::DecisionOpened {
                        decision: dec_id.clone(),
                        decision_kind: DecisionKind::JudgeChange,
                        node: self.rt.node.clone(),
                        menu,
                        commit: None,
                        expires_at: None,
                        parked_session: Some(self.rt.session_id.clone()),
                        discarded_auto: None,
                        allowed_approvers: None,
                    })?;
                    if let Ok(mut st) = self.rt.state.lock() {
                        st.parked_decision = Some(dec_id.clone());
                    }
                    return Ok(json!({
                        "accepted": false,
                        "output": output_raw,
                        "waiting": dec_id.as_str(),
                        "touched_judges": unapproved_judges,
                        "instruction": "Plan scope touches configured judge files; end your turn now to await person approval."
                    }));
                }

                let digest = self.put_blob(&raw_bytes)?;
                let accepted_seq = self.emit(EventBody::DocumentAccepted {
                    node: self.rt.node.clone(),
                    visit: self.rt.visit,
                    output: out_name.clone(),
                    doc_kind: DocumentKind::Tasks,
                    digest: digest.clone(),
                    session: Some(self.rt.session_id.clone()),
                    origin_seq: None,
                })?;

                let task_ids: Vec<&str> = doc.steps.iter().map(|t| t.id.as_str()).collect();
                let output_summary = json!({
                    "digest": digest.as_str(),
                    "tasks": task_ids,
                });
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_tasks = Some(doc);
                    st.accepted_tasks_digest = Some(digest.clone());
                    st.accepted_tasks_origin = (accepted_seq > 0).then_some(accepted_seq);
                    st.accepted_outputs.insert(out_name, output_summary);
                }
                Ok(json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                    "waiting": Value::Null,
                }))
            }
            OutputType::Document(DocumentKind::Spec) => {
                let doc: SpecDocument = serde_json::from_value(value)
                    .map_err(|e| refusal(RuleId::Shape, Some(&format!("invalid `spec`: {e}"))))?;
                let Some(plan) = &self.rt.accepted_plan else {
                    return Err(refusal(
                        RuleId::SpecCoversPlan,
                        Some("no accepted `tasks` plan available to validate `spec` against"),
                    ));
                };
                let doc = validate_spec_for_run(
                    doc,
                    plan,
                    &self.rt.config.run,
                    &self.rt.approved_judge_paths,
                )?;
                if let Some(level) = self.rt.effective_level {
                    crate::tools::validate::validate_adoption_level_0_spec(
                        level,
                        &doc,
                        &self.rt.config.run,
                    )?;
                }
                self.validate_spec_red_at_base(&doc)?;

                let digest = self.put_blob(&raw_bytes)?;
                let accepted_seq = self.emit(EventBody::DocumentAccepted {
                    node: self.rt.node.clone(),
                    visit: self.rt.visit,
                    output: out_name.clone(),
                    doc_kind: DocumentKind::Spec,
                    digest: digest.clone(),
                    session: Some(self.rt.session_id.clone()),
                    origin_seq: None,
                })?;
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_spec = Some(doc);
                    st.accepted_spec_digest = Some(digest.clone());
                    st.accepted_spec_origin = (accepted_seq > 0).then_some(accepted_seq);
                    st.accepted_outputs.insert(out_name, json!(digest.as_str()));
                }
                Ok(json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                }))
            }
            OutputType::Document(DocumentKind::Recommendation) => {
                let doc: RecommendationDocument = serde_json::from_value(value).map_err(|e| {
                    refusal(
                        RuleId::Shape,
                        Some(&format!("invalid `recommendation`: {e}")),
                    )
                })?;
                validate_recommendation(&doc, &self.rt.recommended_gate_menus, &self.rt.tree)?;
                let digest = self.put_blob(&raw_bytes)?;
                self.emit(EventBody::DocumentAccepted {
                    node: self.rt.node.clone(),
                    visit: self.rt.visit,
                    output: out_name.clone(),
                    doc_kind: DocumentKind::Recommendation,
                    digest: digest.clone(),
                    session: Some(self.rt.session_id.clone()),
                    origin_seq: None,
                })?;
                if let Ok(mut st) = self.rt.state.lock() {
                    let gates_map: BTreeMap<String, String> = doc
                        .gates
                        .iter()
                        .map(|(g, r)| (g.as_str().to_string(), r.option.as_str().to_string()))
                        .collect();
                    st.accepted_outputs.insert(
                        out_name,
                        json!({
                            "digest": digest.as_str(),
                            "gates": gates_map,
                        }),
                    );
                }
                Ok(json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                }))
            }
            OutputType::Document(DocumentKind::Findings) => {
                let doc: FindingsDocument = serde_json::from_value(value).map_err(|e| {
                    refusal(RuleId::Shape, Some(&format!("invalid `findings`: {e}")))
                })?;
                let mut doc = doc;
                if self.independent_review() {
                    for item in &mut doc.findings {
                        item.id = (self.rt.next_finding_id)();
                    }
                }
                let raw_bytes = serde_json::to_vec(&doc)
                    .map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
                for item in &doc.findings {
                    if let Some(crit) = &item.proposed_criterion {
                        self.validate_finding_criterion_fails_now(crit)?;
                    }
                }
                let digest = self.put_blob(&raw_bytes)?;
                self.emit(EventBody::DocumentAccepted {
                    node: self.rt.node.clone(),
                    visit: self.rt.visit,
                    output: out_name.clone(),
                    doc_kind: DocumentKind::Findings,
                    digest: digest.clone(),
                    session: Some(self.rt.session_id.clone()),
                    origin_seq: None,
                })?;
                for item in &doc.findings {
                    self.emit(EventBody::FindingPosted {
                        id: item.id.clone(),
                        node: self.rt.node.clone(),
                        severity: item.severity,
                        title: item.title.clone(),
                        location: item.location.clone(),
                    })?;
                    if let Ok(mut st) = self.rt.state.lock() {
                        st.posted_findings.insert(item.id.clone());
                    }
                }
                let finding_ids: Vec<&str> = doc.findings.iter().map(|f| f.id.as_str()).collect();
                let findings_summary = json!({
                    "digest": digest.as_str(),
                    "findings": finding_ids,
                });
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, findings_summary);
                }
                Ok(json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                }))
            }
            OutputType::Document(DocumentKind::Questions) => {
                let doc: QuestionsDocument = serde_json::from_value(value).map_err(|e| {
                    refusal(RuleId::Shape, Some(&format!("invalid `questions`: {e}")))
                })?;
                validate::validate_questions(&doc)?;
                let digest = self.put_blob(&raw_bytes)?;
                self.emit(EventBody::DocumentAccepted {
                    node: self.rt.node.clone(),
                    visit: self.rt.visit,
                    output: out_name.clone(),
                    doc_kind: DocumentKind::Questions,
                    digest: digest.clone(),
                    session: Some(self.rt.session_id.clone()),
                    origin_seq: None,
                })?;
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, json!(digest.as_str()));
                }
                Ok(json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                }))
            }
            OutputType::Document(DocumentKind::Text) => {
                let text = value.as_str().ok_or_else(|| {
                    refusal(
                        RuleId::Shape,
                        Some("`text` document value must be a string"),
                    )
                })?;
                let digest = self.put_blob(text.as_bytes())?;
                self.emit(EventBody::DocumentAccepted {
                    node: self.rt.node.clone(),
                    visit: self.rt.visit,
                    output: out_name.clone(),
                    doc_kind: DocumentKind::Text,
                    digest: digest.clone(),
                    session: Some(self.rt.session_id.clone()),
                    origin_seq: None,
                })?;
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, json!(text));
                }
                Ok(json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                }))
            }
            OutputType::Text => {
                if !value.is_string() {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!("output `{output_raw}` expects a string")),
                    ));
                }
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, value);
                }
                Ok(json!({ "accepted": true, "output": output_raw }))
            }
            OutputType::Int => {
                if !value.is_i64() && !value.is_u64() {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!("output `{output_raw}` expects an integer")),
                    ));
                }
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, value);
                }
                Ok(json!({ "accepted": true, "output": output_raw }))
            }
            OutputType::Bool => {
                if !value.is_boolean() {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!("output `{output_raw}` expects a boolean")),
                    ));
                }
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, value);
                }
                Ok(json!({ "accepted": true, "output": output_raw }))
            }
            OutputType::Paths => {
                let valid = value
                    .as_array()
                    .is_some_and(|arr| arr.iter().all(Value::is_string));
                if !valid {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!(
                            "output `{output_raw}` expects an array of path strings"
                        )),
                    ));
                }
                if let Ok(mut st) = self.rt.state.lock() {
                    st.accepted_outputs.insert(out_name, value);
                }
                Ok(json!({ "accepted": true, "output": output_raw }))
            }
        }
    }

    fn resolve_criterion_cmd(
        &self,
        crit: &TaskCriterion,
    ) -> Result<Option<(String, Option<CommandName>, bool)>, ToolRefusal> {
        match crit {
            TaskCriterion::Cmd { cmd, guard, .. } => Ok(Some((cmd.clone(), None, *guard))),
            TaskCriterion::Run { run, guard, .. } => {
                let Some(def) = self.rt.config.run.commands.get(run) else {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!("unknown configured command `{run}`")),
                    ));
                };
                Ok(Some((def.cmd.clone(), Some(run.clone()), *guard)))
            }
            TaskCriterion::Gone { .. } => Ok(None),
        }
    }

    fn validate_tasks_at_base(&self, doc: &PlanDocument) -> Result<(), ToolRefusal> {
        for task in &doc.steps {
            for crit in &task.criteria {
                let Some((cmd, cmd_name, is_guard)) = self.resolve_criterion_cmd(crit)? else {
                    continue;
                };
                let outcome =
                    (self.rt.eval_command)(&cmd, cmd_name.as_ref(), CommandEvalTarget::Base)
                        .map_err(|e| {
                            if is_guard {
                                refusal(RuleId::GuardGreenAtBase, Some(&e))
                            } else {
                                refusal(RuleId::RedAtBase, Some(&e))
                            }
                        })?;
                if is_guard && !outcome.passed {
                    let exit_label = outcome
                        .exit_code
                        .map_or_else(|| "no_result".to_string(), |c| format!("exit {c}"));
                    return Err(refusal(
                        RuleId::GuardGreenAtBase,
                        Some(&format!(
                            "guard `{cmd}` failed on base ({exit_label}): {}",
                            outcome.distilled
                        )),
                    ));
                }
                if !is_guard {
                    if outcome.exit_code.is_none() {
                        return Err(refusal(
                            RuleId::RedAtBase,
                            Some(&format!(
                                "criterion `{cmd}` produced no_result on base (timeout, signal, or refusal is not red): {}",
                                outcome.distilled
                            )),
                        ));
                    }
                    if outcome.passed {
                        return Err(refusal(
                            RuleId::RedAtBase,
                            Some(&format!(
                                "non-guard criterion `{cmd}` already passed on base; tighten it so it fails on base"
                            )),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_spec_red_at_base(&self, spec: &SpecDocument) -> Result<(), ToolRefusal> {
        for (tid, tspec) in &spec.tasks {
            let files: Vec<(String, String)> = tspec
                .files
                .iter()
                .map(|f| (f.path.clone(), f.content.clone()))
                .collect();
            for test in &tspec.tests {
                let outcome = (self.rt.eval_command)(
                    &test.cmd,
                    None,
                    CommandEvalTarget::ProofOverBase {
                        files: files.clone(),
                    },
                )
                .map_err(|e| refusal(RuleId::SpecRed, Some(&e)))?;
                if outcome.exit_code.is_none() {
                    return Err(refusal(
                        RuleId::SpecRed,
                        Some(&format!(
                            "spec test `{}` for step `{tid}` produced no_result on base (timeout, signal, or refusal is not red): {}",
                            test.cmd, outcome.distilled
                        )),
                    ));
                }
                if outcome.passed {
                    return Err(refusal(
                        RuleId::SpecRed,
                        Some(&format!(
                            "spec test `{}` for step `{tid}` already passed on base",
                            test.cmd
                        )),
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_finding_criterion_fails_now(
        &self,
        crit: &TaskCriterion,
    ) -> Result<(), ToolRefusal> {
        let Some((cmd, cmd_name, _)) = self.resolve_criterion_cmd(crit)? else {
            return Ok(());
        };
        let outcome =
            (self.rt.eval_command)(&cmd, cmd_name.as_ref(), CommandEvalTarget::CurrentTree)
                .map_err(|e| refusal(RuleId::FindingFailsNow, Some(&e)))?;
        if outcome.exit_code.is_none() {
            return Err(refusal(
                RuleId::FindingFailsNow,
                Some(&format!(
                    "proposed_criterion `{cmd}` produced no_result on the current commit (timeout, signal, or refusal is not red): {}",
                    outcome.distilled
                )),
            ));
        }
        if outcome.passed {
            return Err(refusal(
                RuleId::FindingFailsNow,
                Some(&format!(
                    "proposed_criterion `{cmd}` already passed on the current commit"
                )),
            ));
        }
        Ok(())
    }

    fn handle_ask(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let doc: QuestionsDocument = serde_json::from_value(args.clone())
            .map_err(|e| refusal(RuleId::Shape, Some(&format!("invalid `ask` payload: {e}"))))?;
        validate::validate_questions(&doc)?;
        let raw = serde_json::to_vec(&doc).unwrap_or_default();
        let digest = self.put_blob(&raw)?;
        let dec_id = (self.rt.next_decision_id)();
        self.emit(EventBody::DocumentAccepted {
            node: self.rt.node.clone(),
            visit: self.rt.visit,
            output: OutputName::parse("questions").unwrap_or_else(|_| OutputName::example()),
            doc_kind: DocumentKind::Questions,
            digest,
            session: Some(self.rt.session_id.clone()),
            origin_seq: None,
        })?;
        self.emit(EventBody::DecisionOpened {
            decision: dec_id.clone(),
            decision_kind: DecisionKind::Questions,
            node: self.rt.node.clone(),
            menu: vec![DecisionOption {
                id: OptionId::parse("answer").unwrap_or_else(|_| OptionId::example()),
                label: "Send answers".to_string(),
                offered: true,
                withheld_reason: None,
                to: None,
            }],
            commit: None,
            expires_at: None,
            parked_session: Some(self.rt.session_id.clone()),
            discarded_auto: None,
            allowed_approvers: None,
        })?;
        if let Ok(mut st) = self.rt.state.lock() {
            st.parked_decision = Some(dec_id.clone());
        }
        Ok(json!({
            "waiting": dec_id.as_str(),
            "instruction": "End your turn now; the person's answer will arrive on your next turn."
        }))
    }

    fn handle_request_scope(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let paths: Vec<String> = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if paths.is_empty() || reason.is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some("`request_scope` requires non-empty `paths` and `reason`"),
            ));
        }
        let mut protected_hits = Vec::new();
        for p in &paths {
            let norm = p.trim().trim_start_matches("./");
            let bad_path = !is_safe_tree_relative_path(norm);
            let broad_wildcard = is_broad_or_leading_wildcard(norm);
            let hit_protected = bad_path
                || broad_wildcard
                || is_hard_protected_path(norm)
                || path_matches_pattern_list(norm, &self.rt.config.run.permissions.paths_deny)
                || path_matches_pattern_list(norm, &self.rt.config.run.permissions.org_paths_deny)
                || path_matches_pattern_list(norm, &self.rt.config.run.judges)
                || path_matches_pattern_list(norm, &self.rt.spec_protected_files);
            if hit_protected {
                protected_hits.push(p.clone());
            }
        }
        if !protected_hits.is_empty() {
            return Err(refusal(
                RuleId::ProtectedPaths,
                Some(&format!(
                    "requested scope includes protected paths that cannot be expanded: {}",
                    protected_hits.join(", ")
                )),
            ));
        }
        if self.rt.effective_level == Some(yunta_domain::ingestion::AdoptionLevel::ReproOnly) {
            for p in &paths {
                let norm = p.trim().trim_start_matches("./");
                if !crate::tools::validate::scope_pattern_contained_in(
                    norm,
                    &self.rt.config.run.workspace.test_paths,
                ) {
                    return Err(refusal(
                        RuleId::ScopeAllowed,
                        Some(&format!(
                            "requested scope `{norm}` is outside `workspace.test_paths` under Adoption Level 0 (repro_only)"
                        )),
                    ));
                }
            }
        }
        let record = |decision: Option<DecisionId>| {
            self.emit(EventBody::ScopeRequested {
                decision,
                session: self.rt.session_id.clone(),
                paths: paths.clone(),
                reason: reason.clone(),
            })
        };

        match self.rt.config.run.permissions.scope_requests_mode {
            ScopeRequestMode::Deny => {
                record(None)?;
                self.emit(EventBody::ScopeDecided {
                    decision: None,
                    session: self.rt.session_id.clone(),
                    granted: false,
                    by: "policy".to_string(),
                })?;
                return Err(refusal(
                    RuleId::ScopeAllowed,
                    Some("scope expansion is disabled (`permissions.scope_requests.mode: deny`)"),
                ));
            }
            ScopeRequestMode::Rules => {
                let by_rule = rules_that_grant_scope(&self.rt.config.run, self.rt.node_ask);
                if !by_rule.is_empty() {
                    let max_files =
                        usize::try_from(self.rt.config.run.permissions.scope_requests_max_files)
                            .unwrap_or(0);
                    let already_granted = self
                        .rt
                        .state
                        .lock()
                        .map(|st| st.granted_extra_scope.len())
                        .unwrap_or(0);
                    // The box of the session has open the settings of tools that a rule names.
                    // The others need another box, which the answer of a person starts.
                    let settings = OpenedSettings::by(by_rule);
                    let all_allowed = already_granted.saturating_add(paths.len()) <= max_files
                        && paths.iter().all(|p| {
                            let norm = p.trim().trim_start_matches("./");
                            !norm.contains('*')
                                && !norm.contains('?')
                                && !norm.contains('[')
                                && !norm.contains('{')
                                && !norm.contains('}')
                                && path_matches_pattern_list(norm, by_rule)
                                && !settings.leave_closed(norm)
                        });
                    if all_allowed {
                        (self.rt.expand_scope)(&paths)
                            .map_err(|e| refusal(RuleId::ScopeAllowed, Some(&e)))?;
                        record(None)?;
                        self.emit(EventBody::ScopeDecided {
                            decision: None,
                            session: self.rt.session_id.clone(),
                            granted: true,
                            by: "rule".to_string(),
                        })?;
                        if let Ok(mut st) = self.rt.state.lock() {
                            st.granted_extra_scope.extend(paths.clone());
                        }
                        return Ok(json!({ "granted": true, "paths": paths }));
                    }
                }
            }
            ScopeRequestMode::Ask => {}
        }
        let dec_id = (self.rt.next_decision_id)();
        record(Some(dec_id.clone()))?;
        self.emit(EventBody::DecisionOpened {
            decision: dec_id.clone(),
            decision_kind: DecisionKind::Scope,
            node: self.rt.node.clone(),
            menu: approve_deny_menu(),
            commit: None,
            expires_at: None,
            parked_session: Some(self.rt.session_id.clone()),
            discarded_auto: None,
            allowed_approvers: None,
        })?;
        if let Ok(mut st) = self.rt.state.lock() {
            st.parked_decision = Some(dec_id.clone());
        }
        Ok(json!({
            "waiting": dec_id.as_str(),
            "instruction": "End your turn now; wait for person scope approval."
        }))
    }

    fn handle_contest(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let criterion = args
            .get("criterion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if criterion.is_empty() || reason.is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some("`contest` requires non-empty `criterion` and `reason`"),
            ));
        }
        // Guards, workflow invariants, and criteria already met by other tasks can never be contested.
        if criterion.starts_with("guard:") || criterion.starts_with("invariant:") {
            return Err(refusal(
                RuleId::Shape,
                Some("project guards and workflow invariants cannot be contested"),
            ));
        }
        let mut has_proof = false;
        // Use the judge's identifiers. Free prose belongs in reason, never in a waiver key.
        if self.rt.current_task.is_some() || self.rt.plan_self {
            let submitted = self
                .rt
                .state
                .lock()
                .ok()
                .and_then(|st| st.accepted_tasks.clone());
            let tasks = self
                .rt
                .current_task
                .as_ref()
                .map(std::slice::from_ref)
                .or_else(|| submitted.as_ref().map(|p| p.steps.as_slice()))
                .unwrap_or_default();
            has_proof = tasks
                .iter()
                .flat_map(|task| {
                    crate::exec_loop::closing::task_check_specs(
                        task,
                        &self.rt.config.run,
                        self.rt.accepted_spec.as_ref(),
                    )
                })
                .any(|spec| spec.id == criterion && !spec.is_guard && spec.requires_base_proof);
            let allowed: Vec<_> = tasks
                .iter()
                .flat_map(|task| self.contestable_ids(task))
                .collect();
            if !allowed.contains(&criterion) {
                return Err(refusal(
                    RuleId::Shape,
                    Some(&format!(
                        "Use one exact criterion ID from [{}] and put the explanation in reason",
                        allowed.join(", ")
                    )),
                ));
            }
        } else if criterion.starts_with("task:") || criterion.starts_with("spec:") {
            return Err(refusal(
                RuleId::Shape,
                Some("cannot contest a criterion belonging to another task"),
            ));
        }
        let contest_cap = self.rt.config.run.limits.contest_rounds;
        if let Ok(mut st) = self.rt.state.lock() {
            let used = self
                .rt
                .contest_rounds_used
                .saturating_add(st.contest_rounds);
            if used >= contest_cap {
                return Err(refusal(
                    RuleId::Shape,
                    Some(&format!(
                        "contest rounds cap reached (`limits.contest_rounds` = {contest_cap})"
                    )),
                ));
            }
            if !st.contested.insert(criterion.clone()) {
                return Err(refusal(
                    RuleId::Shape,
                    Some("This criterion already has a requested or accepted exception"),
                ));
            }
            st.contest_rounds = st.contest_rounds.saturating_add(1);
        }
        let dec_id = (self.rt.next_decision_id)();
        let (
            bound_plan_digest,
            bound_plan_origin,
            bound_plan_session,
            bound_spec_digest,
            bound_spec_origin,
            bound_spec_session,
        ) = self
            .rt
            .state
            .lock()
            .ok()
            .map(|st| {
                let (pd, po, ps) = if let Some(d) = st.accepted_tasks_digest.clone() {
                    (
                        Some(d),
                        st.accepted_tasks_origin,
                        Some(self.rt.session_id.clone()),
                    )
                } else {
                    (
                        self.rt.accepted_plan_digest.clone(),
                        self.rt.accepted_plan_origin,
                        self.rt.accepted_plan_session.clone(),
                    )
                };
                let (sd, so, ss) = if let Some(d) = st.accepted_spec_digest.clone() {
                    (
                        Some(d),
                        st.accepted_spec_origin,
                        Some(self.rt.session_id.clone()),
                    )
                } else {
                    (
                        self.rt.accepted_spec_digest.clone(),
                        self.rt.accepted_spec_origin,
                        self.rt.accepted_spec_session.clone(),
                    )
                };
                (pd, po, ps, sd, so, ss)
            })
            .unwrap_or_else(|| {
                (
                    self.rt.accepted_plan_digest.clone(),
                    self.rt.accepted_plan_origin,
                    self.rt.accepted_plan_session.clone(),
                    self.rt.accepted_spec_digest.clone(),
                    self.rt.accepted_spec_origin,
                    self.rt.accepted_spec_session.clone(),
                )
            });
        self.emit(EventBody::CriterionContested {
            decision: Some(dec_id.clone()),
            node: self.rt.node.clone(),
            task: self.rt.current_task.as_ref().map(|t| t.id.clone()),
            criterion,
            reason,
            plan_digest: bound_plan_digest,
            plan_origin: bound_plan_origin,
            plan_session: bound_plan_session,
            spec_digest: bound_spec_digest,
            spec_origin: bound_spec_origin,
            spec_session: bound_spec_session,
        })?;
        self.emit(EventBody::DecisionOpened {
            decision: dec_id.clone(),
            decision_kind: DecisionKind::Contest,
            node: self.rt.node.clone(),
            menu: vec![
                DecisionOption {
                    id: OptionId::parse("approve_base").unwrap_or_else(|_| OptionId::example()),
                    label: "Waive the base proof only".into(),
                    offered: has_proof,
                    withheld_reason: (!has_proof)
                        .then(|| "no proof is due on the base commit".to_string()),
                    to: None,
                },
                DecisionOption {
                    id: OptionId::parse("approve").unwrap_or_else(|_| OptionId::example()),
                    label: "Waive this criterion at all stages".into(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
                DecisionOption {
                    id: OptionId::parse("deny").unwrap_or_else(|_| OptionId::example()),
                    label: "Keep all checks".into(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
            ],
            commit: None,
            expires_at: None,
            parked_session: Some(self.rt.session_id.clone()),
            discarded_auto: None,
            allowed_approvers: None,
        })?;
        if let Ok(mut st) = self.rt.state.lock() {
            st.parked_decision = Some(dec_id.clone());
        }
        Ok(json!({
            "waiting": dec_id.as_str(),
            "instruction": "End your turn now; the person's decision on the contested criterion will arrive on your next turn."
        }))
    }

    fn handle_request_reopen(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let gate = args
            .get("gate")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let to = args
            .get("to")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if gate.is_empty() || to.is_empty() || reason.is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some("`request_reopen` requires non-empty `gate`, `to`, and `reason`"),
            ));
        }
        let target_opt = OptionId::parse(&to)
            .map_err(|e| refusal(RuleId::Shape, Some(&format!("invalid `to` option id: {e}"))))?;
        let dec_id = (self.rt.next_decision_id)();
        let gid = yunta_domain::id::NodeId::parse(&gate).map_err(|e| {
            refusal(
                RuleId::Shape,
                Some(&format!(
                    "`request_reopen` requires a local gate node id in the current workflow: {e}"
                )),
            )
        })?;
        let gate_node = match self.rt.node.parent() {
            Some(call_path) => call_path.join(&gid),
            None => NodePath::from_node(&gid),
        };
        let allowed_approvers = self.rt.gate_approvers.get(gid.as_str()).cloned();
        self.emit(EventBody::DecisionOpened {
            decision: dec_id.clone(),
            decision_kind: DecisionKind::Reopen,
            node: gate_node,
            menu: vec![
                DecisionOption {
                    id: target_opt,
                    label: format!("{REOPEN_PREFIX}{to}`: {reason}"),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
                DecisionOption {
                    id: OptionId::parse("keep").unwrap_or_else(|_| OptionId::example()),
                    label: "Keep current option".to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                },
            ],
            commit: None,
            expires_at: None,
            parked_session: Some(self.rt.session_id.clone()),
            discarded_auto: None,
            allowed_approvers,
        })?;
        if let Ok(mut st) = self.rt.state.lock() {
            st.parked_decision = Some(dec_id.clone());
        }
        Ok(json!({
            "waiting": dec_id.as_str(),
            "instruction": "End your turn now; wait for the person's reopen decision."
        }))
    }

    // Independent roles only own identities minted in their sessions.
    // Both document submission and individual posts follow this rule.
    fn independent_review(&self) -> bool {
        self.rt
            .state
            .lock()
            .map_or(true, |st| st.independent_review)
    }

    fn handle_post_finding(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let mut obj = args.clone();
        if self.independent_review() || obj.get("id").is_none() {
            let fid = (self.rt.next_finding_id)();
            if let Some(m) = obj.as_object_mut() {
                m.insert("id".to_string(), json!(fid.as_str()));
            }
        }
        let item: FindingItem = serde_json::from_value(obj).map_err(|e| {
            refusal(
                RuleId::Shape,
                Some(&format!("invalid `post_finding` payload: {e}")),
            )
        })?;
        if let FindingLocation::Document { part, passage, .. } = &item.location {
            let mut proof_files = BTreeMap::new();
            let mut task_proof_files: BTreeMap<(yunta_domain::id::TaskId, String), String> =
                BTreeMap::new();
            let mut task_proof_paths: BTreeSet<(String, String)> = BTreeSet::new();
            if let Some(spec) = &self.rt.accepted_spec {
                for (tid, ts) in &spec.tasks {
                    for f in &ts.files {
                        proof_files.insert(f.path.clone(), f.content.clone());
                        task_proof_files.insert((tid.clone(), f.path.clone()), f.content.clone());
                        task_proof_paths.insert((tid.as_str().to_string(), f.path.clone()));
                    }
                }
            }
            let diff_files = BTreeMap::new();
            if passage.is_some() {
                crate::notes::extract_passage_with_task_proofs(
                    part,
                    *passage,
                    self.rt.accepted_plan.as_ref(),
                    &proof_files,
                    Some(&task_proof_files),
                    &diff_files,
                )
                .map_err(|e| refusal(RuleId::Shape, Some(&e.fix)))?;
            } else if let Some(plan) = self.rt.accepted_plan.as_ref() {
                // Validate that named document parts exist in the accepted plan/spec.
                let exists = match part {
                    yunta_domain::document::Part::Step { step: task } => {
                        plan.steps.iter().any(|t| &t.id == task)
                    }
                    yunta_domain::document::Part::Change { step: task, path } => plan
                        .steps
                        .iter()
                        .find(|t| &t.id == task)
                        .is_some_and(|t| t.changes.iter().any(|c| &c.at == path)),
                    yunta_domain::document::Part::Shape { name } => {
                        plan.shapes.iter().any(|s| &s.name == name)
                    }
                    yunta_domain::document::Part::Choice { id } => {
                        plan.choices.iter().any(|c| &c.id == id)
                    }
                    yunta_domain::document::Part::Proof { step: task } => {
                        plan.steps.iter().any(|t| &t.id == task)
                    }
                    yunta_domain::document::Part::ProofFile { step: task, path } => {
                        task_proof_paths.contains(&(task.as_str().to_string(), path.clone()))
                    }
                    _ => crate::notes::has_section(plan, part).unwrap_or(true),
                };
                if !exists {
                    return Err(refusal(
                        RuleId::Shape,
                        Some(&format!(
                            "document part `{part}` does not exist in the accepted document"
                        )),
                    ));
                }
            }
        }
        if let Some(crit) = &item.proposed_criterion {
            self.validate_finding_criterion_fails_now(crit)?;
        }
        let raw = serde_json::to_vec(&item).unwrap_or_default();
        self.put_blob(&raw)?;
        self.emit(EventBody::FindingPosted {
            id: item.id.clone(),
            node: self.rt.node.clone(),
            severity: item.severity,
            title: item.title.clone(),
            location: item.location.clone(),
        })?;
        if !item.detail.trim().is_empty() {
            self.emit(EventBody::FindingUpdated {
                id: item.id.clone(),
                detail: item.detail.clone(),
            })?;
        }
        if let Ok(mut st) = self.rt.state.lock() {
            st.posted_findings.insert(item.id.clone());
        }
        Ok(json!({
            "id": item.id.as_str(),
            "severity": item.severity,
            "posted": true,
        }))
    }

    fn is_finding_owned_by_node(&self, fid: &FindingId) -> bool {
        {
            let Ok(state) = self.rt.state.lock() else {
                return false;
            };
            if state.posted_findings.contains(fid) {
                return true;
            }
            if state.independent_review {
                return false;
            }
        }
        (self.rt.list_findings)(true).iter().any(|f| {
            f.get("id").and_then(Value::as_str) == Some(fid.as_str())
                && f.get("node").and_then(Value::as_str) == Some(self.rt.node.as_str())
        })
    }

    fn handle_update_finding(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let id_str = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| refusal(RuleId::Shape, Some("`update_finding` requires `id`")))?;
        let detail = args
            .get("detail")
            .and_then(Value::as_str)
            .ok_or_else(|| refusal(RuleId::Shape, Some("`update_finding` requires `detail`")))?;
        let fid =
            FindingId::parse(id_str).map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
        if !self.is_finding_owned_by_node(&fid) {
            return Err(refusal(
                RuleId::ToolNotOffered,
                Some(&format!(
                    "finding `{}` may only be updated by the posting session or another visit of its posting node",
                    fid.as_str()
                )),
            ));
        }
        self.emit(EventBody::FindingUpdated {
            id: fid.clone(),
            detail: detail.to_string(),
        })?;
        Ok(json!({ "id": fid.as_str(), "updated": true }))
    }

    fn handle_withdraw_finding(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let id_str = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| refusal(RuleId::Shape, Some("`withdraw_finding` requires `id`")))?;
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if reason.is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some("`withdraw_finding` requires non-empty `reason`"),
            ));
        }
        let fid =
            FindingId::parse(id_str).map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
        if !self.is_finding_owned_by_node(&fid) {
            return Err(refusal(
                RuleId::ToolNotOffered,
                Some(&format!(
                    "finding `{}` may only be withdrawn by the posting session or another visit of its posting node",
                    fid.as_str()
                )),
            ));
        }
        self.emit(EventBody::FindingWithdrawn {
            id: fid.clone(),
            reason,
        })?;
        Ok(json!({ "id": fid.as_str(), "withdrawn": true }))
    }

    fn handle_findings(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let include_closed = args
            .get("include_closed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let items = (self.rt.list_findings)(include_closed);
        Ok(json!({ "findings": items }))
    }

    fn handle_answer_finding(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let id_str = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| refusal(RuleId::Shape, Some("`answer_finding` requires `id`")))?;
        let answer = args
            .get("answer")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if answer.is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some("`answer_finding` requires non-empty `answer`"),
            ));
        }
        let fid =
            FindingId::parse(id_str).map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
        let digest = self.put_blob(answer.as_bytes())?;
        self.emit(EventBody::FindingAnswered {
            id: fid.clone(),
            session: self.rt.session_id.clone(),
            answer: digest,
        })?;
        Ok(json!({
            "id": fid.as_str(),
            "answered": true,
        }))
    }

    fn handle_answer_note(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let answer = args
            .get("answer")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if answer.is_empty() {
            return Err(refusal(
                RuleId::Shape,
                Some("`answer_note` requires non-empty `answer`"),
            ));
        }
        let followed = args
            .get("followed")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let note_ref = args
            .get("note")
            .ok_or_else(|| refusal(RuleId::Shape, Some("`answer_note` requires `note` index")))?;
        let matched = if let Some(idx) = note_ref.as_u64() {
            self.rt
                .carried_notes
                .iter()
                .find(|n| u64::try_from(n.index).ok() == Some(idx))
        } else if let Some(s) = note_ref.as_str() {
            if let Ok(idx) = s.trim().parse::<usize>() {
                self.rt.carried_notes.iter().find(|n| n.index == idx)
            } else {
                self.rt.carried_notes.iter().find(|n| n.part == s)
            }
        } else {
            None
        };
        let Some(note) = matched else {
            return Err(refusal(
                RuleId::NotesOwed,
                Some("note index does not match any note carried by this session"),
            ));
        };
        let digest = self.put_blob(answer.as_bytes())?;
        self.emit(EventBody::NoteAnswered {
            note: note.key.clone(),
            session: self.rt.session_id.clone(),
            task: self.rt.current_task.as_ref().map(|t| t.id.clone()),
            followed,
            text: digest,
        })?;
        if let Ok(mut st) = self.rt.state.lock() {
            st.answered_notes.insert(note.key.clone());
        }
        Ok(json!({
            "note": note.index,
            "part": note.part,
            "followed": followed,
            "answered": true,
        }))
    }
}

impl<B: BlobStore + Send + Sync + 'static> RunToolHandler for SessionRunToolHandler<B> {
    fn handle(&self, tool: RunTool, arguments: Value) -> Result<Value, ToolRefusal> {
        match tool {
            RunTool::Task => self.handle_task(&arguments),
            RunTool::Check => self.handle_check(&arguments),
            RunTool::Submit => self.handle_submit(&arguments),
            RunTool::PatchSubmission => self.handle_patch_submission(&arguments),
            RunTool::Ask => self.handle_ask(&arguments),
            RunTool::RequestScope => self.handle_request_scope(&arguments),
            RunTool::Contest => self.handle_contest(&arguments),
            RunTool::RequestReopen => self.handle_request_reopen(&arguments),
            RunTool::PostFinding => self.handle_post_finding(&arguments),
            RunTool::UpdateFinding => self.handle_update_finding(&arguments),
            RunTool::WithdrawFinding => self.handle_withdraw_finding(&arguments),
            RunTool::Findings => self.handle_findings(&arguments),
            RunTool::AnswerFinding => self.handle_answer_finding(&arguments),
            RunTool::AnswerNote => self.handle_answer_note(&arguments),
            RunTool::SearchKnowledge | RunTool::ReadKnowledge => {
                let limit = self.rt.config.run.limits.knowledge_calls_per_session;
                {
                    let mut st = self.rt.state.lock().map_err(|_| {
                        refusal(RuleId::Shape, Some("session tool state lock poisoned"))
                    })?;
                    if st.knowledge_calls >= limit {
                        return Err(ToolRefusal {
                            rule: RuleId::ToolNotOffered,
                            why: format!(
                                "session reached `limits.knowledge_calls_per_session` ({limit})"
                            ),
                            remedy: "proceed using the knowledge already retrieved in this session"
                                .to_string(),
                        });
                    }
                    st.knowledge_calls = st.knowledge_calls.saturating_add(1);
                }
                if tool == RunTool::SearchKnowledge {
                    if let (Some(rag_fn), Some(sid)) = (
                        self.rt.rag_search.as_ref(),
                        arguments.get("source_id").and_then(Value::as_str),
                    ) {
                        let query = arguments.get("query").and_then(Value::as_str).unwrap_or("");
                        if let Some(rag_val) = rag_fn(sid, query)? {
                            return Ok(rag_val);
                        }
                    }
                }
                if let Some(kh) = &self.rt.knowledge {
                    kh.handle(tool, arguments)
                } else {
                    Err(refusal(
                        RuleId::ToolNotOffered,
                        Some("no on-demand knowledge sources are enabled for this session"),
                    ))
                }
            }
            RunTool::Read => Err(refusal(
                RuleId::Shape,
                Some("`read` is handled directly by RunToolServer"),
            )),
        }
    }
}

fn approve_deny_menu() -> Vec<DecisionOption> {
    vec![
        DecisionOption {
            id: OptionId::parse("approve").unwrap_or_else(|_| OptionId::example()),
            label: "Approve".to_string(),
            offered: true,
            withheld_reason: None,
            to: None,
        },
        DecisionOption {
            id: OptionId::parse("deny").unwrap_or_else(|_| OptionId::example()),
            label: "Deny".to_string(),
            offered: true,
            withheld_reason: None,
            to: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use yunta_domain::config::Config;
    use yunta_store::blobs::LocalBlobStore;
    use yunta_testkit::plans;

    /// What a session that writes a plan has, in a run where every command fails.
    fn planner(tree: &Path) -> SessionToolRuntime<LocalBlobStore> {
        SessionToolRuntime {
            session_id: SessionId::example(),
            node: NodePath::parse("plan").unwrap(),
            visit: 1,
            tree: tree.to_path_buf(),
            config: Config::default(),
            max_object_bytes: 1024 * 1024,
            declared_outputs: BTreeMap::from([(
                OutputName::parse("tasks").unwrap(),
                OutputType::Document(DocumentKind::Tasks),
            )]),
            plan_self: false,
            current_task: None,
            accepted_plan: None,
            accepted_plan_digest: None,
            accepted_plan_origin: None,
            accepted_plan_session: None,
            accepted_spec: None,
            accepted_spec_digest: None,
            accepted_spec_origin: None,
            accepted_spec_session: None,
            recommended_gate_menus: BTreeMap::new(),
            carried_notes: Vec::new(),
            spec_protected_files: Vec::new(),
            approved_judge_paths: BTreeSet::new(),
            effective_level: None,
            has_tasks_exec_node: false,
            builds_a_plan: false,
            is_merge_repair: false,
            gate_approvers: BTreeMap::new(),
            node_ask: None,
            allows_protected_proposal: Vec::new(),
            contest_rounds_used: 0,
            blobs: Arc::new(LocalBlobStore::open(tree.join("blobs")).unwrap()),
            knowledge: None,
            rag_search: None,
            append_event: Arc::new(|_| Ok(1)),
            next_decision_id: Arc::new(DecisionId::example),
            next_finding_id: Arc::new(FindingId::example),
            eval_command: Arc::new(|cmd, _, _| {
                let passed = cmd == "true";
                Ok(CommandEvalOutcome {
                    passed,
                    exit_code: Some(if passed { 0 } else { 1 }),
                    distilled: if passed { "ok" } else { "red on base" }.to_string(),
                    output_digest: None,
                })
            }),
            live_check: Arc::new(|_| Ok(json!({ "passed": true }))),
            list_findings: Arc::new(|_| Vec::new()),
            expand_scope: Arc::new(|_| Ok(())),
            state: Arc::new(Mutex::new(SessionToolState::default())),
        }
    }

    /// The rule and the lines that send `plan` back to its author, in a run whose agents build it
    /// or in one where nobody does. `None` when it is accepted.
    fn sent_back(
        tree: &Path,
        builds_a_plan: bool,
        plan: &PlanDocument,
    ) -> Option<(RuleId, Vec<String>)> {
        let handler = SessionRunToolHandler::new(SessionToolRuntime {
            builds_a_plan,
            ..planner(tree)
        });
        let refusal = handler
            .handle(RunTool::Submit, json!({ "output": "tasks", "value": plan }))
            .err()?;
        Some((
            refusal.rule,
            refusal.why.lines().map(str::to_owned).collect(),
        ))
    }

    /// A step an agent can build: one file, and a criterion that fails today.
    fn buildable(id: &str) -> PlanStep {
        PlanStep {
            scope: vec!["src/retry.rs".to_owned()],
            criteria: vec![TaskCriterion::Cmd {
                cmd: "false".to_owned(),
                proves: "The delay has a limit".to_owned(),
                proof: Vec::new(),
                guard: false,
                environment: None,
            }],
            ..plans::step(id, "Limit the delay")
        }
    }

    /// Three turns to learn three mistakes is what this rejects: each line names its place, and
    /// the refusal carries the rule of the first.
    #[test]
    fn a_plan_with_three_faults_comes_back_once_with_the_three() {
        let tmp = tempfile::TempDir::new().unwrap();
        let plan = plans::plan(
            "No delay passes one minute\nand the log says so",
            vec![PlanStep {
                depends_on: vec![yunta_domain::id::TaskId::parse("later").unwrap()],
                undo: yunta_domain::plan::Undo::Never("The old delays are gone".to_owned()),
                ..buildable("cap")
            }],
        );

        let (rule, lines) = sent_back(tmp.path(), true, &plan).expect("the plan comes back");

        assert_eq!(rule, RuleId::PlanSays);
        assert_eq!(
            lines,
            [
                "/claim: it is one sentence, on one line",
                "/steps/0/depends_on/0: the plan has no step `later`",
                "/steps/0/ask_first: nothing takes step `cap` back, so a person decides right before it: add `ask_first`",
            ]
        );
    }

    #[test]
    fn a_plan_nobody_builds_here_passes_without_criteria() {
        let tmp = tempfile::TempDir::new().unwrap();
        for name in ["study", "trip"] {
            let plan = plans::named(name);
            assert!(
                plan.steps.iter().all(|step| step.criteria.is_empty()),
                "`{name}` says what each step leaves, not a criterion"
            );
            assert_eq!(sent_back(tmp.path(), false, &plan), None, "{name}");
            let (rule, _) = sent_back(tmp.path(), true, &plan).expect("agents cannot build it");
            assert_eq!(rule, RuleId::CriteriaPresent, "{name}");
        }
    }

    /// A reason is worth what the person finds where it says it comes from.
    #[test]
    fn a_reason_from_a_line_that_does_not_exist_comes_back() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/retry.rs"), "one\ntwo\nthree\n").unwrap();
        let because = |from: &[&str]| {
            let mut plan = plans::plan("No delay passes one minute", vec![buildable("cap")]);
            plan.why.from = from.iter().map(|&from| from.to_owned()).collect();
            sent_back(tmp.path(), true, &plan)
        };

        assert_eq!(
            because(&["src/retry.rs:3", "Ticket 812", "Log of 21 December, 14:30"]),
            None
        );
        assert_eq!(
            because(&["src/retry.rs:1-3", "src/retry.rs:4", "src/wait.rs:1"]),
            Some((
                RuleId::PlanNames,
                vec![
                    "/why/from/1: `src/retry.rs` has 3 lines and no line 4".to_owned(),
                    "/why/from/2: the repository has no file `src/wait.rs` to read".to_owned(),
                ]
            ))
        );
    }

    #[test]
    fn a_plan_with_a_step_of_a_person_comes_back_only_where_agents_build_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let asked = PlanStep {
            who: Some("Ana".to_owned()),
            leaves: Some("The new key, in the vault".to_owned()),
            ..plans::step("key", "Ask for the new key")
        };
        let plan = plans::plan(
            "The service uses the new key",
            vec![buildable("use"), asked],
        );

        assert_eq!(sent_back(tmp.path(), false, &plan), None);
        assert_eq!(
            sent_back(tmp.path(), true, &plan),
            Some((
                RuleId::CriteriaPresent,
                vec!["/steps/1/who: agents of this run build every step of this plan, and Ana does step `key`: leave the step out and name it in `limits.left_out`, or leave `who` out and say how an agent proves it".to_owned()]
            ))
        );
    }

    #[test]
    fn knowledge_calls_per_session_zero_refuses_search_and_read_knowledge() {
        let tmp = tempfile::TempDir::new().unwrap();
        let blobs = Arc::new(LocalBlobStore::open(tmp.path().join("blobs")).unwrap());
        let mut cfg = Config::default();
        cfg.run.limits.knowledge_calls_per_session = 0;

        let rt = SessionToolRuntime {
            session_id: SessionId::example(),
            node: NodePath::parse("work").unwrap(),
            visit: 1,
            tree: tmp.path().to_path_buf(),
            config: cfg,
            max_object_bytes: 1024 * 1024,
            declared_outputs: BTreeMap::new(),
            plan_self: false,
            current_task: None,
            accepted_plan: None,
            accepted_plan_digest: None,
            accepted_plan_origin: None,
            accepted_plan_session: None,
            accepted_spec: None,
            accepted_spec_digest: None,
            accepted_spec_origin: None,
            accepted_spec_session: None,
            recommended_gate_menus: BTreeMap::new(),
            carried_notes: Vec::new(),
            spec_protected_files: Vec::new(),
            approved_judge_paths: BTreeSet::new(),
            effective_level: None,
            has_tasks_exec_node: false,
            builds_a_plan: false,
            is_merge_repair: false,
            gate_approvers: BTreeMap::new(),
            node_ask: None,
            allows_protected_proposal: Vec::new(),
            contest_rounds_used: 0,
            blobs,
            knowledge: None,
            rag_search: None,
            append_event: Arc::new(|_| Ok(1)),
            next_decision_id: Arc::new(DecisionId::example),
            next_finding_id: Arc::new(FindingId::example),
            eval_command: Arc::new(|_, _, _| {
                Ok(CommandEvalOutcome {
                    passed: true,
                    exit_code: Some(0),
                    distilled: String::new(),
                    output_digest: None,
                })
            }),
            live_check: Arc::new(|_| Ok(json!({ "passed": true }))),
            list_findings: Arc::new(|_| Vec::new()),
            expand_scope: Arc::new(|_| Ok(())),
            state: Arc::new(Mutex::new(SessionToolState::default())),
        };
        let handler = SessionRunToolHandler::new(rt);
        for tool in [RunTool::SearchKnowledge, RunTool::ReadKnowledge] {
            let err = handler
                .handle(tool, json!({ "query": "architecture" }))
                .expect_err("knowledge_calls_per_session: 0 must refuse knowledge calls");
            assert_eq!(err.rule, RuleId::ToolNotOffered);
            assert!(err.why.contains("knowledge_calls_per_session"));
        }

        // Also verify `handle_ask` rejects duplicate IDs, empty Choice values, and bad `assumes`.
        let dup_err = handler
            .handle(
                RunTool::Ask,
                json!({
                    "questions": [
                        { "id": "q1", "text": "First?", "type": "bool" },
                        { "id": "q1", "text": "Second?", "type": "bool" }
                    ]
                }),
            )
            .expect_err("duplicate question id must fail");
        assert_eq!(dup_err.rule, RuleId::Shape);

        let empty_choice_err = handler
            .handle(
                RunTool::Ask,
                json!({
                    "questions": [
                        { "id": "q2", "text": "Pick one", "type": "choice", "values": [] }
                    ]
                }),
            )
            .expect_err("choice question with empty values must fail");
        assert_eq!(empty_choice_err.rule, RuleId::Shape);

        let bad_assumes_err = handler
            .handle(
                RunTool::Ask,
                json!({
                    "questions": [
                        { "id": "q3", "text": "Pick one", "type": "choice", "values": ["a", "b"], "assumes": "z" }
                    ]
                }),
            )
            .expect_err("invalid choice assumes must fail");
        assert_eq!(bad_assumes_err.rule, RuleId::Shape);
    }

    /// What `request_scope` answers for `path` where a rule grants requests: whether it waits for a
    /// person, and whether the rule granted it.
    fn asked_for_scope(ask: AskPolicy, allow: &[&str], path: &str) -> (bool, bool) {
        let tmp = tempfile::TempDir::new().unwrap();
        let blobs = Arc::new(LocalBlobStore::open(tmp.path().join("blobs")).unwrap());
        let mut cfg = Config::default();
        cfg.run.default_ask = ask;
        cfg.run.permissions.scope_requests_mode = ScopeRequestMode::Rules;
        cfg.run.permissions.scope_requests_allow = allow.iter().map(ToString::to_string).collect();
        cfg.run.permissions.scope_requests_max_files = 5;

        let emitted = Arc::new(Mutex::new(Vec::<EventBody>::new()));
        let emitted_cb = Arc::clone(&emitted);
        let rt = SessionToolRuntime {
            session_id: SessionId::example(),
            node: NodePath::parse("work").unwrap(),
            visit: 1,
            tree: tmp.path().to_path_buf(),
            config: cfg,
            max_object_bytes: 1024 * 1024,
            declared_outputs: BTreeMap::new(),
            plan_self: false,
            current_task: None,
            accepted_plan: None,
            accepted_plan_digest: None,
            accepted_plan_origin: None,
            accepted_plan_session: None,
            accepted_spec: None,
            accepted_spec_digest: None,
            accepted_spec_origin: None,
            accepted_spec_session: None,
            recommended_gate_menus: BTreeMap::new(),
            carried_notes: Vec::new(),
            spec_protected_files: Vec::new(),
            approved_judge_paths: BTreeSet::new(),
            effective_level: None,
            has_tasks_exec_node: false,
            builds_a_plan: false,
            is_merge_repair: false,
            gate_approvers: BTreeMap::new(),
            node_ask: None,
            allows_protected_proposal: Vec::new(),
            contest_rounds_used: 0,
            blobs,
            knowledge: None,
            rag_search: None,
            append_event: Arc::new(move |body| {
                emitted_cb.lock().unwrap().push(body);
                Ok(1)
            }),
            next_decision_id: Arc::new(DecisionId::example),
            next_finding_id: Arc::new(FindingId::example),
            eval_command: Arc::new(|_, _, _| {
                Ok(CommandEvalOutcome {
                    passed: true,
                    exit_code: Some(0),
                    distilled: String::new(),
                    output_digest: None,
                })
            }),
            live_check: Arc::new(|_| Ok(json!({ "passed": true }))),
            list_findings: Arc::new(|_| Vec::new()),
            expand_scope: Arc::new(|_| Ok(())),
            state: Arc::new(Mutex::new(SessionToolState::default())),
        };
        let answer = SessionRunToolHandler::new(rt)
            .handle(
                RunTool::RequestScope,
                json!({ "paths": [path], "reason": "need extra file" }),
            )
            .expect("a request is granted or waits");
        let events = emitted.lock().unwrap();
        let opened = events.iter().any(|event| {
            let EventBody::DecisionOpened { decision_kind, .. } = event else {
                return false;
            };
            *decision_kind == DecisionKind::Scope
        });
        let granted = events
            .iter()
            .any(|event| matches!(event, EventBody::ScopeDecided { granted: true, .. }));
        assert_eq!(answer.get("waiting").is_some(), opened, "{answer:?}");
        (opened, granted)
    }

    /// A rule grants what it covers, and two things still wait for a person: every request where
    /// the configuration asks always, and one that opens the settings of a tool that the rule does
    /// not name, which no wide pattern does.
    /// Reached by: `crates/domain/src/protected.rs`
    #[test]
    fn a_rule_grants_a_request_for_scope_that_nothing_else_keeps_for_a_person() {
        let (waits, granted) = ((true, false), (false, true));
        for (ask, allow, path, answer) in [
            (AskPolicy::WhenNeeded, "src/**", "src/main.rs", granted),
            (AskPolicy::Always, "src/**", "src/main.rs", waits),
            (AskPolicy::WhenNeeded, "**", ".vscode/launch.json", waits),
            (
                AskPolicy::WhenNeeded,
                "web/**",
                "web/.Claude/settings.json",
                waits,
            ),
            (
                AskPolicy::WhenNeeded,
                ".vscode/**",
                ".vscode/launch.json",
                granted,
            ),
        ] {
            assert_eq!(
                asked_for_scope(ask, &[allow], path),
                answer,
                "{allow}: {path}"
            );
        }
    }

    #[test]
    fn level0_request_scope_and_effective_scope_clamp_to_test_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let blobs = Arc::new(LocalBlobStore::open(tmp.path()).unwrap());
        let mut cfg = Config::default();
        cfg.run.permissions.scope_requests_mode = ScopeRequestMode::Rules;
        cfg.run.workspace.test_paths = vec!["tests/**".to_string()];
        let rt = SessionToolRuntime {
            session_id: SessionId::example(),
            node: NodePath::parse("worker").unwrap(),
            visit: 1,
            tree: tmp.path().to_path_buf(),
            config: cfg,
            max_object_bytes: 1024 * 1024,
            declared_outputs: BTreeMap::new(),
            plan_self: false,
            current_task: None,
            accepted_plan: None,
            accepted_plan_digest: None,
            accepted_plan_origin: None,
            accepted_plan_session: None,
            accepted_spec: None,
            accepted_spec_digest: None,
            accepted_spec_origin: None,
            accepted_spec_session: None,
            recommended_gate_menus: BTreeMap::new(),
            carried_notes: Vec::new(),
            spec_protected_files: Vec::new(),
            approved_judge_paths: BTreeSet::new(),
            effective_level: Some(yunta_domain::ingestion::AdoptionLevel::ReproOnly),
            has_tasks_exec_node: true,
            builds_a_plan: true,
            is_merge_repair: false,
            gate_approvers: BTreeMap::new(),
            node_ask: None,
            allows_protected_proposal: Vec::new(),
            contest_rounds_used: 0,
            blobs,
            knowledge: None,
            rag_search: None,
            append_event: Arc::new(|_| Ok(1)),
            next_decision_id: Arc::new(DecisionId::example),
            next_finding_id: Arc::new(FindingId::example),
            eval_command: Arc::new(|_, _, _| {
                Ok(CommandEvalOutcome {
                    passed: true,
                    exit_code: Some(0),
                    distilled: String::new(),
                    output_digest: None,
                })
            }),
            live_check: Arc::new(|_| Ok(json!({ "passed": true }))),
            list_findings: Arc::new(|_| Vec::new()),
            expand_scope: Arc::new(|_| Ok(())),
            state: Arc::new(Mutex::new(SessionToolState::default())),
        };
        let handler = SessionRunToolHandler::new(rt);
        let err = handler
            .handle(
                RunTool::RequestScope,
                json!({ "paths": ["src/main.rs"], "reason": "touch prod file" }),
            )
            .expect_err("Level 0 must refuse request_scope outside workspace.test_paths");
        assert_eq!(err.rule, RuleId::ScopeAllowed);

        let ok = handler
            .handle(
                RunTool::RequestScope,
                json!({ "paths": ["tests/repro.rs"], "reason": "add repro test" }),
            )
            .expect("Level 0 must allow request_scope contained in workspace.test_paths");
        assert!(ok.get("granted").is_some() || ok.get("waiting").is_some());

        let clamped = crate::exec_loop::closing::effective_session_scope(
            false,
            &["tests/a.rs".to_string(), "src/lib.rs".to_string()],
            &["src/main.rs".to_string(), "tests/extra.rs".to_string()],
            None,
            &["src/other.rs".to_string(), "tests/more.rs".to_string()],
            Some(&["tests/**".to_string()]),
        );
        assert_eq!(
            clamped,
            vec![
                "tests/a.rs".to_string(),
                "tests/extra.rs".to_string(),
                "tests/more.rs".to_string(),
            ]
        );
    }

    #[test]
    fn submit_tasks_and_spec_capture_assigned_origin_seq_for_contest_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "pub fn f() {}\n").unwrap();
        let emitted: Arc<Mutex<Vec<EventBody>>> = Arc::new(Mutex::new(Vec::new()));
        let seq_counter = Arc::new(std::sync::atomic::AtomicU64::new(40));

        let mut declared_outputs = BTreeMap::new();
        declared_outputs.insert(
            OutputName::parse("tasks").unwrap(),
            yunta_domain::workflow::OutputType::Document(DocumentKind::Tasks),
        );
        declared_outputs.insert(
            OutputName::parse("spec").unwrap(),
            yunta_domain::workflow::OutputType::Document(DocumentKind::Spec),
        );

        let state = Arc::new(Mutex::new(SessionToolState::default()));
        let emitted_c = Arc::clone(&emitted);
        let seq_c = Arc::clone(&seq_counter);
        let tasks_payload = plans::filled(json!({
            "claim": "Plan summary",
            "steps": [{
                "id": "edit",
                "title": "Edit lib",
                "scope": ["lib.rs", "tests/**"],
                "criteria": [{ "cmd": "false", "proves": "needs impl", "proof": [], "guard": false }],
                "changes": [{ "at": "lib.rs", "what": "update" }]
            }],
        }));
        let base_plan: PlanDocument = serde_json::from_value(tasks_payload.clone()).unwrap();
        let rt = SessionToolRuntime {
            declared_outputs,
            plan_self: true,
            accepted_plan: Some(base_plan),
            append_event: Arc::new(move |body| {
                let assigned = seq_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                emitted_c.lock().unwrap().push(body);
                Ok(assigned)
            }),
            state: Arc::clone(&state),
            ..planner(tmp.path())
        };
        let handler = SessionRunToolHandler::new(rt);

        handler
            .handle(
                RunTool::Submit,
                json!({
                    "output": "tasks",
                    "value": tasks_payload
                }),
            )
            .expect("submit tasks");

        handler
            .handle(
                RunTool::Submit,
                json!({
                    "output": "spec",
                    "value": {
                        "tasks": {
                            "edit": {
                                "files": [{ "path": "tests/t.rs", "content": "// test" }],
                                "tests": [{ "cmd": "false", "proves": "red on base" }]
                            }
                        }
                    }
                }),
            )
            .expect("submit spec");

        {
            let st = state.lock().unwrap();
            assert_eq!(
                st.accepted_tasks_origin,
                Some(41),
                "tasks submit must capture the exact assigned DocumentAccepted seq"
            );
            assert_eq!(
                st.accepted_spec_origin,
                Some(42),
                "spec submit must capture the exact assigned DocumentAccepted seq"
            );
        }

        handler
            .handle(
                RunTool::Contest,
                json!({
                    "criterion": "task:edit:c1",
                    "reason": "criterion needs waiver"
                }),
            )
            .expect("contest criterion");

        let events = emitted.lock().unwrap();
        let contested = events
            .iter()
            .find_map(|body| match body {
                EventBody::CriterionContested {
                    plan_origin,
                    spec_origin,
                    ..
                } => Some((*plan_origin, *spec_origin)),
                _ => None,
            })
            .expect("CriterionContested emitted");
        assert_eq!(
            contested,
            (Some(41), Some(42)),
            "in-session contest must carry exact submitted plan_origin and spec_origin"
        );
    }
}
