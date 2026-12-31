//! Snapshot views, decision menus, notes views, and subscription payloads.
//!
//! Every client reads these folded snapshots from the daemon instead of folding
//! raw events itself.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::config::{AgentProfileIcon, ConfigScope, KnownCli, LoadsPolicy};
use yunta_domain::document::{
    FindingSeverity, PackManifest, Part, Passage, QuestionsDocument, Receipt,
};
use yunta_domain::event::{
    CapKind, DecisionKind, FailureKind, RunFollows, RunOutcome, RunStatus, StopReason,
};
use yunta_domain::grant::{GrantMoment, GrantProposal};
use yunta_domain::id::{
    AgentName, DecisionId, Digest, NodePath, OptionId, ProviderId, RunId, SessionId, Timestamp,
};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::model::{ExactModel, Model, ModelRule, ProviderModels};
use yunta_domain::plan::approval::PlanApproval;
use yunta_domain::plan::card::{PlanCard, PlanStepState};
use yunta_domain::plan::PlanDocument;
use yunta_domain::relay::{SessionFacts, SessionRecord};
use yunta_domain::session_model::{StandInView, TookOverView};
use yunta_domain::spend::{LimitRefusal, Measure, Prices, SpendLimit, TokenTotals};
use yunta_domain::visits::VisitsSign;

use crate::error::{ErrorCode, ProtocolError};
use crate::methods::PreflightMode;
use crate::usage::{LimitOrigin, LimitReachedView, LowQuotaView, PlanFitView, UsageView};

pub use yunta_domain::event::{RunTarget as RunTargetView, Surface as RunViewSurface};
pub use yunta_domain::outline::{
    BaseStatus, EarlyAnswer, EarlyDecision, RouteStop, RouteStopKind, RunOutline, SessionStanding,
    StepStanding,
};
pub use yunta_domain::visits::RepeatVisits;

/// Paged list response carrying an opaque continuation cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Page<T> {
    pub items: Vec<T>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// A visit that failed. Only the command status is public, never its log or rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeFailureView {
    pub node: NodePath,
    pub visit: u32,
    /// The visits of the step up to this one, once the run had to come back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<VisitsSign>,
    pub at: Timestamp,
    pub kind: FailureKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Complete folded snapshot of one run returned by `run.get` and `run:<id>` attach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunView {
    pub id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<RunTargetView>,
    pub revision: u64,
    pub workflow: String,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    /// The limit the run stopped at, its own or its project's. One a person has yet to answer is
    /// in its decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<LimitReachedView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    pub base_sha: String,
    pub head_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub route: RouteView,
    /// How many times the run had to come back to a step or a delivery check.
    pub repeat_visits: RepeatVisits,
    pub tasks: Vec<TaskView>,
    pub decisions: Vec<DecisionSummaryView>,
    /// In the order they happened, also those of a step that worked out later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<NodeFailureView>,
    /// The earlier run this one was started to follow, while it still exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<RunFollows>,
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
    /// How somebody outside Yunta names this run: the item it started from, what a bridge added
    /// later and the web address of its pull request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_refs: Vec<String>,
    /// Canonical project key that owns this run (when registered or recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The session a stopped run was on, for a resume with another model. Absent while a failed
    /// step waits for its answer: a resume goes back to that question, which takes the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_on: Option<StoppedSessionView>,
    /// When a held run goes on by itself: the first of the days its plan waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumes_at: Option<Timestamp>,
}

/// How far a run had come when a view of it was read. Of two views of one run, the one that saw it
/// further was read later.
///
/// Between log entries an open turn accumulates tokens. Its settlement advances the revision
/// and can reset the count to zero. After the run ends its pull request can still merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RunProgress {
    pub revision: u64,
    merged: bool,
    in_progress_tokens: u64,
}

impl RunView {
    #[must_use]
    pub fn progress(&self) -> RunProgress {
        RunProgress {
            revision: self.revision,
            merged: self
                .pull_request
                .as_ref()
                .is_some_and(PullRequestView::is_merged),
            in_progress_tokens: self
                .usage
                .meter
                .as_ref()
                .map_or(0, |meter| meter.in_progress.tokens),
        }
    }

    /// The last delivery judgment only applies to the commit it checks.
    pub fn current_delivery(&self) -> Option<&DeliveryView> {
        self.delivery
            .last()
            .filter(|d| !self.head_commit.is_empty() && d.commit == self.head_commit)
    }

    /// The open decision a list names for the run: of the ones its reader may answer, the first to
    /// expire, and one that somebody else must answer when there is no other.
    pub fn named_decision(&self) -> Option<&DecisionSummaryView> {
        let open = self.decisions.iter().filter(|held| held.open);
        open.min_by_key(|held| {
            let somebody_else = held.can_resolve == Some(false);
            (
                held.kind == DecisionKind::PullRequest,
                somebody_else,
                held.expires_at.is_none(),
                held.expires_at,
            )
        })
    }
    /// Whether the run waits solely for the forge. A person's open decision takes precedence.
    #[must_use]
    pub fn watching_pull_request(&self) -> bool {
        self.status == RunStatus::Waiting
            && self
                .named_decision()
                .is_some_and(|held| held.kind == DecisionKind::PullRequest)
    }

    /// Each open step waiting on the forge and the conditions it still needs.
    pub fn pull_request_waits(&self) -> impl Iterator<Item = (&NodePath, &str)> {
        self.decisions
            .iter()
            .filter(|decision| decision.open)
            .filter_map(|decision| Some((&decision.node, decision.pull_request_wait.as_deref()?)))
    }

    /// Whether a follower waits for the run to continue without a human decision.
    #[must_use]
    pub fn goes_on_by_itself(&self) -> bool {
        self.status.goes_on_by_itself() || self.watching_pull_request()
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

    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        let sessions = self.sessions.into_iter().map(SessionView::without_prices);
        let decisions = self
            .decisions
            .into_iter()
            .map(DecisionSummaryView::without_prices);
        Self {
            stop_reason: self.stop_reason.map(StopReason::without_prices),
            limit_reached: self.limit_reached.map(LimitReachedView::without_prices),
            decisions: decisions.collect(),
            sessions: sessions.collect(),
            usage: self.usage.without_prices(),
            ..self
        }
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
    /// The route as a person follows it, from [`yunta_domain::outline`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stops: Vec<RouteStop>,
}

impl RouteView {
    /// The steps of the run. One that it may enter later, such as a repair, is none of them until
    /// it does.
    pub fn steps(&self) -> impl DoubleEndedIterator<Item = &NodeRouteView> {
        self.nodes
            .iter()
            .filter(|node| node.in_walk || node.visits > 0)
    }

    /// The stops as a run on its way shows them. Where the run is stands out, so a gate it has
    /// yet to reach reads like every other stop ahead.
    #[must_use]
    pub fn rail(&self) -> Vec<RouteStop> {
        let mut stops = self.stops.clone();
        for stop in &mut stops {
            if matches!(stop.standing, StepStanding::Asks | StepStanding::Answered) {
                stop.standing = StepStanding::Ahead;
            }
        }
        stops
    }

    /// The stop whose agent is at work, or the first whose agent is to come. The workflow a call
    /// runs may have its own.
    #[must_use]
    pub fn next_agent(&self) -> Option<&RouteStop> {
        let at = |standing| {
            let mut stops = self.stops.iter();
            stops.find(move |stop| {
                stop.standing == standing
                    && matches!(stop.kind, RouteStopKind::Agent | RouteStopKind::Call)
            })
        };
        at(StepStanding::Running).or_else(|| at(StepStanding::Ahead))
    }
}

/// One node in the run's route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeRouteView {
    /// Independent review roles and the sessions with evidence for this candidate.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub review_roles: BTreeMap<String, Option<SessionId>>,
    /// The step's session, or one for each of its reviewers. Empty when it opens none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<SeatView>,
    pub path: NodePath,
    pub kind: String,
    pub in_walk: bool,
    /// Why the run did not enter it. Absent for a node that ran, whatever the walk says of it now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_reason: Option<String>,
    pub standing: StepStanding,
    pub visits: u32,
    /// Absent until the run had to come back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<VisitsSign>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_by: Option<DecisionId>,
}

/// One session a step opens and the model it starts with, as the run fixed it. Not
/// [`SessionView`], which a session has once it opens, and which can run a fallback's model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SeatView {
    /// Which reviewer it is, or its agent profile when the step has one session.
    pub role: AgentName,
    pub agent_profile: AgentName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<yunta_domain::roles::RoleBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    /// The CLI it starts on, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    /// What people call the model and its effort: `Opus 5.6 · High`, or `Antigravity default`
    /// when nothing says the version.
    pub model: String,
    /// Whether a person picked it for this run.
    pub picked: bool,
}

/// Folded state of one task within a `tasks` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskView {
    pub id: String,
    pub title: String,
    pub state: PlanStepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Lightweight decision metadata embedded in [`RunView`] (full documents load via `decision.get`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionSummaryView {
    /// The caller may resolve this decision. Shared notifications omit caller permissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_resolve: Option<bool>,
    pub id: DecisionId,
    pub kind: DecisionKind,
    pub node: NodePath,
    pub open: bool,
    /// What remains for the forge to confirm on this visit, in the words of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request_wait: Option<String>,
    /// Whether the checks of a delivery failed and not the step at `node`, as
    /// [`DecisionView::about_the_checks`] says it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub about_the_checks: bool,
    /// The limit it asks about, while it is open. Absent for any other decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<LimitReachedView>,
    pub note_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_option: Option<OptionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

impl DecisionSummaryView {
    /// A human decision belongs in the inbox even if only someone else may answer it.
    #[must_use]
    pub fn asks_person(&self) -> bool {
        self.open && self.kind != DecisionKind::PullRequest
    }

    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            limit_reached: self.limit_reached.map(LimitReachedView::without_prices),
            ..self
        }
    }
}

/// Full hydrated view of a decision returned by `decision.get`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionView {
    pub id: DecisionId,
    pub run: RunId,
    /// The revision of the run this was read at. An answer that carries it as `expected_revision`
    /// is recorded only while the run still stands there.
    pub revision: u64,
    pub kind: DecisionKind,
    pub node: NodePath,
    pub open: bool,
    pub question: String,
    /// What to know to answer. For a question about one step, what the plan says to look at: `After
    /// 4 days with no difference.` For a gate that shows the change, what was left out of it:
    /// `Steps 7 and 8 were left out.`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub menu: Vec<DecisionMenuEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<RecommendationView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanDocument>,
    /// `plan` as a person reads it, the same as in the thread of its run: proposed at the gate that
    /// shows it, and as building it stands at any other decision. The engine gives one with every
    /// plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<PlanCard>,
    /// What a yes to `plan` starts, how far the run goes by itself from there, and the ways it can
    /// go for this plan alone. Absent once it is answered, and where no step waits to go by the
    /// plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<PlanApproval>,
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
    /// The places of the evidence that whoever reads this has opened, on any screen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opened_places: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_round: Option<RoundComparisonView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_option: Option<OptionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_text: Option<String>,
    /// Server-derived validated inputs for a published operation handoff, shown only to authorized owner approvers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub operation_inputs: BTreeMap<String, String>,
    /// Whether what failed is the checks of a delivery and not the step at `node`, which has not
    /// started: a retry judges the same commit again. Never true of another kind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub about_the_checks: bool,
    /// What stopped the launch of the node's last visit, each with its fix, written for the
    /// reader of this view. Empty unless the visit failed before its CLI started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch_issues: Vec<LaunchIssueView>,
    /// What the configuration says now that differs from what the run froze, for a decision
    /// that lists `rebind`. Absent when nothing differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_drift: Option<ConfigDriftView>,
    /// The session a failure decision is about, for a retry with another model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_on: Option<StoppedSessionView>,
    /// Why the rest of `plan` may not fit in what the run has left. Absent when it does, when
    /// nothing limits the run, and before a task of it starts, since only those tell what one uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub may_not_fit: Option<PlanFitView>,
}

/// The step a run cannot go on with, so a person can pick another model for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoppedSessionView {
    pub step: NodePath,
    /// The role the workflow asks for, whose sessions the pick is for.
    pub role: AgentName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    /// The one reviewer the pick is for, when it cannot be for every session of `role`: the step
    /// takes several reviewers from it, and they must differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_role: Option<AgentName>,
    /// The provider of `model`.
    pub provider: ProviderId,
    /// The model a plain retry starts on, when the run knows it: the first one of the step's line,
    /// whoever ran last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ExactModel>,
    /// The models a provider refused the last time this run asked for them, and the ones that did
    /// not take a flagged request of this step, whether Yunta launched them or a CLI put them in
    /// the place of another, so no screen proposes one. A person can still pick it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<ExactModel>,
    /// What the step's reviewers must not share, and the models of the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct: Option<DistinctFrom>,
}

/// The other reviewers of a step whose models a pick must stay clear of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DistinctFrom {
    pub by: Distinct,
    pub others: Vec<ExactModel>,
}

/// What the reviewers of a step must not share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Distinct {
    Provider,
    Model,
}

/// What a person's configuration says now that differs from what the run froze at its start,
/// worded by the engine so every screen paints the same lines. Read each time the decision is
/// shown. Nothing here changes the run until `rebind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigDriftView {
    /// The first line: the file that defines the changed agent profiles now, as the project names it,
    /// or the configuration (`Your .yunta/config.yaml changed since this run started:`). Never a
    /// path of this machine.
    pub heading: String,
    /// The agent profile definitions `rebind` would apply.
    #[serde(default)]
    pub agent_profiles: Vec<AgentProfileChangeView>,
    /// The sentence that names what else the configuration changed, which a live run keeps
    /// until a new run takes it. Absent when nothing else changed. Not an agent profile change: `rebind`
    /// applies those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
}

/// One agent profile `rebind` would apply, or applied: the definition the run has, or had, and the one
/// it gets, each as its rule reads (`Latest Opus · High`), with the CLI when that changes too
/// (`Latest Opus on Claude Code`), and with what takes over from it when its list changes
/// (`Latest Opus · High · if it can't run: spare, then Latest GPT Astra · High`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfileChangeView {
    pub agent_profile: AgentName,
    /// Absent when the run has no definition of the agent profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub to: String,
}

/// What a `grant` option proposes, so a screen can prefill the amount and a caller can read it
/// without parsing words. Resolving `grant` with no amount applies it. `run.grant_preview` answers
/// one for a limit that stopped nothing, which only an amount a person sends applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GrantProposalView {
    pub cap: CapKind,
    /// The proposal in the notation the configuration takes for the cap's limit (`$7`, `7m 30s`,
    /// `512MiB`): the text a screen prefills and sends back, which grants exactly what was
    /// offered. Empty for who may not see prices, when it is one.
    pub amount: String,
    /// The node whose cap rises. Absent for a grant to the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
    /// What is used of the cap, in the unit `cap` is kept in: millionths of a dollar,
    /// tokens, milliseconds, bytes or a count.
    pub used: u64,
    /// Its limit, in the same unit.
    pub allowed: u64,
    /// What is used of that limit alone, before any grant, whichever limit is the closest one.
    /// Absent for a cap that counts neither dollars nor tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<Meter>,
    /// The amounts a person can tap, the smallest first and the proposal among them. Empty for a
    /// cap that counts neither dollars nor tokens, and for who may not see prices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<GrantChoice>,
    /// What the `text` of the request would do as the amount. Absent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written: Option<WrittenAmount>,
}

/// An amount a person can grant with one tap, and what it would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GrantChoice {
    /// What a screen shows on it and sends back: `$7`, `10M`.
    pub amount: String,
    /// The name of the option with that amount: `Grant the run $7 more`.
    pub label: String,
    /// Where it leaves the limit: `New limit $32, $5.55 left`.
    pub line: String,
    /// The meter as the grant would leave it. Absent when nobody has one for what stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub then: Option<Meter>,
}

/// What a text a person wrote would do as the amount of a grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WrittenAmount {
    /// It would do what the [`GrantChoice`] of that amount does.
    Grants {
        /// The name of the option with that amount: `Grant the run 7 more visits`.
        label: String,
        /// Where it leaves the limit: `New limit $32, $5.55 left`.
        line: String,
        /// The meter as the grant would leave it. Absent when nobody has one for what stopped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        then: Option<Box<Meter>>,
    },
    /// Why nothing can be granted with it: it is no amount, or more than the run may have.
    Refused { reason: String },
}

impl GrantProposalView {
    /// `proposal` as a person reads it. `now` is what the run or the session has used of the
    /// limit, from [`run_metered`](crate::usage::run_metered) or
    /// [`session_metered`](crate::usage::session_metered). A session that ended keeps its meter,
    /// and the grant leaves none: the next one of its step has all of the new limit. `most` is what
    /// an organization leaves to grant.
    #[must_use]
    pub fn of(proposal: &GrantProposal, now: Option<&Metered>, most: Option<u64>) -> Self {
        let choices = proposal.choices(most).into_iter().map(|amount| {
            let proposal = GrantProposal {
                amount,
                ..proposal.clone()
            };
            GrantChoice::of(&proposal, now)
        });
        let alone = proposal.cap.measure().zip(now);
        let alone = alone.and_then(|(measure, now)| {
            let limit = SpendLimit::only(measure, now.limit.of(measure)?);
            Meter::read(Metered {
                limit,
                ended: false,
                ..*now
            })
        });
        Self {
            now: alone,
            cap: proposal.cap,
            amount: proposal.cap.notation().write(proposal.amount),
            node: proposal.node.clone(),
            used: proposal.used,
            allowed: proposal.allowed,
            choices: choices.collect(),
            written: None,
        }
    }

    /// The same for who may not see prices: a grant of dollars says nothing of how many.
    #[must_use]
    pub fn without_prices(self) -> Self {
        let cap = self.cap;
        let written = self.written.map(|written| written.without_prices(cap));
        let now = self.now.map(Meter::without_prices);
        if !grants_dollars(cap) {
            let choices = self.choices.into_iter().map(GrantChoice::without_prices);
            return Self {
                now,
                choices: choices.collect(),
                written,
                ..self
            };
        }
        Self {
            now,
            amount: String::new(),
            used: 0,
            allowed: 0,
            choices: Vec::new(),
            written,
            ..self
        }
    }

    /// The name of its option for who may not see prices, which says what share of the limit it
    /// adds. `None` when the name has no dollars.
    fn label_without_prices(&self) -> Option<String> {
        if !grants_dollars(self.cap) {
            return None;
        }
        let proposal = GrantProposal {
            cap: self.cap,
            amount: self.cap.notation().parse(&self.amount).ok()?,
            node: self.node.clone(),
            used: self.used,
            allowed: self.allowed,
            moment: GrantMoment::AtStop {
                wanted: None,
                kept: 0,
            },
        };
        Some(proposal.label(Prices::Hidden))
    }
}

fn grants_dollars(cap: CapKind) -> bool {
    cap.measure() == Some(Measure::Cost)
}

impl GrantChoice {
    /// What `proposal` does, whether or not it is the amount that is proposed.
    fn of(proposal: &GrantProposal, now: Option<&Metered>) -> Self {
        let goes_on = now.filter(|now| !now.ended);
        let raised = proposal.cap.measure().zip(goes_on);
        Self {
            amount: proposal.cap.notation().write(proposal.amount),
            label: proposal.label(Prices::Shown),
            line: proposal.new_limit(now),
            then: raised
                .and_then(|(measure, now)| Meter::read(now.raised(measure, proposal.amount))),
        }
    }

    fn without_prices(self) -> Self {
        Self {
            then: self.then.map(Meter::without_prices),
            ..self
        }
    }
}

impl WrittenAmount {
    /// What `proposal` would do, with the amount a person wrote. `now` is as in
    /// [`GrantProposalView::of`].
    #[must_use]
    pub fn grants(proposal: &GrantProposal, now: Option<&Metered>) -> Self {
        let GrantChoice {
            label, line, then, ..
        } = GrantChoice::of(proposal, now);
        Self::Grants {
            label,
            line,
            then: then.map(Box::new),
        }
    }

    /// The same for who may not see prices. Whoever wrote the amount knows it, so its name stays,
    /// and a limit in dollars is told as how much of it would be used.
    fn without_prices(self, cap: CapKind) -> Self {
        match self {
            Self::Grants { label, line, then } => {
                let then = then.map(|then| Box::new(then.without_prices()));
                let line = if grants_dollars(cap) {
                    then.as_ref()
                        .map_or_else(String::new, |then| then.amount.clone())
                } else {
                    line
                };
                Self::Grants { label, line, then }
            }
            Self::Refused { reason } => Self::Refused { reason },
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
    pub agent_profile: Option<String>,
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
    pub base_status: BaseStatus,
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
    /// Which return to `to_node` taking it would be, from 1. Not the round of the plan that comes
    /// back: the first return brings the second plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_round: Option<u32>,
    /// The most returns its workflow allows. Absent when it sets no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
    /// The steps the run goes on with, when it does not send work back: the ones the answer lets
    /// start. Empty when only the delivery is left, and when a call has to end to know them.
    #[serde(default)]
    pub next_nodes: Vec<NodePath>,
    /// How many tasks the plan holds, when a step that builds it is next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_task_count: Option<usize>,
    #[serde(default)]
    pub settles_findings: BTreeMap<String, usize>,
    #[serde(default)]
    pub note_routing: Vec<NoteDestination>,
    pub recommended: bool,
    /// What the option is called, in sentence case: as its workflow names it, or as the engine
    /// does, with the amount and scope a grant proposes. The thread says the same once it is taken.
    pub label: String,
    /// What a `grant` option proposes. Absent on every other option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<GrantProposalView>,
    /// The steps of the plan that nobody does once it is taken: `Steps 7 and 8 stay undone.`
    /// Absent on every option but the one that leaves a step out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaves_undone: Option<String>,
}

impl DecisionView {
    /// Whether a bridge can ask a person to answer this decision.
    #[must_use]
    pub fn asks_person(&self) -> bool {
        self.open && self.kind != DecisionKind::PullRequest
    }

    /// The same for who may not see prices. The engine words `question`, and the reasons an option
    /// is not offered and an amount is refused, for their reader: this takes the dollars out of
    /// what the options grant and of what was granted.
    #[must_use]
    pub fn without_prices(self) -> Self {
        // The text of a grant is its amount, and of dollars when nothing says of what.
        let granted_dollars = self.kind == DecisionKind::Cap
            && self.resolved_option.as_ref().is_some_and(|taken| {
                let entry = self.menu.iter().find(|entry| entry.option == *taken);
                let grant = entry.and_then(|entry| entry.grant.as_ref());
                taken.as_str() == "grant" && grant.is_none_or(|grant| grants_dollars(grant.cap))
            });
        Self {
            resolved_text: self.resolved_text.filter(|_| !granted_dollars),
            menu: self
                .menu
                .into_iter()
                .map(DecisionMenuEntry::without_prices)
                .collect(),
            may_not_fit: self.may_not_fit.map(PlanFitView::without_prices),
            ..self
        }
    }
}

impl DecisionMenuEntry {
    /// The same for who may not see prices: a grant of dollars says what share of the limit it
    /// adds.
    #[must_use]
    pub fn without_prices(self) -> Self {
        let hidden = self
            .grant
            .as_ref()
            .and_then(GrantProposalView::label_without_prices);
        Self {
            label: hidden.unwrap_or(self.label),
            grant: self.grant.map(GrantProposalView::without_prices),
            ..self
        }
    }

    /// How many more times it can send work back once it is taken. `None` when its workflow sets
    /// no limit, and when it sends nothing back.
    #[must_use]
    pub fn returns_left(&self) -> Option<u32> {
        Some(self.max_rounds?.saturating_sub(self.next_round?))
    }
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
    /// The reader wrote it, whichever of their names it is under.
    #[serde(default)]
    pub mine: bool,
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
}

/// Comparison between the current gate round and the round before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoundComparisonView {
    pub option_taken: OptionId,
    /// The text of an answer that sent no work back. One that did is the first of `notes`, with
    /// what the agent answered to it.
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
    /// What its reviewer says of it beyond the summary. Only the thread of the run has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_criterion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

/// What one session did and used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionAccounting {
    /// The role credited for this session, even when a fallback executes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_commit: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// By the turns that ended, by kind.
    pub tokens: TokenTotals,
    /// What it used, the turn under way included, against its own limit when it has one. Absent
    /// when it used nothing and has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<Meter>,
    pub turns: u64,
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
    pub agent_profile: String,
    /// The agent profile's icon when this session opens. A rebind leaves earlier sessions alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    pub provider: String,
    /// The CLI it runs on, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    /// The model it was asked to run, whatever its CLI put in its place.
    pub model: String,
    /// What people call that model: `Opus 5.6`.
    pub model_name: String,
    /// The effort it runs at. Absent when nobody asked for one and its CLI does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// What it must not share with the other reviewers of its step. Nobody takes over from such a
    /// reviewer, because the next one could be what another reviewer runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct: Option<Distinct>,
    /// The session whose work this one goes on with, without a person starting it again. People
    /// read both as one conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goes_on_from: Option<SessionId>,
    /// The model it took over from, when the one before it could not go on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took_over: Option<TookOverView>,
    /// The model its CLI put in the place of `model`, while one runs. In a session that ended,
    /// the one that ran last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in: Option<StandInView>,
    /// The others that its CLI put there and that answered part of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_stand_ins: Vec<StandInView>,
    /// Whether its process lives. Not whether anybody waits for it, which `standing` says.
    pub active: bool,
    pub standing: SessionStanding,
    /// The box the session ran in, as its launch recorded it: never the reader's machine.
    pub backend: yunta_domain::launch::SandboxBackend,
}

impl SessionView {
    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            accounting: self.accounting.map(|accounting| SessionAccounting {
                meter: accounting.meter.map(Meter::without_prices),
                ..accounting
            }),
            ..self
        }
    }
}

impl SessionRecord for SessionView {
    fn facts(&self) -> SessionFacts<'_> {
        let accounting = self.accounting.as_ref();
        SessionFacts {
            id: &self.id,
            goes_on_from: self.goes_on_from.as_ref(),
            node: &self.node,
            task: accounting.and_then(|it| it.task.as_deref()),
            role: accounting.and_then(|it| it.review_role.as_deref()),
            provider: &self.provider,
            cli: self.cli,
            model: &self.model,
            model_name: &self.model_name,
            effort: self.effort.as_deref(),
            took_over: self.took_over.as_ref(),
            stand_in: self.stand_in.as_ref(),
            earlier_stand_ins: &self.earlier_stand_ins,
        }
    }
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

/// The pull request a run opened, as its log leaves it, and once the run ended as the forge last
/// said, which can change with the revision the run had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullRequestView {
    pub number: u64,
    pub url: String,
    pub head_branch: String,
    /// The branch it asks to merge into.
    pub base_branch: String,
    /// `open`, `approved`, `changes_requested`, `merged` or `closed`.
    pub state: String,
    /// The commit it left on `base_branch`, once the forge said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_commit: Option<String>,
    /// The forge did not answer the last time it was asked, so `state` is what it said before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

impl PullRequestView {
    #[must_use]
    pub fn is_merged(&self) -> bool {
        self.state == "merged"
    }
}

/// Incremental change emitted on `run:<id>` subscriptions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunChange {
    pub run_id: RunId,
    pub revision: u64,
    pub snapshot: RunView,
}

impl RunChange {
    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            snapshot: self.snapshot.without_prices(),
            ..self
        }
    }
}

/// A self-contained update for one tool in a live turn. A late subscriber can
/// receive the outcome after the start falls out of the live buffer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCallView {
    /// First observed voice sequence in this session. Provider identifiers stay private.
    pub id: u64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Reported by the provider or measured between start and outcome by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Something an agent said, or a tool it used. `run:<id>/voice` carries it as it happens, one
/// fragment per frame; `run.voice` returns it as kept, with the fragments of a stretch of prose
/// joined and each tool call once, in its latest state. A client that has both applies the
/// frames whose `seq` is above the last one kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceMessage {
    pub run_id: RunId,
    pub session_id: SessionId,
    /// Orders the frames of one session. On a kept message, the last frame it covers.
    pub seq: u64,
    /// The first frame it covers, which names a kept message while it grows. A live frame covers
    /// itself alone.
    pub first_seq: u64,
    /// When the engine heard it, by the engine's clock. On a kept stretch of prose, when its
    /// first word was heard.
    pub at: Timestamp,
    /// Session-local turn boundary for contiguous assistant text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    /// Present on correlated activity frames. The kind carries the current state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<Box<ToolCallView>>,
    pub kind: String,
    pub text: String,
    /// The model that wrote this answer or made this call. Absent when the session's own did. A
    /// call keeps the one that made it, whoever runs when it ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stand_in: Option<Box<StandInView>>,
}

/// Position of a live frame in its run, session and turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceCursor {
    run_id: RunId,
    session_id: SessionId,
    turn: Option<u32>,
    seq: u64,
    prose: bool,
    tool: Option<u64>,
    stand_in: Option<Box<StandInView>>,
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
            tool: self.tool_call.as_ref().map(|v| v.id),
            stand_in: self.stand_in.clone(),
        }
    }
}

impl VoiceCursor {
    fn same_stream(&self, other: &Self) -> bool {
        self.run_id == other.run_id && self.session_id == other.session_id
    }

    fn same_turn(&self, other: &Self) -> bool {
        self.same_stream(other) && self.turn == other.turn
    }

    /// The model that did it, when its CLI put it in the place of the session's own.
    #[must_use]
    pub fn stand_in(&self) -> Option<&StandInView> {
        self.stand_in.as_deref()
    }

    fn same_model(&self, other: &Self) -> bool {
        match (self.stand_in(), other.stand_in()) {
            (Some(one), Some(other)) => one.is_same_model(other),
            (one, other) => one == other,
        }
    }

    /// Two structured previews belong to the same call only within one agent turn.
    #[must_use]
    pub fn same_call(&self, other: &Self) -> bool {
        self.tool.is_some() && self.tool == other.tool && self.same_turn(other)
    }

    /// Only consecutive calls of one model in the same turn share a disclosure.
    #[must_use]
    pub fn groups_with(&self, other: &Self) -> bool {
        self.tool.is_some()
            && other.tool.is_some()
            && self.same_turn(other)
            && self.same_model(other)
    }

    /// The same stream and turn at another of its frames: a kept stretch of prose covers several.
    #[must_use]
    pub fn at_frame(&self, seq: u64) -> Self {
        Self {
            seq,
            ..self.clone()
        }
    }

    /// A stale snapshot must not replace the most recent preview.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.seq
    }

    /// Tools, missing frames, turn boundaries and another author interrupt consecutive prose.
    #[must_use]
    pub fn continues_prose(&self, previous: &Self) -> bool {
        self.prose
            && previous.prose
            && self.same_turn(previous)
            && self.stand_in == previous.stand_in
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
    /// Something an agent said or did, on `run:<run_id>/voice`.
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

    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        match self {
            Self::RunChanged { topic, change } => Self::RunChanged {
                topic,
                change: Box::new(change.without_prices()),
            },
            Self::DecisionsChanged {
                topic,
                run_id,
                revision,
                decisions,
            } => Self::DecisionsChanged {
                topic,
                run_id,
                revision,
                decisions: decisions
                    .into_iter()
                    .map(DecisionSummaryView::without_prices)
                    .collect(),
            },
            other @ (Self::RunVoice { .. }
            | Self::MergeQueueChanged { .. }
            | Self::InitiativesChanged { .. }
            | Self::RunDeleted { .. }
            | Self::ResyncRequired { .. }) => other,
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
    /// The inputs the workflow declares, as [`WorkflowInputView::declared`] gives them, so a
    /// screen knows what a workflow asks for before a person picks it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<WorkflowInputView>,
    /// Whether an agent may read what a person writes to its runs. A workflow it calls counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_agents: bool,
}

impl WorkflowSummaryView {
    /// The summary of `workflow`, which `place` holds under `name`.
    #[must_use]
    pub fn of(
        name: String,
        place: WorkflowPlace,
        workflow: &yunta_domain::workflow::Workflow,
    ) -> Self {
        Self {
            name,
            place,
            description: workflow.description.clone().unwrap_or_default(),
            node_count: workflow.nodes.len(),
            inputs: WorkflowInputView::declared(workflow),
            has_agents: workflow.has_agents(),
        }
    }
}

/// Detailed workflow inspection including exact source text and revision hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowSourceView {
    pub name: String,
    pub place: WorkflowPlace,
    pub source: String,
    pub revision: String,
    /// The inputs the workflow declares, as [`WorkflowInputView::declared`] gives them, so
    /// `workflow.get` and a preflight report name the same inputs and types.
    pub inputs: Vec<WorkflowInputView>,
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

impl ConfigSourceView {
    /// The same with nothing in dollars. Its `revision` is still the one of the file.
    fn without_prices(self) -> Self {
        let scope = match self.scope.as_str() {
            "person" => ConfigScope::Person,
            _ => ConfigScope::Project,
        };
        Self {
            source: yunta_domain::settings::without_prices(&self.source, scope),
            ..self
        }
    }
}

/// Typed result of `config.get`: raw layer source when `scope` is passed, or the
/// merged resolved [`yunta_domain::config::Config`] when unscoped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ConfigGetResult {
    Source(ConfigSourceView),
    Resolved(Box<yunta_domain::config::Config>),
}

impl ConfigGetResult {
    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        match self {
            Self::Source(source) => Self::Source(source.without_prices()),
            Self::Resolved(config) => Self::Resolved(Box::new(config.without_prices())),
        }
    }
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
    /// Absent in a graph of a workflow that no run follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<StepStanding>,
    /// Absent until the run had to come back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign: Option<VisitsSign>,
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
    /// What each agent profile of this provider says about its model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_profile_models: BTreeMap<String, AgentProfileModelView>,
    /// Static gateway binding summary when this provider routes through a gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<ProviderGatewayStatusView>,
    /// What stops a session of this provider from launching on this machine under the run's
    /// default `loads:`, each with its fix, from the launch value a session builds. Empty when a
    /// session would launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<LaunchIssueView>,
}

/// The model of one role: what its configuration says and what that is today.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfileModelView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    pub rule: ModelRule,
    /// The rule in words: `Latest Opus`.
    pub label: String,
    /// The model a session starts with today. Absent when its provider does not list it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<ExactModel>,
    /// What people call the version that came out after a fixed one: `Opus 5.6`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer: Option<String>,
    /// Whether the model is one an earlier starter configuration wrote, which nobody chose.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_starter: bool,
}

/// Where the models of a provider come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelListSource {
    /// Its CLI listed them.
    Live,
    /// Sessions ran them: the CLI does not list its models.
    Observed,
    /// Nothing says. `note` says why.
    Unavailable,
}

/// The models one provider offers, as a person picks among them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderModelsView {
    pub provider: ProviderId,
    /// What people call the provider: `Claude Code`.
    pub provider_name: String,
    /// The other names an agent profile can write for it: that of the CLI, when a profile takes its
    /// place, and that of the CLI's program.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<ProviderId>,
    /// The CLI that runs them, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    pub source: ModelListSource,
    /// The ID a session runs when none is asked for: the newest of its family that the
    /// organization allows when it refuses the CLI's own. Absent when the CLI does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// The newest of each family first, as `latest` marks it.
    pub models: Vec<Model>,
    /// The IDs of `models` the organization does not allow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
    /// When its CLI last answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<Timestamp>,
    /// When it last refused a session because its account ran out of quota, if that is recent. A
    /// session may start all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_of_quota_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ProviderModelsView {
    /// Whether an agent profile that writes `name` runs on it.
    #[must_use]
    pub fn answers_to(&self, name: &str) -> bool {
        let mut names = std::iter::once(&self.provider).chain(&self.aliases);
        names.any(|own| own.as_str() == name)
    }

    /// What it offers, to read an agent profile's rule against.
    #[must_use]
    pub fn offered(&self) -> ProviderModels {
        ProviderModels {
            cli: self.cli,
            default_model: self.default_model.clone(),
            models: self.models.clone(),
        }
    }
}

/// Actionable client remediation hint attached to a [`PreflightIssue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemediationAction {
    InitProject,
    EditConfig { scope: String },
    EditExecution { scope: String },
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
    MissingAgentProfiles {
        agent_profiles: Vec<String>,
    },
    MissingCommands {
        commands: Vec<String>,
    },
    /// A provider a session of this run may start cannot launch on this machine: `issue` is the
    /// launch issue's code, and the [`PreflightIssue`]'s message and fix are the issue's own.
    /// Also a provider whose gateway the configuration gets wrong for an agent profile that only a node
    /// the request's inputs rule out names: `issue` is then the rule the start's gateway check
    /// refuses with. Not a launch issue the organization's policy states, which is a
    /// `PolicyDenied`.
    Provider {
        provider: String,
        issue: String,
        /// The program a launch did not find, for a reader on this machine.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary: Option<String>,
    },
    /// The request names no workflow a run can start: none is found under that name, or the
    /// name is not a workflow name, such as `Ship` where a file system that ignores case finds
    /// `ship.yaml`.
    WorkflowNotFound {
        workflow: String,
    },
    /// The workflow's own definition is wrong, its defaults included: the request did not
    /// cause it.
    WorkflowInvalid {
        rule: String,
    },
    /// A required input with no default has no value in the request, or a blank text.
    InputMissing {
        input: String,
    },
    /// The request's value for `input` is not of the declared type. `expected` says what the
    /// type takes, in the words of the engine's own check.
    InputInvalid {
        input: String,
        expected: String,
    },
    /// The request's own choices are wrong: a gate it answers, an option it picks, an agent profile it
    /// overrides, an agent profile it overrides with that no node uses and whose provider's gateway a
    /// start refuses, or an input or idempotency key the engine keeps for the runs it starts
    /// itself. `rule` is the rule the request breaks.
    OverrideInvalid {
        rule: String,
    },
    /// What the request writes as the run's limit of `measure` is no amount. The
    /// [`PreflightIssue`]'s message and fix are the words of its
    /// [`LimitRefusal`].
    LimitInvalid {
        measure: Measure,
    },
    /// The organization's policy, or the adoption level in force, refuses the run: `rule` is the
    /// refusal's rule, or the code of a launch issue the policy states.
    PolicyDenied {
        rule: String,
    },
    ParallelRunsCap {
        active: usize,
        limit: u32,
    },
    BaseRefInvalid,
    GatewayUnavailable {
        provider: String,
    },
}

impl PreflightIssueKind {
    /// Whether the caller fixes the issue by changing the request. `false` for what the
    /// machine, the configuration, the policy or the workflow's own definition must change.
    #[must_use]
    pub const fn caller_error(&self) -> bool {
        match self {
            Self::WorkflowNotFound { .. }
            | Self::InputMissing { .. }
            | Self::InputInvalid { .. }
            | Self::OverrideInvalid { .. }
            | Self::LimitInvalid { .. } => true,
            Self::ProjectNotInitialized
            | Self::ConfigInvalid { .. }
            | Self::MissingAgentProfiles { .. }
            | Self::MissingCommands { .. }
            | Self::Provider { .. }
            | Self::WorkflowInvalid { .. }
            | Self::PolicyDenied { .. }
            | Self::ParallelRunsCap { .. }
            | Self::BaseRefInvalid
            | Self::GatewayUnavailable { .. } => false,
        }
    }

    /// The rule this issue states: the rule a policy, workflow or override issue carries, the
    /// issue a provider's launch has, or the kind's own code otherwise. Not the rule of a
    /// refused start, which is `preflight_blocked` whatever its issues are.
    #[must_use]
    pub fn rule(&self) -> &str {
        match self {
            Self::WorkflowInvalid { rule }
            | Self::OverrideInvalid { rule }
            | Self::PolicyDenied { rule } => rule,
            Self::Provider { issue, .. } => issue,
            Self::ProjectNotInitialized => "project_not_initialized",
            Self::ConfigInvalid { .. } => "config_invalid",
            Self::MissingAgentProfiles { .. } => "missing_agent_profiles",
            Self::MissingCommands { .. } => "missing_commands",
            Self::WorkflowNotFound { .. } => "workflow_not_found",
            Self::InputMissing { .. } => "input_missing",
            Self::InputInvalid { .. } => "input_invalid",
            Self::LimitInvalid { .. } => "limit_invalid",
            Self::ParallelRunsCap { .. } => "parallel_runs_cap",
            Self::BaseRefInvalid => "base_ref_invalid",
            Self::GatewayUnavailable { .. } => "gateway_unavailable",
        }
    }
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

impl From<LimitRefusal> for PreflightIssue {
    fn from(refusal: LimitRefusal) -> Self {
        Self {
            kind: PreflightIssueKind::LimitInvalid {
                measure: refusal.measure,
            },
            message: refusal.message,
            fix: refusal.fix,
            remediation: None,
        }
    }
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

/// One project and what a run can start from in it, from `project.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectView {
    pub name: String,
    /// Where the project lives on the daemon's machine, for a reader who may see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Whether the project has a `.yunta/config.yaml`, which `project.init` writes.
    pub has_config: bool,
    /// The git ref a run starts from when its request names none: the project's base, or the
    /// branch checked out when the project sets none and has no `main`, `HEAD` on a detached
    /// commit.
    pub base: String,
    /// The branch checked out in the project; `None` on a detached commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_out: Option<String>,
    /// The local branches, the one with the newest commit first. Those that only say which run
    /// made them are left out; a request may still name one.
    pub branches: Vec<String>,
    /// How many files of the checkout hold changes no commit has, which a run leaves out unless
    /// its request asks for them.
    pub uncommitted_files: u32,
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
    /// The inputs `workflow` declares, in declaration order.
    #[must_use]
    pub fn declared(workflow: &yunta_domain::workflow::Workflow) -> Vec<Self> {
        workflow
            .inputs
            .iter()
            .map(|(name, decl)| Self {
                name: name.as_str().to_string(),
                kind: WorkflowInputKind::from(decl.kind),
                required: decl.required,
                default: decl.default.clone(),
                description: decl.description.clone(),
                values: decl.values.clone(),
                is_request: name.as_str() == "request" || decl.request == Some(true),
            })
            .collect()
    }

    /// Whether a person must give a value: required, and the workflow gives no default.
    #[must_use]
    pub const fn needs_value(&self) -> bool {
        self.required && self.default.is_none()
    }

    /// The text a screen holds for this input once a person leaves it as `text`: the
    /// trimmed text, or `None` when that is empty or the declared default, which the engine
    /// applies itself.
    #[must_use]
    pub fn held<'a>(&self, text: &'a str) -> Option<&'a str> {
        let trimmed = text.trim();
        (!trimmed.is_empty() && self.default.as_deref() != Some(trimmed)).then_some(trimmed)
    }
}

/// What each session of this request runs with. Paths distinguish calls to the same workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionPlan {
    pub steps: Vec<ExecutionStep>,
    /// The agent profiles the project defines.
    pub agent_profiles: Vec<ExecutionAgentProfile>,
    /// The providers a person can pick a model of.
    pub providers: Vec<ExecutionProvider>,
    pub truncated: bool,
    /// What the run may use, once every limit that holds for it is taken in. Empty when nothing
    /// limits it.
    #[serde(default, skip_serializing_if = "SpendLimit::is_none")]
    pub limit: SpendLimit,
    /// Who set it, or took it away, in each measure. One nobody said anything of is not there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub limit_from: BTreeMap<Measure, LimitOrigin>,
    /// The plans that are nearly used and limit a model this run would use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub low_quotas: Vec<LowQuotaView>,
}

impl ExecutionPlan {
    fn is_empty(&self) -> bool {
        self.steps.is_empty() && !self.truncated
    }

    /// The provider and the model each session starts with, or no model while nobody knows which
    /// one it is. What would take over from it is left out, since it may never run.
    #[must_use]
    pub fn starts_with(&self) -> Vec<(&ProviderId, Option<&ExactModel>)> {
        let seats = self.steps.iter().flat_map(|step| &step.seats);
        let started = seats.filter_map(|seat| match &seat.picked {
            Some(picked) => Some((&picked.provider, Some(picked))),
            None => {
                let agent_profile = self
                    .agent_profiles
                    .iter()
                    .find(|it| it.name == seat.agent_profile)?;
                Some((&agent_profile.provider, agent_profile.model.as_ref()))
            }
        });
        started.collect()
    }

    /// The same for who may not see prices: what the run may use in tokens, and in dollars only
    /// the amount they wrote themselves.
    #[must_use]
    pub fn without_prices(mut self) -> Self {
        if self.limit_from.get(&Measure::Cost) != Some(&LimitOrigin::Person) {
            self.limit = self.limit.without_prices();
            // Who set it would say that there is one.
            self.limit_from.remove(&Measure::Cost);
        }
        self
    }
}

/// One step that opens sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionStep {
    pub path: NodePath,
    /// The step's session, or one for each of its reviewers.
    pub seats: Vec<ExecutionSeat>,
    /// What its reviewers must not share. Absent when they can run the same model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct: Option<Distinct>,
    /// Whose settings the step's sessions load. An agent profile can launch under one and not the other.
    pub loads: LoadsPolicy,
}

/// One session of a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionSeat {
    /// Which reviewer it is, or its agent profile when the step has one session.
    pub role: AgentName,
    /// The key of the matching agent profile in [`ExecutionPlan::agent_profiles`].
    pub agent_profile: AgentName,
    /// The workflow name and who selected its agent profile. Absent for a direct choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<yunta_domain::roles::RoleBinding>,
    /// The model this request picks for it, instead of what the agent profile stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<ExactModel>,
}

impl ExecutionSeat {
    /// The name a model pick can use to select the sessions of this role.
    #[must_use]
    pub fn requested(&self) -> &AgentName {
        self.binding
            .as_ref()
            .map_or(&self.agent_profile, |binding| &binding.role)
    }
}

/// One agent profile of the project and what it stands for today.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionAgentProfile {
    pub name: AgentName,
    /// A workflow's own default is displayed under this role and cannot be picked by key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_role: Option<AgentName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<AgentProfileIcon>,
    pub provider: ProviderId,
    /// What its configuration says, in words: `Latest Opus`.
    pub rule: String,
    /// The model a session starts with. Absent when nothing says it before one opens: its
    /// provider does not list it, or a step loads settings that can name another default. The
    /// session starts with what the configuration says as it is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ExactModel>,
    /// The effort its configuration asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Who takes over when this one cannot go on, as a session tries them: its list, then the
    /// lists of the agent profiles in it. One that would launch what an earlier one does is not there.
    pub fallback: Vec<ExecutionFallback>,
    /// Why no session of this agent profile starts, by what the step `loads`: the organization's policy
    /// refuses the agent profile, or this machine cannot launch its provider or one it falls back to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked: BTreeMap<LoadsPolicy, LaunchIssueView>,
}

/// What takes over from an [`ExecutionAgentProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionFallback {
    /// Another agent profile, or the provider of that name.
    AgentProfile { name: AgentName },
    /// One model in the agent profile's place. Its fields say what those of an [`ExecutionAgentProfile`] do.
    Model {
        provider: ProviderId,
        /// What the list says, in words: `Latest GPT Astra`.
        rule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ExactModel>,
        /// The level the list asks for, or the agent profile's when it asks for none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
}

/// One provider a session of this request can run on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionProvider {
    pub id: ProviderId,
    /// What people call it: `Claude Code` for `claude`.
    pub name: String,
    /// The CLI it runs, for its mark. Absent for an agent Yunta knows nothing about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<KnownCli>,
    /// Why no session starts on it, by what the step `loads`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked: BTreeMap<LoadsPolicy, LaunchIssueView>,
    /// When it last refused a session because its account ran out of quota, if that is recent. A
    /// session may start all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_of_quota_at: Option<Timestamp>,
}

impl ExecutionAgentProfile {
    /// Why no session of `step` starts on this agent profile, or `None` when one can.
    #[must_use]
    pub fn cannot_launch_in(&self, step: &ExecutionStep) -> Option<&LaunchIssueView> {
        self.blocked.get(&step.loads)
    }

    /// Why none of `steps` can start on this agent profile, or `None` when one can.
    #[must_use]
    pub fn cannot_launch_in_any<'a>(
        &self,
        steps: impl IntoIterator<Item = &'a ExecutionStep>,
    ) -> Option<&LaunchIssueView> {
        let stops = steps.into_iter().map(|step| self.cannot_launch_in(step));
        stops.reduce(|first, next| next.and(first)).flatten()
    }
}

/// Whether a run request can start, as `run.preflight` answers it and as `run.start` is
/// refused by it: every blocker is one issue, and the report is `ok` when it has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(into = "PreflightReportJson", from = "PreflightReportJson")]
pub struct PreflightReport {
    /// What the run would do; empty when the workflow cannot start as it is written.
    pub outline: RunOutline,
    pub execution: ExecutionPlan,
    pub mode: PreflightMode,
    pub target: Option<RunTargetView>,
    pub workflow: String,
    /// The commit the run would start from. `None` when the request's base names no commit, which
    /// an issue says.
    pub base_sha: Option<String>,
    /// The earlier run the request follows, and whose change the run would start from.
    pub follows: Option<RunFollows>,
    pub warnings: Vec<String>,
    pub issues: Vec<PreflightIssue>,
    pub project_initialized: bool,
    pub inputs: Vec<WorkflowInputView>,
}

/// A [`PreflightReport`] as its JSON carries it: with `ok`, written from the issues, so a reader
/// of the JSON needs no rule to tell a blocked report. On read that `ok` is dropped and the
/// issues decide. Its schema is the report's, under the report's name and description.
#[derive(Serialize, Deserialize, JsonSchema)]
struct PreflightReportJson {
    #[serde(default, skip_serializing_if = "RunOutline::is_empty")]
    outline: RunOutline,
    #[serde(default, skip_serializing_if = "ExecutionPlan::is_empty")]
    execution: ExecutionPlan,
    /// The question this report answers: whether the request can launch, or whether a person
    /// can start filling it in.
    mode: PreflightMode,
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<RunTargetView>,
    workflow: String,
    /// The commit the run would start from, absent when the request's base names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_sha: Option<String>,
    /// The earlier run the request follows, and whose change the run would start from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follows: Option<RunFollows>,
    warnings: Vec<String>,
    issues: Vec<PreflightIssue>,
    #[serde(default)]
    project_initialized: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<WorkflowInputView>,
}

impl From<PreflightReport> for PreflightReportJson {
    fn from(report: PreflightReport) -> Self {
        Self {
            ok: report.ok(),
            outline: report.outline,
            execution: report.execution,
            mode: report.mode,
            target: report.target,
            workflow: report.workflow,
            base_sha: report.base_sha,
            follows: report.follows,
            warnings: report.warnings,
            issues: report.issues,
            project_initialized: report.project_initialized,
            inputs: report.inputs,
        }
    }
}

impl From<PreflightReportJson> for PreflightReport {
    fn from(json: PreflightReportJson) -> Self {
        Self {
            outline: json.outline,
            execution: json.execution,
            mode: json.mode,
            target: json.target,
            workflow: json.workflow,
            base_sha: json.base_sha,
            follows: json.follows,
            warnings: json.warnings,
            issues: json.issues,
            project_initialized: json.project_initialized,
            inputs: json.inputs,
        }
    }
}

impl PreflightReport {
    /// The same for who may not see prices. The engine words `warnings` and `issues` for their
    /// reader.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            execution: self.execution.without_prices(),
            ..self
        }
    }

    /// The rule of the error a start is refused with, whose data is the report.
    pub const REFUSAL_RULE: &'static str = crate::error::rule::PREFLIGHT_BLOCKED;

    /// Whether nothing blocks: the report has no issue.
    #[must_use]
    pub const fn ok(&self) -> bool {
        self.issues.is_empty()
    }

    /// Whether it refuses a request for a model that only a provider's list says. A check asks no
    /// CLI for one: whoever sent the request calls `provider.models` and checks again.
    #[must_use]
    pub fn lacks_a_list(&self) -> bool {
        use PreflightIssueKind::{OverrideInvalid, Provider};
        self.issues.iter().any(|issue| match &issue.kind {
            OverrideInvalid { rule } => rule == "models_not_listed" || rule == "unknown_model",
            Provider { issue, .. } => issue == "models_not_listed",
            _ => false,
        })
    }

    /// What a person reads as the report's status.
    #[must_use]
    pub const fn status(&self) -> &'static str {
        match (self.ok(), self.mode) {
            (false, _) => "blocked",
            (true, PreflightMode::Launch) => "ready to launch",
            (true, PreflightMode::Readiness) => "ready for inputs",
        }
    }

    /// The issue a refused start is explained and audited by: the first `PolicyDenied`, a
    /// refusal of the organization's policy or of the adoption level in force, since nothing the
    /// caller changes in the request starts the run while it stands, else the first issue.
    #[must_use]
    pub fn leading_issue(&self) -> Option<&PreflightIssue> {
        self.issues
            .iter()
            .find(|issue| matches!(issue.kind, PreflightIssueKind::PolicyDenied { .. }))
            .or_else(|| self.issues.first())
    }

    /// The error a start is refused with: `None` when the report has no issue. Its code is
    /// `Invalid` when the caller fixes an issue by changing the request and `Refused`
    /// otherwise, its rule is [`Self::REFUSAL_RULE`], its `problem` is the
    /// [`leading issue`](Self::leading_issue)'s message, its `fix` is the leading issue's fix,
    /// and its data is this report.
    #[must_use]
    pub fn refusal(&self) -> Option<ProtocolError> {
        let leading = self.leading_issue()?;
        let code = if self.issues.iter().any(|issue| issue.kind.caller_error()) {
            ErrorCode::Invalid
        } else {
            ErrorCode::Refused
        };
        Some(
            ProtocolError::new(code, Some(Self::REFUSAL_RULE), leading.message.clone())
                .with_fix(leading.fix.clone())
                .with_data(serde_json::to_value(self).unwrap_or_default()),
        )
    }

    /// The report a start was refused with, when `error` is that refusal.
    #[must_use]
    pub fn of_refusal(error: &ProtocolError) -> Option<Self> {
        if error.rule.as_deref() != Some(Self::REFUSAL_RULE) {
            return None;
        }
        serde_json::from_value(error.data.as_ref().clone()).ok()
    }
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

impl VerifyReport {
    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            receipt: self.receipt.map(Receipt::without_prices),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::event::LimitStop;
    use yunta_domain::spend::{Usd, Used};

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
                first_seq: 1,
                at: Timestamp::example(),
                tool_call: None,
                turn: None,
                kind: "voice".to_string(),
                text: "hello".to_string(),
                stand_in: None,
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

    fn report(mode: PreflightMode, kinds: &[PreflightIssueKind]) -> PreflightReport {
        let issues: Vec<PreflightIssue> = kinds
            .iter()
            .enumerate()
            .map(|(at, kind)| PreflightIssue {
                kind: kind.clone(),
                message: format!("issue {at}"),
                fix: format!("fix {at}"),
                remediation: None,
            })
            .collect();
        PreflightReport {
            outline: RunOutline::default(),
            execution: ExecutionPlan::default(),
            mode,
            target: None,
            workflow: "fix".into(),
            base_sha: Some("abc".into()),
            follows: None,
            warnings: vec!["pinned starter model".into()],
            issues,
            project_initialized: true,
            inputs: vec![WorkflowInputView {
                name: "request".into(),
                kind: WorkflowInputKind::Text,
                required: true,
                default: None,
                description: None,
                values: Vec::new(),
                is_request: true,
            }],
        }
    }

    /// A screen holds a text only when it says something the workflow does not already
    /// say: blank space around it is dropped, and an empty text or the declared default holds
    /// nothing, so the three screens send the same request for the same steps.
    #[test]
    fn a_screen_holds_a_text_only_when_it_differs_from_the_default() {
        let input = |default: Option<&str>| WorkflowInputView {
            name: "branch".to_string(),
            kind: WorkflowInputKind::Text,
            required: false,
            default: default.map(str::to_string),
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        let defaulted = input(Some("main"));
        assert_eq!(defaulted.held("  dev "), Some("dev"));
        assert_eq!(defaulted.held("main"), None);
        assert_eq!(defaulted.held(" main "), None);
        assert_eq!(defaulted.held("   "), None);
        assert_eq!(defaulted.held(""), None);
        assert_eq!(defaulted.held("Main"), Some("Main"));

        let undefaulted = input(None);
        assert_eq!(undefaulted.held(" main "), Some("main"));
        assert_eq!(undefaulted.held("\t"), None);
    }

    #[test]
    fn a_report_says_its_mode_and_never_reads_without_one() {
        for mode in [PreflightMode::Launch, PreflightMode::Readiness] {
            let sent = report(mode, &[PreflightIssueKind::BaseRefInvalid]);
            let wire = serde_json::to_value(&sent).unwrap();
            assert!(wire["mode"].is_string(), "{wire}");
            let read: PreflightReport = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(read, sent);

            let mut unmoded = wire;
            unmoded.as_object_mut().unwrap().remove("mode");
            assert!(
                serde_json::from_value::<PreflightReport>(unmoded).is_err(),
                "a report without a mode is not a report"
            );
        }

        let mut targeted = report(PreflightMode::Launch, &[]);
        targeted.target = Some(RunTargetView {
            project_id: "payments".into(),
            repository_id: yunta_domain::id::ProjectId::example(),
            repository: Some("acme/api".into()),
            workspace: Some("ops".into()),
            work_item: Some("wi-1".into()),
            read_mode: None,
            read_paths: Vec::new(),
            knowledge_sources: Vec::new(),
            writable_paths: vec!["src/**".into()],
            dynamic_scope: false,
            protected_paths: Vec::new(),
            delivery_conditions: Vec::new(),
            changed_paths: Vec::new(),
            rejected_paths: Vec::new(),
        });
        let wire = serde_json::to_value(&targeted).unwrap();
        assert_eq!(wire["target"]["project_id"], "payments");
        assert_eq!(wire["target"]["workspace"], "ops");
        assert_eq!(wire["target"]["work_item"], "wi-1");
        let read: PreflightReport = serde_json::from_value(wire).unwrap();
        assert_eq!(read, targeted);
    }

    /// The JSON says `ok` from the issues, and a JSON whose `ok` contradicts them reads as the
    /// issues say: a reader of the JSON needs no rule, and no writer keeps the two in step.
    #[test]
    fn a_report_is_ok_exactly_when_it_has_no_issue() {
        let blocked = report(PreflightMode::Launch, &[PreflightIssueKind::BaseRefInvalid]);
        let passed = report(PreflightMode::Launch, &[]);
        assert!(!blocked.ok());
        assert!(passed.ok());
        assert_eq!(serde_json::to_value(&blocked).unwrap()["ok"], false);
        assert_eq!(serde_json::to_value(&passed).unwrap()["ok"], true);

        let mut lying = serde_json::to_value(&blocked).unwrap();
        lying["ok"] = true.into();
        let read: PreflightReport = serde_json::from_value(lying).unwrap();
        assert!(!read.ok());
        assert_eq!(read, blocked);

        let mut unsaid = serde_json::to_value(&passed).unwrap();
        unsaid.as_object_mut().unwrap().remove("ok");
        assert!(
            serde_json::from_value::<PreflightReport>(unsaid).is_err(),
            "the JSON always says whether the report is ok"
        );

        let mut issueless = serde_json::to_value(&blocked).unwrap();
        issueless.as_object_mut().unwrap().remove("issues");
        assert!(
            serde_json::from_value::<PreflightReport>(issueless).is_err(),
            "a JSON without its issues does not read as a report that passed"
        );
    }

    #[test]
    fn the_status_says_which_question_an_ok_report_answered() {
        assert_eq!(
            report(PreflightMode::Launch, &[]).status(),
            "ready to launch"
        );
        assert_eq!(
            report(PreflightMode::Readiness, &[]).status(),
            "ready for inputs"
        );
        for mode in [PreflightMode::Launch, PreflightMode::Readiness] {
            assert_eq!(
                report(mode, &[PreflightIssueKind::BaseRefInvalid]).status(),
                "blocked"
            );
        }
    }

    #[test]
    fn a_start_is_refused_by_the_report_whose_issue_says_whose_fix_it_is() {
        assert_eq!(report(PreflightMode::Launch, &[]).refusal(), None);

        let caller = report(
            PreflightMode::Launch,
            &[
                PreflightIssueKind::BaseRefInvalid,
                PreflightIssueKind::InputMissing {
                    input: "request".into(),
                },
            ],
        );
        let refused = caller.refusal().unwrap();
        assert_eq!(refused.code, ErrorCode::Invalid);
        assert_eq!(refused.rule.as_deref(), Some(PreflightReport::REFUSAL_RULE));
        assert_eq!(refused.problem, "issue 0");
        assert_eq!(refused.fix.as_deref(), Some("fix 0"));
        assert_eq!(PreflightReport::of_refusal(&refused), Some(caller));

        let machine = report(
            PreflightMode::Launch,
            &[PreflightIssueKind::Provider {
                provider: "codex".into(),
                issue: "provider_binary_not_found".into(),
                binary: None,
            }],
        );
        let refused = machine.refusal().unwrap();
        assert_eq!(refused.code, ErrorCode::Refused);
        assert_eq!(PreflightReport::of_refusal(&refused), Some(machine));

        let other = ProtocolError::refused("policy_expired", "refresh the policy")
            .with_data(serde_json::to_value(report(PreflightMode::Launch, &[])).unwrap());
        assert_eq!(PreflightReport::of_refusal(&other), None);
    }

    /// A policy issue speaks for a refused start wherever it stands among the issues, since no
    /// change to the request starts the run while it does; without one the first issue speaks.
    #[test]
    fn a_refusal_speaks_for_the_policy_before_any_other_issue() {
        let denied = report(
            PreflightMode::Launch,
            &[
                PreflightIssueKind::InputMissing {
                    input: "request".into(),
                },
                PreflightIssueKind::Provider {
                    provider: "codex".into(),
                    issue: "provider_binary_not_found".into(),
                    binary: None,
                },
                PreflightIssueKind::PolicyDenied {
                    rule: "policy_provider_denied".into(),
                },
            ],
        );
        let leading = denied.leading_issue().unwrap();
        assert_eq!(leading.kind.rule(), "policy_provider_denied");
        let refusal = denied.refusal().unwrap();
        assert_eq!(refusal.problem, "issue 2");
        assert_eq!(refusal.fix.as_deref(), Some("fix 2"));

        let undenied = report(
            PreflightMode::Launch,
            &[
                PreflightIssueKind::BaseRefInvalid,
                PreflightIssueKind::InputMissing {
                    input: "request".into(),
                },
            ],
        );
        assert_eq!(undenied.leading_issue(), undenied.issues.first());
        assert_eq!(report(PreflightMode::Launch, &[]).leading_issue(), None);
    }

    #[test]
    fn the_caller_fixes_only_what_the_request_chose() {
        for kind in &caller_kinds() {
            assert!(kind.caller_error(), "{kind:?}");
        }
        for kind in &other_kinds() {
            assert!(!kind.caller_error(), "{kind:?}");
        }
    }

    #[test]
    fn an_issue_states_the_rule_it_carries_or_its_own_code() {
        for kind in caller_kinds().into_iter().chain(other_kinds()) {
            let wire = serde_json::to_value(&kind).unwrap();
            let carried = ["rule", "issue"]
                .into_iter()
                .find_map(|field| wire.get(field))
                .unwrap_or(&wire["code"]);
            assert_eq!(Some(kind.rule()), carried.as_str(), "{kind:?}");
        }
    }

    fn dollars(text: &str) -> u64 {
        Usd::parse(text).unwrap().micros()
    }

    /// What a run used of a limit of 25 dollars.
    fn used_of_25(cost: &str) -> Metered {
        Metered {
            spent: Used {
                cost: Usd::parse(cost).unwrap(),
                tokens: 1_000,
                unpriced_tokens: 0,
            },
            limit: SpendLimit::only(Measure::Cost, dollars("25")),
            ..Metered::default()
        }
    }

    /// A stop at the run's limit, with the option that raises it.
    fn stopped_at_25(now: &Metered) -> DecisionMenuEntry {
        let stopped = GrantProposal::for_cap(
            &LimitStop::at(CapKind::Cost, dollars("26.45"), dollars("25")),
            &NodePath::parse("sort").unwrap(),
        );
        let mut entry: DecisionMenuEntry = serde_json::from_value(serde_json::json!({
            "option": "grant", "offered": true, "recommended": false,
            "label": stopped.label(Prices::Shown),
        }))
        .unwrap();
        let written = GrantProposal {
            amount: dollars("10"),
            ..stopped.clone()
        };
        entry.grant = Some(GrantProposalView {
            written: Some(WrittenAmount::grants(&written, Some(now))),
            ..GrantProposalView::of(&stopped, Some(now), None)
        });
        entry
    }

    #[test]
    fn a_grant_says_where_each_amount_leaves_the_limit() {
        let now = used_of_25("26.45");
        let grant = stopped_at_25(&now).grant.unwrap();
        assert_eq!(grant.amount, "$7");
        assert_eq!((grant.used, grant.allowed), (26_450_000, 25_000_000));
        assert_eq!(grant.now.as_ref().unwrap().amount, "$26.45 of $25");
        let choices: Vec<_> = grant
            .choices
            .iter()
            .map(|choice| {
                let then = choice.then.as_ref().unwrap();
                (
                    choice.amount.as_str(),
                    choice.label.as_str(),
                    choice.line.as_str(),
                    then.amount.as_str(),
                )
            })
            .collect();
        assert_eq!(
            choices,
            [
                (
                    "$5",
                    "Grant the run $5 more",
                    "New limit $30, $3.55 left",
                    "$26.45 of $30"
                ),
                (
                    "$7",
                    "Grant the run $7 more",
                    "New limit $32, $5.55 left",
                    "$26.45 of $32"
                ),
                (
                    "$10",
                    "Grant the run $10 more",
                    "New limit $35, $8.55 left",
                    "$26.45 of $35"
                ),
                (
                    "$25",
                    "Grant the run $25 more",
                    "New limit $50, $23.55 left",
                    "$26.45 of $50"
                ),
            ]
        );
        let Some(WrittenAmount::Grants { label, line, then }) = grant.written else {
            panic!("the text is an amount");
        };
        assert_eq!(label, choices[2].1);
        assert_eq!(line, choices[2].2);
        assert_eq!(then.as_deref(), grant.choices[2].then.as_ref());
    }

    #[test]
    fn a_grant_ahead_of_a_stop_is_shown_as_one_after_it() {
        let now = used_of_25("22.31");
        let ahead = GrantProposal::ahead(CapKind::Cost, dollars("22.31"), dollars("25"), None);
        let grant = GrantProposalView::of(&ahead, Some(&now), Some(dollars("7")));
        let lines: Vec<_> = grant.choices.iter().map(|it| it.line.as_str()).collect();
        assert_eq!(
            lines,
            ["New limit $30, $7.69 left", "New limit $32, $9.69 left"],
            "the organization leaves no more"
        );

        // What is used of the limit a person raises, and not of the one that is closer.
        let both = Metered {
            limit: SpendLimit {
                cost: Some(Usd::parse("25").unwrap()),
                tokens: Some(1_000),
            },
            ..now
        };
        let grant = GrantProposalView::of(&ahead, Some(&both), None);
        assert_eq!(grant.now.unwrap().amount, "$22.31 of $25");

        let sort = NodePath::parse("sort").unwrap();
        let wall = GrantProposal::ahead(CapKind::WallTime, 0, 1_800_000, Some(sort));
        let grant = GrantProposalView::of(&wall, None, None);
        assert_eq!(grant.amount, "7m 30s");
        assert!(grant.choices.is_empty(), "nobody taps a time");
        assert!(grant.now.is_none(), "a time is no dollars and no tokens");
    }

    #[test]
    fn a_grant_without_prices_says_what_share_of_the_limit_it_adds() {
        let entry = stopped_at_25(&used_of_25("26.45"));
        let mut decision: DecisionView = serde_json::from_value(serde_json::json!({
            "id": DecisionId::example(), "run": RunId::example(), "revision": 1, "kind": "cap",
            "node": "sort", "open": false, "question": "How should it go on?", "menu": [entry],
            "resolved_option": "grant", "resolved_text": "$10",
        }))
        .unwrap();
        assert_eq!(decision.clone().without_prices().resolved_text, None);
        decision.menu[0].grant = None;
        assert_eq!(decision.clone().without_prices().resolved_text, None);
        decision.resolved_option = Some(OptionId::parse("stop").unwrap());
        let stopped = decision.clone().without_prices().resolved_text;
        assert_eq!(stopped, decision.resolved_text, "nothing was granted");

        let entry = entry.without_prices();
        assert_eq!(entry.label, "Grant the run 28% more");
        let grant = entry.grant.clone().unwrap();
        assert_eq!(
            (grant.amount.as_str(), grant.used, grant.allowed),
            ("", 0, 0)
        );
        assert!(grant.choices.is_empty());
        assert_eq!(grant.now.unwrap().amount, "105% of its limit");
        let Some(WrittenAmount::Grants { label, line, .. }) = grant.written else {
            panic!("the text is an amount");
        };
        assert_eq!(label, "Grant the run $10 more", "the reader wrote it");
        assert_eq!(line, "75% of its limit");
        assert_eq!(entry.clone().without_prices(), entry);

        // A grant of tokens has no price in it but what the tokens cost.
        let now = Metered {
            limit: SpendLimit::only(Measure::Tokens, 1_000),
            ..used_of_25("3.95")
        };
        let tokens = GrantProposal::ahead(CapKind::Tokens, 1_000, 1_000, None);
        let grant = GrantProposalView::of(&tokens, Some(&now), None).without_prices();
        assert_eq!(grant.choices[0].line, "New limit 1.1K, 100 left");
        let wire = serde_json::to_string(&grant).unwrap();
        assert!(!wire.contains('$'), "{wire}");
    }

    /// What a run says of itself, on every surface that shows it, has no dollars for who may not
    /// see prices.
    #[test]
    fn a_run_without_prices_has_no_dollars_anywhere() {
        let now = used_of_25("22.31");
        let mut run: RunView = serde_json::from_value(serde_json::json!({
            "id": RunId::example(), "revision": 1, "workflow": "ship", "status": "running",
            "base_sha": "", "head_commit": "", "route": { "nodes": [] }, "tasks": [],
            "decisions": [], "findings": [], "sessions": [], "trees": [], "delivery": [],
            "usage": { "models": [], "steps": [] }, "repeat_visits": RepeatVisits::default(),
        }))
        .unwrap();
        run.usage.meter = Meter::read(now);
        run.sessions.push(SessionView {
            accounting: Some(SessionAccounting {
                meter: Meter::read(now),
                ..SessionAccounting::default()
            }),
            id: SessionId::example(),
            node: NodePath::parse("sort").unwrap(),
            visit: 1,
            agent_profile: "builder".to_string(),
            icon: None,
            provider: "claude".to_string(),
            cli: None,
            model: "claude-opus-5-6".to_string(),
            model_name: "Opus 5.6".to_string(),
            effort: None,
            distinct: None,
            goes_on_from: None,
            took_over: None,
            stand_in: None,
            earlier_stand_ins: Vec::new(),
            active: true,
            standing: SessionStanding::Running,
            backend: yunta_domain::launch::SandboxBackend::Seatbelt,
        });
        let shown = SubscriptionEvent::RunChanged {
            topic: "runs".to_string(),
            change: Box::new(RunChange {
                run_id: run.id.clone(),
                revision: 1,
                snapshot: run,
            }),
        };
        let wire = |event: &SubscriptionEvent| serde_json::to_string(event).unwrap();
        assert_eq!(wire(&shown).matches("$22.31 of $25").count(), 4);
        let hidden = wire(&shown.without_prices());
        for dollars in ["$", "22.31", "\"25\""] {
            assert!(!hidden.contains(dollars), "{dollars} in {hidden}");
        }
        assert_eq!(hidden.matches("89% of its limit").count(), 4);
    }

    #[test]
    fn an_execution_plan_without_prices_keeps_its_limit_in_tokens() {
        let limit = |cost: &str| SpendLimit {
            tokens: Some(40),
            ..SpendLimit::only(Measure::Cost, dollars(cost))
        };
        let plan = ExecutionPlan {
            limit: limit("25"),
            limit_from: BTreeMap::from([
                (Measure::Cost, LimitOrigin::Workflow),
                (Measure::Tokens, LimitOrigin::Person),
            ]),
            ..ExecutionPlan::default()
        }
        .without_prices();
        assert_eq!(plan.limit, SpendLimit::only(Measure::Tokens, 40));
        assert_eq!(
            plan.limit_from,
            BTreeMap::from([(Measure::Tokens, LimitOrigin::Person)])
        );
    }

    /// Without it, the screen where they wrote the amount would say there is no limit.
    #[test]
    fn an_execution_plan_without_prices_keeps_the_cost_its_person_wrote() {
        let plan = ExecutionPlan {
            limit: SpendLimit::only(Measure::Cost, dollars("25")),
            limit_from: BTreeMap::from([(Measure::Cost, LimitOrigin::Person)]),
            ..ExecutionPlan::default()
        };
        assert_eq!(plan.clone().without_prices(), plan);
    }

    #[test]
    fn a_limit_nobody_can_read_blocks_the_start_in_its_own_words() {
        let written = yunta_domain::spend::WrittenLimit {
            cost: Some("0".to_string()),
            tokens: None,
        };
        let refusal = written.read().unwrap_err().remove(0);
        let issue = PreflightIssue::from(refusal);
        assert_eq!(
            serde_json::to_value(&issue).unwrap(),
            serde_json::json!({
                "kind": { "code": "limit_invalid", "measure": "cost" },
                "message": "A cost limit of 0 lets a run use nothing.",
                "fix": "Write it as $25 or 0.50, or `none` for no limit.",
            })
        );
    }

    fn caller_kinds() -> Vec<PreflightIssueKind> {
        vec![
            PreflightIssueKind::WorkflowNotFound {
                workflow: "fix".into(),
            },
            PreflightIssueKind::InputMissing {
                input: "request".into(),
            },
            PreflightIssueKind::InputInvalid {
                input: "count".into(),
                expected: "an integer".into(),
            },
            PreflightIssueKind::OverrideInvalid {
                rule: "unknown_gate".into(),
            },
            PreflightIssueKind::LimitInvalid {
                measure: Measure::Cost,
            },
        ]
    }

    fn other_kinds() -> Vec<PreflightIssueKind> {
        vec![
            PreflightIssueKind::ProjectNotInitialized,
            PreflightIssueKind::ConfigInvalid {
                scope: "project".into(),
                path: ".yunta/config.yaml".into(),
                line: None,
                column: None,
            },
            PreflightIssueKind::MissingAgentProfiles {
                agent_profiles: vec!["builder".into()],
            },
            PreflightIssueKind::MissingCommands {
                commands: vec!["test".into()],
            },
            PreflightIssueKind::Provider {
                provider: "codex".into(),
                issue: "provider_binary_not_found".into(),
                binary: None,
            },
            PreflightIssueKind::WorkflowInvalid {
                rule: "invalid_input".into(),
            },
            PreflightIssueKind::PolicyDenied {
                rule: "policy_provider_denied".into(),
            },
            PreflightIssueKind::ParallelRunsCap {
                active: 1,
                limit: 1,
            },
            PreflightIssueKind::BaseRefInvalid,
            PreflightIssueKind::GatewayUnavailable {
                provider: "codex".into(),
            },
        ]
    }
}
