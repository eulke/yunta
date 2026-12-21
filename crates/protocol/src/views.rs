//! Snapshot views, decision menus, notes views, and subscription payloads.
//!
//! Every client reads these folded snapshots from the daemon instead of folding
//! raw events itself.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::document::{
    FindingSeverity, PackManifest, Part, Passage, QuestionsDocument, Receipt, TasksDocument,
    TokenTotals,
};
use yunta_domain::event::{DecisionKind, RunOutcome, RunStatus, StopReason};
use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, RunId, SessionId, Timestamp};

pub use yunta_domain::event::Surface as RunViewSurface;

/// Paged list response carrying an opaque continuation cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Page<T> {
    pub items: Vec<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Complete folded snapshot of one run returned by `run.get` and `run:<id>` attach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunView {
    pub id: RunId,
    pub revision: u64,
    pub workflow: String,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    pub base_sha: String,
    pub head_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub route: RouteView,
    pub tasks: Vec<TaskView>,
    pub decisions: Vec<DecisionSummaryView>,
    pub findings: Vec<FindingView>,
    pub sessions: Vec<SessionView>,
    pub usage: UsageView,
    pub trees: Vec<TreeView>,
    pub delivery: Vec<DeliveryView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_recovery: Option<WorkerRecoveryView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_fingerprint: Option<String>,
    /// Canonical project key that owns this run (when registered or recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl RunView {
    /// Usage already reported on open turns and the unspent part of their reservations.
    pub fn pending_tokens(&self) -> (u64, u64) {
        self.sessions
            .iter()
            .filter_map(|s| s.accounting.as_ref())
            .fold((0u64, 0u64), |(live, reserved), a| {
                (
                    live.saturating_add(a.in_flight_weighted),
                    reserved.saturating_add(a.reserved_weighted),
                )
            })
    }

    /// Counts reports on the current candidate separately from task completion.
    pub fn review_progress(&self) -> (usize, usize) {
        self.route
            .nodes
            .iter()
            .filter(|n| n.in_walk)
            .flat_map(|n| n.review_roles.values())
            .fold((0, 0), |(done, total), report| {
                (done + usize::from(report.is_some()), total + 1)
            })
    }

    pub fn available_tokens(&self) -> Option<u64> {
        let (live, reserved) = self.pending_tokens();
        (self.usage.cap > 0).then(|| {
            self.usage
                .cap
                .saturating_sub(self.usage.weighted_tokens)
                .saturating_sub(live)
                .saturating_sub(reserved)
        })
    }
}

/// Folded summary of worker failover recovery after `worker_lost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerRecoveryView {
    pub lost_worker: String,
    pub resumed_worker: String,
    pub checkpoint_digest: String,
    pub interrupted_non_repeatable: bool,
}

/// Derived walk graph of a run so interfaces render maps without evaluating expressions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RouteView {
    pub nodes: Vec<NodeRouteView>,
}

/// Status of one node in the run's route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeRouteView {
    /// Independent review roles and the sessions with evidence for this candidate.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub review_roles: BTreeMap<String, Option<SessionId>>,
    pub path: NodePath,
    pub kind: String,
    pub in_walk: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_reason: Option<String>,
    pub status: String,
    pub visits: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_by: Option<DecisionId>,
}

/// Folded state of one task within a `tasks` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskView {
    pub id: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub carried_notes: Vec<NoteView>,
}

/// Lightweight decision metadata embedded in [`RunView`] (full documents load via `decision.get`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionSummaryView {
    pub id: DecisionId,
    pub kind: DecisionKind,
    pub node: NodePath,
    pub open: bool,
    pub note_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_option: Option<OptionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

/// Full hydrated view of a decision returned by `decision.get`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionView {
    pub id: DecisionId,
    pub run: RunId,
    pub kind: DecisionKind,
    pub node: NodePath,
    pub open: bool,
    pub question: String,
    pub menu: Vec<DecisionMenuEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<RecommendationView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<TasksDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<QuestionsDocument>,
    #[serde(default)]
    pub document_deliverers: BTreeMap<String, DocumentDelivererView>,
    #[serde(default)]
    pub base_criteria: Vec<BaseCriterionView>,
    #[serde(default)]
    pub proof_files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub diff_files: BTreeMap<String, Vec<(usize, String)>>,
    #[serde(default)]
    pub findings: Vec<FindingView>,
    #[serde(default)]
    pub notes: Vec<NoteView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_round: Option<RoundComparisonView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_option: Option<OptionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_text: Option<String>,
    /// What stopped the launch of the node's last visit, each with its fix, written for the
    /// reader of this view. Empty unless the visit failed before its CLI started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch_issues: Vec<LaunchIssueView>,
    /// What the configuration says now that differs from what the run froze, for a decision
    /// that lists `rebind`. Absent when nothing differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_drift: Option<ConfigDriftView>,
}

/// What a person's configuration says now that differs from what the run froze at its start,
/// worded by the engine so every screen paints the same lines. Read each time the decision is
/// shown. Nothing here changes the run until `rebind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigDriftView {
    /// The first line: the file that defines the changed runners now, as the project names it,
    /// or the configuration (`Your .yunta/config.yaml changed since this run started:`). Never a
    /// path of this machine.
    pub heading: String,
    /// The runner definitions `rebind` would apply.
    #[serde(default)]
    pub runners: Vec<RunnerChangeView>,
    /// The sentence that names what else the configuration changed, which a live run keeps
    /// until a new run takes it. Absent when nothing else changed. Not a runner change: `rebind`
    /// applies those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
}

/// One runner `rebind` would apply, or applied: the definition the run has, or had, and the one
/// it gets, each named the way screens name a runner (`claude / opus`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunnerChangeView {
    pub runner: yunta_domain::id::RunnerName,
    /// Absent when the run has no definition of the runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub to: String,
}

/// What a `grant` option proposes, so a screen can prefill the amount and a caller can read it
/// without parsing words. Resolving `grant` with no amount applies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GrantProposalView {
    pub cap: yunta_domain::event::CapKind,
    /// The proposal in the notation the configuration takes for the cap's limit (`20000`,
    /// `7m 30s`, `512MiB`): the text a screen prefills and sends back, which grants exactly
    /// what was offered.
    pub amount: String,
    /// The node whose cap rises. Absent for a grant to the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
}

impl From<&yunta_domain::grant::GrantProposal> for GrantProposalView {
    fn from(proposal: &yunta_domain::grant::GrantProposal) -> Self {
        Self {
            cap: proposal.cap,
            amount: proposal.cap.notation().write(proposal.amount),
            node: proposal.node.clone(),
        }
    }
}

/// One issue that stopped a launch, as a reader sees it. Not the recorded issue: a remote
/// reader receives only the code, message and fix written for a remote reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LaunchIssueView {
    pub code: String,
    pub message: String,
    pub fix: String,
}

impl LaunchIssueView {
    /// The issue written for its reader: `remote` hides what only this machine may see.
    #[must_use]
    pub fn for_reader(issue: &yunta_domain::launch::LaunchIssue, remote: bool) -> Self {
        Self {
            code: issue.code().to_string(),
            message: issue.message(remote),
            fix: issue.fix(remote),
        }
    }
}

impl From<&yunta_domain::launch::LaunchIssue> for LaunchIssueView {
    /// The issue as recorded: a remote reader's events are redacted before they are projected.
    fn from(issue: &yunta_domain::launch::LaunchIssue) -> Self {
        Self::for_reader(issue, false)
    }
}

/// Recommendation banner on a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecommendationView {
    pub by: String,
    pub option: OptionId,
    pub reason: String,
}

/// Session attribution for a document shown on a gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentDelivererView {
    pub node: NodePath,
    pub visit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Base judgment result for one criterion shown on a plan review gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BaseCriterionView {
    pub task_id: String,
    pub criterion_id: String,
    pub proves: String,
    pub command: String,
    pub is_guard: bool,
    pub base_status: String,
    #[serde(default)]
    pub proof_files: Vec<String>,
}

/// One option in a decision menu carrying everything taking it would do, as data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionMenuEntry {
    pub option: OptionId,
    pub offered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_offered_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_node: Option<NodePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_round: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    pub next_nodes: Vec<NodePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_task_count: Option<usize>,
    #[serde(default)]
    pub settles_findings: BTreeMap<String, usize>,
    #[serde(default)]
    pub note_routing: Vec<NoteDestination>,
    pub recommended: bool,
    /// The engine's words for an option whose words say more than its name: the amount and
    /// scope a grant proposes, that a retry keeps the runner the run has. Absent for an option
    /// every screen names by its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// What a `grant` option proposes. Absent on every other option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<GrantProposalView>,
}

/// Where one person note goes if a given menu option is picked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoteDestination {
    pub part: Part,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage: Option<Passage>,
    pub target_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    pub builder_cannot_edit_proof: bool,
}

/// Derived delivery state of a person's note after a gate is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoteState {
    Pending,
    WaitingForTask,
    Carried,
    ReachedNoSession,
}

/// One session's answer to a carried person note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoteAnswerView {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub followed: bool,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub work_not_kept: bool,
}

/// One person note attached to a gate decision, hydrated with lines and answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoteView {
    pub index: usize,
    pub author: String,
    pub part: Part,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage: Option<Passage>,
    #[serde(default)]
    pub quoted_lines: Vec<(usize, String)>,
    pub text: String,
    pub state: NoteState,
    #[serde(default)]
    pub answers: Vec<NoteAnswerView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage_status: Option<PartDiffState>,
}

/// Status of a part or passage when comparing two rounds of the same gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartDiffState {
    New,
    Stands,
    Changed,
    Gone,
    Settled,
}

/// Comparison between the current gate round and the round before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoundComparisonView {
    pub option_taken: OptionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_text: Option<String>,
    pub notes: Vec<NoteView>,
    pub part_changes: BTreeMap<String, PartDiffState>,
}

/// Reviewer finding shown in run views and plan review gates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindingView {
    pub id: String,
    pub severity: FindingSeverity,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_criterion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

/// Per-session accounting from completed turns plus a separate live estimate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionAccounting {
    /// The role credited for this session, even when a fallback executes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_commit: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertain: bool,
    #[serde(default)]
    pub reconciled_turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub tokens: TokenTotals,
    pub turns: u64,
    pub in_flight_weighted: u64,
    /// Remaining commitment after accounting for any live estimate.
    #[serde(default)]
    pub reserved_weighted: u64,
    /// Bytes of supplied context by source. Includes no document content.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prompt_parts: BTreeMap<String, u64>,
    pub prompt_bytes: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub repair_turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_effort: Option<String>,
}

/// Summary of one provider session inside a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting: Option<SessionAccounting>,
    pub id: SessionId,
    pub node: NodePath,
    pub visit: u32,
    pub runner: String,
    pub provider: String,
    pub model: String,
    pub active: bool,
    pub parked: bool,
    /// The box the session ran in, as its launch recorded it: never the reader's machine.
    pub backend: yunta_domain::launch::SandboxBackend,
}

/// Token and cost usage summary including cost-weighted normalized total and KV hit rate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UsageView {
    pub tokens: TokenTotals,
    pub weighted_tokens: u64,
    pub cap: u64,
    pub cache_hit_rate: f64,
}

/// Active worktree lease summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TreeView {
    pub path: String,
    pub holder: String,
    pub mode: String,
}

/// Independent delivery judgment summary per judged commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeliveryView {
    pub commit: String,
    pub passed: bool,
    pub passed_checks: usize,
    pub failed_checks: usize,
    pub clone_ms: u64,
    pub command_ms: u64,
}

/// Pull request summary attached to a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestView {
    pub number: u64,
    pub url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub state: String,
}

/// Incremental change emitted on `run:<id>` subscriptions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunChange {
    pub run_id: RunId,
    pub revision: u64,
    pub snapshot: RunView,
}

/// Ephemeral voice or tool-activity frame emitted on `run:<id>/voice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceMessage {
    pub run_id: RunId,
    pub session_id: SessionId,
    pub seq: u64,
    /// Session-local turn boundary for contiguous assistant text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    pub kind: String,
    pub text: String,
}

/// Position of a live frame in its run, session and turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceCursor {
    run_id: RunId,
    session_id: SessionId,
    turn: Option<u32>,
    seq: u64,
    prose: bool,
}

impl VoiceMessage {
    /// Identifies the frame without retaining its text.
    #[must_use]
    pub fn cursor(&self) -> VoiceCursor {
        VoiceCursor {
            run_id: self.run_id.clone(),
            session_id: self.session_id.clone(),
            turn: self.turn,
            seq: self.seq,
            prose: self.kind == "voice",
        }
    }
}

impl VoiceCursor {
    fn same_stream(&self, other: &Self) -> bool {
        self.run_id == other.run_id && self.session_id == other.session_id
    }

    /// A subscription snapshot can repeat a frame inside a displayed row.
    #[must_use]
    pub fn covers(&self, first_seq: u64, frame: &Self) -> bool {
        self.same_stream(frame) && (first_seq..=self.seq).contains(&frame.seq)
    }

    /// Tools, missing frames and turn boundaries interrupt consecutive prose.
    #[must_use]
    pub fn continues_prose(&self, previous: &Self) -> bool {
        self.prose
            && previous.prose
            && self.same_stream(previous)
            && self.turn == previous.turn
            && previous.seq.checked_add(1) == Some(self.seq)
    }
}

/// Canonical JSON-RPC 2.0 notification method name for all daemon push events.
pub const SUBSCRIPTION_EVENT_METHOD: &str = "subscription.event";

/// Unified server-push event delivered as `params` of JSON-RPC 2.0
/// `method: "subscription.event"` notifications across Unix sockets and WebSockets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubscriptionEvent {
    /// Incremental run state snapshot on `runs` or `run:<run_id>`.
    RunChanged {
        topic: String,
        change: Box<RunChange>,
    },
    /// Ephemeral agent voice or tool-activity frame on `run:<run_id>/voice`.
    RunVoice {
        topic: String,
        run_id: RunId,
        message: VoiceMessage,
    },
    /// Open decision set update on `decisions`, including when `decisions` becomes empty.
    DecisionsChanged {
        topic: String,
        run_id: RunId,
        revision: u64,
        decisions: Vec<DecisionSummaryView>,
    },
    /// Merge queue status snapshot update on `merge_queue`.
    MergeQueueChanged {
        topic: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        status: crate::methods::MergeQueueStatusView,
    },
    /// Multi-repository initiative state update on `initiatives`.
    InitiativesChanged {
        topic: String,
        initiative_id: String,
        state: yunta_domain::initiative::InitiativeState,
    },
    /// Run deletion push emitted on `run.delete` and non-dry-run `run.prune`.
    RunDeleted {
        topic: String,
        run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
    },
    /// Push frame emitted when a client's broadcast receiver lagged and must resync state.
    ResyncRequired { topic: String, reason: String },
}

impl SubscriptionEvent {
    /// Subscription topic carried by this push event.
    #[must_use]
    pub fn topic(&self) -> &str {
        match self {
            Self::RunChanged { topic, .. }
            | Self::RunVoice { topic, .. }
            | Self::DecisionsChanged { topic, .. }
            | Self::MergeQueueChanged { topic, .. }
            | Self::InitiativesChanged { topic, .. }
            | Self::RunDeleted { topic, .. }
            | Self::ResyncRequired { topic, .. } => topic.as_str(),
        }
    }

    /// Wraps this event in a canonical JSON-RPC 2.0 `subscription.event` notification.
    #[must_use]
    pub fn into_notification(self) -> crate::rpc::RpcNotification {
        crate::rpc::RpcNotification::new(
            SUBSCRIPTION_EVENT_METHOD,
            serde_json::to_value(self).unwrap_or_default(),
        )
    }

    /// Decodes a canonical `subscription.event` JSON-RPC notification into a typed event.
    #[must_use]
    pub fn from_notification(notif: &crate::rpc::RpcNotification) -> Option<Self> {
        if notif.method != SUBSCRIPTION_EVENT_METHOD {
            return None;
        }
        serde_json::from_value(notif.params.clone()).ok()
    }
}

/// Where a workflow file is read from or saved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowPlace {
    Project,
    OtherProject { project: String },
    Person,
}

/// Compare-and-swap precondition for `workflow.save` and `config.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExpectedRevision {
    Absent,
    Revision { sha256: String },
}

/// Summary of one discoverable workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowSummaryView {
    pub name: String,
    pub place: WorkflowPlace,
    pub description: String,
    pub node_count: usize,
}

/// Detailed workflow inspection including exact source text and revision hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowSourceView {
    pub name: String,
    pub place: WorkflowPlace,
    pub source: String,
    pub revision: String,
    pub inputs: Vec<String>,
    pub gates: BTreeMap<String, Vec<String>>,
}

/// Raw configuration layer file source and SHA-256 revision for scoped `config.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigSourceView {
    pub scope: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Typed result of `config.get`: raw layer source when `scope` is passed, or the
/// merged resolved [`yunta_domain::config::Config`] when unscoped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ConfigGetResult {
    Source(ConfigSourceView),
    Resolved(Box<yunta_domain::config::Config>),
}

/// Static workflow check report returned by `workflow.check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowCheckView {
    pub ok: bool,
    pub diagnostics: Vec<WorkflowDiagnosticView>,
}

/// One diagnostic from `workflow.check` or `config.check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowDiagnosticView {
    pub rule: String,
    pub message: String,
    pub fix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
}

/// Graph representation of a workflow for CLI/TUI/Web rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowGraphView {
    pub workflow: String,
    pub nodes: Vec<GraphNodeView>,
    pub edges: Vec<GraphEdgeView>,
}

/// One node in [`WorkflowGraphView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphNodeView {
    pub id: String,
    pub kind: String,
    pub standby: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// One directed edge in [`WorkflowGraphView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GraphEdgeView {
    pub from: String,
    pub to: String,
    pub kind: String,
    pub label: String,
}

/// Health and sandbox probe status returned by `daemon.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStatusView {
    pub version: String,
    pub uptime_secs: u64,
    pub sandbox_backend: String,
    pub live_runs: usize,
    pub waiting_runs: usize,
    pub socket_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub active_clients: usize,
    #[serde(default)]
    pub failed_deliveries: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The trust store the daemon's own HTTP clients use.
    #[serde(default)]
    pub trust: DaemonTrustView,
    /// What a daemon screen says beside its rows, from [`daemon_notices`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<DaemonNotice>,
}

/// The state of the daemon's trust store, as `yunta doctor` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonTrustView {
    /// Why the daemon started with no trust store for its own HTTP clients; `None` when it has
    /// one. Its clients refuse to connect until the cause is repaired and the daemon restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<LaunchIssueView>,
    /// `network.ca_bundle` is set and this machine has no system roots file, so the file a
    /// launched tool that replaces its own roots reads holds the bundle alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bundle_without_system_roots: bool,
}

/// What a daemon screen says beside its rows, in order: each of `warnings`, then the state of
/// `trust`. The daemon words them once on [`DaemonStatusView::notices`], so the CLI, the TUI, the
/// desktop and the web say the same sentence.
#[must_use]
pub fn daemon_notices(warnings: &[String], trust: &DaemonTrustView) -> Vec<DaemonNotice> {
    let mut notices: Vec<DaemonNotice> = warnings
        .iter()
        .map(|warning| DaemonNotice {
            tone: DaemonNoticeTone::Warning,
            text: format!("Warning: {warning}"),
            fix: None,
        })
        .collect();
    if let Some(missing) = &trust.missing {
        notices.push(DaemonNotice {
            tone: DaemonNoticeTone::Problem,
            text: format!(
                "The daemon has no trust store for its own HTTP clients: {}",
                missing.message
            ),
            fix: Some(missing.fix.clone()),
        });
    }
    if trust.bundle_without_system_roots {
        notices.push(DaemonNotice {
                tone: DaemonNoticeTone::Note,
                text: "`network.ca_bundle` is set and this machine has no system roots file: a launched tool that replaces its own roots trusts the bundle alone.".to_string(),
                fix: None,
            });
    }
    notices
}

/// One thing a daemon screen says beside its rows, worded by [`daemon_notices`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonNotice {
    pub tone: DaemonNoticeTone,
    pub text: String,
    /// What repairs it, when the notice is a problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// How much a [`DaemonNotice`] matters to its reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DaemonNoticeTone {
    /// The daemon's own HTTP clients refuse to connect until it is repaired.
    Problem,
    /// A condition the daemon reports about itself.
    Warning,
    /// A fact about how launches trust certificates.
    Note,
}

/// Evolution domain owning one pending or applied migration item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MigrationDomain {
    StoreSchema,
    StoreProjections,
    PolicyState,
    ConfigYaml,
    WorkflowYaml,
    PacksLock,
}

/// Blocking vs advisory severity classification for a pending migration item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MigrationSeverity {
    Blocking,
    Advisory,
}

/// Operational risk category describing what applying one migration item mutates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MigrationRisk {
    DerivedRebuild,
    SchemaRepair,
    PolicyReset,
    UserFileEdit,
}

/// One pending storage, policy, or repository configuration migration item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingMigrationView {
    pub id: String,
    pub domain: MigrationDomain,
    pub severity: MigrationSeverity,
    pub risk: MigrationRisk,
    pub target: String,
    pub summary: String,
    pub preview: String,
    /// Backup path written before applying when a local backup is created (`None` on remote calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub reversible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
}

/// Current storage and repository migration plan returned by `migration.plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MigrationPlanView {
    pub ready: bool,
    pub maintenance_mode: bool,
    pub schema_version: u32,
    pub supported_schema_version: u32,
    pub projection_version: u32,
    pub supported_projection_version: u32,
    pub items: Vec<PendingMigrationView>,
}

/// Parameters for `migration.plan`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MigrationPlanParams {
    #[serde(default)]
    pub domain: Option<MigrationDomain>,
}

/// Parameters for `migration.apply`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MigrationApplyParams {
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default)]
    pub include_advisory: bool,
    #[serde(default)]
    pub expected_revisions: BTreeMap<String, String>,
}

/// One completed migration step reported by `migration.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppliedMigrationView {
    pub id: String,
    pub domain: MigrationDomain,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub detail: String,
}

/// Result returned by `migration.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MigrationApplyResult {
    pub ok: bool,
    pub applied: Vec<AppliedMigrationView>,
    pub remaining: Vec<PendingMigrationView>,
    pub maintenance_cleared: bool,
}

/// Installed pack summary returned by `pack.list` / `pack.audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PackSummary {
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub source: String,
    pub manifest: PackManifest,
}

/// Static readiness state of a provider's configured gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GatewayStatusState {
    /// Static gateway URL parsed and permitted by active policy.
    Configured,
    /// Dynamic gateway URL resolved only at session open or preflight.
    Dynamic,
    /// Static gateway declaration or reference is invalid.
    Invalid,
    /// Active organization policy rejects this gateway.
    PolicyDenied,
}

/// Static gateway summary attached to one [`ProviderStatusView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderGatewayStatusView {
    /// `true` for Yunta's built-in key-through-gateway; `false` for the provider's own
    /// `providers.<id>.gateway`.
    pub builtin: bool,
    /// Static scheme, host, and port origin when known (`None` for dynamic or invalid URLs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Network access class (`public` or `private`).
    pub access: yunta_domain::config::GatewayAccess,
    /// The state the launch value's issues give the gateway; what is wrong is in
    /// [`ProviderStatusView::issues`].
    pub state: GatewayStatusState,
}

/// Status of one configured provider CLI returned by `provider.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderStatusView {
    pub id: String,
    pub binary: String,
    pub available: bool,
    pub hosts: Vec<String>,
    pub loopback_ipc: bool,
    /// Requested runner models grouped by the CLI that handles each profile.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runner_models: BTreeMap<String, yunta_domain::config::ModelSelection>,
    /// Static gateway binding summary when this provider routes through a gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<ProviderGatewayStatusView>,
    /// What stops a session of this provider from launching on this machine under the run's
    /// default `loads:`, each with its fix, from the launch value a session builds. Empty when a
    /// session would launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<LaunchIssueView>,
}

/// How a provider's model catalog was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelDiscoverySource {
    Live,
    Observed,
    RollingAliases,
    Unavailable,
}

/// Discovered model capabilities and catalog for one provider CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderModelCatalogView {
    pub provider: String,
    pub source: ModelDiscoverySource,
    pub supports_auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Actionable client remediation hint attached to a [`PreflightIssue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemediationAction {
    InitProject,
    EditConfig { scope: String },
    CheckProviders,
    RunMigrate,
    InspectWorkflow { workflow: String },
}

/// Machine-readable classification for one preflight blocker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum PreflightIssueKind {
    ProjectNotInitialized,
    ConfigInvalid {
        scope: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        column: Option<usize>,
    },
    MissingRunners {
        runners: Vec<String>,
    },
    MissingCommands {
        commands: Vec<String>,
    },
    /// The launch value of a provider a session of this run would start refuses it: `issue` is
    /// the issue's code, and the [`PreflightIssue`]'s message and fix are the issue's own.
    Provider {
        provider: String,
        issue: String,
    },
    WorkflowNotFound {
        workflow: String,
    },
    WorkflowInvalid {
        rule: String,
    },
    InputInvalid {
        input: String,
        rule: String,
    },
    PolicyDenied {
        rule: String,
    },
    ParallelRunsCap {
        active: usize,
        limit: u32,
    },
    BaseRefInvalid,
    MaintenanceRequired,
    GatewayUnavailable {
        provider: String,
    },
}

/// One structured preflight blocker surfaced by `run.preflight`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PreflightIssue {
    pub kind: PreflightIssueKind,
    pub message: String,
    pub fix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<RemediationAction>,
}

/// Typed result of `project.init` (both preview `dry_run: true` and applied `dry_run: false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectInitView {
    pub ok: bool,
    pub dry_run: bool,
    pub wrote_config: bool,
    pub project_root: String,
    pub primary_provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_provider: Option<String>,
    pub detected_providers: Vec<String>,
    pub test_command: String,
    pub read_allow: Vec<String>,
    pub config_yaml: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starter_pack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Machine-readable input type exposed in [`WorkflowInputView`] for interactive launch forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowInputKind {
    Text,
    Bool,
    Int,
    Enum,
    Document {
        document: yunta_domain::document::DocumentKind,
    },
}

impl WorkflowInputKind {
    /// Converts this protocol input kind into its domain [`yunta_domain::workflow::InputType`].
    #[must_use]
    pub const fn to_domain(self) -> yunta_domain::workflow::InputType {
        match self {
            Self::Text => yunta_domain::workflow::InputType::Text,
            Self::Bool => yunta_domain::workflow::InputType::Bool,
            Self::Int => yunta_domain::workflow::InputType::Int,
            Self::Enum => yunta_domain::workflow::InputType::Enum,
            Self::Document { document } => yunta_domain::workflow::InputType::Document(document),
        }
    }
}

impl From<yunta_domain::workflow::InputType> for WorkflowInputKind {
    fn from(kind: yunta_domain::workflow::InputType) -> Self {
        match kind {
            yunta_domain::workflow::InputType::Text => Self::Text,
            yunta_domain::workflow::InputType::Bool => Self::Bool,
            yunta_domain::workflow::InputType::Int => Self::Int,
            yunta_domain::workflow::InputType::Enum => Self::Enum,
            yunta_domain::workflow::InputType::Document(document) => Self::Document { document },
        }
    }
}

/// Validation failure for one form input checked against [`WorkflowInputView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputCheckError {
    MissingRequired,
    InvalidValue(&'static str),
}

/// Declared workflow input metadata returned by `run.preflight`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowInputView {
    pub name: String,
    pub kind: WorkflowInputKind,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// True when the top-level `request` field populates this input
    /// (`name == "request"` or workflow declaration `request: true`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_request: bool,
}

impl WorkflowInputView {
    /// Validates a trimmed interactive form input string (matching the trimmed values
    /// submitted by interactive forms; `None` or whitespace-only is omitted from
    /// the submitted `run.start` payload) using the canonical domain parser.
    pub fn check_form_value(&self, raw: Option<&str>) -> Result<(), InputCheckError> {
        let trimmed = raw.map(str::trim).unwrap_or("");
        if trimmed.is_empty() {
            if self.required && self.default.is_none() {
                return Err(InputCheckError::MissingRequired);
            }
            return Ok(());
        }
        yunta_domain::scheduler::input_value_for_parts(self.kind.to_domain(), &self.values, trimmed)
            .map(|_| ())
            .map_err(InputCheckError::InvalidValue)
    }
}

/// Result of `run.preflight` validating workflow, inputs, config, and disk/slot budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PreflightReport {
    pub ok: bool,
    pub workflow: String,
    pub base_sha: String,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub issues: Vec<PreflightIssue>,
    #[serde(default)]
    pub project_initialized: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<WorkflowInputView>,
}

/// Result of `run.verify` validating receipt integrity and delivery verdicts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct VerifyReport {
    pub run_id: RunId,
    pub ok: bool,
    pub receipt_digest: Option<Digest>,
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Receipt>,
}

/// Aggregated token, session, and wall-clock statistics returned by `run.stats`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StatsView {
    pub runs: usize,
    pub sessions: usize,
    pub tokens: TokenTotals,
    pub weighted_tokens: u64,
    pub cache_hit_rate: f64,
    pub wall_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_get_result_discriminates_source_and_resolved() {
        let src = ConfigSourceView {
            scope: "project".to_string(),
            source: "commands: {}\n".to_string(),
            revision: Some("abc".to_string()),
        };
        let src_json = serde_json::to_value(&src).unwrap();
        let decoded_src: ConfigGetResult = serde_json::from_value(src_json).unwrap();
        assert_eq!(decoded_src, ConfigGetResult::Source(src));

        let cfg = yunta_domain::config::Config::default();
        let cfg_json = serde_json::to_value(&cfg).unwrap();
        let decoded_cfg: ConfigGetResult = serde_json::from_value(cfg_json).unwrap();
        assert_eq!(decoded_cfg, ConfigGetResult::Resolved(Box::new(cfg)));
    }

    #[test]
    fn subscription_event_round_trips_all_variants_including_empty_decisions() {
        let cleared = SubscriptionEvent::DecisionsChanged {
            topic: "decisions".to_string(),
            run_id: RunId::example(),
            revision: 4,
            decisions: Vec::new(),
        };
        let notif = cleared.clone().into_notification();
        assert_eq!(notif.method, SUBSCRIPTION_EVENT_METHOD);
        assert_eq!(notif.params["kind"], "decisions_changed");
        assert_eq!(notif.params["topic"], "decisions");
        assert_eq!(SubscriptionEvent::from_notification(&notif), Some(cleared));

        let voice = SubscriptionEvent::RunVoice {
            topic: format!("run:{}/voice", RunId::example()),
            run_id: RunId::example(),
            message: VoiceMessage {
                run_id: RunId::example(),
                session_id: SessionId::example(),
                seq: 1,
                turn: None,
                kind: "voice".to_string(),
                text: "hello".to_string(),
            },
        };
        let voice_notif = voice.clone().into_notification();
        assert_eq!(voice_notif.method, SUBSCRIPTION_EVENT_METHOD);
        assert_eq!(voice_notif.params["kind"], "run_voice");
        assert_eq!(
            SubscriptionEvent::from_notification(&voice_notif),
            Some(voice)
        );

        let init = SubscriptionEvent::InitiativesChanged {
            topic: "initiatives".to_string(),
            initiative_id: "release-q1".to_string(),
            state: yunta_domain::initiative::InitiativeState::Running,
        };
        let init_notif = init.clone().into_notification();
        assert_eq!(init_notif.params["kind"], "initiatives_changed");
        assert_eq!(
            SubscriptionEvent::from_notification(&init_notif),
            Some(init)
        );
    }

    #[test]
    fn workflow_input_view_check_form_value_covers_all_kinds_and_defaults() {
        let req_text = WorkflowInputView {
            name: "request".into(),
            kind: WorkflowInputKind::Text,
            required: true,
            default: None,
            description: Some("What needs to be fixed".into()),
            values: Vec::new(),
            is_request: true,
        };
        assert_eq!(
            req_text.check_form_value(None),
            Err(InputCheckError::MissingRequired)
        );
        assert_eq!(
            req_text.check_form_value(Some("   \t\n")),
            Err(InputCheckError::MissingRequired)
        );
        assert_eq!(req_text.check_form_value(Some("  Fix crash  ")), Ok(()));

        let opt_text = WorkflowInputView {
            required: false,
            ..req_text.clone()
        };
        assert_eq!(opt_text.check_form_value(None), Ok(()));
        assert_eq!(opt_text.check_form_value(Some("   ")), Ok(()));

        let req_with_default = WorkflowInputView {
            default: Some("fallback".into()),
            ..req_text
        };
        assert_eq!(req_with_default.check_form_value(None), Ok(()));
        assert_eq!(req_with_default.check_form_value(Some("  ")), Ok(()));

        let bool_inp = WorkflowInputView {
            name: "proof".into(),
            kind: WorkflowInputKind::Bool,
            required: false,
            default: Some("true".into()),
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        assert_eq!(bool_inp.check_form_value(Some(" true ")), Ok(()));
        assert_eq!(bool_inp.check_form_value(Some("false")), Ok(()));
        assert_eq!(
            bool_inp.check_form_value(Some("maybe")),
            Err(InputCheckError::InvalidValue("true or false"))
        );

        let int_inp = WorkflowInputView {
            name: "limit".into(),
            kind: WorkflowInputKind::Int,
            required: true,
            default: None,
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        assert_eq!(
            int_inp.check_form_value(Some("")),
            Err(InputCheckError::MissingRequired)
        );
        assert_eq!(int_inp.check_form_value(Some(" -42 ")), Ok(()));
        assert_eq!(
            int_inp.check_form_value(Some("abc")),
            Err(InputCheckError::InvalidValue("an integer"))
        );

        let enum_inp = WorkflowInputView {
            name: "mode".into(),
            kind: WorkflowInputKind::Enum,
            required: true,
            default: None,
            description: None,
            values: vec!["hold".into(), "publish".into()],
            is_request: false,
        };
        assert_eq!(enum_inp.check_form_value(Some(" hold ")), Ok(()));
        assert_eq!(
            enum_inp.check_form_value(Some("other")),
            Err(InputCheckError::InvalidValue(
                "one of the declared enum values"
            ))
        );

        let tasks_inp = WorkflowInputView {
            name: "plan".into(),
            kind: WorkflowInputKind::Document {
                document: yunta_domain::document::DocumentKind::Tasks,
            },
            required: false,
            default: None,
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        assert_eq!(
            tasks_inp.check_form_value(Some(r#"{"summary":"ok","tasks":[]}"#)),
            Ok(())
        );
        assert_eq!(
            tasks_inp.check_form_value(Some("not-json")),
            Err(InputCheckError::InvalidValue("a tasks document in JSON"))
        );

        let findings_inp = WorkflowInputView {
            name: "review".into(),
            kind: WorkflowInputKind::Document {
                document: yunta_domain::document::DocumentKind::Findings,
            },
            required: false,
            default: None,
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        assert_eq!(
            findings_inp.check_form_value(Some(r#"{"findings":[]}"#)),
            Ok(())
        );
        assert_eq!(
            findings_inp.check_form_value(Some("{}")),
            Err(InputCheckError::InvalidValue("a findings document in JSON"))
        );

        let spec_inp = WorkflowInputView {
            name: "spec".into(),
            kind: WorkflowInputKind::Document {
                document: yunta_domain::document::DocumentKind::Spec,
            },
            required: false,
            default: None,
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        assert_eq!(spec_inp.check_form_value(Some("plain prose spec")), Ok(()));
    }
}
