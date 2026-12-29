//! Stateful live-session [`RunToolHandler`] implementing every Yunta run tool.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
use yunta_contract::tools::RunTool;
use yunta_domain::config::Config;
use yunta_domain::document::{
    DocumentKind, FindingItem, FindingLocation, FindingsDocument, QuestionsDocument,
    RecommendationDocument, SpecDocument, TaskCriterion,
};
use yunta_domain::event::{DecisionKind, DecisionOption, Event, EventBody, NoteKey, TaskRef};
use yunta_domain::id::{
    CommandName, DecisionId, Digest, FindingId, GateId, NodePath, OptionId, OutputName, Seq,
    SessionId,
};
use yunta_domain::outside_plan::{
    AnsweredBy, AskedUnder, Asker, OutsideAnswer, OutsideFile, OutsideRecord, TestWords,
};
use yunta_domain::plan::difference::ChangedTest;
use yunta_domain::plan::{PlanDocument, PlanStep};
use yunta_domain::workflow::OutputType;
use yunta_store::traits::BlobStore;

use crate::knowledge::KnowledgeRegistry;
use crate::outside::{name_in, paths_of, Outside, Rest, Taken};
use crate::owed_tests::Reviewer;
use crate::tools::schemas::{
    AnswerTestToolParams, GoOutsidePlanToolParams, OutsideFileParam, TestFindingParam,
};
use crate::tools::validate::{
    self, apply_submission_patch, find_outside_the_tests, read_as, validate_recommendation,
    validate_spec_for_run, Mistakes, PlanAsked, PlanGoes,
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

/// Callback supplied by the engine to read the log of the run.
pub type ReadLogFn = Arc<dyn Fn() -> Result<Vec<Event>, String> + Send + Sync>;

/// Callback supplied by the engine to append `batch` whole right after the event `seen`, and with it
/// to let the session write `places`. `false`, with nothing written or let in, when the log moved.
pub type AppendTogetherFn =
    Arc<dyn Fn(u64, &[String], Vec<EventBody>) -> Result<bool, String> + Send + Sync>;

/// Callback supplied by the engine to list the files that changed in the tree of the session since
/// its visit began.
pub type ChangedFilesFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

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
    /// Decision id currently parking this session (`ask`, `go_outside_plan`, `contest`, `request_reopen`).
    pub parked_decision: Option<DecisionId>,
    /// Note keys already answered via `answer_note` during this visit.
    pub answered_notes: BTreeSet<NoteKey>,
    /// Finding ids posted during this session (eligible for `update_finding` / `withdraw_finding`).
    pub posted_findings: BTreeSet<FindingId>,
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

/// What one call to `go_outside_plan` puts in the log.
struct Asks<'a> {
    session: &'a SessionId,
    step: &'a Asker,
    plan: Option<Seq>,
    why: &'a str,
}

impl Asks<'_> {
    fn asked(
        &self,
        decision: Option<DecisionId>,
        files: Vec<OutsideFile>,
        for_a_setting: bool,
    ) -> EventBody {
        EventBody::OutsideAsked {
            decision,
            session: self.session.clone(),
            node: self.step.node.clone(),
            task: self.step.task.clone(),
            plan: self.plan,
            files,
            why: self.why.to_string(),
            for_a_setting,
        }
    }

    fn answered(&self, answer: OutsideAnswer, by: AnsweredBy) -> EventBody {
        EventBody::OutsideDecided {
            session: self.session.clone(),
            answer,
            by,
        }
    }
}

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
    /// The tests from before the run that this review answers for.
    pub owed_tests: Vec<ChangedTest>,
    pub spec_protected_files: Vec<String>,
    pub approved_judge_paths: BTreeSet<String>,
    pub effective_level: Option<yunta_domain::ingestion::AdoptionLevel>,
    /// Whether the workflow of this step has a step that builds a plan.
    pub has_tasks_exec_node: bool,
    /// Where the run takes a plan that this session hands in.
    pub plan_goes: PlanGoes,
    pub is_merge_repair: bool,
    pub gate_approvers: BTreeMap<String, Vec<String>>,
    /// What the step may do with the files its plan does not name.
    pub outside: Outside,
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
    pub read_log: ReadLogFn,
    pub append_together: AppendTogetherFn,
    pub changed_files: ChangedFilesFn,
    pub state: Arc<Mutex<SessionToolState>>,
}

/// The [`RunToolHandler`] wired into every real agent/tasks session.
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

    /// Every step of a plan that the run builds starts from a commit, so nothing may be half done
    /// when the agent that wrote it hands it in.
    fn refuse_work_before_the_plan(&self) -> Result<(), ToolRefusal> {
        let changed = (self.rt.changed_files)();
        if changed.is_empty() {
            return Ok(());
        }
        let files: Vec<String> = changed.iter().map(|file| format!("`{file}`")).collect();
        Err(refusal(
            RuleId::PlanBeforeWork,
            Some(&format!(
                "this plan stops in the middle, so the run builds each step of it on a commit of its own, and these files already changed: {}",
                files.join(", ")
            )),
        ))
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
        // One that only this patch keeps from being read would leave its author with no document to
        // patch.
        if let Err(refused) = self.has_its_shape(output, &patched) {
            if self.has_its_shape(output, &last_val).is_ok() {
                let why = format!("{}\nThe document stays as it was.", refused.why);
                return Err(ToolRefusal { why, ..refused });
            }
        }
        self.validate_and_accept_submission(output, patched)
    }

    /// Whether `value` reads as the document that `output` is.
    fn has_its_shape(&self, output: &str, value: &Value) -> Result<(), ToolRefusal> {
        let output = OutputName::parse(output).ok();
        match output.and_then(|output| self.output_type(&output)) {
            Some(OutputType::Document(kind)) => validate::has_the_shape_of(kind, value),
            _ => Ok(()),
        }
    }

    /// What this session declares that `output` is. A session that builds its own plan hands it in
    /// as `tasks`, which it does not declare.
    fn output_type(&self, output: &OutputName) -> Option<OutputType> {
        let its_own = self.rt.plan_self && output.as_str() == "tasks";
        let its_own = its_own.then_some(OutputType::Document(DocumentKind::Tasks));
        self.rt.declared_outputs.get(output).cloned().or(its_own)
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

        let expected_type = self.output_type(&out_name).ok_or_else(|| {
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
                let doc: PlanDocument = read_as(&value)?;
                let asked = PlanAsked {
                    tree: &self.rt.tree,
                    config: &self.rt.config.run,
                    goes: self.rt.plan_goes,
                    accepted_spec: self.rt.accepted_spec.as_ref(),
                    allows_protected_proposal: &self.rt.allows_protected_proposal,
                };
                let mut wrong = Mistakes::default();
                let judges = asked.find(&doc, &value, &mut wrong);
                if let Some(level) = self.rt.effective_level {
                    if self.rt.plan_self || self.rt.has_tasks_exec_node {
                        find_outside_the_tests(level, &doc, &self.rt.config.run, &mut wrong);
                    }
                    wrong.unproven_at(level, &doc, self.rt.is_merge_repair);
                }
                wrong.refuse()?;
                let goes_to_the_run = self.rt.plan_self && doc.has_a_stop();
                if goes_to_the_run {
                    self.refuse_work_before_the_plan()?;
                }
                self.validate_tasks_at_base(&doc)?;

                // If scope touches configured `judges` paths not yet approved by a person,
                // park on `DecisionKind::JudgeChange` BEFORE emitting `DocumentAccepted` so a denied
                // plan never enters the durable log and a revised plan touching a new judge path
                // opens a fresh approval decision.
                let unapproved_judges: Vec<String> = judges
                    .into_iter()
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
                        about: self.step(),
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
                let mut reply = json!({
                    "accepted": true,
                    "output": output_raw,
                    "digest": digest.as_str(),
                    "waiting": Value::Null,
                });
                if let Some(reply) = reply.as_object_mut().filter(|_| goes_to_the_run) {
                    let ends = "Something in the middle of this plan waits for a person or for a day, so the run builds it step by step from here. End your turn now and change no file.";
                    reply.insert("instruction".to_owned(), json!(ends));
                }
                Ok(reply)
            }
            OutputType::Document(DocumentKind::Spec) => {
                let doc: SpecDocument = read_as(&value)?;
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
                let doc: RecommendationDocument = read_as(&value)?;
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
                let mut doc: FindingsDocument = read_as(&value)?;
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
                let doc: QuestionsDocument = read_as(&value)?;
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
        let doc: QuestionsDocument = read_as(args)?;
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
            about: self.step(),
        })?;
        if let Ok(mut st) = self.rt.state.lock() {
            st.parked_decision = Some(dec_id.clone());
        }
        Ok(json!({
            "waiting": dec_id.as_str(),
            "instruction": "End your turn now; the person's answer will arrive on your next turn."
        }))
    }

    /// The step of a plan this session works on, which is all that what it asks holds.
    fn step(&self) -> Option<TaskRef> {
        Some(TaskRef {
            node: self.rt.node.clone(),
            task: self.rt.current_task.as_ref()?.id.clone(),
            plan: Seq::new(self.rt.accepted_plan_origin?).ok()?,
        })
    }

    /// The files of a call to `go_outside_plan`, and why the work needs them. `is_changed` says
    /// whether the session already changed one that is still there.
    fn asked_files(
        &self,
        args: &Value,
        is_changed: impl Fn(&str) -> bool + Copy,
    ) -> Result<(Vec<OutsideFile>, String), ToolRefusal> {
        let shape = |why: &str| refusal(RuleId::Shape, Some(why));
        let read: GoOutsidePlanToolParams = serde_json::from_value(args.clone()).map_err(|_| {
            shape(
                "`go_outside_plan` takes `why`, and `files`: each one a path, or for a test that \
                 was there before the run `{ path, expected, expects }`",
            )
        })?;
        let why = read.why.trim().to_string();
        if read.files.is_empty() || why.is_empty() {
            return Err(shape(
                "`go_outside_plan` needs at least one file, and the reason in `why`",
            ));
        }
        let said = |text: Option<String>| {
            let text = text.map(|text| text.trim().to_string());
            text.filter(|text| !text.is_empty())
        };
        let (mut files, mut name_none) = (Vec::new(), Vec::new());
        for file in read.files {
            let (wrote, test) = match file {
                OutsideFileParam::Path(path) => (path, None),
                OutsideFileParam::Test(test) => {
                    let expects = said(test.expects);
                    let words = |expected| TestWords { expected, expects };
                    (test.path, said(test.expected).map(words))
                }
            };
            match name_in(&self.rt.tree, &wrote, is_changed) {
                Some(path) => files.push(OutsideFile { path, test }),
                None => name_none.push(wrote),
            }
        }
        if !name_none.is_empty() {
            return Err(refusal(
                RuleId::ProtectedPaths,
                Some(&format!(
                    "name each file from the root of the repository, or a folder with `/` at its \
                     end. These name none: {}. Nothing was taken",
                    name_none.join(", ")
                )),
            ));
        }
        Ok((files, why))
    }

    fn handle_go_outside_plan(&self, args: &Value) -> Result<Value, ToolRefusal> {
        let changed = std::cell::OnceCell::new();
        let is_changed = |path: &str| {
            let changed = changed.get_or_init(|| (self.rt.changed_files)());
            changed.iter().any(|file| file == path) && self.rt.tree.join(path).exists()
        };
        let (files, why) = self.asked_files(args, is_changed)?;
        let (own, own_at) = {
            let state = self.rt.state.lock();
            let state =
                state.map_err(|_| refusal(RuleId::Shape, Some("session state lock poisoned")))?;
            (state.accepted_tasks.clone(), state.accepted_tasks_origin)
        };
        let outside = self.rt.outside.with_its_plan(own.as_ref());
        let asks = Asks {
            session: &self.rt.session_id,
            step: &outside.asker,
            plan: match &outside.asker.plan {
                AskedUnder::ItsOwn => own_at.and_then(|at| Seq::new(at).ok()),
                handed_in => handed_in.plan(),
            },
            why: &why,
        };
        let failed = |err: String| refusal(RuleId::ScopeAllowed, Some(&err));
        // Another call of this step can take what the choice leaves it meanwhile, so the answer is
        // of the log it is written on.
        loop {
            let log = (self.rt.read_log)().map_err(failed)?;
            let seen = log.last().map_or(0, |event| event.seq.get());
            let record = OutsideRecord::of(&log, &outside.asker);
            let outcome = outside.asks_for(&files, &record, is_changed)?;
            let opens: Vec<String> = outcome.taken.iter().flat_map(Taken::paths).collect();
            let mut batch = Vec::new();
            for taken in outcome.taken {
                batch.push(asks.asked(None, taken.files, false));
                batch.push(asks.answered(OutsideAnswer::Allow, taken.by));
            }
            let mut waits = outcome.waits;
            let mut refused = None;
            match outcome.rest {
                Rest::Nothing => {}
                Rest::DoWithout(files) => {
                    let without = paths_of(&files).join(", ");
                    let why = format!(
                        "this step stays inside its plan, and nobody is asked for: {without}"
                    );
                    refused = Some(ToolRefusal {
                        rule: RuleId::ScopeAllowed,
                        why: if opens.is_empty() {
                            why
                        } else {
                            format!("{why}. You may change: {}", opens.join(", "))
                        },
                        remedy: "do without it and say so in your summary".to_string(),
                    });
                    batch.push(asks.asked(None, files, false));
                    batch.push(asks.answered(OutsideAnswer::Without, AnsweredBy::Rule));
                }
                Rest::Ask {
                    files,
                    for_a_setting,
                } => {
                    let question = (self.rt.next_decision_id)();
                    batch.push(asks.asked(Some(question.clone()), files, for_a_setting));
                    batch.push(self.opens_the_question(question.clone()));
                    waits = Some(question);
                }
            }
            if !batch.is_empty()
                && !(self.rt.append_together)(seen, &opens, batch).map_err(failed)?
            {
                continue;
            }
            if let Some(refused) = refused {
                return Err(refused);
            }
            return Ok(match waits {
                Some(question) => {
                    if let Ok(mut state) = self.rt.state.lock() {
                        state.parked_decision = Some(question.clone());
                    }
                    json!({
                        "taken": opens,
                        "waiting": question.as_str(),
                        "instruction": "End your turn now. A person says whether you take these \
                                        files, and your next turn brings the answer."
                    })
                }
                None if opens.is_empty() => {
                    json!({ "instruction": "Your plan names these files. Go on." })
                }
                None => json!({ "taken": opens, "instruction": "Go on." }),
            });
        }
    }

    /// The question whether this step takes the files that the event before it asks for.
    fn opens_the_question(&self, decision: DecisionId) -> EventBody {
        let menu = OutsideAnswer::ALL.into_iter().filter_map(|answer| {
            Some(DecisionOption {
                id: OptionId::parse(answer.as_str()).ok()?,
                label: answer.label().to_string(),
                offered: true,
                withheld_reason: None,
                to: None,
            })
        });
        EventBody::DecisionOpened {
            decision,
            decision_kind: DecisionKind::OutsidePlan,
            node: self.rt.node.clone(),
            menu: menu.collect(),
            commit: None,
            expires_at: None,
            parked_session: Some(self.rt.session_id.clone()),
            discarded_auto: None,
            allowed_approvers: None,
            about: self.step(),
        }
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
            about: self.step(),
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
            about: None,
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
        let item: FindingItem = read_as(&obj)?;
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
                .map_err(|e| refusal(RuleId::Shape, Some(&e.problem)))?;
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
        for says in self.posts(&item)? {
            self.emit(says)?;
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

    /// What the log says once `item` is posted, which nothing refuses.
    fn posts(&self, item: &FindingItem) -> Result<Vec<EventBody>, ToolRefusal> {
        if let Some(crit) = &item.proposed_criterion {
            self.validate_finding_criterion_fails_now(crit)?;
        }
        let raw = serde_json::to_vec(item).unwrap_or_default();
        self.put_blob(&raw)?;
        let mut says = vec![EventBody::FindingPosted {
            id: item.id.clone(),
            node: self.rt.node.clone(),
            severity: item.severity,
            title: item.title.clone(),
            location: item.location.clone(),
        }];
        if !item.detail.trim().is_empty() {
            says.push(EventBody::FindingUpdated {
                id: item.id.clone(),
                detail: item.detail.clone(),
            });
        }
        Ok(says)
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

impl<B: BlobStore + Send + Sync + 'static> SessionRunToolHandler<B> {
    /// Takes what a review says of one test, with the finding of one that did not have to change,
    /// all in one append: nobody reads that it disagrees and finds nothing to mend.
    fn handle_answer_test(&self, args: Value) -> Result<Value, ToolRefusal> {
        let shape = |why: &str| refusal(RuleId::Shape, Some(why));
        let said: AnswerTestToolParams = serde_json::from_value(args)
            .map_err(|e| shape(&format!("invalid `answer_test` payload: {e}")))?;
        let says = said.says.trim();
        if says.is_empty() {
            return Err(shape("`answer_test` requires non-empty `says`"));
        }
        let mut owed = self.rt.owed_tests.iter();
        let Some(test) = owed.find(|test| test.goes_by(&said.path)) else {
            return Err(refusal(
                RuleId::TestsOwed,
                Some(&format!(
                    "`{}` is not among the tests this visit answers for:\n{}",
                    said.path,
                    crate::owed_tests::listed(&self.rt.owed_tests)
                )),
            ));
        };
        let new =
            match (said.agrees, said.finding) {
                (true, Some(_)) => return Err(shape(
                    "you agree with the change and give a finding about it. Leave `finding` out, \
                     or say `agrees: false`",
                )),
                (false, None) => {
                    return Err(shape(
                        "you do not agree, so say what is wrong in `finding`: \
                     `{ title, detail, severity }`, or the id of one you posted about this test",
                    ))
                }
                (true, None) => None,
                (false, Some(TestFindingParam::Posted(id))) => {
                    if !self.is_finding_owned_by_node(&id) {
                        return Err(shape(&format!("you posted no finding `{}`", id.as_str())));
                    }
                    Some((id, Vec::new(), None))
                }
                (false, Some(TestFindingParam::New(new))) => {
                    let item = FindingItem {
                        id: (self.rt.next_finding_id)(),
                        title: new.title,
                        detail: new.detail,
                        severity: new.severity,
                        location: FindingLocation::Tree {
                            path: test.path.clone(),
                            line: new.line,
                        },
                        proposed_criterion: new.proposed_criterion,
                    };
                    Some((item.id.clone(), self.posts(&item)?, Some(item.detail)))
                }
            };
        let failed = |e: String| {
            refusal(
                RuleId::Shape,
                Some(&format!("engine could not record it: {e}")),
            )
        };
        loop {
            let log = (self.rt.read_log)().map_err(failed)?;
            let seen = log.last().map_or(0, |event| event.seq.get());
            let reviewer = Reviewer::of(&self.rt.session_id, &self.rt.node, &log);
            let known = reviewer.finding_about(test, &log);
            // Whoever disagreed about this test before says more of the same finding.
            let (finding, mut batch) = match (&new, &known) {
                (None, _) => (None, Vec::new()),
                (Some((_, _, Some(detail))), Some(known)) => {
                    let more = EventBody::FindingUpdated {
                        id: known.clone(),
                        detail: detail.clone(),
                    };
                    (Some(known.clone()), vec![more])
                }
                (Some((id, posts, _)), _) => (Some(id.clone()), posts.clone()),
            };
            batch.push(EventBody::TestAnswered {
                node: self.rt.node.clone(),
                visit: self.rt.visit,
                session: self.rt.session_id.clone(),
                path: test.path.clone(),
                content: test.holds.name().map(str::to_owned),
                agrees: said.agrees,
                says: says.to_owned(),
                finding: finding.clone(),
            });
            if !(self.rt.append_together)(seen, &[], batch).map_err(failed)? {
                continue;
            }
            if let (Some(id), Ok(mut st)) = (&finding, self.rt.state.lock()) {
                st.posted_findings.insert(id.clone());
            }
            let log = (self.rt.read_log)().map_err(failed)?;
            let left = reviewer.owes(&self.rt.owed_tests, &log);
            let left: Vec<&str> = left.iter().map(|test| test.path.as_str()).collect();
            let mut reply = json!({ "path": test.path, "agrees": said.agrees, "left": left });
            if let (Some(reply), Some(finding)) = (reply.as_object_mut(), &finding) {
                reply.insert("finding".to_owned(), json!(finding.as_str()));
            }
            if let (true, Some(known), Some(reply)) = (said.agrees, known, reply.as_object_mut()) {
                let instruction = format!(
                    "Your finding `{}` about this test is still open. Withdraw it if it no longer \
                     holds.",
                    known.as_str()
                );
                reply.insert("instruction".to_owned(), json!(instruction));
            }
            return Ok(reply);
        }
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
            RunTool::GoOutsidePlan => self.handle_go_outside_plan(&arguments),
            RunTool::Contest => self.handle_contest(&arguments),
            RunTool::RequestReopen => self.handle_request_reopen(&arguments),
            RunTool::PostFinding => self.handle_post_finding(&arguments),
            RunTool::UpdateFinding => self.handle_update_finding(&arguments),
            RunTool::WithdrawFinding => self.handle_withdraw_finding(&arguments),
            RunTool::Findings => self.handle_findings(&arguments),
            RunTool::AnswerFinding => self.handle_answer_finding(&arguments),
            RunTool::AnswerNote => self.handle_answer_note(&arguments),
            RunTool::AnswerTest => self.handle_answer_test(arguments),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use yunta_domain::config::{AskPolicy, Config};
    use yunta_domain::fold::RunState;
    use yunta_domain::id::NodeId;
    use yunta_domain::outside_plan::{Leeway, StepScope};
    use yunta_domain::run_change::TestContent;
    use yunta_domain::workflow::parse_workflow;
    use yunta_store::blobs::LocalBlobStore;
    use yunta_testkit::plans;

    /// What `config` leaves the step `work` of a workflow that says nothing else, in the plan
    /// whose approval chose `approved`.
    fn leeway(config: &Config, approved: Option<&str>, proofs: &[String]) -> Leeway {
        let plan = Seq::new(7).unwrap();
        let approved = approved.map(|picked| (plan, picked.parse().unwrap()));
        let state = RunState {
            config: config.run.clone(),
            outside_plan: approved.into_iter().collect(),
            ..RunState::default()
        };
        let workflow = "version: 1\nnodes:\n  work: { kind: tasks, plan: plan.tasks }\n";
        let step = NodeId::parse("work").unwrap();
        Leeway::of(
            &state,
            &parse_workflow(workflow).unwrap(),
            &step,
            Some(plan),
            proofs,
        )
    }

    fn owned(places: &[&str]) -> Vec<String> {
        places.iter().map(ToString::to_string).collect()
    }

    /// A step that writes `scope` and has `leeway` for the rest.
    fn outside(scope: &[&str], leeway: Leeway) -> Outside {
        Outside {
            asker: Asker {
                node: NodePath::parse("work").unwrap(),
                task: None,
                plan: AskedUnder::Accepted(None),
            },
            scope: StepScope::of_a_plan(owned(scope)),
            leeway,
        }
    }

    /// The log of a run that this test alone writes, and the box of its sessions.
    #[derive(Clone, Default)]
    struct Kept {
        log: Arc<Mutex<Vec<Event>>>,
        /// What the box of a session was opened to.
        opened: Arc<Mutex<Vec<String>>>,
        told: Arc<Mutex<usize>>,
    }

    impl Kept {
        fn append(&self, body: EventBody) -> u64 {
            let mut log = self.log.lock().unwrap();
            let seq = log.last().map_or(Seq::FIRST, |last| last.seq.next());
            log.push(Event {
                run: yunta_domain::id::RunId::example(),
                seq,
                at: yunta_domain::id::Timestamp::from_millis(0),
                actor: yunta_domain::event::Actor::engine(),
                body,
            });
            seq.get()
        }

        /// The kinds of event since the last look, each answer with who gave it.
        fn recorded(&self) -> Vec<String> {
            let log = self.log.lock().unwrap();
            let mut told = self.told.lock().unwrap();
            let said = log.iter().skip(*told).map(|event| match &event.body {
                EventBody::OutsideDecided { answer, by, .. } => match by {
                    AnsweredBy::Rule => format!("{} by rule", answer.as_str()),
                    AnsweredBy::Person { .. } => format!("{} by a person", answer.as_str()),
                },
                other => other.kind_name().to_string(),
            });
            let said = said.collect();
            *told = log.len();
            said
        }

        /// A session of `outside` that asks in this run.
        fn session(&self, outside: Outside, tree: &Path) -> Asking {
            let (append, read, take) = (self.clone(), self.clone(), self.clone());
            let handler = SessionRunToolHandler::new(SessionToolRuntime {
                node: outside.asker.node.clone(),
                outside,
                append_event: Arc::new(move |body| Ok(append.append(body))),
                read_log: Arc::new(move || Ok(read.log.lock().unwrap().clone())),
                append_together: Arc::new(move |seen, places, bodies| {
                    let last = take.log.lock().unwrap().last().map_or(0, |e| e.seq.get());
                    if last != seen {
                        return Ok(false);
                    }
                    for body in bodies {
                        take.append(body);
                    }
                    take.opened.lock().unwrap().extend(places.to_vec());
                    Ok(true)
                }),
                ..planner(tree)
            });
            Asking {
                handler,
                kept: self.clone(),
            }
        }
    }

    /// A session that asks for files.
    struct Asking {
        handler: SessionRunToolHandler<LocalBlobStore>,
        kept: Kept,
    }

    impl Asking {
        fn under(tree: &Path, said: &str) -> Self {
            let mut config = Config::default();
            config.run.permissions.outside_plan.organization = Some(said.parse().unwrap());
            config.run.permissions.paths_deny = vec!["*.lock".to_string()];
            let leeway = leeway(&config, None, &["tests/proof.rs".to_string()]);
            Kept::default().session(outside(&["src/plan.rs"], leeway), tree)
        }

        fn asks_for(&self, files: &[&str]) -> Result<Value, ToolRefusal> {
            self.calls(json!(files))
        }

        fn calls(&self, files: Value) -> Result<Value, ToolRefusal> {
            let request = json!({ "files": files, "why": "the types are wrong" });
            self.handler.handle(RunTool::GoOutsidePlan, request)
        }

        fn takes(&self, file: &str) -> bool {
            self.asks_for(&[file]).unwrap().get("waiting").is_none()
        }

        fn recorded(&self) -> Vec<String> {
            self.kept.recorded()
        }

        fn record(&self) -> OutsideRecord {
            let log = self.kept.log.lock().unwrap();
            OutsideRecord::of(&log, &self.handler.rt.outside.asker)
        }

        fn opened(&self) -> Vec<String> {
            self.kept.opened.lock().unwrap().clone()
        }
    }

    /// Reached by: `crates/domain/src/outside_plan.rs`
    #[test]
    fn a_step_takes_a_file_asks_for_it_or_does_without_as_its_choice_says() {
        let tmp = tempfile::tempdir().unwrap();

        let goes_on = Asking::under(tmp.path(), "go_on");
        let answer = goes_on.asks_for(&["src/a.rs", "web/**"]).unwrap();
        assert_eq!(answer["taken"], json!(["src/a.rs", "web/"]));
        assert_eq!(goes_on.recorded(), ["outside_asked", "allow by rule"]);
        assert_eq!(goes_on.opened(), ["src/a.rs", "web/"]);
        let named = goes_on.asks_for(&["src/plan.rs"]).unwrap();
        assert_eq!(named.get("taken"), None, "{named}");
        assert_eq!(goes_on.recorded(), [""; 0]);

        let asks = Asking::under(tmp.path(), "ask");
        assert!(asks.asks_for(&["src/a.rs"]).unwrap()["waiting"].is_string());
        assert_eq!(asks.recorded(), ["outside_asked", "decision_opened"]);
        assert!(asks.opened().is_empty());

        let stays = Asking::under(tmp.path(), "never");
        let refused = stays.asks_for(&["./src/a.rs"]).unwrap_err();
        assert_eq!(refused.rule, RuleId::ScopeAllowed);
        assert_eq!(refused.remedy, "do without it and say so in your summary");
        assert!(refused.why.contains("src/a.rs"), "{}", refused.why);
        assert_eq!(stays.recorded(), ["outside_asked", "without by rule"]);
        assert!(stays.opened().is_empty());

        for said in ["go_on", "ask", "never"] {
            let step = Asking::under(tmp.path(), said);
            for closed in [
                "Cargo.lock",
                "tests/proof.rs",
                ".git/config",
                "docs/AGENTS.md",
                "../x",
            ] {
                let refused = step.asks_for(&["src/a.rs", closed]).unwrap_err();
                assert_eq!(refused.rule, RuleId::ProtectedPaths, "{said}: {closed}");
                assert!(
                    refused
                        .why
                        .contains(&format!(": {closed}. Nothing was taken")),
                    "{}",
                    refused.why
                );
                assert!(step.recorded().is_empty(), "{said}: {closed}");
            }
            assert!(step.opened().is_empty(), "{said}");
        }
    }

    /// Nobody can say yes to a closed file by another name of it, nor to a folder that holds it.
    ///
    /// Reached by: `crates/domain/src/outside_plan/leeway.rs`
    #[test]
    fn what_is_closed_stays_closed_by_another_name_and_by_its_folder() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("tests")).unwrap();
        std::fs::write(tmp.path().join("Cargo.lock"), "").unwrap();
        std::os::unix::fs::symlink("Cargo.lock", tmp.path().join("pinned")).unwrap();
        let step = Asking::under(tmp.path(), "go_on");
        for (wrote, closed) in [
            ("pinned", "Cargo.lock"),
            ("./tests//proof.rs", "tests/proof.rs"),
            ("tests", "tests/"),
            ("tests/**", "tests/"),
            ("docs/AGENTS.md/", "docs/AGENTS.md/"),
        ] {
            let refused = step.asks_for(&[wrote]).unwrap_err();
            assert_eq!(refused.rule, RuleId::ProtectedPaths, "{wrote}");
            let says = format!("nobody can say yes to: {closed}. Nothing was taken");
            assert_eq!(refused.why, says, "{wrote}");
        }
        assert!(step.recorded().is_empty());
        assert!(step.takes("tests/limits.rs"), "the rest, file by file");
    }

    /// What goes forward is first, which every window shows last and as the main button.
    #[test]
    fn the_question_offers_this_one_all_or_none() {
        let tmp = tempfile::tempdir().unwrap();
        let step = Asking::under(tmp.path(), "ask");
        step.asks_for(&["docs/limits.md"]).unwrap();
        let log = step.kept.log.lock().unwrap();
        let [asked, opened] = log.as_slice() else {
            panic!("{log:?}");
        };
        let EventBody::OutsideAsked { decision, why, .. } = &asked.body else {
            panic!("{asked:?}");
        };
        assert_eq!(why, "the types are wrong");
        let EventBody::DecisionOpened {
            decision: of,
            decision_kind: DecisionKind::OutsidePlan,
            menu,
            ..
        } = &opened.body
        else {
            panic!("{opened:?}");
        };
        assert_eq!(decision.as_ref(), Some(of));
        let menu = menu
            .iter()
            .map(|option| (option.id.as_str(), option.label.as_str()));
        assert_eq!(
            menu.collect::<Vec<_>>(),
            [
                ("allow", "Allow it"),
                ("allow_run", "Allow all in this run"),
                ("without", "Do without it"),
            ]
        );
    }

    /// The count is of one step: what its earlier sessions took counts, what a person allowed does
    /// not, and asking twice for a file is one file.
    #[test]
    fn the_files_a_step_took_are_counted_over_its_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.run.permissions.outside_plan.person =
            Some("{ ask_after_files: 3 }".parse().unwrap());
        let outside = outside(&["src/plan.rs"], leeway(&config, None, &[]));
        let run = Kept::default();
        let session = || run.session(outside.clone(), tmp.path());
        assert!(session().takes("src/a.rs"));
        let step = session();
        let allowed = json!(["allowed/one.rs", "allowed/two.rs", "allowed/three.rs"]);
        let waits = step.calls(allowed).unwrap()["waiting"].clone();
        run.append(EventBody::OutsideDecided {
            session: SessionId::example(),
            answer: OutsideAnswer::Allow,
            by: AnsweredBy::Person {
                decision: DecisionId::parse(waits.as_str().unwrap()).unwrap(),
            },
        });

        let step = session();
        assert!(step.takes("src/b.rs"));
        assert!(step.takes("./src/b.rs"));
        assert!(step.takes("allowed/two.rs"));
        assert!(step.takes("src/c.rs"));
        assert!(!step.takes("src/d.rs"));
    }

    /// Another call of the step wrote between what this one read and what it was about to write.
    /// It answers by the log as it is then, so the last place the choice leaves goes to one.
    #[test]
    fn a_call_that_the_log_overtook_counts_what_the_other_took() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.run.permissions.outside_plan.person =
            Some("{ ask_after_files: 1 }".parse().unwrap());
        let outside = outside(&["src/plan.rs"], leeway(&config, None, &[]));
        let run = Kept::default();
        let other = run.session(outside.clone(), tmp.path());
        let mut late = run.session(outside, tmp.path());
        let record = Arc::clone(&late.handler.rt.append_together);
        let overtaken = Mutex::new(Some(other));
        late.handler.rt.append_together = Arc::new(move |seen, places, bodies| {
            if let Some(other) = overtaken.lock().unwrap().take() {
                assert!(other.takes("src/first.rs"));
            }
            record(seen, places, bodies)
        });

        assert!(!late.takes("src/second.rs"), "two took the last place");
        assert_eq!(late.opened(), ["src/first.rs"]);
        assert_eq!(
            late.recorded(),
            [
                "outside_asked",
                "allow by rule",
                "outside_asked",
                "decision_opened"
            ]
        );
    }

    /// An agent that does not end its turn asks again, and a person reads one question.
    #[test]
    fn a_file_that_waits_for_a_person_is_asked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut step = Asking::under(tmp.path(), "{ go_on_in: [web/**] }");
        let nth = Arc::new(Mutex::new(0));
        step.handler.rt.next_decision_id = Arc::new(move || {
            let mut nth = nth.lock().unwrap();
            *nth += 1;
            DecisionId::parse(format!("01J0000000000000000000000{nth}")).unwrap()
        });
        let first = step.asks_for(&["docs/**", "src/a.rs"]).unwrap();
        assert_eq!(step.recorded(), ["outside_asked", "decision_opened"]);

        // By its name, or in a directory that waits.
        for again in [["src/a.rs"].as_slice(), &["docs/limits.md", "src/a.rs"]] {
            let answer = step.asks_for(again).unwrap();
            assert_eq!(answer["waiting"], first["waiting"], "{again:?}");
            assert_eq!(step.recorded(), [""; 0], "{again:?}");
        }
        // What nobody has to say yes to does not wait with it.
        let beside = step.asks_for(&["src/a.rs", "web/app.ts"]).unwrap();
        assert_eq!(beside["taken"], json!(["web/app.ts"]));
        assert_eq!(beside["waiting"], first["waiting"]);
        assert_eq!(step.recorded(), ["outside_asked", "allow by rule"]);

        let other = step.asks_for(&["src/a.rs", "src/b.rs"]).unwrap();
        assert_ne!(other["waiting"], first["waiting"]);
        assert_eq!(step.recorded(), ["outside_asked", "decision_opened"]);
        let log = step.kept.log.lock().unwrap();
        let asked = log.iter().rev().find_map(|event| match &event.body {
            EventBody::OutsideAsked { files, .. } => Some(paths_of(files)),
            _ => None,
        });
        assert_eq!(asked.unwrap(), ["src/b.rs"]);
    }

    /// A test from before the run says what the project expects, so the log has what it expected
    /// and what it expects now, from whoever knows it.
    #[test]
    fn a_test_from_before_the_run_says_what_it_expected_and_what_it_expects() {
        let tmp = tempfile::tempdir().unwrap();
        let there = "tests/limits.rs";
        let mut step = outside(&["src/plan.rs", "tests/**"], Leeway::default());
        step.scope = step.scope.with_tests(BTreeSet::from([there.to_string()]));
        let step = Kept::default().session(step, tmp.path());

        for untold in [
            json!([there]),
            json!([{ "path": there, "expects": "ten tries" }]),
            json!([{ "path": there, "expected": "  " }]),
            json!(["src/other.rs", there]),
        ] {
            let refused = step.calls(untold.clone()).unwrap_err();
            assert!(refused.why.contains(there), "{untold}: {}", refused.why);
            assert!(!refused.why.contains("src/other.rs"), "{}", refused.why);
            assert!(refused.remedy.contains("expected"), "{}", refused.remedy);
            assert_eq!(step.recorded(), [""; 0], "{untold}");
        }

        let told = json!({ "path": there, "expected": "five tries", "expects": "ten tries" });
        let answer = step.calls(json!([told])).unwrap();
        assert_eq!(answer["taken"], json!([there]));
        let record = step.record();
        let words = record.said_of(there).unwrap().test.clone().unwrap();
        assert_eq!(words.expected, "five tries");
        assert_eq!(words.expects.as_deref(), Some("ten tries"));

        // One that the run itself added is a file like any other.
        assert!(step.takes("tests/new.rs"));
    }

    /// Nothing says what it expects now, so the step removes it. One that is still there, and
    /// different, did not go anywhere.
    #[test]
    fn a_test_with_nothing_to_expect_now_is_one_that_goes_away() {
        let tmp = tempfile::tempdir().unwrap();
        let there = "tests/limits.rs";
        let mut step = outside(&[], Leeway::default());
        step.scope = step.scope.with_tests(BTreeSet::from([there.to_string()]));
        let mut step = Kept::default().session(step, tmp.path());
        step.handler.rt.changed_files = Arc::new(|| vec!["tests/limits.rs".to_string()]);
        let goes = json!([{ "path": there, "expected": "five tries" }]);

        std::fs::create_dir(tmp.path().join("tests")).unwrap();
        std::fs::write(tmp.path().join(there), "ten tries").unwrap();
        let refused = step.calls(goes.clone()).unwrap_err();
        assert!(refused.remedy.contains("expects"), "{}", refused.remedy);

        std::fs::remove_file(tmp.path().join(there)).unwrap();
        assert_eq!(step.calls(goes).unwrap()["taken"], json!([there]));
    }

    /// A session of a review that answers for one test that moved and one that is gone.
    fn reviewing(tree: &Path) -> Asking {
        let changed = |path: &str, was: Option<&str>, holds: Option<&str>| ChangedTest {
            path: path.to_owned(),
            was: was.map(str::to_owned),
            holds: holds.map_or(TestContent::Gone, |name| {
                TestContent::Holds(name.to_owned())
            }),
            by: vec!["Step 1".to_owned()],
            expected: None,
            expects: None,
            why: None,
        };
        let mut review = Kept::default().session(outside(&[], Leeway::default()), tree);
        review.handler.rt.owed_tests = vec![
            changed("tests/limits.rs", Some("tests/limit.rs"), Some("sha256:1")),
            changed("tests/gone.rs", None, None),
        ];
        let next = Mutex::new(0);
        review.handler.rt.next_finding_id = Arc::new(move || {
            let mut next = next.lock().unwrap();
            *next += 1;
            FindingId::parse(format!("01J0000000000000000000000{next}")).unwrap()
        });
        review
    }

    /// What it thinks of a test and the finding that goes with it are one append, and one test
    /// never leaves two findings of the same reviewer.
    #[test]
    fn a_review_that_does_not_agree_leaves_one_finding_with_its_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let review = reviewing(tmp.path());
        let answers = |args: Value| review.handler.handle(RunTool::AnswerTest, args);
        let finding =
            |detail: &str| json!({ "title": "A lost test", "severity": "major", "detail": detail });

        let (gone, says) = ("tests/gone.rs", "It was the only one.");
        for (untold, why) in [
            (
                json!({ "path": gone, "agrees": true, "says": " " }),
                "non-empty `says`",
            ),
            (
                json!({ "path": gone, "agrees": false, "says": says }),
                "`finding`",
            ),
            (
                json!({ "path": gone, "agrees": true, "says": says, "finding": finding(says) }),
                "`finding`",
            ),
            (
                json!({ "path": gone, "agrees": false, "says": says, "finding": FindingId::example() }),
                "no finding",
            ),
            (
                json!({ "path": "src/a.rs", "agrees": true, "says": says }),
                "`src/a.rs`",
            ),
        ] {
            let refused = answers(untold).unwrap_err();
            assert!(refused.why.contains(why), "{why}: {}", refused.why);
        }
        assert_eq!(review.recorded(), [""; 0]);

        // Its old name is how the plan and the base call it.
        let agreed = answers(json!({ "path": "tests/limit.rs", "agrees": true, "says": "Fine." }));
        assert_eq!(
            agreed.unwrap(),
            json!({ "path": "tests/limits.rs", "agrees": true, "left": [gone] })
        );
        assert_eq!(review.recorded(), ["test_answered"]);

        let disagrees = |detail| {
            let said =
                json!({ "path": gone, "agrees": false, "says": says, "finding": finding(detail) });
            answers(said).unwrap()
        };
        let first = disagrees(says);
        assert_eq!(
            (&first["left"], first["finding"].is_string()),
            (&json!([]), true)
        );
        // What a finding says at length is an event of its own.
        let posted = ["finding_posted", "finding_updated", "test_answered"];
        assert_eq!(review.recorded(), posted);
        let again = disagrees("It checked the short waits.");
        assert_eq!(again["finding"], first["finding"]);
        assert_eq!(review.recorded(), ["finding_updated", "test_answered"]);

        let agreed =
            answers(json!({ "path": gone, "agrees": true, "says": "I see why." })).unwrap();
        let open = agreed["instruction"].as_str().unwrap();
        assert!(open.contains(first["finding"].as_str().unwrap()), "{open}");
        assert_eq!(review.recorded(), ["test_answered"]);
    }

    /// A step that names a directory asks for all it holds, however it writes it.
    #[test]
    fn a_directory_that_is_there_counts_as_all_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("web")).unwrap();
        let step = Asking::under(tmp.path(), "{ ask_after_files: 9 }");
        assert!(step.takes("webby"));
        for path in ["web", "./web/"] {
            assert!(!step.takes(path), "{path}");
        }
        let free = Asking::under(tmp.path(), "{ go_on_in: [web/**] }");
        assert!(free.takes("web"));
    }

    #[test]
    fn the_yes_to_the_plan_decides_for_its_step() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.run.permissions.outside_plan.person = Some("never".parse().unwrap());
        let under = |config: &Config, approved| {
            let step = outside(&["src/plan.rs"], leeway(config, approved, &[]));
            Kept::default().session(step, tmp.path())
        };
        assert!(under(&config, None).asks_for(&["src/a.rs"]).is_err());
        assert!(under(&config, Some("go_on")).takes("src/a.rs"));
        config.run.permissions.outside_plan.organization = Some("ask".parse().unwrap());
        assert!(!under(&config, Some("go_on")).takes("src/a.rs"));
    }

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
            owed_tests: Vec::new(),
            spec_protected_files: Vec::new(),
            approved_judge_paths: BTreeSet::new(),
            effective_level: None,
            has_tasks_exec_node: false,
            plan_goes: PlanGoes::Nowhere,
            is_merge_repair: false,
            gate_approvers: BTreeMap::new(),
            outside: outside(&[], Leeway::default()),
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
            read_log: Arc::new(|| Ok(Vec::new())),
            append_together: Arc::new(|_, _, _| Ok(true)),
            changed_files: Arc::new(Vec::new),
            state: Arc::new(Mutex::new(SessionToolState::default())),
        }
    }

    /// The rule and the lines that send `plan` back to its author, in a run that takes it where it
    /// `goes`. `None` when it is accepted.
    fn sent_back(
        tree: &Path,
        plan_goes: PlanGoes,
        plan: &impl serde::Serialize,
    ) -> Option<(RuleId, Vec<String>)> {
        let handler = SessionRunToolHandler::new(SessionToolRuntime {
            plan_goes,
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

        let (rule, lines) =
            sent_back(tmp.path(), PlanGoes::StepByStep, &plan).expect("the plan comes back");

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

    /// What the plan says of itself and what the run asks of it are one refusal too, with what mends
    /// each kind.
    #[test]
    fn a_plan_comes_back_once_whatever_the_rules_it_breaks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut plan = json!(plans::plan(" ", vec![buildable("cap")]));
        plan["steps"][0]["scope"] = json!(["src/retry.rs", "AGENTS.md"]);
        plan["steps"][0]["criteria"][0]
            .as_object_mut()
            .unwrap()
            .remove("proof");
        let handler = SessionRunToolHandler::new(SessionToolRuntime {
            plan_goes: PlanGoes::StepByStep,
            ..planner(tmp.path())
        });
        let refused = handler.handle(RunTool::Submit, json!({ "output": "tasks", "value": plan }));
        let refused = refused.unwrap_err();
        assert_eq!(refused.rule, RuleId::PlanSays);
        assert_eq!(
            refused.why.lines().collect::<Vec<_>>(),
            [
                "/claim: say in one sentence what will be true when it is done",
                "/steps/0/criteria/0/proof: it is missing. Write `[]` when the command is enough \
                 by itself",
                "/steps/0/scope/1: nobody can say yes to `AGENTS.md`: leave it out",
            ]
        );
        for rule in [
            RuleId::PlanSays,
            RuleId::ProofDeclared,
            RuleId::ScopeAllowed,
        ] {
            let mend = refusal(rule, None).remedy;
            assert_eq!(
                refused.remedy.matches(&mend).count(),
                1,
                "{}",
                refused.remedy
            );
        }
    }

    /// The card of a plan says to a person where it asks them. One agent that builds it whole never
    /// does, and in a run that does nothing with the plan its questions are for whoever reads it.
    ///
    /// Reached by: `crates/domain/src/plan.rs`
    #[test]
    fn a_plan_that_one_agent_builds_stops_nowhere() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut plan = with_others_and_days();
        plan.steps[0].ask_first = Some(serde_json::from_value(json!({ "what": "Start" })).unwrap());
        let (rule, lines) = sent_back(tmp.path(), PlanGoes::ToOneAgent, &plan).unwrap();
        assert_eq!(rule, RuleId::PlanInOneGo);
        let says = "one agent builds the whole plan in one go, so nothing stops here";
        let stops = [
            "/starts",
            "/steps/0/ask_first",
            "/steps/1/who",
            "/steps/2/not_before",
        ];
        assert_eq!(lines, stops.map(|at| format!("{at}: {says}")));

        for goes in [PlanGoes::Nowhere, PlanGoes::StepByStep] {
            assert_eq!(sent_back(tmp.path(), goes, &plan), None, "{goes:?}");
        }
        let straight = plans::plan("No delay lasts", vec![buildable("cap")]);
        assert_eq!(sent_back(tmp.path(), PlanGoes::ToOneAgent, &straight), None);
    }

    /// The same for its shape: `serde` alone would tell the first of these and no other.
    #[test]
    fn a_plan_with_three_mistakes_in_its_shape_comes_back_once_with_the_three() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut plan = json!(plans::plan("No delay lasts", vec![buildable("cap")]));
        plan["summary"] = json!("Limit the delay");
        plan["limits"] = json!(["The first tries"]);
        plan["steps"][0]["takes"] = json!("short");

        let (rule, lines) =
            sent_back(tmp.path(), PlanGoes::StepByStep, &plan).expect("the plan comes back");

        assert_eq!(rule, RuleId::Shape);
        let places = lines.iter().filter_map(|line| line.split(':').next());
        let places: BTreeSet<&str> = places.collect();
        let wrong = ["/limits", "/steps/0/takes", "/summary"];
        assert_eq!(places, BTreeSet::from(wrong), "{lines:#?}");
        assert_eq!(lines.len(), wrong.len(), "{lines:#?}");
    }

    /// A patch that takes the shape of the document away is undone, so its author patches the
    /// document that was there: the last one they sent, or the published one they start from.
    #[test]
    fn a_patch_that_does_not_fit_leaves_the_document_as_it_was() {
        let tmp = tempfile::TempDir::new().unwrap();
        let published = json!(plans::plan("No delay lasts", vec![buildable("cap")]));
        let digest = Digest::of_bytes(b"published");
        let author = SessionRunToolHandler::new(SessionToolRuntime {
            plan_goes: PlanGoes::StepByStep,
            state: Arc::new(Mutex::new(SessionToolState {
                published_draft: Some(Arc::new(PlanDraft {
                    output: "tasks".to_owned(),
                    digest: digest.clone(),
                    value: published,
                })),
                ..SessionToolState::default()
            })),
            ..planner(tmp.path())
        });
        let patches = |mut patch: Value, base: Option<&Digest>| {
            patch["base_digest"] = json!(base.map(Digest::as_str));
            author.handle(RunTool::PatchSubmission, patch)
        };
        let misfits = [
            (json!({ "path": "/", "value": null }), "the document"),
            (json!({ "path": "/limits", "value": "none" }), "/limits"),
        ];
        let is_undone = |base| {
            for (patch, at) in &misfits {
                let refused = patches(patch.clone(), base).unwrap_err();
                assert_eq!(refused.rule, RuleId::Shape, "{at}");
                assert!(refused.why.contains(at), "{}", refused.why);
                assert!(
                    refused.why.ends_with("\nThe document stays as it was."),
                    "{}",
                    refused.why
                );
            }
        };

        is_undone(Some(&digest));
        // This one reads well and breaks a rule, so it is what the next patch is of.
        let refused =
            patches(json!({ "path": "/claim", "value": " " }), Some(&digest)).unwrap_err();
        assert_eq!(refused.rule, RuleId::PlanSays);
        is_undone(None);
        let mended = patches(
            json!({ "path": "/claim", "value": "No delay passes one minute" }),
            None,
        );
        assert_eq!(mended.unwrap()["accepted"], true);
    }

    /// One that was sent with the wrong shape is mended a patch at a time.
    #[test]
    fn a_document_with_the_wrong_shape_is_mended_by_patches() {
        let tmp = tempfile::TempDir::new().unwrap();
        let author = SessionRunToolHandler::new(planner(tmp.path()));
        let mut plan = json!(plans::plan("No delay lasts", vec![buildable("cap")]));
        plan["steps"][0]["takes"] = json!("short");
        plan["summary"] = json!("Limit the delay");
        let sent = author.handle(RunTool::Submit, json!({ "output": "tasks", "value": plan }));
        assert_eq!(sent.unwrap_err().rule, RuleId::Shape);

        let first = json!({ "path": "/steps/0/takes", "value": "10m" });
        let refused = author.handle(RunTool::PatchSubmission, first).unwrap_err();
        assert!(!refused.why.contains("/steps/0/takes"), "{}", refused.why);
        assert!(!refused.why.contains("stays as it was"), "{}", refused.why);
        let second = json!({ "path": "/summary", "value": null });
        let mended = author.handle(RunTool::PatchSubmission, second).unwrap();
        assert_eq!(mended["accepted"], true);
    }

    /// Nobody runs the criteria of a plan that names who does every step, wherever it is.
    #[test]
    fn a_plan_no_agent_builds_passes_without_criteria() {
        let tmp = tempfile::TempDir::new().unwrap();
        for name in ["study", "trip"] {
            let plan = plans::named(name);
            assert!(
                plan.steps
                    .iter()
                    .all(|step| !step.is_built() && step.criteria.is_empty()),
                "`{name}` says who does each step, and not a criterion"
            );
            for goes in [PlanGoes::Nowhere, PlanGoes::StepByStep] {
                assert_eq!(sent_back(tmp.path(), goes, &plan), None, "{name}");
            }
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
            sent_back(tmp.path(), PlanGoes::StepByStep, &plan)
        };

        assert_eq!(
            because(&[
                "src/retry.rs:3",
                "Work item 812",
                "Log of 21 December, 14:30"
            ]),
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

    /// A step of `Ana` between two the run builds, and a day before the last one.
    fn with_others_and_days() -> PlanDocument {
        let asked = PlanStep {
            who: Some("Ana".to_owned()),
            leaves: Some("The new key, in the vault".to_owned()),
            depends_on: vec![yunta_domain::id::TaskId::parse("read").unwrap()],
            ..plans::step("key", "Ask for the new key")
        };
        let last = PlanStep {
            depends_on: vec![yunta_domain::id::TaskId::parse("key").unwrap()],
            not_before: Some(jiff::civil::date(2027, 1, 8)),
            ..buildable("use")
        };
        PlanDocument {
            starts: Some(jiff::civil::date(2027, 1, 4)),
            ..plans::plan(
                "The service uses the new key",
                vec![buildable("read"), asked, last],
            )
        }
    }

    /// The run asks when somebody else's step is done and waits for the days, so neither sends a
    /// plan back. What an agent builds still says how it is proven.
    #[test]
    fn a_plan_with_steps_of_others_and_days_is_built_like_any_other() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut plan = with_others_and_days();
        for goes in [PlanGoes::Nowhere, PlanGoes::StepByStep] {
            assert_eq!(sent_back(tmp.path(), goes, &plan), None);
        }
        plan.steps[2].criteria.clear();
        plan.steps[2].leaves = Some("The service with the new key".to_owned());
        assert_eq!(sent_back(tmp.path(), PlanGoes::Nowhere, &plan), None);
        let (rule, _) = sent_back(tmp.path(), PlanGoes::StepByStep, &plan).unwrap();
        assert_eq!(rule, RuleId::CriteriaPresent);
    }

    /// Hands `plan` in as an agent that plans for itself, with `changed` in its tree.
    fn hands_in_its_own(
        tree: &Path,
        changed: &[&str],
        plan: &PlanDocument,
    ) -> Result<Value, ToolRefusal> {
        let changed: Vec<String> = changed.iter().map(|&file| file.to_owned()).collect();
        SessionRunToolHandler::new(SessionToolRuntime {
            plan_self: true,
            plan_goes: PlanGoes::StepByStep,
            changed_files: Arc::new(move || changed.clone()),
            ..planner(tree)
        })
        .handle(RunTool::Submit, json!({ "output": "tasks", "value": plan }))
    }

    /// The run builds such a plan from here, on commits that must not carry what its author left
    /// half done. A plan with nothing in the middle goes on in the session that wrote it.
    #[test]
    fn a_plan_that_stops_in_the_middle_is_handed_in_before_any_work() {
        let tmp = tempfile::TempDir::new().unwrap();
        let stops = with_others_and_days();
        let changed = ["src/retry.rs", "notes.md"];

        let refusal = hands_in_its_own(tmp.path(), &changed, &stops).unwrap_err();
        assert_eq!(refusal.rule, RuleId::PlanBeforeWork);
        let why = "(this plan stops in the middle, so the run builds each step of it on a commit of its own, and these files already changed: `src/retry.rs`, `notes.md`)";
        assert!(refusal.why.ends_with(why), "{}", refusal.why);
        let taken = hands_in_its_own(tmp.path(), &[], &stops).unwrap();
        let ends = "Something in the middle of this plan waits for a person or for a day, so the run builds it step by step from here. End your turn now and change no file.";
        assert_eq!(taken["instruction"], ends);

        let goes_on = plans::plan("The delay has a limit", vec![buildable("cap")]);
        let taken = hands_in_its_own(tmp.path(), &changed, &goes_on).unwrap();
        assert_eq!(taken.get("instruction"), None);
    }

    #[test]
    fn knowledge_calls_per_session_zero_refuses_search_and_read_knowledge() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.run.limits.knowledge_calls_per_session = 0;

        let rt = SessionToolRuntime {
            config: cfg,
            declared_outputs: BTreeMap::new(),
            ..planner(tmp.path())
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

    /// What the tool answers for `path` under the choice `said`: whether it waits for a person, and
    /// whether the step took it by itself.
    fn asked_for(ask: AskPolicy, said: &str, path: &str) -> (bool, bool) {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.run.default_ask = ask;
        cfg.run.permissions.outside_plan.person = Some(said.parse().unwrap());
        let step = Kept::default().session(outside(&[], leeway(&cfg, None, &[])), tmp.path());
        let answer = step
            .asks_for(&[path])
            .expect("a request is granted or waits");
        let waits = answer.get("waiting").is_some();
        let recorded = step.recorded();
        let said = |kind: &str| recorded.iter().any(|said| said == kind);
        assert_eq!(waits, said("decision_opened"), "{answer:?}");
        (waits, said("allow by rule"))
    }

    /// A step takes by itself what the choice gives it, and two things still wait for a person:
    /// every request where the configuration asks always, and one that opens the settings of a
    /// tool that nobody named, which no wide place does.
    /// Reached by: `crates/domain/src/protected.rs`
    #[test]
    fn a_step_takes_by_itself_what_nothing_else_keeps_for_a_person() {
        let (waits, granted) = ((true, false), (false, true));
        for (ask, said, path, answer) in [
            (AskPolicy::WhenNeeded, "go_on", "src/main.rs", granted),
            (
                AskPolicy::WhenNeeded,
                "{ go_on_in: [src/**] }",
                "src/main.rs",
                granted,
            ),
            (
                AskPolicy::Always,
                "{ go_on_in: [src/**] }",
                "src/main.rs",
                waits,
            ),
            (AskPolicy::WhenNeeded, "go_on", ".vscode/launch.json", waits),
            (
                AskPolicy::WhenNeeded,
                "{ go_on_in: [web/**] }",
                "web/.Claude/settings.json",
                waits,
            ),
            (
                AskPolicy::WhenNeeded,
                "{ go_on_in: [.vscode/**] }",
                ".vscode/launch.json",
                granted,
            ),
        ] {
            assert_eq!(asked_for(ask, said, path), answer, "{said}: {path}");
        }
    }

    /// Nobody lets a step out of the tests while the project keeps its agents to them, not a yes to
    /// everything either.
    #[test]
    fn a_project_that_keeps_its_agents_to_the_tests_lets_nobody_out_of_them() {
        let tmp = tempfile::tempdir().unwrap();
        for said in ["go_on", "ask", "never"] {
            let mut config = Config::default();
            config.run.permissions.outside_plan.person = Some(said.parse().unwrap());
            let mut step = outside(&["tests/a.rs", "src/lib.rs"], leeway(&config, None, &[]));
            step.scope = step.scope.only_in(Some(owned(&["tests/**"])));
            let let_in = owned(&["src/main.rs", "tests/extra.rs"]);
            let scope = step.scope.let_into(let_in);
            assert_eq!(scope.writes(), ["tests/a.rs"]);
            assert_eq!(scope.let_in(), ["tests/extra.rs"]);
            let step = Kept::default().session(step, tmp.path());
            let refused = step.asks_for(&["src/main.rs"]).unwrap_err();
            assert_eq!(refused.rule, RuleId::ScopeAllowed, "{said}");
            assert!(
                refused.why.contains("workspace.test_paths"),
                "{}",
                refused.why
            );
            assert_eq!(step.recorded(), [""; 0], "{said}");
            if said == "go_on" {
                assert!(step.takes("tests/repro.rs"));
            }
        }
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
