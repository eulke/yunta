//! Real execution loop modules driving `Engine::drive_run`.
//!
//! Shares live run spend and admission estimates (`budget`) across sessions.
//! Splits confinement/proxy setup (`confinement`), workspace/command/delivery judgment
//! (`judge`), prompt compilation & handover (`prompt`), closing judgment (`closing`),
//! parallel task execution (`tasks`), and core agent sessions (`session`) into cohesive units.

pub(crate) mod budget;
pub mod closing;
pub mod confinement;
pub mod judge;
pub mod prompt;
pub mod session;
pub mod tasks;

use std::collections::BTreeMap;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use yunta_domain::event::{Actor, Event, EventBody};
use yunta_domain::id::{DecisionId, Digest, FindingId, RunId};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::views::VoiceMessage;
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{ProviderRuntime, SessionControl};
use yunta_store::backend::{BlobBackend, ControlStore};
use yunta_store::traits::EventStore;
use yunta_workspace::manager::WorkspaceManager;

use crate::engine::Clock;

/// Maximum blob size stored for receipts, outputs, and tool payloads (4 MiB).
pub(crate) const MAX_STORED_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum inline byte budget captured per command or judgment verdict before truncation (8 KiB).
pub(crate) const DEFAULT_INLINE_LIMIT_BYTES: usize = 8 * 1024;

/// Fallback epoch milliseconds used when a monotonic clock timestamp cannot convert to `u64`.
pub(crate) const FALLBACK_EPOCH_MS: u64 = 1_700_000_000_000;

/// Returns the effective inline tool/command output byte ceiling from `config.limits.tool_output_inline`,
/// falling back to [`DEFAULT_INLINE_LIMIT_BYTES`] only when unset (`0`).
pub(crate) fn effective_inline_limit(config: &yunta_domain::config::Config) -> usize {
    usize::try_from(config.limits.tool_output_inline.0)
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_INLINE_LIMIT_BYTES)
}

/// Default for command nodes and command probes. Criteria use the run's judgment limit.
pub(crate) const DEFAULT_CMD_TIMEOUT_SECS: u64 = 120;

/// Monotonic nonce ensuring concurrent task/judgment temporary directories never collide.
static TEMP_DIR_NONCE: AtomicU64 = AtomicU64::new(1);

/// Allocates a process-unique monotonic nonce for temporary worktrees and scratch directories.
pub(crate) fn next_temp_nonce() -> u64 {
    TEMP_DIR_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// Returns the short, collision-resistant suffix (last 10 ULID entropy chars) of `run_id`
/// for worktree and socket directories so runs created in the same millisecond never collide.
pub(crate) fn short_run_id(run_id: &RunId) -> &str {
    let s = run_id.as_str();
    s.get(s.len().saturating_sub(10)..).unwrap_or(s)
}

/// Maps a submission sequence to the index of the first finish that publishes
/// that exact output. A later visit can propose the same bytes without finishing.
/// Roles can submit in either order or complete on separate visits.
pub(crate) fn published_documents(events: &[Event]) -> BTreeMap<u64, usize> {
    let mut submitted = BTreeMap::new();
    let mut selected = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        match &event.body {
            EventBody::DocumentAccepted {
                node,
                output,
                digest,
                ..
            } => {
                submitted.insert((node, output, digest.as_str()), event.seq.get());
            }
            EventBody::NodeFinished { node, outputs, .. } => {
                for (output, value) in outputs {
                    let Some(digest) = value.get("digest").unwrap_or(value).as_str() else {
                        continue;
                    };
                    if let Some(seq) = submitted.get(&(node, output, digest)) {
                        selected.entry(*seq).or_insert(index);
                    }
                }
            }
            _ => {}
        }
    }
    selected
}

/// No list means there are no explicit output reads. An empty list means
/// all the declared reads are excluded, so no fallback document can appear.
pub(crate) type GateOutputs<'a> = Vec<(&'a str, &'a str)>;

/// Resolve the same reads for presentation and delivery against the facts
/// available when the decision opens, even after the candidate changes.
pub(crate) fn gate_outputs<'a>(
    workflow: &'a yunta_domain::workflow::Workflow,
    path: &yunta_domain::id::NodePath,
    history: &[Event],
    checked: Option<&yunta_domain::check::CheckedWorkflow>,
) -> Result<Option<GateOutputs<'a>>, String> {
    use yunta_domain::expr::{eval_expr, ExprValue};
    use yunta_domain::workflow::{NodeKind, ReadKind};
    let gate = yunta_domain::id::NodeId::parse(path.as_str())
        .ok()
        .and_then(|id| workflow.nodes.get(&id));
    let Some(NodeKind::Gate(gate)) = gate.map(|node| &node.kind) else {
        return Ok(None);
    };
    let conditional = gate.shows.iter().any(|read| {
        matches!(read.kind, ReadKind::NodeOutput { optional: true, .. })
            || read.when.is_some() && matches!(read.kind, ReadKind::NodeOutput { .. })
    });
    let env = if conditional {
        let state = history.iter().fold(
            yunta_domain::fold::RunState::default(),
            yunta_domain::fold::fold,
        );
        let reconstructed;
        let plan = if let Some(plan) = checked {
            plan
        } else {
            reconstructed = yunta_domain::check::check_workflow(
                workflow.clone(),
                &state.config,
                &Default::default(),
            )
            .map_err(|_| format!("Cannot reconstruct gate inputs for {path}"))?;
            &reconstructed
        };
        Some(yunta_domain::scheduler::value_env_from_state(&state, plan))
    } else {
        None
    };
    let mut sources = None;
    for read in &gate.shows {
        let ReadKind::NodeOutput {
            node,
            output,
            optional,
        } = &read.kind
        else {
            continue;
        };
        let selected = sources.get_or_insert_with(Vec::new);
        if let Some(values) = &env {
            // An earlier visit can leave a digest behind after the producer
            // drops out of the walk. Consult the scheduler's current values.
            if *optional
                && matches!(
                    values.values.get(&format!("nodes.{node}.{output}")),
                    None | Some(ExprValue::Absent)
                )
            {
                continue;
            }
            if read.when.as_ref().is_some_and(|condition| {
                !matches!(
                    eval_expr(condition, values),
                    Ok(Some(ExprValue::Bool(true)))
                )
            }) {
                continue;
            }
        }
        selected.push((node.as_str(), output.as_str()));
    }
    Ok(sources)
}

/// Criterion names are local to the executing node and the documents it uses.
/// Base exemptions do not release candidate checks or delivery obligations.
#[derive(Default)]
pub(crate) struct CriterionEvidence {
    pub(crate) waived: BTreeSet<String>,
    pub(crate) waived_proofs: BTreeSet<String>,
    pub(crate) red_on_base: BTreeSet<String>,
}

pub(crate) fn criterion_evidence(
    events: &[Event],
    checked: &yunta_domain::check::CheckedWorkflow,
    owner: &yunta_domain::id::NodePath,
) -> CriterionEvidence {
    use yunta_domain::document::DocumentKind;
    use yunta_domain::event::{CriterionPhase, CriterionVerdict, DecisionKind};
    let mut published = None;
    let mut evidence = CriterionEvidence::default();
    let mut open = BTreeSet::new();
    let mut base_only = BTreeSet::new();
    let definition = yunta_domain::id::NodeId::parse(owner.as_str())
        .ok()
        .and_then(|id| checked.workflow.nodes.get(&id));
    for ev in events {
        match &ev.body {
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind,
                ..
            } if definition.is_some_and(|wf_node| {
                tasks::uses_document(wf_node, owner, node, output, *doc_kind)
            }) =>
            {
                // A self-planner judges its own proposal before publication.
                // Other nodes only consume outputs the producer publishes.
                if node != owner
                    && !published
                        .get_or_insert_with(|| published_documents(events))
                        .contains_key(&ev.seq.get())
                {
                    continue;
                }
                open.clear();
                if *doc_kind == DocumentKind::Tasks {
                    evidence = CriterionEvidence::default();
                } else {
                    evidence.waived.retain(|id| !id.starts_with("spec:"));
                    evidence.waived_proofs.retain(|id| !id.starts_with("spec:"));
                    evidence.red_on_base.retain(|id| !id.starts_with("spec:"));
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind: DecisionKind::Contest,
                node,
                ..
            } if node == owner => {
                open.insert(decision);
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } if open.contains(decision) && option.as_str() == "approve_base" => {
                base_only.insert(decision);
            }
            EventBody::ContestResolved {
                decision,
                accepted_criterion: Some(criterion),
            } if open.remove(decision) => {
                evidence.waived_proofs.insert(criterion.clone());
                if !base_only.contains(decision) {
                    evidence.waived.insert(criterion.clone());
                }
            }
            EventBody::CriteriaJudged { node, results, .. } if node == owner => {
                for result in results.iter().filter(|r| r.phase == CriterionPhase::Proof) {
                    if result.red_on_base && matches!(result.verdict, CriterionVerdict::Red { .. })
                    {
                        evidence.red_on_base.insert(result.name.clone());
                    } else {
                        evidence.red_on_base.remove(&result.name);
                    }
                }
            }
            _ => {}
        }
    }
    evidence
}

/// Returns `true` when `criterion_id` is a project guard, workflow invariant, or declared
/// task guard that can never be contested or skipped as an accepted deviation.
pub(crate) fn is_non_contestable_criterion(criterion_id: &str, is_guard: bool) -> bool {
    is_guard || criterion_id.starts_with("guard:") || criterion_id.starts_with("invariant:")
}

/// Collects the exact judge path patterns authorized by resolved `DecisionKind::JudgeChange`
/// decisions on the run (revoking paths if a later `JudgeChange` for them was denied).
pub(crate) fn collect_approved_judge_paths(events: &[Event]) -> BTreeSet<String> {
    use crate::tools::session_handler::JUDGE_CHANGE_APPROVE_PREFIX;
    use std::collections::BTreeMap;

    let mut pending: BTreeMap<DecisionId, Vec<String>> = BTreeMap::new();
    let mut approved = BTreeSet::new();
    for ev in events {
        match &ev.body {
            EventBody::DecisionOpened {
                decision,
                decision_kind: yunta_domain::event::DecisionKind::JudgeChange,
                menu,
                ..
            } => {
                let paths: Vec<String> = menu
                    .iter()
                    .find(|o| o.id.as_str() == "approve")
                    .and_then(|o| o.label.strip_prefix(JUDGE_CHANGE_APPROVE_PREFIX))
                    .map(|rest| {
                        rest.split(',')
                            .map(|s| s.trim().trim_start_matches("./").to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                pending.insert(decision.clone(), paths);
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => {
                if let Some(paths) = pending.remove(decision) {
                    if option.as_str() == "approve" {
                        for p in paths {
                            approved.insert(p);
                        }
                    } else {
                        for p in &paths {
                            approved.remove(p);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    approved
}

/// Computes the exact judge path patterns permitted for a session's write enforcement:
/// - For a task session (`current_task: Some(task)`): only approved judge paths declared in
///   `task.scope`.
/// - For a `plan: self` session: approved judge paths from the run (narrowed by the accepted plan).
/// - For all other agent nodes (including `scope: tree` nodes such as `fix-findings`): empty,
///   keeping every `config.judges` pattern protected.
pub(crate) fn session_approved_judge_paths(
    events: &[Event],
    current_task: Option<&yunta_domain::document::TaskItem>,
    plan_self: bool,
) -> BTreeSet<String> {
    let run_approved = collect_approved_judge_paths(events);
    if run_approved.is_empty() {
        return BTreeSet::new();
    }
    if let Some(task) = current_task {
        return crate::tools::validate::approved_task_paths(&task.scope, &run_approved)
            .into_iter()
            .collect();
    }
    if plan_self {
        return run_approved;
    }
    BTreeSet::new()
}

/// Computes the exact set of repository-relative paths changed so far in the run
/// (`base_sha..HEAD` plus any uncommitted modified/untracked files) for `scope: run`.
pub(crate) fn compute_run_changed_paths(
    engine: &crate::engine::Engine,
    tree: &std::path::Path,
    base_sha: &str,
) -> Vec<String> {
    compute_run_changed_paths_with_git(engine.workspace().git(), tree, base_sha)
}

/// Computes changed repository-relative paths using an owned/borrowed [`yunta_workspace::git::HermeticGit`]
/// so async callers can run blocking `git` subprocesses on Tokio's blocking pool.
pub(crate) fn compute_run_changed_paths_with_git(
    git: &yunta_workspace::git::HermeticGit,
    tree: &std::path::Path,
    base_sha: &str,
) -> Vec<String> {
    if !tree.join(".git").exists() || base_sha.is_empty() {
        return Vec::new();
    }
    let mut set = BTreeSet::new();
    if let Ok(paths) = git.diff_name_only(tree, base_sha) {
        set.extend(paths);
    }
    let ignored_markers = yunta_sandbox::bwrap::active_markers_under(tree);
    if let Ok((modified, untracked)) = git.status_paths(tree) {
        for p in modified.into_iter().chain(untracked) {
            if !ignored_markers.contains(p.trim_start_matches("./")) {
                set.insert(p);
            }
        }
    }
    set.into_iter().collect()
}

/// Live handle registered for an open session so `steer_session` queues steering messages
/// into an ordered inbox consumed strictly at turn boundaries without racing active turns,
/// and `stop_run` / `close_run` can cleanly terminate all active sessions for a run.
#[derive(Clone)]
pub(crate) struct LiveSessionHandle {
    pub(crate) run_id: RunId,
    pub(crate) control: Arc<dyn SessionControl>,
    pub(crate) steer_inbox: Arc<Mutex<VecDeque<(String, Digest, bool)>>>,
}

/// Factory opening a [`ProviderRuntime`] for a [`ProviderKind`].
///
/// Defaults to [`yunta_providers::driver_for_kind`] in production. Tests that exercise
/// protocol/UI parity without invoking external CLIs may install a custom double.
pub type ProviderFactory = Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync>;

/// Callback receiving ephemeral live voice and tool-activity frames from running sessions.
pub type VoiceSink = Arc<dyn Fn(VoiceMessage) + Send + Sync>;

/// Callback notified whenever a durable run event is appended to the event log.
pub type RunEventSink = Arc<dyn Fn(&RunId) + Send + Sync>;

/// Production [`ProviderFactory`] returning the real protocol drivers (`ClaudeControlDriver`,
/// `CodexAppServerDriver`, `AcpDriver`).
pub fn default_provider_factory() -> ProviderFactory {
    Arc::new(yunta_providers::driver_for_kind)
}

/// Lightweight cloneable handle to shared [`crate::engine::Engine`] storage and workspace
/// resources passed into synchronous MCP run-tool callbacks.
#[derive(Clone)]
pub struct EngineRuntimeHandle {
    pub project_root: PathBuf,
    pub person_root: PathBuf,
    pub data_dir: PathBuf,
    pub store: Arc<ControlStore>,
    pub blobs: Arc<BlobBackend>,
    pub active_policy: Arc<Mutex<Option<yunta_domain::policy::OrgPolicy>>>,
    pub cached_resolved_secrets: Arc<Mutex<std::collections::VecDeque<String>>>,
    pub extra_redaction_secrets: Arc<Mutex<Option<crate::engine::ExtraSecretsHook>>>,
    pub workspace: WorkspaceManager,
    pub clock: Clock,
    pub id_counter: Arc<Mutex<u128>>,
    pub run_event_sink: Arc<Mutex<Option<RunEventSink>>>,
    pub run_environments: Arc<
        Mutex<
            BTreeMap<
                (RunId, yunta_domain::id::EnvName),
                yunta_sandbox::compose::ProvisionedEnvironment,
            >,
        >,
    >,
    pub rag: Arc<crate::rag::RagBroker>,
    pub external_sandbox: bool,
    pub shutting_down: Arc<std::sync::atomic::AtomicBool>,
}

impl EngineRuntimeHandle {
    /// Returns all active sandbox forwarder endpoints and `YUNTA_ENV_*` environment variables
    /// currently provisioned for `run_id`.
    pub fn active_run_env_bindings(
        &self,
        run_id: &RunId,
    ) -> (
        Vec<yunta_sandbox::confinement::EnvEndpoint>,
        BTreeMap<String, String>,
    ) {
        let Ok(guard) = self.run_environments.lock() else {
            return (Vec::new(), BTreeMap::new());
        };
        let mut endpoints = Vec::new();
        let mut env_vars = BTreeMap::new();
        for ((rid, _), prov) in guard.iter() {
            if rid == run_id {
                endpoints.extend(prov.sandbox_endpoints.iter().cloned());
                env_vars.extend(yunta_domain::environment::env_vars_for_endpoints(
                    &prov.endpoints,
                ));
            }
        }
        (endpoints, env_vars)
    }
    /// Builds a [`yunta_sandbox::env::SecretRedactor`] carrying configured secrets,
    /// forge token, daemon/gateway secrets, and active organization redaction patterns.
    #[must_use]
    pub fn active_redactor(&self) -> yunta_sandbox::env::SecretRedactor {
        let patterns = self
            .active_policy
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.redaction_patterns.clone()))
            .unwrap_or_default();
        let cfg = crate::engine::load_effective_config(&self.project_root, &self.person_root);
        let secrets = crate::engine::collect_redaction_secrets_for_config(
            &cfg,
            &self.cached_resolved_secrets,
            &self.extra_redaction_secrets,
        );
        yunta_sandbox::env::SecretRedactor::with_patterns(secrets, &patterns)
    }

    /// Allocates the next monotonic decision identifier.
    pub fn next_decision_id(&self) -> DecisionId {
        let n = self.bump_id_counter();
        let ts_ms = u64::try_from((self.clock)().as_millis()).unwrap_or(FALLBACK_EPOCH_MS);
        DecisionId::from_parts(ts_ms, n)
    }

    /// Allocates the next monotonic finding identifier from the restart-seeded counter.
    pub fn next_finding_id(&self) -> FindingId {
        let n = self.bump_id_counter();
        let ts_ms = u64::try_from((self.clock)().as_millis()).unwrap_or(FALLBACK_EPOCH_MS);
        FindingId::from_parts(ts_ms, n)
    }

    fn bump_id_counter(&self) -> u128 {
        self.id_counter
            .lock()
            .map(|mut c| {
                let v = *c;
                *c = c.saturating_add(1);
                v
            })
            .unwrap_or(1)
    }

    /// Reads all durable events for `run_id`.
    pub fn events_for_run(&self, run_id: &RunId) -> Result<Vec<Event>, ProtocolError> {
        self.store
            .events_for_run(run_id)
            .map_err(crate::engine::store_error_to_protocol)
    }

    /// Appends `body` atomically as the next sequential event on `run_id`, refusing writes
    /// once graceful daemon shutdown has begun.
    pub fn append_next_event(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
    ) -> Result<(), ProtocolError> {
        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ProtocolError::new(
                yunta_protocol::error::ErrorCode::Unavailable,
                Some("daemon_shutting_down"),
                "daemon is shutting down",
            ));
        }
        let at = (self.clock)();
        let appended = self
            .store
            .append_next_batch(run_id, at, vec![(actor, body)])
            .map_err(crate::engine::store_error_to_protocol)?;
        if appended.is_none() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        let sink = self.run_event_sink.lock().ok().and_then(|g| g.clone());
        if let Some(f) = sink {
            f(run_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::DocumentKind;
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::{NodePath, OutputName, Seq, Timestamp};

    #[test]
    fn replacement_tasks_cannot_inherit_waivers_or_late_replies_for_reused_ids() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let owner = NodePath::parse("implement").unwrap();
        let workflow = yunta_domain::workflow::parse_workflow(
            r#"version: 1
defaults: {runner: worker, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  proofs: {kind: agent, after: [plan], prompt: Prove, outputs: {checks: spec}}
  implement: {kind: tasks, plan: nodes.plan.tasks, spec: nodes.proofs.checks, prompt: Work}
"#,
        )
        .unwrap();
        let config = yunta_domain::config::parse_single_config(
            "version: 1\nrunners: {worker: {provider: claude}}\n",
        )
        .unwrap();
        let checked =
            yunta_domain::check::check_workflow(workflow, &config, &Default::default()).unwrap();
        let evidence = |events: &[Event]| criterion_evidence(events, &checked, &owner);
        let open = EventBody::DecisionOpened {
            decision: DecisionId::example(),
            decision_kind: DecisionKind::Contest,
            node: NodePath::parse("implement").unwrap(),
            menu: Vec::new(),
            commit: None,
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
        };
        let replace = EventBody::DocumentAccepted {
            node: NodePath::parse("plan").unwrap(),
            visit: 2,
            output: OutputName::parse("tasks").unwrap(),
            doc_kind: DocumentKind::Tasks,
            digest: Digest::example(),
            session: None,
        };
        let reply = EventBody::ContestResolved {
            decision: DecisionId::example(),
            accepted_criterion: Some("task:edit:c1".into()),
        };
        let mut task = yunta_domain::document::TasksDocument::example()
            .tasks
            .remove(0);
        task.id = yunta_domain::id::TaskId::parse("edit").unwrap();
        task.criteria.extend(task.criteria.clone());
        let base = event(
            2,
            EventBody::DecisionResolved {
                decision: DecisionId::example(),
                option: yunta_domain::id::OptionId::parse("approve_base").unwrap(),
                text: None,
                how: yunta_domain::event::DecisionResolutionHow::Person,
                checked_revision: None,
            },
        );
        let approved = [event(1, open.clone()), base, event(3, reply.clone())];
        assert!(evidence(&approved).waived.is_empty());
        let required: Vec<_> = tasks::task_base_criteria(&task, &evidence(&approved).waived_proofs)
            .map(|(id, _)| id)
            .collect();
        assert_eq!(required, ["task:edit:c2"]);

        let publish = EventBody::NodeFinished {
            node: NodePath::parse("plan").unwrap(),
            visit: 2,
            outputs: BTreeMap::from([(
                OutputName::parse("tasks").unwrap(),
                serde_json::json!({"digest": Digest::example()}),
            )]),
        };
        let mut events = vec![event(1, open.clone()), event(2, reply.clone())];
        assert!(evidence(&events).waived.contains("task:edit:c1"));
        events.push(event(3, replace.clone()));
        assert!(evidence(&events).waived.contains("task:edit:c1"));
        let mut proof_only = approved.to_vec();
        proof_only.push(event(4, replace.clone()));
        assert!(evidence(&proof_only).waived_proofs.contains("task:edit:c1"));
        events.push(event(4, publish.clone()));
        assert!(evidence(&events).waived.is_empty());
        assert!(evidence(&events).waived_proofs.is_empty());
        let mut spec_events = vec![
            event(1, open.clone()),
            event(
                2,
                EventBody::ContestResolved {
                    decision: DecisionId::example(),
                    accepted_criterion: Some("spec:edit:t1".into()),
                },
            ),
            event(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("proofs").unwrap(),
                    visit: 2,
                    output: OutputName::parse("checks").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: Digest::example(),
                    session: None,
                },
            ),
        ];
        assert!(evidence(&spec_events).waived.contains("spec:edit:t1"));
        spec_events.push(event(
            4,
            EventBody::NodeFinished {
                node: NodePath::parse("proofs").unwrap(),
                visit: 2,
                outputs: BTreeMap::from([(
                    OutputName::parse("checks").unwrap(),
                    serde_json::json!(Digest::example()),
                )]),
            },
        ));
        assert!(evidence(&spec_events).waived.is_empty());

        let late = [
            event(1, open),
            event(2, replace),
            event(3, publish),
            event(4, reply),
        ];
        assert!(evidence(&late).waived.is_empty());
    }
}
