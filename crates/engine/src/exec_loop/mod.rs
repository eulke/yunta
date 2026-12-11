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

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use yunta_domain::event::{Actor, Event, EventBody};
use yunta_domain::id::{DecisionId, Digest, FindingId, RunId, Seq};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::views::VoiceMessage;
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{ProviderRuntime, SessionControl};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::sqlite::SqliteStore;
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

/// Default timeout in seconds for a single confined command or judgment check.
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

/// Collects all criterion identifiers accepted as deviations via `ContestResolved`.
pub(crate) fn collect_accepted_contested_criteria(events: &[Event]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for ev in events {
        if let EventBody::ContestResolved {
            accepted_criterion: Some(crit),
            ..
        } = &ev.body
        {
            out.insert(crit.clone());
        }
    }
    out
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
/// into an ordered inbox consumed strictly at turn boundaries without racing active turns.
#[derive(Clone)]
pub(crate) struct LiveSessionHandle {
    pub(crate) control: Arc<dyn SessionControl>,
    pub(crate) steer_inbox: Arc<Mutex<VecDeque<(String, Digest, bool)>>>,
}

/// Drives a list of futures to completion concurrently while preserving original input order.
pub(crate) async fn join_all_concurrent<F>(futs: Vec<F>) -> Vec<F::Output>
where
    F: std::future::Future,
{
    let mut slots: Vec<Option<std::pin::Pin<Box<F>>>> =
        futs.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut results: Vec<Option<F::Output>> = (0..slots.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut all_done = true;
        for (slot, out) in slots.iter_mut().zip(results.iter_mut()) {
            if let Some(fut) = slot.as_mut() {
                match fut.as_mut().poll(cx) {
                    std::task::Poll::Ready(val) => {
                        *out = Some(val);
                        *slot = None;
                    }
                    std::task::Poll::Pending => {
                        all_done = false;
                    }
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results.into_iter().flatten().collect()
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
    pub data_dir: PathBuf,
    pub store: Arc<Mutex<SqliteStore>>,
    pub blobs: Arc<LocalBlobStore>,
    pub active_policy: Arc<Mutex<Option<yunta_domain::policy::OrgPolicy>>>,
    pub workspace: WorkspaceManager,
    pub clock: Clock,
    pub id_counter: Arc<Mutex<u128>>,
    pub run_event_sink: Arc<Mutex<Option<RunEventSink>>>,
    pub external_sandbox: bool,
}

impl EngineRuntimeHandle {
    /// Builds a [`yunta_sandbox::env::SecretRedactor`] carrying active organization redaction patterns.
    #[must_use]
    pub fn active_redactor(&self) -> yunta_sandbox::env::SecretRedactor {
        let patterns = self
            .active_policy
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.redaction_patterns.clone()))
            .unwrap_or_default();
        yunta_sandbox::env::SecretRedactor::with_patterns(Vec::new(), &patterns)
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
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Internal, Some("lock"), "store lock poisoned")
            })?
            .events_for_run(run_id)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("store"), e.to_string()))
    }

    /// Appends `body` as the next sequential event on `run_id`.
    pub fn append_next_event(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
    ) -> Result<(), ProtocolError> {
        {
            let store = self.store.lock().map_err(|_| {
                ProtocolError::new(ErrorCode::Internal, Some("lock"), "store lock poisoned")
            })?;
            let existing = store.events_for_run(run_id).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("store"), e.to_string())
            })?;
            let next_n = existing.last().map_or(1, |e| e.seq.get() + 1);
            let seq = Seq::new(next_n)
                .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("seq"), e.to_string()))?;
            let ev = Event {
                run: run_id.clone(),
                seq,
                at: (self.clock)(),
                actor,
                body,
            };
            store.append(&ev).map_err(|e| {
                ProtocolError::new(ErrorCode::Internal, Some("store"), e.to_string())
            })?;
        }
        let sink = self.run_event_sink.lock().ok().and_then(|g| g.clone());
        if let Some(f) = sink {
            f(run_id);
        }
        Ok(())
    }
}
