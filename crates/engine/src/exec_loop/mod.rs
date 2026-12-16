//! Real execution loop modules driving `Engine::drive_run`.
//!
//! Splits confinement/proxy setup (`confinement`), workspace/command/delivery judgment
//! (`judge`), prompt compilation & handover (`prompt`), closing judgment (`closing`),
//! parallel task execution (`tasks`), and core agent sessions (`session`) into cohesive units.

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

/// Accepted contested criterion deviations scoped by originating workflow frame and plan digest
/// so a waiver approved in one sub-workflow plan never waives an identically named criterion
/// in an unrelated sibling plan, while preserving waivers across same-digest re-exports.
#[derive(Debug, Default, Clone)]
pub(crate) struct AcceptedContests {
    entries: BTreeSet<(
        Option<yunta_domain::id::NodePath>,
        Option<yunta_domain::id::Digest>,
        String,
    )>,
}

impl AcceptedContests {
    /// Returns `true` when `crit_id` was explicitly waived for `plan_digest` (or for the
    /// same `scope` before a plan digest was bound).
    pub(crate) fn is_accepted_for_plan(
        &self,
        plan_digest: Option<&yunta_domain::id::Digest>,
        scope: Option<&yunta_domain::id::NodePath>,
        crit_id: &str,
    ) -> bool {
        match plan_digest {
            Some(pd) => self.entries.iter().any(|(s, d, c)| {
                c == crit_id && (d.as_ref() == Some(pd) || (d.is_none() && s.as_ref() == scope))
            }),
            None => self
                .entries
                .iter()
                .any(|(s, _, c)| c == crit_id && s.as_ref() == scope),
        }
    }

    /// Returns `true` when `crit_id` is accepted in any active plan/scope.
    #[cfg(test)]
    pub(crate) fn contains(&self, crit_id: &str) -> bool {
        self.entries.iter().any(|(_, _, c)| c == crit_id)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Collects all criterion identifiers accepted as deviations via `ContestResolved`,
/// scoped by originating plan digest and workflow frame.
pub(crate) fn collect_accepted_contested_criteria(events: &[Event]) -> AcceptedContests {
    let mut entries: BTreeSet<(
        Option<yunta_domain::id::NodePath>,
        Option<yunta_domain::id::Digest>,
        String,
    )> = BTreeSet::new();
    let mut open: BTreeMap<
        yunta_domain::id::DecisionId,
        (
            Option<yunta_domain::id::NodePath>,
            Option<yunta_domain::id::Digest>,
        ),
    > = BTreeMap::new();
    let mut tasks_by_producer: BTreeMap<
        (yunta_domain::id::NodePath, yunta_domain::id::OutputName),
        yunta_domain::id::Digest,
    > = BTreeMap::new();
    let mut specs_by_producer: BTreeMap<
        (yunta_domain::id::NodePath, yunta_domain::id::OutputName),
        yunta_domain::id::Digest,
    > = BTreeMap::new();
    let mut latest_plan_by_scope: BTreeMap<
        Option<yunta_domain::id::NodePath>,
        yunta_domain::id::Digest,
    > = BTreeMap::new();

    for ev in events {
        match &ev.body {
            EventBody::CallEntered {
                node: call_node,
                input_documents,
                ..
            } => {
                tasks_by_producer
                    .retain(|(p, _), _| p != call_node && p.strip_prefix(call_node).is_none());
                specs_by_producer
                    .retain(|(p, _), _| p != call_node && p.strip_prefix(call_node).is_none());
                latest_plan_by_scope.retain(|scope, _| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                });
                open.retain(|_, (scope, _)| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                });
                for doc_ref in input_documents.values() {
                    if doc_ref.doc_kind == yunta_domain::document::DocumentKind::Tasks {
                        latest_plan_by_scope
                            .insert(Some(call_node.clone()), doc_ref.digest.clone());
                    }
                }
                entries.retain(|(scope, pd, _)| {
                    let in_reentered = scope
                        .as_ref()
                        .is_some_and(|s| s == call_node || s.strip_prefix(call_node).is_some());
                    if !in_reentered {
                        return true;
                    }
                    pd.as_ref().is_some_and(|d| {
                        tasks_by_producer.values().any(|ad| ad == d)
                            || latest_plan_by_scope.values().any(|ad| ad == d)
                    })
                });
            }
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: yunta_domain::document::DocumentKind::Tasks,
                digest,
                ..
            } => {
                let scope = node.parent();
                let is_reexport = tasks_by_producer.values().any(|d| d == digest);
                let prev = tasks_by_producer.insert((node.clone(), output.clone()), digest.clone());
                latest_plan_by_scope.insert(scope.clone(), digest.clone());
                if !is_reexport {
                    if let Some(old) = prev {
                        if old != *digest && !tasks_by_producer.values().any(|d| d == &old) {
                            entries.retain(|(_, pd, _)| pd.as_ref() != Some(&old));
                            open.retain(|_, (_, pd)| pd.as_ref() != Some(&old));
                        }
                    }
                    // Also invalidate any pre-plan (digest-less) waivers/open contests in the same scope.
                    entries.retain(|(s, pd, _)| !(s == &scope && pd.is_none()));
                    open.retain(|_, (s, pd)| !(s == &scope && pd.is_none()));
                }
            }
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: yunta_domain::document::DocumentKind::Spec,
                digest,
                ..
            } => {
                let scope = node.parent();
                let is_reexport = specs_by_producer.values().any(|d| d == digest);
                specs_by_producer.insert((node.clone(), output.clone()), digest.clone());
                if !is_reexport {
                    let scope_plan = latest_plan_by_scope.get(&scope).cloned();
                    entries.retain(|(s, pd, crit)| {
                        !(crit.starts_with("spec:")
                            && s == &scope
                            && (pd.is_none() || *pd == scope_plan))
                    });
                    open.retain(|_, (s, pd)| !(s == &scope && (pd.is_none() || *pd == scope_plan)));
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind: yunta_domain::event::DecisionKind::Contest,
                node,
                ..
            } => {
                let scope = node.parent();
                let plan_digest = latest_plan_by_scope.get(&scope).cloned();
                open.insert(decision.clone(), (scope, plan_digest));
            }
            _ => {}
        }
        if let EventBody::ContestResolved {
            accepted_criterion: Some(crit),
            decision,
        } = &ev.body
        {
            if let Some((scope, pd)) = open.remove(decision) {
                entries.insert((scope, pd, crit.clone()));
            } else if !(crit.starts_with("task:") || crit.starts_with("spec:")) {
                entries.insert((None, None, crit.clone()));
            }
        }
    }
    AcceptedContests { entries }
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
        let task_scopes: BTreeSet<String> = task
            .scope
            .iter()
            .map(|p| p.trim().trim_start_matches("./").to_string())
            .collect();
        return run_approved
            .into_iter()
            .filter(|p| task_scopes.contains(p))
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
            output: OutputName::example(),
            doc_kind: DocumentKind::Tasks,
            digest: Digest::example(),
            session: None,
        };
        let reply = EventBody::ContestResolved {
            decision: DecisionId::example(),
            accepted_criterion: Some("task:edit:c1".into()),
        };
        let mut events = vec![event(1, open.clone()), event(2, reply.clone())];
        assert!(collect_accepted_contested_criteria(&events).contains("task:edit:c1"));
        events.push(event(3, replace.clone()));
        assert!(collect_accepted_contested_criteria(&events).is_empty());
        let late = [event(1, open), event(2, replace), event(3, reply)];
        assert!(collect_accepted_contested_criteria(&late).is_empty());
    }

    #[test]
    fn sibling_plan_contests_stay_isolated_across_reexports_and_replacements() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let d1 = Digest::of_bytes(b"plan-a");
        let d2 = Digest::of_bytes(b"plan-b");
        let d2_rev = Digest::of_bytes(b"plan-b-revised");
        let dec1 = DecisionId::example();
        let events = vec![
            event(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a/plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d1.clone(),
                    session: None,
                },
            ),
            event(
                2,
                EventBody::DecisionOpened {
                    decision: dec1.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("call-a/impl").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                },
            ),
            event(
                3,
                EventBody::ContestResolved {
                    decision: dec1,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
            // Re-exporting plan A onto parent preserves plan A's waiver.
            event(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("plan").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d1.clone(),
                    session: None,
                },
            ),
            // Sibling call-b accepts plan B and later revises it; neither waives B nor drops A.
            event(
                5,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-b/plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d2.clone(),
                    session: None,
                },
            ),
            event(
                6,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-b/plan").unwrap(),
                    visit: 2,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d2_rev.clone(),
                    session: None,
                },
            ),
        ];
        let accepted = collect_accepted_contested_criteria(&events);
        let scope_a = NodePath::parse("call-a").unwrap();
        let scope_b = NodePath::parse("call-b").unwrap();
        assert!(accepted.is_accepted_for_plan(Some(&d1), Some(&scope_a), "task:edit:c1"));
        assert!(!accepted.is_accepted_for_plan(Some(&d2), Some(&scope_b), "task:edit:c1"));
        assert!(!accepted.is_accepted_for_plan(Some(&d2_rev), Some(&scope_b), "task:edit:c1"));
    }
}
