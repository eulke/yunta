//! A session keeps one draft under validation. Only checks on a separate checkout can outlive
//! a reply. A waiting call owns the check until it returns a progress report, so cancelling
//! that call drops the check. The worker has no authority to accept a document.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};
use tokio_util::task::AbortOnDropHandle;
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
use yunta_contract::tools::RunTool;
use yunta_domain::document::{
    DocumentKind, FindingsDocument, QuestionsDocument, RecommendationDocument, SpecDocument,
};
use yunta_domain::event::{DecisionKind, DecisionOption, EventBody};
use yunta_domain::id::{OptionId, OutputName};
use yunta_domain::plan::PlanDocument;
use yunta_domain::workflow::OutputType;
use yunta_store::traits::BlobStore;

use super::{
    recording_failed, BaseChecks, CommandCheckFn, CommandEvalTarget, CriterionCommand,
    SessionRunToolHandler, JUDGE_CHANGE_APPROVE_PREFIX, TOOL_WAIT,
};
use crate::tools::validate::{
    self, apply_submission_patch, find_outside_the_tests, read_as, validate_recommendation,
    validate_spec_for_run, Mistakes, PlanAsked,
};
use crate::tools::ToolCall;

fn no_pending_check() -> ToolRefusal {
    refusal(
        RuleId::Shape,
        Some("no check is running for this output, supply `value`"),
    )
}

struct Draft {
    output: String,
    value: Value,
}

pub(super) struct PendingSubmission {
    turn: u64,
    draft: Draft,
    check: BaseCheck,
}

enum Validation {
    Ready(Submission),
    Checking(BaseCheck),
}

struct BaseCheck {
    progress: watch::Receiver<String>,
    result: AbortOnDropHandle<Result<Submission, ToolRefusal>>,
}

struct Submission {
    name: OutputName,
    bytes: Vec<u8>,
    content: Content,
}

enum Content {
    Tasks {
        plan: Box<PlanDocument>,
        judges: Vec<String>,
    },
    Spec(SpecDocument),
    Findings(FindingsDocument),
    Recommendation(RecommendationDocument),
    Questions,
    Text,
    Scalar,
}

impl<B: BlobStore + Send + Sync + 'static> SessionRunToolHandler<B> {
    pub(super) async fn submit(
        &self,
        call: &ToolCall,
        tool: RunTool,
        mut args: Value,
    ) -> Result<Value, ToolRefusal> {
        let deadline = Instant::now() + TOOL_WAIT;
        let mut slot = timeout_at(deadline, self.submission.lock())
            .await
            .map_err(|_| {
                refusal(
                    RuleId::Shape,
                    Some("another submission is still running, retry this call"),
                )
            })?;
        call.ensure_live()?;

        let (output, value) = if tool == RunTool::PatchSubmission {
            let draft = self.patch(&args)?;
            (draft.output, Some(draft.value))
        } else {
            let output = args
                .get("output")
                .and_then(Value::as_str)
                .ok_or_else(|| refusal(RuleId::Shape, Some("`submit` requires string `output`")))?
                .to_owned();
            let value = args
                .get_mut("value")
                .map(Value::take)
                .or_else(|| args.get_mut("document").map(Value::take));
            (output, value)
        };

        if let Some(job) = slot.take() {
            if job.turn == call.turn_start() {
                if job.draft.output == output
                    && value.as_ref().is_none_or(|v| *v == job.draft.value)
                {
                    return self.wait(call, deadline, &mut slot, job).await;
                }
                if value.is_none() {
                    *slot = Some(job);
                    return Err(no_pending_check());
                }
            }
            job.check.result.abort();
            // best-effort: a replacement discards any result the previous check produced.
            let _ = job.check.result.await;
        }

        let draft = Draft {
            output,
            value: value.ok_or_else(no_pending_check)?,
        };
        call.ensure_live()?;
        match self.validate(call, &draft).await {
            Ok(Validation::Checking(check)) => {
                let job = PendingSubmission {
                    turn: call.turn_start(),
                    draft,
                    check,
                };
                self.wait(call, deadline, &mut slot, job).await
            }
            Ok(Validation::Ready(submission)) => self.finish(call, draft, Ok(submission)),
            Err(error) => self.finish(call, draft, Err(error)),
        }
    }

    async fn wait(
        &self,
        call: &ToolCall,
        deadline: Instant,
        slot: &mut Option<PendingSubmission>,
        mut job: PendingSubmission,
    ) -> Result<Value, ToolRefusal> {
        match timeout_at(deadline, &mut job.check.result).await {
            Ok(result) => {
                let checked = result.map_err(|e| {
                    refusal(RuleId::Shape, Some(&format!("validation stopped: {e}")))
                })?;
                self.finish(call, job.draft, checked)
            }
            Err(_) => {
                call.ensure_live()?;
                let reply = json!({
                    "accepted": false,
                    "output": job.draft.output,
                    "running": *job.check.progress.borrow(),
                    "instruction": "Validation is still running. Call `submit` with only `output` to keep waiting."
                });
                *slot = Some(job);
                Ok(reply)
            }
        }
    }

    async fn validate(&self, call: &ToolCall, draft: &Draft) -> Result<Validation, ToolRefusal> {
        let submission = self.prepare(draft)?;
        let eval = self.rt.eval_command.clone();
        let (label, progress) = watch::channel(String::from("starting validation"));
        let result = match submission.content {
            Content::Tasks { ref plan, .. } => {
                let commands = plan
                    .steps
                    .iter()
                    .flat_map(|step| &step.criteria)
                    .filter_map(|crit| self.resolve_criterion_cmd(crit).transpose())
                    .collect::<Result<Vec<_>, _>>()?;
                if commands.is_empty() {
                    return Ok(Validation::Ready(submission));
                }
                if !self.rt.has_base_checkout {
                    check_tasks(eval, commands, PlanCheck::Live).await?;
                    return Ok(Validation::Ready(submission));
                }
                call.validate(async move {
                    check_tasks(eval, commands, PlanCheck::OnBase(label)).await?;
                    Ok(submission)
                })
            }
            Content::Spec(spec) => call.validate(async move {
                check_spec(eval, &spec, label).await?;
                Ok(Submission {
                    content: Content::Spec(spec),
                    ..submission
                })
            }),
            Content::Findings(ref doc) => {
                for item in &doc.findings {
                    if let Some(criterion) = &item.proposed_criterion {
                        self.validate_finding_criterion_fails_now(criterion).await?;
                    }
                }
                return Ok(Validation::Ready(submission));
            }
            _ => return Ok(Validation::Ready(submission)),
        };
        Ok(Validation::Checking(BaseCheck { progress, result }))
    }

    fn finish(
        &self,
        call: &ToolCall,
        draft: Draft,
        result: Result<Submission, ToolRefusal>,
    ) -> Result<Value, ToolRefusal> {
        call.commit(|| {
            // No checked append guards a scalar or a rejection. Use the log at this point.
            if matches!(
                &result,
                Err(_)
                    | Ok(Submission {
                        content: Content::Scalar,
                        ..
                    })
            ) {
                let log = (self.rt.read_log)().map_err(recording_failed)?;
                self.ensure_turn(call, &log)?;
            }
            let reply = match result {
                Ok(submission) => Ok(self.accept(call, submission, &draft.value)?),
                Err(error) if error.rule == RuleId::SessionOver => return Err(error),
                Err(error) => Err(error),
            };
            // A rejected document is still the base for the next patch.
            let mut state = self.state()?;
            if state
                .published_draft
                .as_ref()
                .is_some_and(|d| d.output == draft.output)
            {
                state.published_draft = None;
            }
            state.last_submission = Some((draft.output, draft.value));
            reply
        })
    }

    fn patch(&self, args: &Value) -> Result<Draft, ToolRefusal> {
        let (last_output, last_val) = {
            let guard = self.state()?;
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
        Ok(Draft {
            output: last_output,
            value: patched,
        })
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

    fn prepare(&self, draft: &Draft) -> Result<Submission, ToolRefusal> {
        let Draft {
            output: output_raw,
            value,
        } = draft;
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

        let mut raw_bytes =
            serde_json::to_vec(value).map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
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

        let expects = |expected: &str| {
            refusal(
                RuleId::Shape,
                Some(&format!("output `{output_raw}` expects {expected}")),
            )
        };
        let content = match expected_type {
            OutputType::Document(DocumentKind::Tasks) => {
                let doc: PlanDocument = read_as(value)?;
                let asked = PlanAsked {
                    tree: &self.rt.tree,
                    config: &self.rt.config.run,
                    goes: self.rt.plan_goes,
                    accepted_spec: self.rt.accepted_spec.as_ref(),
                    allows_protected_proposal: &self.rt.allows_protected_proposal,
                };
                let mut wrong = Mistakes::default();
                let judges = asked.find(&doc, value, &mut wrong);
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

                let judges = judges
                    .into_iter()
                    .filter(|path| !self.rt.approved_judge_paths.contains(path.as_str()))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                Content::Tasks {
                    plan: Box::new(doc),
                    judges,
                }
            }
            OutputType::Document(DocumentKind::Spec) => {
                let doc: SpecDocument = read_as(value)?;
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
                    validate::validate_adoption_level_0_spec(level, &doc, &self.rt.config.run)?;
                }

                Content::Spec(doc)
            }
            OutputType::Document(DocumentKind::Recommendation) => {
                let doc: RecommendationDocument = read_as(value)?;
                validate_recommendation(&doc, &self.rt.recommended_gate_menus, &self.rt.tree)?;
                Content::Recommendation(doc)
            }
            OutputType::Document(DocumentKind::Findings) => Content::Findings(read_as(value)?),
            OutputType::Document(DocumentKind::Questions) => {
                let doc: QuestionsDocument = read_as(value)?;
                validate::validate_questions(&doc)?;
                Content::Questions
            }
            OutputType::Document(DocumentKind::Text) => {
                let text = value.as_str().ok_or_else(|| {
                    refusal(
                        RuleId::Shape,
                        Some("`text` document value must be a string"),
                    )
                })?;
                raw_bytes = text.as_bytes().to_vec();
                Content::Text
            }
            OutputType::Text if !value.is_string() => return Err(expects("a string")),
            OutputType::Int if !value.is_i64() && !value.is_u64() => {
                return Err(expects("an integer"))
            }
            OutputType::Bool if !value.is_boolean() => return Err(expects("a boolean")),
            OutputType::Paths
                if !value
                    .as_array()
                    .is_some_and(|xs| xs.iter().all(Value::is_string)) =>
            {
                return Err(expects("an array of path strings"));
            }
            OutputType::Text | OutputType::Int | OutputType::Bool | OutputType::Paths => {
                Content::Scalar
            }
        };
        Ok(Submission {
            name: out_name,
            bytes: raw_bytes,
            content,
        })
    }

    fn accept(
        &self,
        call: &ToolCall,
        submission: Submission,
        value: &Value,
    ) -> Result<Value, ToolRefusal> {
        let Submission {
            name,
            mut bytes,
            mut content,
        } = submission;
        let mut reply = serde_json::Map::new();
        reply.insert("accepted".into(), Value::Bool(true));
        reply.insert("output".into(), json!(name.as_str()));
        let kind = match &mut content {
            Content::Tasks { plan, judges } => {
                if self.rt.plan_self && plan.has_a_stop() {
                    self.refuse_work_before_the_plan()?;
                    reply.insert("instruction".into(), json!("Something in the middle of this plan waits for a person or for a day, so the run builds it step by step from here. End your turn now and change no file."));
                }
                if !judges.is_empty() {
                    return self.ask_about_judges(call, &name, judges);
                }
                reply.insert("waiting".into(), Value::Null);
                DocumentKind::Tasks
            }
            Content::Spec(_) => DocumentKind::Spec,
            Content::Findings(doc) => {
                if self.independent_review() {
                    for item in &mut doc.findings {
                        item.id = (self.rt.next_finding_id)();
                    }
                }
                bytes = serde_json::to_vec(doc)
                    .map_err(|e| refusal(RuleId::Shape, Some(&e.to_string())))?;
                DocumentKind::Findings
            }
            Content::Recommendation(_) => DocumentKind::Recommendation,
            Content::Questions => DocumentKind::Questions,
            Content::Text => DocumentKind::Text,
            Content::Scalar => {
                self.state()?.accepted_outputs.insert(name, value.clone());
                return Ok(Value::Object(reply));
            }
        };
        let digest = self.put_blob(&bytes)?;
        let mut batch = vec![EventBody::DocumentAccepted {
            node: self.rt.node.clone(),
            visit: self.rt.visit,
            output: name.clone(),
            doc_kind: kind,
            digest: digest.clone(),
            session: Some(self.rt.session_id.clone()),
            origin_seq: None,
        }];
        if let Content::Findings(doc) = &content {
            batch.extend(doc.findings.iter().map(|item| EventBody::FindingPosted {
                id: item.id.clone(),
                node: self.rt.node.clone(),
                severity: item.severity,
                title: item.title.clone(),
                location: item.location.clone(),
            }));
        }
        let first = self.emit(call, batch)?;
        let origin = (first > 0).then_some(first);
        reply.insert("digest".into(), json!(digest.as_str()));
        let mut state = self.state()?;
        let summary = match content {
            Content::Tasks { plan, .. } => {
                let ids: Vec<_> = plan.steps.iter().map(|step| step.id.as_str()).collect();
                let summary = json!({ "digest": digest.as_str(), "tasks": ids });
                state.accepted_tasks = Some(*plan);
                state.accepted_tasks_digest = Some(digest);
                state.accepted_tasks_origin = origin;
                summary
            }
            Content::Spec(doc) => {
                state.accepted_spec = Some(doc);
                state.accepted_spec_digest = Some(digest.clone());
                state.accepted_spec_origin = origin;
                json!(digest.as_str())
            }
            Content::Findings(doc) => {
                let ids: Vec<_> = doc.findings.iter().map(|item| item.id.as_str()).collect();
                state
                    .posted_findings
                    .extend(doc.findings.iter().map(|item| item.id.clone()));
                json!({ "digest": digest.as_str(), "findings": ids })
            }
            Content::Recommendation(doc) => {
                let gates: BTreeMap<_, _> = doc
                    .gates
                    .iter()
                    .map(|(g, r)| (g.as_str(), r.option.as_str()))
                    .collect();
                json!({ "digest": digest.as_str(), "gates": gates })
            }
            Content::Questions => json!(digest.as_str()),
            Content::Text | Content::Scalar => value.clone(),
        };
        state.accepted_outputs.insert(name, summary);
        Ok(Value::Object(reply))
    }

    fn ask_about_judges(
        &self,
        call: &ToolCall,
        output: &OutputName,
        judges: &[String],
    ) -> Result<Value, ToolRefusal> {
        let dec_id = (self.rt.next_decision_id)();
        let menu = vec![
            DecisionOption {
                id: OptionId::parse("approve").unwrap_or_else(|_| OptionId::example()),
                label: format!("{JUDGE_CHANGE_APPROVE_PREFIX}{}", judges.join(", ")),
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
        self.emit(
            call,
            vec![EventBody::DecisionOpened {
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
            }],
        )?;
        self.state()?.parked_decision = Some(dec_id.clone());
        Ok(json!({
            "accepted": false,
            "output": output.as_str(),
            "waiting": dec_id.as_str(),
            "touched_judges": judges,
            "instruction": "Plan scope touches configured judge files; end your turn now to await person approval."
        }))
    }
}

enum PlanCheck {
    Live,
    OnBase(watch::Sender<String>),
}

async fn check_tasks(
    eval: CommandCheckFn,
    checks: Vec<CriterionCommand>,
    site: PlanCheck,
) -> Result<(), ToolRefusal> {
    let mut base = BaseChecks::default();
    let total = checks.len();
    for (idx, CriterionCommand { cmd, name, guard }) in checks.into_iter().enumerate() {
        let rule = if guard {
            RuleId::GuardGreenAtBase
        } else {
            RuleId::RedAtBase
        };
        let outcome = match &site {
            PlanCheck::Live => eval(cmd.clone(), name, CommandEvalTarget::CurrentTree).await,
            PlanCheck::OnBase(progress) => {
                progress.send_replace(format!("[{}/{total}] {cmd}", idx + 1));
                eval(cmd.clone(), name, CommandEvalTarget::Base(&mut base)).await
            }
        }
        .map_err(|e| refusal(rule, Some(&e)))?;
        if guard && !outcome.passed {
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
        if !guard {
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
    Ok(())
}

async fn check_spec(
    eval: CommandCheckFn,
    spec: &SpecDocument,
    progress: watch::Sender<String>,
) -> Result<(), ToolRefusal> {
    for (tid, tspec) in &spec.tasks {
        let files: Vec<(String, String)> = tspec
            .files
            .iter()
            .map(|f| (f.path.clone(), f.content.clone()))
            .collect();
        for test in &tspec.tests {
            progress.send_replace(format!("[{tid}] {}", test.cmd));
            let outcome = eval(
                test.cmd.clone(),
                None,
                CommandEvalTarget::ProofOverBase {
                    files: files.clone(),
                },
            )
            .await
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
