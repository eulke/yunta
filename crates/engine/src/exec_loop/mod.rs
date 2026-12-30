//! Real execution loop modules driving `Engine::drive_run`.
//!
//! Shares live run spend and admission estimates (`budget`) across sessions.

pub(crate) mod budget;
pub mod closing;
pub mod confinement;
mod cut;
pub mod gateway;
mod integration;
pub mod judge;
mod own_plan;
mod pr_settings;
pub mod prompt;
pub mod session;
pub(crate) mod session_policy;
pub(crate) mod steps;
pub mod tasks;
mod tool_calls;
pub(crate) mod witness;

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
use yunta_workspace::manager::WorktreeManager;

use crate::engine::{refuse_while_shutting_down, Clock};

/// Maximum blob size stored for receipts, outputs, and tool payloads (4 MiB).
pub(crate) const MAX_STORED_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum inline byte budget captured per command or judgment verdict before truncation (8 KiB).
pub(crate) const DEFAULT_INLINE_LIMIT_BYTES: usize = 8 * 1024;

/// Fallback epoch milliseconds used when a monotonic clock timestamp cannot convert to `u64`.
pub(crate) const FALLBACK_EPOCH_MS: u64 = 1_700_000_000_000;

/// Returns the effective inline tool/command output byte ceiling from `config.limits.tool_output_inline`,
/// falling back to [`DEFAULT_INLINE_LIMIT_BYTES`] only when unset (`0`).
pub(crate) fn effective_inline_limit(config: &yunta_domain::config::RunConfig) -> usize {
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

/// Explicit lineage provenance for a document reference.
/// Distinguishes an exact originating `DocumentAccepted` sequence (`Exact`), a historical
/// origin-less reference whose digest had no conflicting siblings (`UniqueHistorical`), and an
/// ambiguous origin-less reference with multiple independent byte-identical sibling origins
/// (`Ambiguous`). Never overloads `None` across wildcard and ambiguous states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DocLineage {
    Exact(u64),
    UniqueHistorical,
    Ambiguous,
}

impl DocLineage {
    /// Returns the exact originating sequence when known, or `None` for historical/ambiguous entries.
    pub(crate) fn origin_seq(self) -> Option<u64> {
        match self {
            Self::Exact(seq) => Some(seq),
            Self::UniqueHistorical | Self::Ambiguous => None,
        }
    }

    /// Converts an optional exact origin sequence into `Exact` or `UniqueHistorical`.
    pub(crate) fn from_opt_origin(origin: Option<u64>) -> Self {
        match origin {
            Some(seq) => Self::Exact(seq),
            None => Self::UniqueHistorical,
        }
    }
}

/// Content digest paired with explicit [`DocLineage`] provenance.
pub(crate) type DocLineageId = (yunta_domain::id::Digest, DocLineage);

/// Canonical document lineage identity: content digest plus originating `DocumentAccepted`
/// sequence number (`None` only for historical events predating `origin_seq`). Genuine
/// re-exports and forwarded call inputs share the same `(digest, origin_seq)`, whereas
/// independent sibling producers emitting byte-identical documents have distinct `origin_seq`.
pub(crate) type DocIdentity = (yunta_domain::id::Digest, Option<u64>);

/// Returns `true` when `recorded` matches `(expected_digest, expected_origin)`, requiring exact
/// `origin_seq` equality whenever both sides carry lineage metadata.
pub(crate) fn doc_identity_matches(
    expected_digest: &yunta_domain::id::Digest,
    expected_origin: Option<u64>,
    recorded: &DocIdentity,
) -> bool {
    &recorded.0 == expected_digest
        && match (expected_origin, recorded.1) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

/// Returns `true` when `recorded` authorizes a criterion waiver for
/// `(expected_digest, expected_lineage)` given `active_origin_count` distinct live origins for
/// `expected_digest`. Ambiguous lineages never authorize any waiver, and `UniqueHistorical`
/// authorizes only while at most one distinct origin exists for that digest.
pub(crate) fn doc_lineage_authorizes(
    expected_digest: &yunta_domain::id::Digest,
    expected_lineage: DocLineage,
    recorded: &DocLineageId,
    active_origin_count: usize,
) -> bool {
    if &recorded.0 != expected_digest {
        return false;
    }
    match (expected_lineage, recorded.1) {
        (DocLineage::Ambiguous, _) | (_, DocLineage::Ambiguous) => false,
        (DocLineage::Exact(a), DocLineage::Exact(b)) => a == b,
        (DocLineage::Exact(_), DocLineage::UniqueHistorical)
        | (DocLineage::UniqueHistorical, DocLineage::Exact(_))
        | (DocLineage::UniqueHistorical, DocLineage::UniqueHistorical) => active_origin_count <= 1,
    }
}

/// Returns `true` when a tracked `DocLineageId` remains alive under the surviving producer map.
pub(crate) fn doc_lineage_alive<'a>(
    id: &DocLineageId,
    producers: impl Iterator<Item = &'a DocIdentity>,
) -> bool {
    match id.1 {
        DocLineage::Exact(orig) => producers
            .into_iter()
            .any(|(d, po)| d == &id.0 && *po == Some(orig)),
        DocLineage::UniqueHistorical | DocLineage::Ambiguous => {
            producers.into_iter().any(|(d, _)| d == &id.0)
        }
    }
}

type AcceptedContestEntry = (
    Option<yunta_domain::id::NodePath>,
    Option<DocLineageId>,
    Option<DocLineageId>,
    String,
);

type OpenContestEntry = (
    Option<yunta_domain::id::NodePath>,
    Option<DocLineageId>,
    Option<DocLineageId>,
    Option<String>,
);

/// Accepted contested criterion deviations scoped by originating workflow frame, bound plan
/// lineage `(digest, DocLineage)`, and (for `spec:` criteria) bound spec lineage so a waiver
/// approved in one plan or spec never waives an identically named criterion in an unrelated
/// (even byte-identical) sibling plan/spec, while preserving waivers across genuine re-exports
/// and forwarded inputs.
#[derive(Debug, Default, Clone)]
pub(crate) struct AcceptedContests {
    entries: BTreeSet<AcceptedContestEntry>,
    active_plan_origin_counts: BTreeMap<yunta_domain::id::Digest, usize>,
    active_spec_origin_counts: BTreeMap<yunta_domain::id::Digest, usize>,
}

impl AcceptedContests {
    /// Returns `true` when `crit_id` was explicitly waived for `(plan_digest, plan_lineage)` and
    /// `(spec_digest, spec_lineage)`.
    pub(crate) fn is_accepted_for_lineage(
        &self,
        plan: Option<(&yunta_domain::id::Digest, DocLineage)>,
        spec: Option<(&yunta_domain::id::Digest, DocLineage)>,
        scope: Option<&yunta_domain::id::NodePath>,
        crit_id: &str,
    ) -> bool {
        let is_task = crit_id.starts_with("task:");
        let is_spec = crit_id.starts_with("spec:");
        if !is_task && !is_spec {
            // Node-level criteria (e.g. `sub/worker:c1`) are scoped strictly to their
            // owning workflow frame and invocation, never bound to a parent plan digest.
            return self.entries.iter().any(|(s, d, sd, c)| {
                c == crit_id && d.is_none() && sd.is_none() && s.as_ref() == scope
            });
        }
        let spec_matches = |recorded_spec: Option<&DocLineageId>,
                            recorded_scope: Option<&yunta_domain::id::NodePath>|
         -> bool {
            if !is_spec {
                return true;
            }
            match (spec, recorded_spec) {
                (Some((expected, expected_lin)), Some(actual)) => {
                    let count = self
                        .active_spec_origin_counts
                        .get(expected)
                        .copied()
                        .unwrap_or(0);
                    doc_lineage_authorizes(expected, expected_lin, actual, count)
                }
                (Some(_), None) => recorded_scope == scope,
                (None, Some(_)) => false,
                (None, None) => recorded_scope == scope,
            }
        };
        match plan {
            Some((pd, plan_lin)) => {
                let count = self.active_plan_origin_counts.get(pd).copied().unwrap_or(0);
                self.entries.iter().any(|(s, d, sd, c)| {
                    let plan_ok = match d {
                        Some(actual) => doc_lineage_authorizes(pd, plan_lin, actual, count),
                        None => s.as_ref() == scope,
                    };
                    c == crit_id && plan_ok && spec_matches(sd.as_ref(), s.as_ref())
                })
            }
            None => self.entries.iter().any(|(s, d, sd, c)| {
                c == crit_id
                    && d.is_none()
                    && s.as_ref() == scope
                    && spec_matches(sd.as_ref(), s.as_ref())
            }),
        }
    }

    /// Returns `true` when `crit_id` was explicitly waived for `(plan_digest, plan_origin)` and
    /// `(spec_digest, spec_origin)` (falling back to same-scope digest-less entries only when no
    /// digest was recorded).
    pub(crate) fn is_accepted_for_plan(
        &self,
        plan_digest: Option<&yunta_domain::id::Digest>,
        plan_origin: Option<u64>,
        spec_digest: Option<&yunta_domain::id::Digest>,
        spec_origin: Option<u64>,
        scope: Option<&yunta_domain::id::NodePath>,
        crit_id: &str,
    ) -> bool {
        self.is_accepted_for_lineage(
            plan_digest.map(|d| (d, DocLineage::from_opt_origin(plan_origin))),
            spec_digest.map(|d| (d, DocLineage::from_opt_origin(spec_origin))),
            scope,
            crit_id,
        )
    }
}

/// Infers explicit [`DocLineage`] for a historical pre-origin document reference (`origin == None`).
/// Prefers an exact `(digest, source_session)` producer match when unique; otherwise accepts a
/// digest-only match ONLY when exactly one distinct surviving origin exists across active producers.
/// Returns `DocLineage::Ambiguous` when multiple independent byte-identical sibling producers hold
/// the digest so an ambiguous reference never authorizes waivers or attaches closures by order,
/// and `DocLineage::UniqueHistorical` when no live producer holds the digest yet.
pub(crate) fn infer_historical_doc_lineage<'a>(
    digest: &yunta_domain::id::Digest,
    source_session: Option<&yunta_domain::id::SessionId>,
    producers: impl Iterator<Item = (&'a DocIdentity, Option<&'a yunta_domain::id::SessionId>)> + Clone,
) -> DocLineage {
    if let Some(sid) = source_session {
        let mut session_origins: BTreeSet<u64> = BTreeSet::new();
        for ((d, orig), psid) in producers.clone() {
            if d == digest && psid == Some(sid) {
                if let Some(o) = orig {
                    session_origins.insert(*o);
                }
            }
        }
        if session_origins.len() == 1 {
            return DocLineage::Exact(session_origins.into_iter().next().unwrap_or(0));
        }
    }
    let mut digest_origins: BTreeSet<u64> = BTreeSet::new();
    for ((d, orig), _) in producers {
        if d == digest {
            if let Some(o) = orig {
                digest_origins.insert(*o);
            }
        }
    }
    match digest_origins.len() {
        0 => DocLineage::UniqueHistorical,
        1 => DocLineage::Exact(digest_origins.into_iter().next().unwrap_or(0)),
        _ => DocLineage::Ambiguous,
    }
}

/// Infers explicit [`DocLineage`] for a historical pre-origin document reference in `scope`.
/// Inspects every live lineage for `digest` visible in `scope`:
/// - all live producers whose owning frame (`node.parent()`) equals `scope`
/// - all live forwarded `CallInputDocument` bindings in `scope`
///
/// Returns `DocLineage::Ambiguous` whenever `scope` holds `> 1` distinct live origin or any
/// `Ambiguous` forwarded input for `digest` so sibling producers or multi-input calls never
/// promote ambiguous references by iteration order. Falls back to global
/// [`infer_historical_doc_lineage`] only when `scope` has zero visible entries for `digest`.
pub(crate) fn infer_scoped_historical_doc_lineage<'a>(
    digest: &yunta_domain::id::Digest,
    scope: Option<&yunta_domain::id::NodePath>,
    source_session: Option<&yunta_domain::id::SessionId>,
    producers: impl Iterator<
            Item = (
                &'a yunta_domain::id::NodePath,
                &'a DocIdentity,
                Option<&'a yunta_domain::id::SessionId>,
            ),
        > + Clone,
    call_inputs_in_scope: impl Iterator<Item = &'a DocLineageId>,
) -> DocLineage {
    if let Some(sid) = source_session {
        let mut session_origins: BTreeSet<u64> = BTreeSet::new();
        for (_, (d, orig), psid) in producers.clone() {
            if d == digest && psid == Some(sid) {
                if let Some(o) = orig {
                    session_origins.insert(*o);
                }
            }
        }
        if session_origins.len() == 1 {
            return DocLineage::Exact(session_origins.into_iter().next().unwrap_or(0));
        }
    }

    let mut scoped_origins: BTreeSet<u64> = BTreeSet::new();
    let mut saw_scoped_any = false;
    let mut saw_scoped_ambiguous = false;
    for (pnode, (d, orig), _) in producers.clone() {
        if d == digest && pnode.parent().as_ref() == scope {
            saw_scoped_any = true;
            if let Some(o) = orig {
                scoped_origins.insert(*o);
            }
        }
    }
    for (d, lin) in call_inputs_in_scope {
        if d == digest {
            saw_scoped_any = true;
            match lin {
                DocLineage::Exact(o) => {
                    scoped_origins.insert(*o);
                }
                DocLineage::Ambiguous => {
                    saw_scoped_ambiguous = true;
                }
                DocLineage::UniqueHistorical => {}
            }
        }
    }
    if saw_scoped_ambiguous || scoped_origins.len() > 1 {
        return DocLineage::Ambiguous;
    }
    if scoped_origins.len() == 1 {
        return DocLineage::Exact(scoped_origins.into_iter().next().unwrap_or(0));
    }
    if saw_scoped_any {
        return DocLineage::UniqueHistorical;
    }

    infer_historical_doc_lineage(digest, None, producers.map(|(_, id, sess)| (id, sess)))
}

/// Returns `true` when `target` belongs to the outgoing `old` lineage and should be evicted:
/// exact origin matches always evict, while non-exact historical/ambiguous entries evict only
/// when no surviving producer still holds `old.0`.
pub(crate) fn doc_lineage_evicted_by_replacement(
    old: &DocIdentity,
    target: &DocLineageId,
    digest_still_alive: bool,
) -> bool {
    if target.0 != old.0 {
        return false;
    }
    match (old.1, target.1) {
        (Some(a), DocLineage::Exact(b)) => a == b,
        _ => !digest_still_alive,
    }
}

/// Counts distinct live originating sequences per digest across `producers`.
pub(crate) fn count_distinct_origins_by_digest<'a>(
    producers: impl Iterator<Item = &'a DocIdentity>,
) -> BTreeMap<yunta_domain::id::Digest, usize> {
    let mut origins_by_digest: BTreeMap<yunta_domain::id::Digest, BTreeSet<Option<u64>>> =
        BTreeMap::new();
    for (d, orig) in producers {
        origins_by_digest
            .entry(d.clone())
            .or_default()
            .insert(*orig);
    }
    origins_by_digest
        .into_iter()
        .map(|(d, set)| (d, set.len()))
        .collect()
}

/// Collects all criterion identifiers accepted as deviations via `ContestResolved`,
/// scoped by exact recorded `(plan_digest, plan_lineage)` / `(spec_digest, spec_lineage)`
/// provenance and workflow frame.
pub(crate) fn collect_accepted_contested_criteria(events: &[Event]) -> AcceptedContests {
    let mut entries: BTreeSet<AcceptedContestEntry> = BTreeSet::new();
    let mut contest_bindings: BTreeMap<
        yunta_domain::id::DecisionId,
        (Option<DocLineageId>, Option<DocLineageId>, String),
    > = BTreeMap::new();
    let mut open: BTreeMap<yunta_domain::id::DecisionId, OpenContestEntry> = BTreeMap::new();
    let mut tasks_by_producer: BTreeMap<
        (yunta_domain::id::NodePath, yunta_domain::id::OutputName),
        (DocIdentity, Option<yunta_domain::id::SessionId>),
    > = BTreeMap::new();
    let mut specs_by_producer: BTreeMap<
        (yunta_domain::id::NodePath, yunta_domain::id::OutputName),
        (DocIdentity, Option<yunta_domain::id::SessionId>),
    > = BTreeMap::new();
    let mut latest_plan_by_scope: BTreeMap<Option<yunta_domain::id::NodePath>, DocLineageId> =
        BTreeMap::new();
    let mut latest_spec_by_scope: BTreeMap<Option<yunta_domain::id::NodePath>, DocLineageId> =
        BTreeMap::new();
    let mut call_input_plans_by_scope: BTreeMap<yunta_domain::id::NodePath, Vec<DocLineageId>> =
        BTreeMap::new();
    let mut call_input_specs_by_scope: BTreeMap<yunta_domain::id::NodePath, Vec<DocLineageId>> =
        BTreeMap::new();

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
                latest_spec_by_scope.retain(|scope, _| {
                    scope
                        .as_ref()
                        .is_none_or(|s| s != call_node && s.strip_prefix(call_node).is_none())
                });
                call_input_plans_by_scope
                    .retain(|s, _| s != call_node && s.strip_prefix(call_node).is_none());
                call_input_specs_by_scope
                    .retain(|s, _| s != call_node && s.strip_prefix(call_node).is_none());
                let mut call_plan_inputs: Vec<DocLineageId> = Vec::new();
                let mut call_spec_inputs: Vec<DocLineageId> = Vec::new();
                for doc_ref in input_documents.values() {
                    let resolved_lineage = match doc_ref.origin_seq {
                        Some(orig) => DocLineage::Exact(orig),
                        None => match doc_ref.doc_kind {
                            yunta_domain::document::DocumentKind::Tasks => {
                                infer_historical_doc_lineage(
                                    &doc_ref.digest,
                                    doc_ref.source_session.as_ref(),
                                    tasks_by_producer
                                        .values()
                                        .map(|(id, sess)| (id, sess.as_ref())),
                                )
                            }
                            yunta_domain::document::DocumentKind::Spec => {
                                infer_historical_doc_lineage(
                                    &doc_ref.digest,
                                    doc_ref.source_session.as_ref(),
                                    specs_by_producer
                                        .values()
                                        .map(|(id, sess)| (id, sess.as_ref())),
                                )
                            }
                            _ => DocLineage::UniqueHistorical,
                        },
                    };
                    let id = (doc_ref.digest.clone(), resolved_lineage);
                    match doc_ref.doc_kind {
                        yunta_domain::document::DocumentKind::Tasks => {
                            call_plan_inputs.push(id);
                        }
                        yunta_domain::document::DocumentKind::Spec => {
                            call_spec_inputs.push(id);
                        }
                        _ => {}
                    }
                }
                // Record all forwarded inputs for this call scope so multiple byte-identical
                // inputs preserve ambiguity rather than overwriting by map iteration order.
                if let Some((last_d, _)) = call_plan_inputs.last() {
                    let lin = infer_scoped_historical_doc_lineage(
                        last_d,
                        Some(call_node),
                        None,
                        tasks_by_producer
                            .iter()
                            .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                        call_plan_inputs.iter(),
                    );
                    latest_plan_by_scope.insert(Some(call_node.clone()), (last_d.clone(), lin));
                }
                if let Some((last_d, _)) = call_spec_inputs.last() {
                    let lin = infer_scoped_historical_doc_lineage(
                        last_d,
                        Some(call_node),
                        None,
                        specs_by_producer
                            .iter()
                            .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                        call_spec_inputs.iter(),
                    );
                    latest_spec_by_scope.insert(Some(call_node.clone()), (last_d.clone(), lin));
                }
                if !call_plan_inputs.is_empty() {
                    call_input_plans_by_scope.insert(call_node.clone(), call_plan_inputs);
                }
                if !call_spec_inputs.is_empty() {
                    call_input_specs_by_scope.insert(call_node.clone(), call_spec_inputs);
                }
                // Every verified `CallInputDocument` originates from an ancestor `DocumentAccepted`,
                // so producer maps are the single canonical source of truth for document liveness.
                let plan_alive = |id: &DocLineageId| -> bool {
                    doc_lineage_alive(id, tasks_by_producer.values().map(|(ad, _)| ad))
                };
                let spec_alive = |id: &DocLineageId| -> bool {
                    doc_lineage_alive(id, specs_by_producer.values().map(|(ad, _)| ad))
                };
                // Drop dangling parent-scope latest entries and forwarded inputs whose producer was evicted.
                latest_plan_by_scope.retain(|_, id| plan_alive(id));
                latest_spec_by_scope.retain(|_, id| spec_alive(id));
                for inputs in call_input_plans_by_scope.values_mut() {
                    inputs.retain(plan_alive);
                }
                call_input_plans_by_scope.retain(|_, v| !v.is_empty());
                for inputs in call_input_specs_by_scope.values_mut() {
                    inputs.retain(spec_alive);
                }
                call_input_specs_by_scope.retain(|_, v| !v.is_empty());
                open.retain(|_, (scope, pd, sd, crit)| {
                    let in_reentered = scope
                        .as_ref()
                        .is_some_and(|s| s == call_node || s.strip_prefix(call_node).is_some());
                    if in_reentered {
                        return false;
                    }
                    let is_task_or_spec = crit
                        .as_deref()
                        .is_none_or(|c| c.starts_with("task:") || c.starts_with("spec:"));
                    let is_spec = crit.as_deref().is_none_or(|c| c.starts_with("spec:"));
                    if is_task_or_spec && pd.as_ref().is_some_and(|d| !plan_alive(d)) {
                        return false;
                    }
                    if is_spec && sd.as_ref().is_some_and(|d| !spec_alive(d)) {
                        return false;
                    }
                    true
                });
                entries.retain(|(scope, pd, sd, crit)| {
                    let in_reentered = scope
                        .as_ref()
                        .is_some_and(|s| s == call_node || s.strip_prefix(call_node).is_some());
                    let is_task = crit.starts_with("task:");
                    let is_spec = crit.starts_with("spec:");
                    if in_reentered {
                        // Node-level waivers never survive call re-entry because the called
                        // workflow definition or its criteria may change between visits.
                        if !is_task && !is_spec {
                            return false;
                        }
                        if !pd.as_ref().is_some_and(&plan_alive) {
                            return false;
                        }
                        if is_spec && !sd.as_ref().is_some_and(&spec_alive) {
                            return false;
                        }
                        return true;
                    }
                    // Outside the re-entered call, still evict task/spec waivers bound to an
                    // exported document lineage that was just evicted and has no surviving source.
                    if (is_task || is_spec) && pd.as_ref().is_some_and(|d| !plan_alive(d)) {
                        return false;
                    }
                    if is_spec && sd.as_ref().is_some_and(|d| !spec_alive(d)) {
                        return false;
                    }
                    true
                });
            }
            EventBody::CriterionContested {
                decision: Some(dec_id),
                node,
                criterion,
                plan_digest,
                plan_origin,
                plan_session,
                spec_digest,
                spec_origin,
                spec_session,
                ..
            } => {
                let scope = node.parent();
                let scope_plan_inputs = scope
                    .as_ref()
                    .and_then(|cp| call_input_plans_by_scope.get(cp))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let scope_spec_inputs = scope
                    .as_ref()
                    .and_then(|cp| call_input_specs_by_scope.get(cp))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let resolved_plan = plan_digest.as_ref().map(|d| {
                    let lin = match plan_origin {
                        Some(orig) => DocLineage::Exact(*orig),
                        None => infer_scoped_historical_doc_lineage(
                            d,
                            scope.as_ref(),
                            plan_session.as_ref(),
                            tasks_by_producer
                                .iter()
                                .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                            scope_plan_inputs.iter(),
                        ),
                    };
                    (d.clone(), lin)
                });
                let resolved_spec = spec_digest.as_ref().map(|d| {
                    let lin = match spec_origin {
                        Some(orig) => DocLineage::Exact(*orig),
                        None => infer_scoped_historical_doc_lineage(
                            d,
                            scope.as_ref(),
                            spec_session.as_ref(),
                            specs_by_producer
                                .iter()
                                .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                            scope_spec_inputs.iter(),
                        ),
                    };
                    (d.clone(), lin)
                });
                contest_bindings.insert(
                    dec_id.clone(),
                    (resolved_plan, resolved_spec, criterion.clone()),
                );
            }
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: yunta_domain::document::DocumentKind::Tasks,
                digest,
                session,
                origin_seq,
                ..
            } => {
                let scope = node.parent();
                let orig = origin_seq.unwrap_or(ev.seq.get());
                let new_id: DocIdentity = (digest.clone(), Some(orig));
                let new_lin_id: DocLineageId = (digest.clone(), DocLineage::Exact(orig));
                let is_reexport = tasks_by_producer.values().any(|(id, _)| id == &new_id);
                let prev = tasks_by_producer.insert(
                    (node.clone(), output.clone()),
                    (new_id.clone(), session.clone()),
                );
                latest_plan_by_scope.insert(scope.clone(), new_lin_id);
                // Always evict waivers bound to an outgoing lineage when its last producer changes,
                // even when the replacement digest is already live on another producer.
                if let Some((old, _)) = prev {
                    if old != new_id && !tasks_by_producer.values().any(|(id, _)| id == &old) {
                        let digest_still_alive =
                            tasks_by_producer.values().any(|((d, _), _)| d == &old.0);
                        latest_plan_by_scope.retain(|_, id| {
                            !doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                        });
                        for inputs in call_input_plans_by_scope.values_mut() {
                            inputs.retain(|id| {
                                !doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                            });
                        }
                        call_input_plans_by_scope.retain(|_, v| !v.is_empty());
                        entries.retain(|(_, pd, _, crit)| {
                            !((crit.starts_with("task:") || crit.starts_with("spec:"))
                                && pd.as_ref().is_some_and(|id| {
                                    doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                                }))
                        });
                        open.retain(|_, (_, pd, _, crit)| {
                            !(crit
                                .as_deref()
                                .is_none_or(|c| c.starts_with("task:") || c.starts_with("spec:"))
                                && pd.as_ref().is_some_and(|id| {
                                    doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                                }))
                        });
                    }
                }
                if !is_reexport {
                    // Also invalidate any pre-plan (digest-less) task/spec waivers and open
                    // contests in the same scope without disturbing unrelated node-criterion waivers.
                    entries.retain(|(s, pd, _, crit)| {
                        !((crit.starts_with("task:") || crit.starts_with("spec:"))
                            && s == &scope
                            && pd.is_none())
                    });
                    open.retain(|_, (s, pd, _, crit)| {
                        !(crit
                            .as_deref()
                            .is_none_or(|c| c.starts_with("task:") || c.starts_with("spec:"))
                            && s == &scope
                            && pd.is_none())
                    });
                }
            }
            EventBody::DocumentAccepted {
                node,
                output,
                doc_kind: yunta_domain::document::DocumentKind::Spec,
                digest,
                session,
                origin_seq,
                ..
            } => {
                let scope = node.parent();
                let orig = origin_seq.unwrap_or(ev.seq.get());
                let new_id: DocIdentity = (digest.clone(), Some(orig));
                let new_lin_id: DocLineageId = (digest.clone(), DocLineage::Exact(orig));
                let is_reexport = specs_by_producer.values().any(|(id, _)| id == &new_id);
                let prev = specs_by_producer.insert(
                    (node.clone(), output.clone()),
                    (new_id.clone(), session.clone()),
                );
                latest_spec_by_scope.insert(scope.clone(), new_lin_id);
                // Always evict waivers bound to an outgoing spec lineage when its last producer
                // changes, even when the replacement digest is already live on another producer.
                if let Some((old, _)) = prev {
                    if old != new_id && !specs_by_producer.values().any(|(id, _)| id == &old) {
                        let digest_still_alive =
                            specs_by_producer.values().any(|((d, _), _)| d == &old.0);
                        latest_spec_by_scope.retain(|_, id| {
                            !doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                        });
                        for inputs in call_input_specs_by_scope.values_mut() {
                            inputs.retain(|id| {
                                !doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                            });
                        }
                        call_input_specs_by_scope.retain(|_, v| !v.is_empty());
                        entries.retain(|(_, _, sd, crit)| {
                            !(crit.starts_with("spec:")
                                && sd.as_ref().is_some_and(|id| {
                                    doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                                }))
                        });
                        open.retain(|_, (_, _, sd, crit)| {
                            !(crit.as_deref().is_none_or(|c| c.starts_with("spec:"))
                                && sd.as_ref().is_some_and(|id| {
                                    doc_lineage_evicted_by_replacement(&old, id, digest_still_alive)
                                }))
                        });
                    }
                }
                if !is_reexport {
                    entries.retain(|(s, _, sd, crit)| {
                        !(crit.starts_with("spec:") && s == &scope && sd.is_none())
                    });
                    open.retain(|_, (s, _, sd, crit)| {
                        !(crit.as_deref().is_none_or(|c| c.starts_with("spec:"))
                            && s == &scope
                            && sd.is_none())
                    });
                }
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind: yunta_domain::event::DecisionKind::Contest,
                node,
                ..
            } => {
                let scope = node.parent();
                let scope_plan_inputs = scope
                    .as_ref()
                    .and_then(|cp| call_input_plans_by_scope.get(cp))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let scope_spec_inputs = scope
                    .as_ref()
                    .and_then(|cp| call_input_specs_by_scope.get(cp))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let fallback_scoped_plan = || -> Option<DocLineageId> {
                    latest_plan_by_scope.get(&scope).map(|(d, _)| {
                        let lin = infer_scoped_historical_doc_lineage(
                            d,
                            scope.as_ref(),
                            None,
                            tasks_by_producer
                                .iter()
                                .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                            scope_plan_inputs.iter(),
                        );
                        (d.clone(), lin)
                    })
                };
                let fallback_scoped_spec = || -> Option<DocLineageId> {
                    latest_spec_by_scope.get(&scope).map(|(d, _)| {
                        let lin = infer_scoped_historical_doc_lineage(
                            d,
                            scope.as_ref(),
                            None,
                            specs_by_producer
                                .iter()
                                .map(|((p, _), (id, sess))| (p, id, sess.as_ref())),
                            scope_spec_inputs.iter(),
                        );
                        (d.clone(), lin)
                    })
                };
                if let Some((recorded_plan, recorded_spec, crit)) =
                    contest_bindings.remove(decision)
                {
                    let is_task = crit.starts_with("task:");
                    let is_spec = crit.starts_with("spec:");
                    // `CriterionContested` already resolved `recorded_plan` / `recorded_spec`
                    // against all live same-scope producers and forwarded inputs; preserve
                    // `DocLineage::Ambiguous` as-is rather than promoting it via `latest_*_by_scope`.
                    let plan_id = if is_task || is_spec {
                        recorded_plan.or_else(fallback_scoped_plan)
                    } else {
                        None
                    };
                    let spec_id = if is_spec {
                        recorded_spec.or_else(fallback_scoped_spec)
                    } else {
                        None
                    };
                    open.insert(decision.clone(), (scope, plan_id, spec_id, Some(crit)));
                } else {
                    let plan_id = fallback_scoped_plan();
                    let spec_id = fallback_scoped_spec();
                    open.insert(decision.clone(), (scope, plan_id, spec_id, None));
                }
            }
            _ => {}
        }
        if let EventBody::ContestResolved {
            accepted_criterion: Some(crit),
            decision,
        } = &ev.body
        {
            if let Some((scope, pd, sd, _)) = open.remove(decision) {
                let is_task = crit.starts_with("task:");
                let is_spec = crit.starts_with("spec:");
                if !is_task && !is_spec {
                    entries.insert((scope, None, None, crit.clone()));
                } else if is_task {
                    entries.insert((scope, pd, None, crit.clone()));
                } else {
                    entries.insert((scope, pd, sd, crit.clone()));
                }
            } else if !(crit.starts_with("task:") || crit.starts_with("spec:")) {
                entries.insert((None, None, None, crit.clone()));
            }
        }
    }
    let active_plan_origin_counts =
        count_distinct_origins_by_digest(tasks_by_producer.values().map(|(id, _)| id));
    let active_spec_origin_counts =
        count_distinct_origins_by_digest(specs_by_producer.values().map(|(id, _)| id));
    AcceptedContests {
        entries,
        active_plan_origin_counts,
        active_spec_origin_counts,
    }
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

/// Reconstruct the local facts available at an event, before a call closes.
pub(super) fn state_at(
    events: &[Event],
    scope: Option<&yunta_domain::id::NodePath>,
) -> Result<yunta_domain::fold::RunState, String> {
    let root = events.iter().fold(
        yunta_domain::fold::RunState::default(),
        yunta_domain::fold::fold,
    );
    match scope {
        Some(path) => root
            .active_calls
            .get(path)
            .map(|frame| yunta_domain::scheduler::project_call_state(&root, path, frame))
            .ok_or_else(|| format!("Missing call frame for {path}")),
        None => Ok(root),
    }
}

/// The workflow `path` belongs to, as the log recorded it up to the end of `history`.
pub(crate) fn recorded_plan(
    blobs: &impl yunta_store::traits::BlobStore,
    workflow: &yunta_domain::workflow::Workflow,
    path: &yunta_domain::id::NodePath,
    state: &yunta_domain::fold::RunState,
    history: &[Event],
) -> Result<yunta_domain::check::CheckedWorkflow, String> {
    let mut ctx = yunta_domain::check::CheckContext {
        call_path_prefix: path.parent(),
        call_depth: u32::try_from(path.depth().saturating_sub(1)).unwrap_or(u32::MAX),
        ..Default::default()
    };
    crate::engine::Engine::restore_call_definitions(blobs, history, &mut ctx)?;
    yunta_domain::check::recorded_plan(workflow, &state.config, &ctx)
        .map_err(|_| format!("Cannot reconstruct the workflow of {path}"))
}

/// Resolve the same reads for presentation and delivery against the facts
/// available when the decision opens, even after the candidate changes.
pub(crate) fn gate_outputs(
    blobs: &impl yunta_store::traits::BlobStore,
    workflow: &yunta_domain::workflow::Workflow,
    path: &yunta_domain::id::NodePath,
    history: &[Event],
    checked: Option<&yunta_domain::check::CheckedWorkflow>,
) -> Result<Option<yunta_domain::scheduler::GateOutputs>, String> {
    use yunta_domain::workflow::{NodeKind, ReadKind};
    let gate = workflow.nodes.get(&path.leaf());
    let Some(NodeKind::Gate(gate)) = gate.map(|node| &node.kind) else {
        return Ok(None);
    };
    let conditional = gate.shows.iter().any(|read| {
        matches!(
            read.kind,
            ReadKind::NodeOutput { optional: true, .. } | ReadKind::Input { optional: true, .. }
        ) || read.when.is_some()
            && matches!(
                read.kind,
                ReadKind::NodeOutput { .. } | ReadKind::Input { .. }
            )
    });
    let env = if conditional {
        let state = state_at(history, path.parent().as_ref())?;
        let recorded;
        let plan = match checked {
            Some(plan) => plan,
            None => {
                recorded = recorded_plan(blobs, workflow, path, &state, history)?;
                &recorded
            }
        };
        Some(yunta_domain::scheduler::value_env_from_state(&state, plan))
    } else {
        None
    };
    Ok(yunta_domain::scheduler::gate_outputs(gate, env.as_ref()))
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
    let mut bound = BTreeMap::new();
    let mut approvals = None;
    let definition = checked.workflow.nodes.get(&owner.leaf());
    let prefix = owner.parent();
    let start = prefix
        .and_then(|p| {
            events
                .iter()
                .rposition(|e| matches!(&e.body, EventBody::CallEntered { node,.. } if node == &p))
        })
        .unwrap_or_default();
    for ev in events.iter().skip(start) {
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
            EventBody::CriterionContested {
                decision: Some(id),
                node,
                plan_digest: Some(plan),
                plan_origin,
                spec_digest,
                spec_origin,
                ..
            } if node == owner => {
                bound.insert(id, (plan, *plan_origin, spec_digest.as_ref(), *spec_origin));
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
                // An owner match alone does not prove identity when a
                // forwarded document is replaced or its origin is ambiguous.
                if let Some((plan, origin, spec, spec_origin)) = bound.remove(decision) {
                    let accepted = approvals
                        .get_or_insert_with(|| collect_accepted_contested_criteria(events));
                    if !accepted.is_accepted_for_plan(
                        Some(plan),
                        origin,
                        spec,
                        spec_origin,
                        owner.parent().as_ref(),
                        criterion,
                    ) {
                        continue;
                    }
                }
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
    current_task: Option<&yunta_domain::plan::PlanStep>,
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
/// `run_voice` reads all that the session said, and `stop_run` / `close_run` can cleanly
/// terminate all active sessions for a run.
#[derive(Clone)]
pub(crate) struct LiveSessionHandle {
    pub(crate) run_id: RunId,
    pub(crate) control: Arc<dyn SessionControl>,
    pub(crate) gate: crate::tools::SessionGate,
    pub(crate) steer_inbox: Arc<Mutex<VecDeque<(String, Digest, bool)>>>,
    pub(crate) voice: crate::voice::Voice,
}

/// Factory opening a [`ProviderRuntime`] for a [`ProviderKind`].
///
/// Defaults to [`yunta_providers::driver_for_kind`] in production. Tests that exercise
/// protocol/UI parity without invoking external CLIs may install a custom double.
pub type ProviderFactory = Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync>;

/// Callback receiving each voice and tool-activity frame of a running session as it happens.
pub type VoiceSink = Arc<dyn Fn(VoiceMessage) + Send + Sync>;

/// Callback notified when the log advances or an open turn reports usage.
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
    pub active_policy: Arc<yunta_blocking::Mutex<Option<yunta_domain::policy::OrgPolicy>>>,
    pub cached_resolved_secrets: Arc<Mutex<std::collections::VecDeque<String>>>,
    pub extra_redaction_secrets: Arc<Mutex<Option<crate::engine::ExtraSecretsHook>>>,
    pub workspace: WorktreeManager,
    pub clock: Clock,
    pub id_counter: Arc<Mutex<u128>>,
    pub run_event_sink: Arc<Mutex<Option<RunEventSink>>>,
    pub(crate) run_wakes: Arc<crate::run_wake::RunWakes>,
    pub(crate) gaps: Arc<crate::gap::Gaps>,
    pub run_environments: Arc<
        Mutex<
            BTreeMap<
                (RunId, yunta_domain::id::EnvName),
                yunta_environments::ProvisionedEnvironment,
            >,
        >,
    >,
    pub rag: Arc<crate::rag::RagBroker>,
    pub external_sandbox: bool,
    /// The account the daemon runs as.
    pub host_paths: yunta_sandbox::host_paths::HostPaths,
    pub remote_mode: Arc<std::sync::atomic::AtomicBool>,
    pub shutting_down: Arc<std::sync::atomic::AtomicBool>,
}

impl EngineRuntimeHandle {
    /// Returns whether the owning engine serves a remote listener.
    #[must_use]
    pub fn is_remote_mode(&self) -> bool {
        self.remote_mode.load(std::sync::atomic::Ordering::Acquire)
    }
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
        let cfg = crate::engine::load_effective_config(
            &self.project_root,
            &self.person_root,
            &self.host_paths.home,
        );
        let secrets = crate::engine::collect_redaction_secrets_for_config(
            &cfg,
            &self.host_paths,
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

    /// Appends `body` atomically as the next sequential event on `run_id`, returning its assigned
    /// sequence number and refusing writes once graceful daemon shutdown has begun.
    pub fn append_next_event(
        &self,
        run_id: &RunId,
        actor: Actor,
        body: EventBody,
    ) -> Result<u64, ProtocolError> {
        refuse_while_shutting_down(self.shutting_down.load(Ordering::Acquire))?;
        let at = (self.clock)();
        let Some(appended) = self
            .store
            .append_next_batch(run_id, at, vec![(actor, body)])
            .map_err(crate::engine::store_error_to_protocol)?
        else {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        };
        let seq = appended.last().map_or(0, |ev| ev.seq.get());
        self.tell_of(run_id);
        Ok(seq)
    }

    /// Appends `batch` right after the event `seen`. `false`, with nothing written, when something
    /// else was written since.
    pub(crate) fn append_right_after(
        &self,
        run_id: &RunId,
        seen: u64,
        batch: Vec<(Actor, EventBody)>,
    ) -> Result<bool, ProtocolError> {
        refuse_while_shutting_down(self.shutting_down.load(Ordering::Acquire))?;
        let now = (self.clock)();
        match (self.store).append_checked_batch(run_id, seen, now, batch) {
            Ok(Some(_)) => {
                self.tell_of(run_id);
                Ok(true)
            }
            Ok(None) => Err(ProtocolError::not_found("run", run_id.as_str())),
            Err(yunta_store::traits::StoreError::SequenceMismatch { .. }) => Ok(false),
            Err(error) => Err(crate::engine::store_error_to_protocol(error)),
        }
    }

    /// Tells whoever follows the run that something was written on it.
    fn tell_of(&self, run_id: &RunId) {
        self.run_wakes.wake(run_id);
        let sink = self.run_event_sink.lock().ok().and_then(|g| g.clone());
        if let Some(f) = sink {
            f(run_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::DocumentKind;
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::{NodePath, OutputName, Seq, Timestamp};
    use yunta_testkit::plans;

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
            about: None,
        };
        let replace = EventBody::DocumentAccepted {
            node: NodePath::parse("plan").unwrap(),
            visit: 2,
            output: OutputName::parse("tasks").unwrap(),
            doc_kind: DocumentKind::Tasks,
            digest: Digest::example(),
            session: None,
            origin_seq: None,
        };
        let reply = EventBody::ContestResolved {
            decision: DecisionId::example(),
            accepted_criterion: Some("task:edit:c1".into()),
        };
        let mut task = plans::parser().steps.remove(0);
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
                outside_plan: None,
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
                    origin_seq: None,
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
                    origin_seq: None,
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
                    about: None,
                },
            ),
            event(
                3,
                EventBody::ContestResolved {
                    decision: dec1,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
            // Re-exporting plan A onto parent preserves plan A's waiver via `origin_seq`.
            event(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("plan").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d1.clone(),
                    session: None,
                    origin_seq: Some(1),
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
                    origin_seq: None,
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
                    origin_seq: None,
                },
            ),
        ];
        let accepted = collect_accepted_contested_criteria(&events);
        let scope_a = NodePath::parse("call-a").unwrap();
        let scope_b = NodePath::parse("call-b").unwrap();
        assert!(accepted.is_accepted_for_plan(
            Some(&d1),
            Some(1),
            None,
            None,
            Some(&scope_a),
            "task:edit:c1"
        ));
        assert!(!accepted.is_accepted_for_plan(
            Some(&d2),
            Some(5),
            None,
            None,
            Some(&scope_b),
            "task:edit:c1"
        ));
        assert!(!accepted.is_accepted_for_plan(
            Some(&d2_rev),
            Some(6),
            None,
            None,
            Some(&scope_b),
            "task:edit:c1"
        ));
    }

    #[test]
    fn exact_plan_and_spec_bindings_isolate_same_scope_waivers() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let d1 = Digest::of_bytes(b"plan-first");
        let d2 = Digest::of_bytes(b"plan-second");
        let s1 = Digest::of_bytes(b"spec-alpha");
        let s2 = Digest::of_bytes(b"spec-beta");
        let dec_plan = DecisionId::from_parts(1_750_000_000_000, 1);
        let dec_spec = DecisionId::from_parts(1_750_000_000_000, 2);
        let events = vec![
            event(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d1.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: d2.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-a").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: s1.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: s2.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            // Explicit task execution on earlier plan `d1` (even after `d2` arrived in the same root scope).
            event(
                5,
                EventBody::CriterionContested {
                    decision: Some(dec_plan.clone()),
                    node: NodePath::parse("impl-a").unwrap(),
                    task: None,
                    criterion: "task:edit:c1".into(),
                    reason: "explicit plan-a waiver".into(),
                    plan_digest: Some(d1.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: Some(s1.clone()),
                    spec_origin: Some(3),
                    spec_session: None,
                },
            ),
            event(
                6,
                EventBody::DecisionOpened {
                    decision: dec_plan.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl-a").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                7,
                EventBody::ContestResolved {
                    decision: dec_plan,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
            // Spec criterion contested against `(d1, s1)` must not waive `(d1, s2)`.
            event(
                8,
                EventBody::CriterionContested {
                    decision: Some(dec_spec.clone()),
                    node: NodePath::parse("impl-a").unwrap(),
                    task: None,
                    criterion: "spec:edit:t1".into(),
                    reason: "spec-alpha waiver".into(),
                    plan_digest: Some(d1.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: Some(s1.clone()),
                    spec_origin: Some(3),
                    spec_session: None,
                },
            ),
            event(
                9,
                EventBody::DecisionOpened {
                    decision: dec_spec.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl-a").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                10,
                EventBody::ContestResolved {
                    decision: dec_spec,
                    accepted_criterion: Some("spec:edit:t1".into()),
                },
            ),
        ];
        let accepted = collect_accepted_contested_criteria(&events);
        // Task waiver applies ONLY to `d1`, never to `d2` or digest-less `None`.
        assert!(accepted.is_accepted_for_plan(
            Some(&d1),
            Some(1),
            Some(&s1),
            Some(3),
            None,
            "task:edit:c1"
        ));
        assert!(!accepted.is_accepted_for_plan(
            Some(&d2),
            Some(2),
            Some(&s2),
            Some(4),
            None,
            "task:edit:c1"
        ));
        assert!(!accepted.is_accepted_for_plan(None, None, None, None, None, "task:edit:c1"));
        // Spec waiver applies ONLY to `(d1, s1)`, never to `(d1, s2)` or `(d1, None)`.
        assert!(accepted.is_accepted_for_plan(
            Some(&d1),
            Some(1),
            Some(&s1),
            Some(3),
            None,
            "spec:edit:t1"
        ));
        assert!(!accepted.is_accepted_for_plan(
            Some(&d1),
            Some(1),
            Some(&s2),
            Some(4),
            None,
            "spec:edit:t1"
        ));
        assert!(!accepted.is_accepted_for_plan(
            Some(&d1),
            Some(1),
            None,
            None,
            None,
            "spec:edit:t1"
        ));
    }

    #[test]
    fn open_task_contests_survive_spec_updates_and_node_waivers_clear_on_call_reentry() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let plan_d = Digest::of_bytes(b"plan-shared");
        let spec_1 = Digest::of_bytes(b"spec-one");
        let spec_2 = Digest::of_bytes(b"spec-two");
        let call_node = NodePath::parse("sub").unwrap();
        let dec_task = DecisionId::from_parts(1_750_000_000_000, 10);
        let dec_node = DecisionId::from_parts(1_750_000_000_000, 11);

        let mut events = vec![
            event(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_d.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-writer").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_1.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            // Open a task contest while a parallel spec producer updates S1 -> S2.
            event(
                3,
                EventBody::CriterionContested {
                    decision: Some(dec_task.clone()),
                    node: NodePath::parse("impl").unwrap(),
                    task: None,
                    criterion: "task:edit:c1".into(),
                    reason: "task contest".into(),
                    plan_digest: Some(plan_d.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            event(
                4,
                EventBody::DecisionOpened {
                    decision: dec_task.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                5,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-writer").unwrap(),
                    visit: 2,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_2.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                6,
                EventBody::ContestResolved {
                    decision: dec_task,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
            // Enter `sub` with `plan_d` as input and accept a node criterion waiver `sub/worker:c1`.
            event(
                7,
                EventBody::CallEntered {
                    node: call_node.clone(),
                    visit: 1,
                    workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                    workflow_digest: Digest::of_bytes(b"child-first"),
                    call_depth: 1,
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    input_documents: BTreeMap::from([(
                        "plan".into(),
                        yunta_domain::event::CallInputDocument {
                            doc_kind: DocumentKind::Tasks,
                            digest: plan_d.clone(),
                            source_session: None,
                            origin_seq: Some(1),
                        },
                    )]),
                    prompt_files: BTreeMap::new(),
                },
            ),
            event(
                8,
                EventBody::CriterionContested {
                    decision: Some(dec_node.clone()),
                    node: NodePath::parse("sub/worker").unwrap(),
                    task: None,
                    criterion: "sub/worker:c1".into(),
                    reason: "node waiver".into(),
                    plan_digest: Some(plan_d.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            event(
                9,
                EventBody::DecisionOpened {
                    decision: dec_node.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("sub/worker").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                10,
                EventBody::ContestResolved {
                    decision: dec_node,
                    accepted_criterion: Some("sub/worker:c1".into()),
                },
            ),
            // A parallel Tasks acceptance inside `sub` must not evict `sub/worker:c1`.
            event(
                11,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("sub/planner").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: Digest::of_bytes(b"child-plan"),
                    session: None,
                    origin_seq: None,
                },
            ),
        ];

        let before_reentry = collect_accepted_contested_criteria(&events);
        assert!(before_reentry.is_accepted_for_plan(
            Some(&plan_d),
            Some(1),
            Some(&spec_2),
            Some(5),
            None,
            "task:edit:c1"
        ));
        assert!(before_reentry.is_accepted_for_plan(
            Some(&plan_d),
            Some(1),
            None,
            None,
            Some(&call_node),
            "sub/worker:c1"
        ));

        // Re-entering `sub` (even with the same parent plan `plan_d`) MUST evict `sub/worker:c1`.
        events.push(event(
            12,
            EventBody::CallEntered {
                node: call_node.clone(),
                visit: 2,
                workflow: yunta_domain::id::WorkflowName::parse("child").unwrap(),
                workflow_digest: Digest::of_bytes(b"child-revised"),
                call_depth: 1,
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::from([(
                    "plan".into(),
                    yunta_domain::event::CallInputDocument {
                        doc_kind: DocumentKind::Tasks,
                        digest: plan_d.clone(),
                        source_session: None,
                        origin_seq: Some(1),
                    },
                )]),
                prompt_files: BTreeMap::new(),
            },
        ));
        let after_reentry = collect_accepted_contested_criteria(&events);
        assert!(!after_reentry.is_accepted_for_plan(
            Some(&plan_d),
            Some(1),
            None,
            None,
            Some(&call_node),
            "sub/worker:c1"
        ));
        // Root plan task waiver remains unaffected.
        assert!(after_reentry.is_accepted_for_plan(
            Some(&plan_d),
            Some(1),
            Some(&spec_2),
            Some(5),
            None,
            "task:edit:c1"
        ));
    }

    #[test]
    fn reentering_spec_exporting_call_evicts_parent_scope_spec_waivers_and_open_contests() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let plan_d = Digest::of_bytes(b"root-plan");
        let spec_1 = Digest::of_bytes(b"exported-spec-one");
        let call_node = NodePath::parse("spec-sub").unwrap();
        let dec_waived = DecisionId::from_parts(1_750_000_000_000, 20);
        let dec_late = DecisionId::from_parts(1_750_000_000_000, 21);

        let mut events = vec![
            event(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_d.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            // Child call exports S1 onto parent (root) scope.
            event(
                2,
                EventBody::DocumentAccepted {
                    node: call_node.clone(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_1.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            // Root-scope task approves waiver for `spec:edit:t1` and opens a second contest.
            event(
                3,
                EventBody::CriterionContested {
                    decision: Some(dec_waived.clone()),
                    node: NodePath::parse("impl").unwrap(),
                    task: None,
                    criterion: "spec:edit:t1".into(),
                    reason: "waive s1".into(),
                    plan_digest: Some(plan_d.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: Some(spec_1.clone()),
                    spec_origin: Some(2),
                    spec_session: None,
                },
            ),
            event(
                4,
                EventBody::DecisionOpened {
                    decision: dec_waived.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                5,
                EventBody::ContestResolved {
                    decision: dec_waived,
                    accepted_criterion: Some("spec:edit:t1".into()),
                },
            ),
            event(
                6,
                EventBody::CriterionContested {
                    decision: Some(dec_late.clone()),
                    node: NodePath::parse("impl").unwrap(),
                    task: None,
                    criterion: "spec:edit:t2".into(),
                    reason: "open s1 contest".into(),
                    plan_digest: Some(plan_d.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: Some(spec_1.clone()),
                    spec_origin: Some(2),
                    spec_session: None,
                },
            ),
            event(
                7,
                EventBody::DecisionOpened {
                    decision: dec_late.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
        ];

        assert!(
            collect_accepted_contested_criteria(&events).is_accepted_for_plan(
                Some(&plan_d),
                Some(1),
                Some(&spec_1),
                Some(2),
                None,
                "spec:edit:t1"
            )
        );

        // Re-entering `spec-sub` evicts S1 across root scope too, dropping both the waiver
        // and any late ContestResolved reply for `dec_late`.
        events.push(event(
            8,
            EventBody::CallEntered {
                node: call_node,
                visit: 2,
                workflow: yunta_domain::id::WorkflowName::parse("spec-child").unwrap(),
                workflow_digest: Digest::of_bytes(b"spec-child-next"),
                call_depth: 1,
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::new(),
                prompt_files: BTreeMap::new(),
            },
        ));
        events.push(event(
            9,
            EventBody::ContestResolved {
                decision: dec_late,
                accepted_criterion: Some("spec:edit:t2".into()),
            },
        ));
        let after = collect_accepted_contested_criteria(&events);
        assert!(!after.is_accepted_for_plan(
            Some(&plan_d),
            Some(1),
            Some(&spec_1),
            Some(2),
            None,
            "spec:edit:t1"
        ));
        assert!(!after.is_accepted_for_plan(
            Some(&plan_d),
            Some(1),
            Some(&spec_1),
            Some(2),
            None,
            "spec:edit:t2"
        ));
    }

    #[test]
    fn replacing_digest_with_already_live_sibling_still_evicts_outgoing_waivers() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let plan_a = Digest::of_bytes(b"plan-a");
        let plan_b = Digest::of_bytes(b"plan-b");
        let spec_a = Digest::of_bytes(b"spec-a");
        let spec_b = Digest::of_bytes(b"spec-b");
        let dec_task = DecisionId::from_parts(1_750_000_000_000, 10);
        let dec_spec = DecisionId::from_parts(1_750_000_000_000, 11);

        let events = vec![
            // Producer P accepts plan_a + spec_a; sibling Q accepts plan_b + spec_b.
            event(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-p").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                2,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-q").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-p").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-q").unwrap(),
                    visit: 1,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            // Approve task waiver on plan_a and spec waiver on spec_a.
            event(
                5,
                EventBody::CriterionContested {
                    decision: Some(dec_task.clone()),
                    node: NodePath::parse("impl").unwrap(),
                    task: None,
                    criterion: "task:edit:c1".into(),
                    reason: "waive plan_a".into(),
                    plan_digest: Some(plan_a.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            event(
                6,
                EventBody::DecisionOpened {
                    decision: dec_task.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                7,
                EventBody::ContestResolved {
                    decision: dec_task,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
            event(
                8,
                EventBody::CriterionContested {
                    decision: Some(dec_spec.clone()),
                    node: NodePath::parse("impl").unwrap(),
                    task: None,
                    criterion: "spec:edit:t1".into(),
                    reason: "waive spec_a".into(),
                    plan_digest: Some(plan_b.clone()),
                    plan_origin: Some(2),
                    plan_session: None,
                    spec_digest: Some(spec_a.clone()),
                    spec_origin: Some(3),
                    spec_session: None,
                },
            ),
            event(
                9,
                EventBody::DecisionOpened {
                    decision: dec_spec.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("impl").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                10,
                EventBody::ContestResolved {
                    decision: dec_spec,
                    accepted_criterion: Some("spec:edit:t1".into()),
                },
            ),
            // Producer P replaces plan_a -> plan_b (already live on Q) and spec_a -> spec_b
            // (already live on Q), then later produces plan_a and spec_a again (A -> B -> A).
            event(
                11,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-p").unwrap(),
                    visit: 2,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                12,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-p").unwrap(),
                    visit: 2,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_b.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                13,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("plan-p").unwrap(),
                    visit: 3,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: plan_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                14,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("spec-p").unwrap(),
                    visit: 3,
                    output: OutputName::parse("spec").unwrap(),
                    doc_kind: DocumentKind::Spec,
                    digest: spec_a.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
        ];

        let after = collect_accepted_contested_criteria(&events);
        assert!(
            !after.is_accepted_for_plan(Some(&plan_a), Some(13), None, None, None, "task:edit:c1"),
            "outgoing plan_a waiver must be evicted even when replaced by already-live plan_b"
        );
        assert!(
            !after.is_accepted_for_plan(
                Some(&plan_b),
                Some(2),
                Some(&spec_a),
                Some(14),
                None,
                "spec:edit:t1"
            ),
            "outgoing spec_a waiver must be evicted even when replaced by already-live spec_b"
        );
    }

    #[test]
    fn independent_byte_identical_sibling_plans_isolate_contest_waivers() {
        let event = |seq, body| Event {
            run: RunId::example(),
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::from_millis(1),
            actor: Actor::engine(),
            body,
        };
        let identical = Digest::of_bytes(b"identical-plan-bytes");
        let dec_a = DecisionId::from_parts(1_750_000_000_000, 30);
        let call_a = NodePath::parse("call-a").unwrap();
        let mut events = vec![
            // Sibling call-a produces `identical` at seq 1 and re-exports it at seq 2.
            event(
                1,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-a/plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: identical.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                2,
                EventBody::DocumentAccepted {
                    node: call_a.clone(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: identical.clone(),
                    session: None,
                    origin_seq: Some(1),
                },
            ),
            // Sibling call-b independently produces byte-identical `identical` at seq 3 and re-exports it at seq 4.
            event(
                3,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-b/plan").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: identical.clone(),
                    session: None,
                    origin_seq: None,
                },
            ),
            event(
                4,
                EventBody::DocumentAccepted {
                    node: NodePath::parse("call-b").unwrap(),
                    visit: 1,
                    output: OutputName::parse("tasks").unwrap(),
                    doc_kind: DocumentKind::Tasks,
                    digest: identical.clone(),
                    session: None,
                    origin_seq: Some(3),
                },
            ),
            // Approve contest waiver strictly on call-a's plan lineage (`origin_seq: 1`).
            event(
                5,
                EventBody::CriterionContested {
                    decision: Some(dec_a.clone()),
                    node: NodePath::parse("exec-a").unwrap(),
                    task: None,
                    criterion: "task:edit:c1".into(),
                    reason: "waive call-a only".into(),
                    plan_digest: Some(identical.clone()),
                    plan_origin: Some(1),
                    plan_session: None,
                    spec_digest: None,
                    spec_origin: None,
                    spec_session: None,
                },
            ),
            event(
                6,
                EventBody::DecisionOpened {
                    decision: dec_a.clone(),
                    decision_kind: DecisionKind::Contest,
                    node: NodePath::parse("exec-a").unwrap(),
                    menu: Vec::new(),
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                    allowed_approvers: None,
                    about: None,
                },
            ),
            event(
                7,
                EventBody::ContestResolved {
                    decision: dec_a,
                    accepted_criterion: Some("task:edit:c1".into()),
                },
            ),
        ];

        let accepted = collect_accepted_contested_criteria(&events);
        assert!(
            accepted.is_accepted_for_plan(
                Some(&identical),
                Some(1),
                None,
                None,
                None,
                "task:edit:c1"
            ),
            "waiver must apply to call-a's genuine re-export lineage (origin 1)"
        );
        assert!(
            !accepted.is_accepted_for_plan(
                Some(&identical),
                Some(3),
                None,
                None,
                None,
                "task:edit:c1"
            ),
            "waiver on call-a must NOT leak into independent byte-identical sibling call-b (origin 3)"
        );

        // Re-entering call-a must evict origin 1's waiver even though call-b still holds identical bytes.
        events.push(event(
            8,
            EventBody::CallEntered {
                node: call_a,
                visit: 2,
                workflow: yunta_domain::id::WorkflowName::parse("planner").unwrap(),
                workflow_digest: Digest::of_bytes(b"planner-next"),
                call_depth: 1,
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::new(),
                prompt_files: BTreeMap::new(),
            },
        ));
        let after_evict = collect_accepted_contested_criteria(&events);
        assert!(
            !after_evict.is_accepted_for_plan(
                Some(&identical),
                Some(1),
                None,
                None,
                None,
                "task:edit:c1"
            ),
            "re-entering call-a must evict origin 1's waiver despite surviving byte-identical sibling"
        );
    }
}
