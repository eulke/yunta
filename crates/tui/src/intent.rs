//! Protocol-only side effects (`Effect`), daemon responses (`News`), live
//! `SubscriptionEvent` decoding with revision-gap recovery, grapheme-safe text
//! editing, and smart-case fuzzy ranking (`nucleo-matcher`).
//!
//! Every [`Effect`] maps 1:1 to a non-internal `yunta-protocol` [`Method`] so
//! every TUI mutation enters exclusively through the daemon protocol.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as NucleoConfig, Matcher, Utf32Str};
use serde_json::{json, Value};
use surco_tty::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use yunta_client::core::ClientCore;
use yunta_domain::document::{Part, Passage, Receipt};
use yunta_domain::event::Event;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_domain::model::ModelPick;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    ConfigCheckParams, ConfigSaveParams, DecisionGetParams, DecisionMarkOpenedParams,
    DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, InitiativeIdParams,
    InitiativeListResult, KnowledgeSearchHit, KnowledgeSearchParams, KnowledgeSearchResult,
    KnowledgeSourcesResult, KnowledgeSyncParams, KnowledgeSyncResult, LearningDismissParams,
    LearningProposalsResult, MergeQueueEvictParams, MergeQueueItemIdParams, MergeQueueStatusView,
    Method, MetricsFlakyResult, ModelRefresh, PackParams, PolicyStatusView, ProjectInitParams,
    ProjectParams, ProviderModelsParams, ProviderProbeParams, ProviderProbeResult, Role,
    RunDeleteParams, RunGrantParams, RunGrantResult, RunListParams, RunPreflightParams,
    RunPruneParams, RunPruneResult, RunResumeParams, RunResumeResult, RunStartParams,
    RunStartResult, SessionMessageParams, WorkflowCheckParams, WorkflowGetParams,
    WorkflowGraphParams, WorkflowListParams, WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionSummaryView, DecisionView, ExpectedRevision,
    MigrationApplyParams, MigrationApplyResult, MigrationPlanParams, MigrationPlanView,
    PackSummary, Page, PreflightReport, ProjectInitView, ProjectView, ProviderModelsView,
    ProviderStatusView, RunView, SubscriptionEvent, VoiceMessage, WorkflowCheckView,
    WorkflowGraphView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};
use yunta_render::new_run::{ListedProject, Question};

use crate::geometry::grapheme_cells;

/// Configuration layer edited in the TUI Settings view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsScope {
    Person,
    Project,
    Organization,
}

impl SettingsScope {
    /// Wire scope name passed to `config.get` and `config.save`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Project => "project",
            Self::Organization => "organization",
        }
    }

    /// Next scope in the cycle (`Person -> Project -> Organization -> Person`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Person => Self::Project,
            Self::Project => Self::Organization,
            Self::Organization => Self::Person,
        }
    }
}

/// Exact passage-keyed anchor uniquely identifying an unsent note draft.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NoteAnchorKey {
    pub part_key: String,
    pub start: u32,
    pub end: u32,
}

impl NoteAnchorKey {
    /// Builds a canonical anchor key `<part>:<start>-<end>` (with `0-0` for part-level notes).
    #[must_use]
    pub fn from_part(part: &Part, passage: Option<Passage>) -> Self {
        let (start, end) = passage.map_or((0, 0), |p| (p.start, p.end));
        Self {
            part_key: part.to_string(),
            start,
            end,
        }
    }
}

/// Which New run screen a call is from, so its answer goes back to it and not to the one on
/// display by then.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NewRunId {
    /// The draft of a project. `None` is the project the terminal was opened in, which no
    /// request of its screen names.
    Project(Option<String>),
    /// The correction of this stopped run.
    Correction(RunId),
}

/// Protocol side effect emitted by [`crate::state::TuiApp`] and executed by
/// [`crate::runtime::DaemonPerformer`].
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    ListRuns {
        all: bool,
    },
    /// The runs of a project the terminal was not opened in; [`Self::ListRuns`] reads the ones
    /// of the project it was.
    ListProjectRuns {
        project: String,
    },
    ListProjects,
    /// `None` reads the project the terminal was opened in.
    GetProject {
        project: Option<String>,
    },
    ListWorkflows {
        project: Option<String>,
    },
    GetWorkflow {
        name: String,
    },
    GetWorkflowGraph {
        workflow: String,
        run_id: RunId,
    },
    GetRun {
        run_id: RunId,
    },
    VerifyRun {
        run_id: RunId,
    },
    GetRunReceipt {
        run_id: RunId,
    },
    GetRunEvents {
        run_id: RunId,
    },
    RunPreflight {
        screen: NewRunId,
        question: Question,
        params: Box<RunPreflightParams>,
    },
    PreviewProjectInit {
        project: Option<String>,
    },
    InitProject {
        project: Option<String>,
    },
    LoadMigrationPlan,
    ApplyMigrations {
        ids: Vec<String>,
        include_advisory: bool,
        expected_revisions: BTreeMap<String, String>,
    },
    /// Reads the models of every provider.
    GetProviderModels {
        refresh: ModelRefresh,
    },
    /// Proves how one provider would launch on the daemon's machine. With `turn` its CLI also
    /// takes one, which spends tokens.
    ProbeProvider {
        provider: String,
        turn: bool,
    },
    StartRun {
        screen: NewRunId,
        params: Box<RunStartParams>,
    },
    StopRun {
        run_id: RunId,
    },
    ResumeRun {
        run_id: RunId,
        /// What the stopped step goes on with, when a person picked another model for it.
        model: Option<ModelPick>,
    },
    GrantRun {
        run_id: RunId,
        cap: yunta_domain::event::CapKind,
        /// In the cap's notation, as a person writes it; the engine reads it.
        amount: String,
    },
    CloseRun {
        run_id: RunId,
    },
    DeleteRun {
        run_id: RunId,
        force: bool,
    },
    PruneRuns {
        include_finished: bool,
        dry_run: bool,
    },
    SyncRun {
        run_id: RunId,
    },
    GetDecision {
        run_id: RunId,
        decision_id: DecisionId,
    },
    MarkDecisionOpened {
        run_id: RunId,
        decision_id: DecisionId,
        place: String,
    },
    AddNote {
        run_id: RunId,
        decision_id: DecisionId,
        part: Part,
        passage: Option<Passage>,
        text: String,
        submission_id: u64,
    },
    ResolveDecision {
        run_id: RunId,
        decision_id: DecisionId,
        option: OptionId,
        text: Option<String>,
        answers: Option<BTreeMap<String, Value>>,
        /// What the stopped step goes on with, when a person picked another model for it.
        model: Option<ModelPick>,
        expected_revision: Option<u64>,
    },
    SteerSession {
        run_id: RunId,
        session_id: yunta_domain::id::SessionId,
        text: String,
    },
    InterruptSession {
        run_id: RunId,
        session_id: yunta_domain::id::SessionId,
    },
    GetDaemonStatus,
    GetProviderStatus,
    GetMergeQueueStatus,
    MergeQueuePause {
        item_id: String,
    },
    MergeQueueResume {
        item_id: String,
    },
    MergeQueueEvict {
        item_id: String,
    },
    ListInitiatives,
    InitiativePause {
        id: String,
    },
    InitiativeResume {
        id: String,
    },
    GetConfig {
        scope: Option<String>,
        req_id: u64,
    },
    PreviewSettings {
        scope: SettingsScope,
        source: String,
        generation: u64,
    },
    GetPolicyStatus,
    CheckConfig {
        scope: SettingsScope,
        source: String,
        expected_revision: Option<String>,
    },
    SaveConfig {
        scope: SettingsScope,
        source: String,
        expected_revision: Option<String>,
    },
    CheckWorkflow {
        name: String,
        place: WorkflowPlace,
        source: String,
        expected_revision: Option<String>,
    },
    SaveWorkflow {
        name: String,
        place: WorkflowPlace,
        source: String,
        expected_revision: Option<String>,
    },
    GetMetricsSummary,
    GetMetricsFlaky,
    ListKnowledgeSources,
    SearchKnowledge {
        query: String,
    },
    SyncKnowledge {
        source_id: Option<String>,
    },
    ListLearningProposals,
    DismissLearningProposal {
        proposal_id: String,
    },
    ListPacks {
        global: bool,
    },
}

impl Effect {
    /// Returns the exact non-internal `yunta-protocol` [`Method`] for this effect.
    #[must_use]
    pub const fn method(&self) -> Method {
        match self {
            Self::ListRuns { .. } | Self::ListProjectRuns { .. } => Method::RunList,
            Self::ListProjects => Method::ProjectList,
            Self::GetProject { .. } => Method::ProjectGet,
            Self::ListWorkflows { .. } => Method::WorkflowList,
            Self::GetWorkflow { .. } => Method::WorkflowGet,
            Self::GetWorkflowGraph { .. } => Method::WorkflowGraph,
            Self::GetRun { .. } => Method::RunGet,
            Self::VerifyRun { .. } => Method::RunVerify,
            Self::GetRunReceipt { .. } => Method::RunReceipt,
            Self::GetRunEvents { .. } => Method::RunEvents,
            Self::RunPreflight { .. } => Method::RunPreflight,
            Self::PreviewProjectInit { .. } | Self::InitProject { .. } => Method::ProjectInit,
            Self::LoadMigrationPlan => Method::MigrationPlan,
            Self::ApplyMigrations { .. } => Method::MigrationApply,
            Self::GetProviderModels { .. } => Method::ProviderModels,
            Self::ProbeProvider { .. } => Method::ProviderProbe,
            Self::StartRun { .. } => Method::RunStart,
            Self::StopRun { .. } => Method::RunStop,
            Self::ResumeRun { .. } => Method::RunResume,
            Self::GrantRun { .. } => Method::RunGrant,
            Self::CloseRun { .. } => Method::RunClose,
            Self::DeleteRun { .. } => Method::RunDelete,
            Self::PruneRuns { .. } => Method::RunPrune,
            Self::SyncRun { .. } => Method::RunSync,
            Self::GetDecision { .. } => Method::DecisionGet,
            Self::MarkDecisionOpened { .. } => Method::DecisionMarkOpened,
            Self::AddNote { .. } => Method::DecisionNote,
            Self::ResolveDecision { .. } => Method::DecisionResolve,
            Self::SteerSession { .. } => Method::SessionSteer,
            Self::InterruptSession { .. } => Method::SessionInterrupt,
            Self::GetDaemonStatus => Method::DaemonStatus,
            Self::GetProviderStatus => Method::ProviderStatus,
            Self::GetMergeQueueStatus => Method::MergeQueueStatus,
            Self::MergeQueuePause { .. } => Method::MergeQueuePause,
            Self::MergeQueueResume { .. } => Method::MergeQueueResume,
            Self::MergeQueueEvict { .. } => Method::MergeQueueEvict,
            Self::ListInitiatives => Method::InitiativeList,
            Self::InitiativePause { .. } => Method::InitiativePause,
            Self::InitiativeResume { .. } => Method::InitiativeResume,
            Self::GetConfig { .. } => Method::ConfigGet,
            Self::PreviewSettings { .. } => Method::ConfigEdit,
            Self::GetPolicyStatus => Method::PolicyStatus,
            Self::CheckConfig { .. } => Method::ConfigCheck,
            Self::SaveConfig { .. } => Method::ConfigSave,
            Self::CheckWorkflow { .. } => Method::WorkflowCheck,
            Self::SaveWorkflow { .. } => Method::WorkflowSave,
            Self::GetMetricsSummary => Method::MetricsSummary,
            Self::GetMetricsFlaky => Method::MetricsFlaky,
            Self::ListKnowledgeSources => Method::KnowledgeSources,
            Self::SearchKnowledge { .. } => Method::KnowledgeSearch,
            Self::SyncKnowledge { .. } => Method::KnowledgeSync,
            Self::ListLearningProposals => Method::LearningProposals,
            Self::DismissLearningProposal { .. } => Method::LearningDismiss,
            Self::ListPacks { .. } => Method::PackList,
        }
    }

    /// Returns the primary run ID targeted by this effect for automatic push subscription switching.
    #[must_use]
    pub fn target_run_id(&self) -> Option<&RunId> {
        match self {
            Self::GetRun { run_id }
            | Self::VerifyRun { run_id }
            | Self::GetRunReceipt { run_id }
            | Self::GetRunEvents { run_id }
            | Self::StopRun { run_id }
            | Self::ResumeRun { run_id, .. }
            | Self::GrantRun { run_id, .. }
            | Self::CloseRun { run_id }
            | Self::SyncRun { run_id }
            | Self::GetDecision { run_id, .. }
            | Self::MarkDecisionOpened { run_id, .. }
            | Self::AddNote { run_id, .. }
            | Self::ResolveDecision { run_id, .. }
            | Self::SteerSession { run_id, .. }
            | Self::InterruptSession { run_id, .. }
            | Self::GetWorkflowGraph { run_id, .. } => Some(run_id),
            _ => None,
        }
    }

    /// Encodes JSON-RPC parameters matching `crates/protocol/schemas/methods.json`.
    #[must_use]
    pub fn to_rpc_params(&self) -> Value {
        match self {
            Self::ListRuns { all } => to_json(RunListParams {
                cursor: None,
                limit: None,
                all: *all,
                project: None,
            }),
            Self::ListProjectRuns { project } => to_json(RunListParams {
                cursor: None,
                limit: None,
                all: true,
                project: Some(project.clone()),
            }),
            Self::GetProject { project } => to_json(ProjectParams {
                name: project.clone(),
                ..ProjectParams::default()
            }),
            Self::ListWorkflows { project } => to_json(WorkflowListParams {
                project: project.clone(),
            }),
            Self::GetWorkflow { name } => to_json(WorkflowGetParams {
                name: name.clone(),
                place: None,
            }),
            Self::GetWorkflowGraph { workflow, run_id } => to_json(WorkflowGraphParams {
                workflow: Some(workflow.clone()),
                run_id: Some(run_id.clone()),
                project: None,
            }),
            Self::GetRun { run_id }
            | Self::VerifyRun { run_id }
            | Self::GetRunReceipt { run_id }
            | Self::GetRunEvents { run_id }
            | Self::StopRun { run_id }
            | Self::CloseRun { run_id }
            | Self::SyncRun { run_id } => json!({ "run_id": run_id.as_str() }),
            Self::InterruptSession { run_id, session_id } => to_json(SessionMessageParams {
                run_id: run_id.clone(),
                session_id: Some(session_id.clone()),
                message: None,
                delegated_actor: None,
            }),
            Self::RunPreflight { params, .. } => to_json(params),
            Self::PreviewProjectInit { project } => to_json(ProjectInitParams {
                force: false,
                dry_run: true,
                project: project.clone(),
            }),
            Self::InitProject { project } => to_json(ProjectInitParams {
                force: false,
                dry_run: false,
                project: project.clone(),
            }),
            Self::LoadMigrationPlan => to_json(MigrationPlanParams { domain: None }),
            Self::ApplyMigrations {
                ids,
                include_advisory,
                expected_revisions,
            } => to_json(MigrationApplyParams {
                ids: ids.clone(),
                include_advisory: *include_advisory,
                expected_revisions: expected_revisions.clone(),
            }),
            Self::GetProviderModels { refresh } => {
                to_json(ProviderModelsParams { refresh: *refresh })
            }
            Self::ProbeProvider { provider, turn } => to_json(ProviderProbeParams {
                provider: provider.clone(),
                project: None,
                loads: None,
                turn: *turn,
            }),
            Self::StartRun { params, .. } => to_json(params),
            Self::ResumeRun { run_id, model } => to_json(RunResumeParams {
                run_id: run_id.clone(),
                grant_tokens: None,
                runner_override: None,
                model: model.clone(),
                return_after_commit: true,
                delegated_actor: None,
            }),
            Self::GrantRun {
                run_id,
                cap,
                amount,
            } => to_json(RunGrantParams {
                run_id: run_id.clone(),
                cap: *cap,
                amount: amount.clone(),
                node: None,
                delegated_actor: None,
            }),
            Self::DeleteRun { run_id, force } => to_json(RunDeleteParams {
                run_id: run_id.clone(),
                force: *force,
            }),
            Self::PruneRuns {
                include_finished,
                dry_run,
            } => to_json(RunPruneParams {
                include_finished: *include_finished,
                dry_run: *dry_run,
            }),
            Self::GetDecision {
                run_id,
                decision_id,
            } => to_json(DecisionGetParams {
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
            }),
            Self::MarkDecisionOpened {
                run_id,
                decision_id,
                place,
            } => to_json(DecisionMarkOpenedParams {
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
                place: place.clone(),
                delegated_actor: None,
            }),
            Self::AddNote {
                run_id,
                decision_id,
                part,
                passage,
                text,
                ..
            } => to_json(DecisionNoteParams {
                run_id: run_id.clone(),
                decision_id: decision_id.clone(),
                part: part.clone(),
                passage: *passage,
                text: text.clone(),
                delegated_actor: None,
            }),
            Self::ResolveDecision {
                run_id,
                decision_id,
                option,
                text,
                answers,
                model,
                expected_revision,
            } => to_json(yunta_protocol::methods::DecisionSubmission {
                return_after_commit: true,
                supports_criterion_scopes: true,
                answer: DecisionResolveParams {
                    run_id: run_id.clone(),
                    decision_id: decision_id.clone(),
                    option: option.clone(),
                    text: text.clone(),
                    answers: answers.clone().unwrap_or_default(),
                    model: model.clone(),
                    delegated_actor: None,
                    expected_revision: *expected_revision,
                },
            }),
            Self::SteerSession {
                run_id,
                session_id,
                text,
            } => to_json(SessionMessageParams {
                run_id: run_id.clone(),
                session_id: Some(session_id.clone()),
                message: Some(text.clone()),
                delegated_actor: None,
            }),
            Self::ListProjects
            | Self::GetDaemonStatus
            | Self::GetProviderStatus
            | Self::GetMergeQueueStatus
            | Self::ListInitiatives
            | Self::GetPolicyStatus
            | Self::GetMetricsSummary
            | Self::GetMetricsFlaky
            | Self::ListKnowledgeSources
            | Self::ListLearningProposals => json!({}),
            Self::SearchKnowledge { query } => to_json(KnowledgeSearchParams {
                query: query.clone(),
                project_id: None,
                actor_groups: Vec::new(),
                source_id: None,
                limit: Some(50),
            }),
            Self::SyncKnowledge { source_id } => to_json(KnowledgeSyncParams {
                project_id: None,
                source_id: source_id.clone(),
            }),
            Self::DismissLearningProposal { proposal_id } => to_json(LearningDismissParams {
                proposal_id: proposal_id.clone(),
                cooldown_ms: None,
            }),
            Self::ListPacks { global } => to_json(PackParams {
                global: *global,
                ..PackParams::default()
            }),
            Self::MergeQueuePause { item_id } | Self::MergeQueueResume { item_id } => {
                to_json(MergeQueueItemIdParams {
                    item_id: item_id.clone(),
                })
            }
            Self::MergeQueueEvict { item_id } => to_json(MergeQueueEvictParams {
                item_id: item_id.clone(),
                reason: "evicted from terminal UI".to_string(),
            }),
            Self::InitiativePause { id } | Self::InitiativeResume { id } => {
                to_json(InitiativeIdParams { id: id.clone() })
            }
            Self::GetConfig { scope, .. } => json!({ "scope": scope }),
            Self::PreviewSettings { scope, source, .. } => {
                json!({"scope":scope.as_str(),"source":source,"edits":[]})
            }
            Self::CheckConfig { scope, source, .. } => to_json(ConfigCheckParams {
                path: None,
                source: Some(source.clone()),
                scope: Some(scope.as_str().to_string()),
                project: None,
            }),
            Self::SaveConfig {
                scope,
                source,
                expected_revision,
            } => to_json(ConfigSaveParams {
                scope: scope.as_str().to_string(),
                source: source.clone(),
                expected: match expected_revision {
                    Some(sha256) => ExpectedRevision::Revision {
                        sha256: sha256.clone(),
                    },
                    None => ExpectedRevision::Absent,
                },
                project: None,
            }),
            Self::CheckWorkflow { name, source, .. } => to_json(WorkflowCheckParams {
                name: Some(name.clone()),
                source: Some(source.clone()),
                profile: None,
                project: None,
            }),
            Self::SaveWorkflow {
                name,
                place,
                source,
                expected_revision,
            } => to_json(WorkflowSaveParams {
                name: name.clone(),
                place: place.clone(),
                source: source.clone(),
                expected: match expected_revision {
                    Some(sha256) => ExpectedRevision::Revision {
                        sha256: sha256.clone(),
                    },
                    None => ExpectedRevision::Absent,
                },
            }),
        }
    }

    /// Decodes a successful JSON-RPC response payload into a typed [`News`] event.
    #[must_use]
    pub fn decode_response(&self, val: Value) -> News {
        match self {
            Self::ListRuns { .. } => {
                decode_or_err::<Page<RunView>>(val, |p| News::RunsLoaded(p.items))
            }
            Self::ListProjectRuns { project } => {
                let project = project.clone();
                decode_or_err::<Page<RunView>>(val, |p| News::ProjectRunsLoaded {
                    project,
                    runs: p.items,
                })
            }
            Self::ListProjects => decode_or_err::<Page<String>>(val, |p| {
                let listed = p.items.iter().map(|entry| ListedProject::parse(entry));
                News::ProjectsLoaded(listed.collect())
            }),
            Self::GetProject { project } => {
                let project = project.clone();
                decode_or_err::<ProjectView>(val, |view| News::ProjectLoaded { project, view })
            }
            Self::ListWorkflows { project } => {
                let project = project.clone();
                decode_or_err::<Page<WorkflowSummaryView>>(val, |p| News::WorkflowsLoaded {
                    project,
                    workflows: p.items,
                })
            }
            Self::GetWorkflow { .. } => {
                decode_or_err::<WorkflowSourceView>(val, News::WorkflowLoaded)
            }
            Self::GetWorkflowGraph { run_id, .. } => {
                let rid = run_id.clone();
                decode_or_err::<WorkflowGraphView>(val, |graph| News::WorkflowGraphLoaded {
                    run_id: rid,
                    graph,
                    revision: None,
                })
            }
            Self::GetRun { .. } => decode_or_err::<RunView>(val, News::RunLoaded),
            Self::VerifyRun { .. } => decode_or_err(val, News::RunVerified),
            Self::GetRunReceipt { run_id } => {
                let rid = run_id.clone();
                decode_or_err::<Receipt>(val, |receipt| News::RunReceiptLoaded {
                    run_id: rid,
                    receipt,
                })
            }
            Self::GetRunEvents { run_id } => {
                let rid = run_id.clone();
                decode_or_err::<Page<Event>>(val, |page| News::RunEventsLoaded {
                    run_id: rid,
                    events: page.items,
                })
            }
            Self::RunPreflight {
                screen, question, ..
            } => {
                let question = *question;
                decode_or_map::<PreflightReport>(
                    val,
                    |report| News::PreflightLoaded {
                        screen: screen.clone(),
                        question,
                        report,
                    },
                    |error| News::PreflightFailed {
                        screen: screen.clone(),
                        question,
                        error,
                    },
                )
            }
            Self::PreviewProjectInit { project } => decode_or_map::<ProjectInitView>(
                val,
                |view| News::ProjectInitPreviewed {
                    project: project.clone(),
                    view,
                },
                |error| News::ProjectInitFailed {
                    project: project.clone(),
                    dry_run: true,
                    error,
                },
            ),
            Self::InitProject { project } => decode_or_map::<ProjectInitView>(
                val,
                |view| News::ProjectInitialized {
                    project: project.clone(),
                    view,
                },
                |error| News::ProjectInitFailed {
                    project: project.clone(),
                    dry_run: false,
                    error,
                },
            ),
            Self::LoadMigrationPlan => decode_or_map::<MigrationPlanView>(
                val,
                News::MigrationPlanLoaded,
                News::MigrationFailed,
            ),
            Self::ApplyMigrations { .. } => decode_or_map::<MigrationApplyResult>(
                val,
                News::MigrationsApplied,
                News::MigrationFailed,
            ),
            Self::GetProviderModels { refresh } => decode_or_map::<Vec<ProviderModelsView>>(
                val,
                |lists| News::ProviderModelsLoaded {
                    refresh: *refresh,
                    lists,
                },
                |error| News::ProviderModelsFailed {
                    refresh: *refresh,
                    error,
                },
            ),
            Self::ProbeProvider { provider, .. } => {
                let provider = provider.clone();
                let failed = provider.clone();
                decode_or_map::<ProviderProbeResult>(
                    val,
                    |result| News::ProviderProbed {
                        provider,
                        result: Box::new(result),
                    },
                    |error| News::ProviderProbeFailed {
                        provider: failed,
                        error,
                    },
                )
            }
            Self::StartRun { screen, .. } => decode_or_map::<RunStartResult>(
                val,
                |started| News::RunStarted {
                    screen: screen.clone(),
                    run: started.run,
                    warnings: started.warnings,
                },
                |error| News::StartRunFailed {
                    screen: screen.clone(),
                    error,
                },
            ),
            Self::StopRun { .. } | Self::CloseRun { .. } | Self::SyncRun { .. } => {
                decode_or_err::<RunView>(val, News::RunUpdated)
            }
            Self::ResumeRun { .. } => decode_or_err::<RunResumeResult>(val, News::RunResumed),
            Self::GrantRun { .. } => decode_or_err::<RunGrantResult>(val, News::RunGranted),
            Self::DeleteRun { run_id, .. } => News::RunDeleted(run_id.clone()),
            Self::PruneRuns { .. } => decode_or_err::<RunPruneResult>(val, News::PruneCompleted),
            Self::GetDecision { .. } => {
                decode_or_err::<DecisionView>(val, |decision| News::DecisionLoaded {
                    decision,
                    revision: None,
                })
            }
            Self::MarkDecisionOpened { .. } => News::DecisionPlaceMarked,
            Self::AddNote { submission_id, .. } => {
                let sub_id = *submission_id;
                decode_or_err::<DecisionView>(val, |decision| News::NoteSaved {
                    decision,
                    revision: None,
                    submission_id: sub_id,
                })
            }
            Self::ResolveDecision { decision_id, .. } => {
                decode_or_err::<DecisionResolveResult>(val, |resolved| News::DecisionResolved {
                    decision_id: decision_id.clone(),
                    resolved,
                })
            }
            Self::SteerSession { run_id, .. } => News::SessionSteered(run_id.clone()),
            Self::InterruptSession { run_id, .. } => News::SessionInterrupted(run_id.clone()),
            Self::GetDaemonStatus => decode_or_err::<DaemonStatusView>(val, News::DaemonStatus),
            Self::GetProviderStatus => {
                decode_or_err::<Vec<ProviderStatusView>>(val, News::ProvidersLoaded)
            }
            Self::GetMergeQueueStatus => {
                decode_or_err::<MergeQueueStatusView>(val, News::MergeQueueLoaded)
            }
            Self::MergeQueuePause { .. }
            | Self::MergeQueueResume { .. }
            | Self::MergeQueueEvict { .. } => News::MergeQueueActionDone,
            Self::ListInitiatives => decode_or_err::<InitiativeListResult>(val, |res| {
                News::InitiativesLoaded(res.initiatives)
            }),
            Self::InitiativePause { .. } | Self::InitiativeResume { .. } => {
                decode_or_err::<InitiativeView>(val, News::InitiativeUpdated)
            }
            Self::GetConfig { scope, req_id } => {
                match serde_json::from_value::<ConfigSourceView>(val) {
                    Ok(src)
                        if scope.as_deref() == Some(&src.scope)
                            && matches!(src.scope.as_str(), "project" | "person") =>
                    {
                        News::ConfigLoaded {
                            scope: Some(if src.scope == "project" {
                                SettingsScope::Project
                            } else {
                                SettingsScope::Person
                            }),
                            source: src.source,
                            revision: src.revision,
                            req_id: *req_id,
                        }
                    }
                    _ => News::Error(ProtocolError::internal(
                        "Cannot identify this settings layer. Reload before editing.",
                    )),
                }
            }
            Self::PreviewSettings {
                scope, generation, ..
            } => News::SettingsPreviewed {
                scope: *scope,
                generation: *generation,
                result: serde_json::from_value(val)
                    .map_err(|_| ProtocolError::internal("Cannot read effective settings.")),
            },
            Self::GetPolicyStatus => {
                decode_or_err::<PolicyStatusView>(val, |p| News::PolicyStatusLoaded(Box::new(p)))
            }
            Self::CheckConfig {
                scope,
                source,
                expected_revision,
            } => {
                let s = *scope;
                let src = source.clone();
                let exp = expected_revision.clone();
                match serde_json::from_value::<WorkflowCheckView>(val) {
                    Ok(report) => News::ConfigChecked {
                        scope: s,
                        source: src,
                        expected_revision: exp,
                        report,
                    },
                    Err(err) => News::EditorSaveFailed {
                        label: format!("{}.config.yaml", s.as_str()),
                        scope: Some(s),
                        error: ProtocolError::new(
                            ErrorCode::Internal,
                            Some("decode_response"),
                            format!("failed to decode daemon response: {err}"),
                        ),
                    },
                }
            }
            Self::SaveConfig { scope, source, .. } => News::ConfigSaved {
                scope: *scope,
                saved_source: source.clone(),
            },
            Self::CheckWorkflow {
                name,
                place,
                source,
                expected_revision,
            } => {
                let n = name.clone();
                let label = format!("{name}.yaml");
                let pl = place.clone();
                let src = source.clone();
                let exp = expected_revision.clone();
                decode_or_map::<WorkflowCheckView>(
                    val,
                    |report| News::WorkflowChecked {
                        name: n,
                        place: pl,
                        source: src,
                        expected_revision: exp,
                        report,
                    },
                    |error| News::EditorSaveFailed {
                        label,
                        scope: None,
                        error,
                    },
                )
            }
            Self::SaveWorkflow { name, .. } => {
                let label = format!("{name}.yaml");
                decode_or_map::<WorkflowSaveResult>(val, News::WorkflowSaved, |error| {
                    News::EditorSaveFailed {
                        label,
                        scope: None,
                        error,
                    }
                })
            }
            Self::GetMetricsSummary => decode_or_err::<MetricsSummaryView>(val, |m| {
                News::MetricsSummaryLoaded(Box::new(m))
            }),
            Self::GetMetricsFlaky => {
                decode_or_err::<MetricsFlakyResult>(val, |r| News::MetricsFlakyLoaded(r.tests))
            }
            Self::ListKnowledgeSources => decode_or_err::<KnowledgeSourcesResult>(val, |r| {
                News::KnowledgeSourcesLoaded(r.sources)
            }),
            Self::SearchKnowledge { query } => {
                let q = query.clone();
                decode_or_err::<KnowledgeSearchResult>(val, |r| News::KnowledgeSearchLoaded {
                    query: q,
                    hits: r.hits,
                })
            }
            Self::SyncKnowledge { .. } => {
                decode_or_err::<KnowledgeSyncResult>(val, |r| News::KnowledgeSynced(r.synced.len()))
            }
            Self::ListLearningProposals => decode_or_err::<LearningProposalsResult>(val, |r| {
                News::LearningProposalsLoaded(r.proposals)
            }),
            Self::DismissLearningProposal { proposal_id } => {
                News::LearningProposalDismissed(proposal_id.clone())
            }
            Self::ListPacks { global } => {
                let is_global = *global;
                decode_or_err::<Page<PackSummary>>(val, |p| News::PacksLoaded {
                    global: is_global,
                    packs: p.items,
                })
            }
        }
    }
}

fn to_json<T: serde::Serialize>(val: T) -> Value {
    serde_json::to_value(val).unwrap_or_else(|_| json!({}))
}

fn decode_or_err<T: serde::de::DeserializeOwned>(
    val: Value,
    build: impl FnOnce(T) -> News,
) -> News {
    decode_or_map(val, build, News::Error)
}

fn decode_or_map<T: serde::de::DeserializeOwned>(
    val: Value,
    build: impl FnOnce(T) -> News,
    on_err: impl FnOnce(ProtocolError) -> News,
) -> News {
    match serde_json::from_value::<T>(val) {
        Ok(parsed) => build(parsed),
        Err(err) => on_err(ProtocolError::new(
            ErrorCode::Internal,
            Some("decode_response"),
            format!("failed to decode daemon response: {err}"),
        )),
    }
}

/// Typed daemon responses and live push notifications delivered into [`crate::state::TuiApp`].
#[derive(Debug, Clone)]
pub enum News {
    PracticeCompleted {
        root: std::path::PathBuf,
        result: Result<RunView, ProtocolError>,
        next_root: Option<std::path::PathBuf>,
    },
    ConnectedRole(Option<Role>),
    PreflightLoaded {
        screen: NewRunId,
        question: Question,
        report: PreflightReport,
    },
    PreflightFailed {
        screen: NewRunId,
        question: Question,
        error: ProtocolError,
    },
    StartRunFailed {
        screen: NewRunId,
        error: ProtocolError,
    },
    ProjectInitPreviewed {
        project: Option<String>,
        view: ProjectInitView,
    },
    ProjectInitialized {
        project: Option<String>,
        view: ProjectInitView,
    },
    ProjectInitFailed {
        project: Option<String>,
        dry_run: bool,
        error: ProtocolError,
    },
    MigrationPlanLoaded(MigrationPlanView),
    MigrationsApplied(MigrationApplyResult),
    MigrationFailed(ProtocolError),
    /// The answer to the [`Effect::GetProviderModels`] with the same `refresh`.
    ProviderModelsLoaded {
        refresh: ModelRefresh,
        lists: Vec<ProviderModelsView>,
    },
    ProviderModelsFailed {
        refresh: ModelRefresh,
        error: ProtocolError,
    },
    ProviderProbed {
        provider: String,
        result: Box<ProviderProbeResult>,
    },
    ProviderProbeFailed {
        provider: String,
        error: ProtocolError,
    },
    RunsLoaded(Vec<RunView>),
    ProjectRunsLoaded {
        project: String,
        runs: Vec<RunView>,
    },
    /// The names of the projects the daemon knows.
    ProjectsLoaded(Vec<ListedProject>),
    ProjectLoaded {
        project: Option<String>,
        view: ProjectView,
    },
    WorkflowsLoaded {
        project: Option<String>,
        workflows: Vec<WorkflowSummaryView>,
    },
    WorkflowLoaded(WorkflowSourceView),
    WorkflowGraphLoaded {
        run_id: RunId,
        graph: WorkflowGraphView,
        revision: Option<u64>,
    },
    RunStarted {
        screen: NewRunId,
        run: RunView,
        /// What the check of the start warns of, which its screen can have shown already.
        warnings: Vec<String>,
    },
    RunLoaded(RunView),
    RunUpdated(RunView),
    /// A resume recorded, with what the run goes on with.
    RunResumed(RunResumeResult),
    /// A grant recorded, with the engine's sentence for what it raised.
    RunGranted(RunGrantResult),
    RunDeleted(RunId),
    PruneCompleted(RunPruneResult),
    RunVerified(yunta_protocol::views::VerifyReport),
    RunReceiptLoaded {
        run_id: RunId,
        receipt: Receipt,
    },
    RunEventsLoaded {
        run_id: RunId,
        events: Vec<Event>,
    },
    DecisionLoaded {
        decision: DecisionView,
        revision: Option<u64>,
    },
    NoteSaved {
        decision: DecisionView,
        revision: Option<u64>,
        submission_id: u64,
    },
    EditorSaveFailed {
        label: String,
        scope: Option<SettingsScope>,
        error: ProtocolError,
    },
    /// The engine recorded the answer to `decision_id`: the run after it, and what it applied.
    DecisionResolved {
        decision_id: DecisionId,
        resolved: DecisionResolveResult,
    },
    /// The engine refused a resolution of `decision_id` of `run_id`; the decision stays open.
    DecisionResolveFailed {
        run_id: RunId,
        decision_id: DecisionId,
        error: ProtocolError,
    },
    /// A read of `decision_id` failed; what it was asked for is not answered.
    DecisionReadFailed {
        decision_id: DecisionId,
        error: ProtocolError,
    },
    DecisionPlaceMarked,
    DecisionRequested {
        run_id: RunId,
        revision: u64,
        decisions: Vec<DecisionSummaryView>,
    },
    VoiceReceived(VoiceMessage),
    /// The live session of the run took the steering message.
    SessionSteered(RunId),
    /// The live session of the run took the interrupt.
    SessionInterrupted(RunId),
    /// The engine refused a command a person gave about the run (stop, resume, grant, close,
    /// sync, delete, steer, interrupt).
    RunRefused {
        run_id: RunId,
        error: ProtocolError,
    },
    DaemonStatus(DaemonStatusView),
    ProvidersLoaded(Vec<ProviderStatusView>),
    MergeQueueLoaded(MergeQueueStatusView),
    MergeQueueActionDone,
    InitiativesLoaded(Vec<InitiativeView>),
    InitiativeUpdated(InitiativeView),
    InitiativesChanged,
    ConfigLoaded {
        scope: Option<SettingsScope>,
        source: String,
        revision: Option<String>,
        req_id: u64,
    },
    SettingsPreviewed {
        scope: SettingsScope,
        generation: u64,
        result: Result<yunta_domain::settings::ConfigForm, ProtocolError>,
    },
    PolicyStatusLoaded(Box<PolicyStatusView>),
    ConfigChecked {
        scope: SettingsScope,
        source: String,
        expected_revision: Option<String>,
        report: WorkflowCheckView,
    },
    ConfigSaved {
        scope: SettingsScope,
        saved_source: String,
    },
    ConfigSaveConflict {
        scope: SettingsScope,
        message: String,
    },
    WorkflowChecked {
        name: String,
        place: WorkflowPlace,
        source: String,
        expected_revision: Option<String>,
        report: WorkflowCheckView,
    },
    WorkflowSaved(WorkflowSaveResult),
    WorkflowSaveConflict {
        name: String,
        message: String,
    },
    MetricsSummaryLoaded(Box<MetricsSummaryView>),
    MetricsPolicyDisabled(String),
    MetricsFlakyLoaded(Vec<FlakyTestRecord>),
    KnowledgeSourcesLoaded(Vec<KnowledgeSourceSpec>),
    KnowledgeSearchLoaded {
        query: String,
        hits: Vec<KnowledgeSearchHit>,
    },
    KnowledgeSynced(usize),
    LearningProposalsLoaded(Vec<LearningProposal>),
    LearningProposalDismissed(String),
    PacksLoaded {
        global: bool,
        packs: Vec<PackSummary>,
    },
    ConnectionChanged {
        connected: bool,
        resyncing: bool,
        detail: Option<String>,
    },
    StaleRevisionIgnored {
        run_id: RunId,
        seen: u64,
        incoming: u64,
    },
    Error(ProtocolError),
}

/// Outcome of decoding a live daemon push notification through [`ClientCore`].
#[derive(Debug, Clone)]
pub enum PushOutcome {
    /// Deliver directly to the TUI state machine.
    Deliver(Box<News>),
    /// Revision gap detected: fetch a fresh `run.get` snapshot before delivering.
    RefreshRun {
        run_id: RunId,
        fallback: Box<RunView>,
    },
    /// Broadcast lag or reconnect required a full snapshot resync from the daemon.
    ResyncAll,
}

/// Decodes a canonical `subscription.event` JSON-RPC push notification via
/// [`SubscriptionEvent::from_notification`], enforcing revision ordering and
/// gap recovery via `core`.
#[must_use]
pub fn decode_push_notification(
    core: &mut ClientCore,
    notif: RpcNotification,
) -> Option<PushOutcome> {
    let event = SubscriptionEvent::from_notification(&notif)?;
    match event {
        SubscriptionEvent::RunChanged { change, .. } => {
            let run_id = change.run_id;
            let rev = change.revision;
            if let Some(seen) = core.last_revision(run_id.as_str()) {
                if rev < seen {
                    return Some(PushOutcome::Deliver(Box::new(News::StaleRevisionIgnored {
                        run_id,
                        seen,
                        incoming: rev,
                    })));
                }
                if rev == seen {
                    return None;
                }
            }
            if core.record_revision(run_id.as_str(), rev) {
                Some(PushOutcome::RefreshRun {
                    run_id,
                    fallback: Box::new(change.snapshot),
                })
            } else {
                Some(PushOutcome::Deliver(Box::new(News::RunUpdated(
                    change.snapshot,
                ))))
            }
        }
        SubscriptionEvent::RunVoice { message, .. } => {
            Some(PushOutcome::Deliver(Box::new(News::VoiceReceived(message))))
        }
        SubscriptionEvent::DecisionsChanged {
            run_id,
            revision,
            decisions,
            ..
        } => Some(PushOutcome::Deliver(Box::new(News::DecisionRequested {
            run_id,
            revision,
            decisions,
        }))),
        SubscriptionEvent::MergeQueueChanged { status, .. } => Some(PushOutcome::Deliver(
            Box::new(News::MergeQueueLoaded(status)),
        )),
        SubscriptionEvent::InitiativesChanged { .. } => {
            Some(PushOutcome::Deliver(Box::new(News::InitiativesChanged)))
        }
        SubscriptionEvent::RunDeleted { run_id, .. } => {
            Some(PushOutcome::Deliver(Box::new(News::RunDeleted(run_id))))
        }
        SubscriptionEvent::ResyncRequired { .. } => Some(PushOutcome::ResyncAll),
    }
}

/// The text a person is editing, in a field of one line or in a box of several rows.
///
/// The cursor never splits a grapheme cluster and a paste never triggers a command. Line breaks
/// enter through [`Self::insert_break`] and [`Self::insert_lines`] alone, so a field that calls
/// neither stays one line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextEditBuffer {
    text: String,
    /// Byte offset of the editing cursor (always on a grapheme cluster boundary).
    cursor: usize,
    /// The column the cursor keeps while it goes up and down over shorter rows.
    column: Option<usize>,
    /// The first row on screen when not all of them fit.
    top: usize,
}

impl TextEditBuffer {
    /// Creates an empty text buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a buffer initialized with `initial` and cursor at the end.
    #[must_use]
    pub fn from_text(initial: impl Into<String>) -> Self {
        let mut buffer = Self::default();
        buffer.set(initial);
        buffer
    }

    /// Creates a buffer that holds `raw` with its line breaks, clean of terminal escapes, and
    /// the cursor at the end.
    #[must_use]
    pub fn from_lines(raw: &str) -> Self {
        Self::from_text(clean_lines(raw))
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns `true` when the buffer holds no characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Replaces the entire buffer and places cursor at the end.
    pub fn set(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.place(self.text.len());
    }

    /// Clears the buffer completely.
    pub fn clear(&mut self) {
        self.set("");
    }

    /// Applies one key of a text editor and says whether it was one. `wrap` is the width the
    /// text wraps at, which gives the rows to go up and down and lets a line break in; a field
    /// of one line has none.
    pub fn press(&mut self, key: KeyEvent, wrap: Option<usize>) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match (key.code, wrap) {
                (KeyCode::Char('a'), _) => self.move_line_start(),
                (KeyCode::Char('e'), _) => self.move_line_end(),
                (KeyCode::Char('u'), _) => self.delete_line(),
                (KeyCode::Char('n'), Some(_)) => self.insert_break(),
                _ => return false,
            }
            return true;
        }
        match (key.code, wrap) {
            (KeyCode::Char(ch), _) if !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert_char(ch);
            }
            (KeyCode::Backspace, _) => self.backspace(),
            (KeyCode::Delete, _) => self.delete_next(),
            (KeyCode::Left, _) => self.move_left(),
            (KeyCode::Right, _) => self.move_right(),
            (KeyCode::Home, _) => self.move_line_start(),
            (KeyCode::End, _) => self.move_line_end(),
            (KeyCode::Up, Some(width)) => self.move_up(width),
            (KeyCode::Down, Some(width)) => self.move_down(width),
            _ => return false,
        }
        true
    }

    /// Inserts a printable character at the cursor position.
    pub fn insert_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        self.insert(ch.encode_utf8(&mut [0; 4]));
    }

    /// Ends the line at the cursor and goes on in a line of its own.
    pub fn insert_break(&mut self) {
        self.insert("\n");
    }

    /// Sanitizes and inserts a pasted string, stripping ANSI escape sequences,
    /// collapsing CR/LF/tabs into spaces, and dropping control characters so
    /// paste never triggers commands.
    pub fn insert_paste(&mut self, raw: &str) {
        let stripped =
            crate::geometry::sanitize_terminal_text(&raw.replace(['\r', '\n', '\t'], " "));
        let mut clean = String::with_capacity(stripped.len());
        let mut prev_space = false;
        for ch in stripped.chars() {
            if ch == ' ' {
                if !prev_space {
                    clean.push(' ');
                    prev_space = true;
                }
            } else {
                clean.push(ch);
                prev_space = false;
            }
        }
        self.insert(&clean);
    }

    /// Inserts a pasted text with its line breaks, clean of everything a terminal would run.
    pub fn insert_lines(&mut self, raw: &str) {
        self.insert(&clean_lines(raw));
    }

    /// Keep literal command whitespace. Reject unsafe controls as a unit so
    /// removing them cannot join tokens or change what the shell executes.
    pub(crate) fn insert_command(&mut self, raw: &str) -> bool {
        let text = raw.replace("\r\n", "\n").replace('\r', "\n");
        if text
            .split(['\t', '\n'])
            .any(|s| crate::geometry::sanitize_terminal_text(s) != s)
        {
            return false;
        }
        self.insert(&text);
        true
    }

    fn insert(&mut self, clean: &str) {
        self.text.insert_str(self.cursor, clean);
        self.place(self.cursor + clean.len());
    }

    /// Deletes one extended UAX #29 grapheme cluster before the cursor.
    pub fn backspace(&mut self) {
        let end = self.cursor;
        self.move_left();
        self.text.drain(self.cursor..end);
    }

    /// Deletes the grapheme cluster after the cursor.
    pub fn delete_next(&mut self) {
        let start = self.cursor;
        self.move_right();
        self.text.drain(start..self.cursor);
        self.place(start);
    }

    /// Deletes the line the cursor is in. An empty line goes with its break, so pressing the key
    /// again goes on with the line above.
    pub fn delete_line(&mut self) {
        let (start, end) = self.line();
        let start = if start == end {
            start.saturating_sub(1)
        } else {
            start
        };
        self.text.drain(start..end);
        self.place(start);
    }

    /// Moves the cursor one grapheme cluster left.
    pub fn move_left(&mut self) {
        let (before, _) = self.split_at_cursor();
        let step = before.graphemes(true).next_back().map_or(0, str::len);
        self.place(self.cursor - step);
    }

    /// Moves the cursor one grapheme cluster right.
    pub fn move_right(&mut self) {
        let (_, after) = self.split_at_cursor();
        let step = after.graphemes(true).next().map_or(0, str::len);
        self.place(self.cursor + step);
    }

    /// Moves the cursor to the start of its line, however many rows the line wraps into.
    pub fn move_line_start(&mut self) {
        self.place(self.line().0);
    }

    /// Moves the cursor to the end of its line, however many rows the line wraps into.
    pub fn move_line_end(&mut self) {
        self.place(self.line().1);
    }

    /// Moves the cursor to the row above, as the text wraps at `width`.
    pub fn move_up(&mut self, width: usize) {
        let (row, _) = self.caret(width);
        if let Some(above) = row.checked_sub(1) {
            self.move_to_row(above, width);
        }
    }

    /// Moves the cursor to the row below, as the text wraps at `width`.
    pub fn move_down(&mut self, width: usize) {
        let (row, _) = self.caret(width);
        self.move_to_row(row + 1, width);
    }

    fn move_to_row(&mut self, row: usize, width: usize) {
        let (_, column) = self.caret(width);
        let column = self.column.unwrap_or(column);
        let rows = self.row_spans(width);
        let Some(span) = rows.get(row).cloned() else {
            return;
        };
        // The end of a row that wraps is the start of the next one, so the cursor stops before
        // its last cluster.
        let wraps = rows.get(row + 1).is_some_and(|next| next.start == span.end);
        let text = self.text.get(span.clone()).unwrap_or("");
        let last = text.graphemes(true).next_back().map_or(0, str::len);
        let room = text.len() - if wraps { last } else { 0 };
        let mut cells = 0;
        let mut offset = 0;
        for grapheme in text.graphemes(true) {
            cells += grapheme_cells(grapheme);
            if cells > column || offset + grapheme.len() > room {
                break;
            }
            offset += grapheme.len();
        }
        self.place(span.start + offset);
        self.column = Some(column);
    }

    /// The text as it wraps at `width` cells, one slice per row and at least one. A row breaks
    /// after its last space, or inside a word longer than the row; the spaces at a break stay at
    /// the end of their row, past the width when they do not fit.
    #[must_use]
    pub fn rows(&self, width: usize) -> Vec<&str> {
        self.row_spans(width)
            .into_iter()
            .map(|span| self.text.get(span).unwrap_or(""))
            .collect()
    }

    /// The row and the column of the cursor, as the text wraps at `width`.
    #[must_use]
    pub fn caret(&self, width: usize) -> (usize, usize) {
        let rows = self.row_spans(width);
        let row = rows
            .iter()
            .rposition(|span| span.start <= self.cursor)
            .unwrap_or(0);
        let start = rows.get(row).map_or(0, |span| span.start);
        let before = self.text.get(start..self.cursor).unwrap_or("");
        (row, crate::geometry::display_width(before).min(width))
    }

    /// The rows to show where only `height` of them fit, as the text wraps at `width`: the ones
    /// [`Self::keep_in_view`] left there, moved no further than the cursor needs.
    #[must_use]
    pub fn window(&self, width: usize, height: usize) -> Range<usize> {
        let rows = self.row_spans(width).len();
        let height = height.max(1);
        let (cursor, _) = self.caret(width);
        let top = self
            .top
            .clamp((cursor + 1).saturating_sub(height), cursor)
            .min(rows.saturating_sub(height));
        top..rows.min(top + height)
    }

    /// Scrolls the text as far as the cursor needs to be on one of the `height` rows shown.
    pub fn keep_in_view(&mut self, width: usize, height: usize) {
        self.top = self.window(width, height).start;
    }

    fn row_spans(&self, width: usize) -> Vec<Range<usize>> {
        let mut rows = Vec::new();
        let mut line_start = 0;
        for line in self.text.split('\n') {
            let mut start = line_start;
            let mut cells = 0;
            let mut after_space = None;
            for (offset, grapheme) in line.grapheme_indices(true) {
                let at = line_start + offset;
                let wide = grapheme_cells(grapheme);
                while grapheme != " " && cells + wide > width && start < at {
                    let (next, used) = after_space.take().unwrap_or((at, cells));
                    rows.push(start..next);
                    start = next;
                    cells -= used;
                }
                cells += wide;
                if grapheme == " " {
                    after_space = Some((at + grapheme.len(), cells));
                }
            }
            line_start += line.len() + 1;
            rows.push(start..line_start - 1);
        }
        rows
    }

    /// The start and the end of the line the cursor is in.
    fn line(&self) -> (usize, usize) {
        let (before, after) = self.split_at_cursor();
        (
            before.rfind('\n').map_or(0, |at| at + 1),
            self.cursor + after.find('\n').unwrap_or(after.len()),
        )
    }

    fn place(&mut self, cursor: usize) {
        self.cursor = cursor;
        self.column = None;
    }

    /// Returns `(before_cursor, after_cursor)` slices for rendering a visual caret.
    #[must_use]
    pub fn split_at_cursor(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }
}

/// `raw` with its line breaks and nothing else a terminal would act on.
fn clean_lines(raw: &str) -> String {
    let lines = raw.replace("\r\n", "\n").replace('\r', "\n");
    let clean: Vec<String> = lines
        .split('\n')
        .map(crate::geometry::sanitize_terminal_text)
        .collect();
    clean.join("\n")
}

thread_local! {
    static FUZZY_MATCHER: RefCell<Matcher> = RefCell::new(Matcher::new(NucleoConfig::DEFAULT));
}

/// Smart-case fuzzy ranks `candidates` against `query` using `nucleo-matcher`,
/// preserving original order when `query` is empty and breaking ties by index.
#[must_use]
pub fn fuzzy_rank<T>(query: &str, items: &[T], text_of: impl Fn(&T) -> String) -> Vec<usize> {
    fuzzy_rank_fields(query, items, |item| [text_of(item)])
}

/// Each word matches within one field. A query can combine a workspace and a step,
/// but a workflow name cannot pick up stray letters from a repository digest.
pub(crate) fn fuzzy_rank_fields<'a, T, S: AsRef<str>, const N: usize>(
    query: &str,
    items: &'a [T],
    fields_of: impl Fn(&'a T) -> [S; N],
) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..items.len()).collect();
    }
    let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
    let mut scored: Vec<(u32, usize)> = Vec::new();
    FUZZY_MATCHER.with(|cell| {
        let mut matcher = cell.borrow_mut();
        let mut buf = Vec::new();
        for (idx, item) in items.iter().enumerate() {
            let fields = fields_of(item);
            let score = pattern.atoms.iter().try_fold(0_u32, |sum, atom| {
                let mut best = None;
                for field in &fields {
                    buf.clear();
                    let text = Utf32Str::new(field.as_ref(), &mut buf);
                    let score = atom.score(text, &mut matcher);
                    if atom.negative && score.is_none() {
                        return None;
                    }
                    best = best.max(score);
                }
                best.map(|value| sum + u32::from(value))
            });
            if let Some(score) = score {
                scored.push((score, idx));
            }
        }
    });
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grapheme_backspace_and_paste_sanitization_are_safe() {
        let mut buf = TextEditBuffer::from_text("ok e\u{0301}");
        buf.backspace();
        assert_eq!(buf.as_str(), "ok ");
        buf.insert_paste("line1\r\nline2\t\x1b[31m!");
        assert_eq!(buf.as_str(), "ok line1 line2 !");
    }

    /// The marker stands where the cursor is, so a case reads as a person sees it.
    fn with_cursor(buf: &TextEditBuffer) -> String {
        let (before, after) = buf.split_at_cursor();
        format!("{before}|{after}")
    }

    fn keys(buf: &mut TextEditBuffer, width: usize, codes: &[KeyCode]) {
        for code in codes {
            assert!(buf.press(KeyEvent::plain(*code), Some(width)), "{code:?}");
        }
    }

    fn control(buf: &mut TextEditBuffer, wrap: Option<usize>, letter: char) -> bool {
        let chord = KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
        buf.press(chord, wrap)
    }

    #[test]
    fn text_wraps_after_spaces_and_inside_a_word_longer_than_the_row() {
        let buf = TextEditBuffer::from_text("Retry the failed payments\n\nabcdefghijkl 漢字漢字漢");
        assert_eq!(
            buf.rows(10),
            [
                "Retry the ",
                "failed ",
                "payments",
                "",
                "abcdefghij",
                "kl ",
                "漢字漢字漢"
            ]
        );
        assert_eq!(TextEditBuffer::new().rows(10), [""]);
        let spaces = TextEditBuffer::from_text("ab     cd");
        assert_eq!(spaces.rows(4), ["ab     ", "cd"]);
        assert_eq!(TextEditBuffer::from_text("漢a").rows(1), ["漢", "a"]);
    }

    #[test]
    fn the_cursor_goes_up_and_down_by_the_rows_on_screen_and_keeps_its_column() {
        use KeyCode::{Char, Down, Up};
        let mut buf = TextEditBuffer::from_text("Retry the failed payments\nno\nthe other line");
        keys(&mut buf, 10, &[Up, Up]);
        assert_eq!(
            with_cursor(&buf),
            "Retry the failed payments\nno|\nthe other line"
        );
        keys(&mut buf, 10, &[Up, Up]);
        assert_eq!(
            with_cursor(&buf),
            "Retry the fail|ed payments\nno\nthe other line"
        );
        keys(&mut buf, 10, &[Down, Down, Down, Down, Down]);
        assert_eq!(
            with_cursor(&buf),
            "Retry the failed payments\nno\nthe other line|"
        );
        // Past a row that wraps the cursor stays in the row it was moved to.
        let mut wide = TextEditBuffer::from_text("ab cd\nlonger");
        keys(&mut wide, 4, &[Up, Up, Char('x')]);
        assert_eq!(wide.caret(4).0, 1);
        assert_eq!(wide.as_str(), "ab cdx\nlonger");
    }

    #[test]
    fn a_long_text_scrolls_only_as_far_as_the_cursor_needs() {
        use KeyCode::{Down, Up};
        let mut buf = TextEditBuffer::from_text("1\n2\n3\n4\n5\n6");
        let mut shown = |codes: &[KeyCode]| {
            keys(&mut buf, 10, codes);
            buf.keep_in_view(10, 3);
            buf.window(10, 3)
        };
        assert_eq!(shown(&[]), 3..6);
        assert_eq!(shown(&[Up, Up]), 3..6);
        assert_eq!(shown(&[Up]), 2..5);
        assert_eq!(shown(&[Down, Down]), 2..5);
        assert_eq!(shown(&[Down]), 3..6);
        assert_eq!(TextEditBuffer::new().window(10, 3), 0..1);
    }

    #[test]
    fn line_keys_work_on_the_line_the_cursor_is_in() {
        let mut buf = TextEditBuffer::from_text("one\ntwo three\nfour");
        keys(&mut buf, 40, &[KeyCode::Up, KeyCode::Home]);
        assert_eq!(with_cursor(&buf), "one\n|two three\nfour");
        assert!(control(&mut buf, Some(40), 'e'));
        assert_eq!(with_cursor(&buf), "one\ntwo three|\nfour");
        assert!(control(&mut buf, Some(40), 'n'));
        keys(&mut buf, 40, &[KeyCode::Char('!')]);
        assert_eq!(with_cursor(&buf), "one\ntwo three\n!|\nfour");
        assert!(control(&mut buf, Some(40), 'a'));
        assert!(control(&mut buf, Some(40), 'u'));
        assert_eq!(with_cursor(&buf), "one\ntwo three\n|\nfour");
        for _ in 0..4 {
            assert!(control(&mut buf, Some(40), 'u'));
        }
        assert_eq!(with_cursor(&buf), "|\nfour");
    }

    #[test]
    fn a_field_of_one_line_takes_no_line_break_and_leaves_the_row_keys_to_the_screen() {
        let mut buf = TextEditBuffer::from_text("PAY-1");
        assert!(!control(&mut buf, None, 'n'));
        assert!(!control(&mut buf, None, 'k'));
        assert!(!buf.press(KeyEvent::plain(KeyCode::Up), None));
        assert!(!buf.press(KeyEvent::plain(KeyCode::Enter), Some(20)));
        assert_eq!(buf.as_str(), "PAY-1");
    }

    #[test]
    fn a_paste_keeps_its_line_breaks_and_drops_what_a_terminal_would_run() {
        let mut buf = TextEditBuffer::from_text("Fix:");
        buf.insert_lines("\r\none\r\x1b[31mtwo\x07\n  three");
        assert_eq!(buf.as_str(), "Fix:\none\ntwo\n  three");
    }

    #[test]
    fn fuzzy_rank_preserves_order_when_empty_and_ranks_best_matches() {
        let items = ["payments-api", "auth-svc", "ledger-core"];
        assert_eq!(fuzzy_rank("", &items, |s| (*s).to_string()), vec![0, 1, 2]);
        let ranked = fuzzy_rank("auth", &items, |s| (*s).to_string());
        assert_eq!(ranked, vec![1]);
    }

    /// What New run asks as it opens: only its model makes a question.
    fn opening_question() -> Effect {
        let mut app = crate::state::seeded_app();
        let opened = app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        let mut asked = opened.effects.into_iter();
        let asked = asked.find(|effect| matches!(effect, Effect::RunPreflight { .. }));
        asked.expect("New run asks as it opens")
    }

    #[test]
    fn every_tui_effect_maps_to_a_non_internal_protocol_method() {
        let run_id = RunId::example();
        let dec_id = DecisionId::example();
        let opt_id = OptionId::parse("approve").expect("valid option");
        let all_effects = vec![
            Effect::ListRuns { all: false },
            Effect::ListProjectRuns {
                project: "demo".into(),
            },
            Effect::ListProjects,
            Effect::GetProject { project: None },
            Effect::ListWorkflows { project: None },
            Effect::GetWorkflow { name: "w".into() },
            Effect::GetWorkflowGraph {
                workflow: "w".into(),
                run_id: run_id.clone(),
            },
            Effect::GetRun {
                run_id: run_id.clone(),
            },
            Effect::VerifyRun {
                run_id: RunId::example(),
            },
            Effect::GetRunReceipt {
                run_id: run_id.clone(),
            },
            Effect::GetRunEvents {
                run_id: run_id.clone(),
            },
            opening_question(),
            Effect::PreviewProjectInit { project: None },
            Effect::InitProject { project: None },
            Effect::LoadMigrationPlan,
            Effect::ApplyMigrations {
                ids: vec!["store.schema".into()],
                include_advisory: false,
                expected_revisions: BTreeMap::new(),
            },
            Effect::GetProviderModels {
                refresh: ModelRefresh::Now,
            },
            Effect::ProbeProvider {
                provider: "codex".into(),
                turn: true,
            },
            Effect::StartRun {
                screen: NewRunId::Project(None),
                params: Box::default(),
            },
            Effect::StopRun {
                run_id: run_id.clone(),
            },
            Effect::ResumeRun {
                run_id: run_id.clone(),
                model: None,
            },
            Effect::GrantRun {
                run_id: run_id.clone(),
                cap: yunta_domain::event::CapKind::Tokens,
                amount: "1000".into(),
            },
            Effect::CloseRun {
                run_id: run_id.clone(),
            },
            Effect::DeleteRun {
                run_id: run_id.clone(),
                force: false,
            },
            Effect::PruneRuns {
                include_finished: false,
                dry_run: true,
            },
            Effect::SyncRun {
                run_id: run_id.clone(),
            },
            Effect::GetDecision {
                run_id: run_id.clone(),
                decision_id: dec_id.clone(),
            },
            Effect::AddNote {
                run_id: run_id.clone(),
                decision_id: dec_id.clone(),
                part: Part::Plan,
                passage: None,
                text: "note".into(),
                submission_id: 1,
            },
            Effect::ResolveDecision {
                run_id: run_id.clone(),
                decision_id: dec_id,
                option: opt_id,
                text: None,
                answers: None,
                model: None,
                expected_revision: Some(1),
            },
            Effect::SteerSession {
                run_id: run_id.clone(),
                text: "steer".into(),
                session_id: yunta_domain::id::SessionId::example(),
            },
            Effect::InterruptSession {
                run_id,
                session_id: yunta_domain::id::SessionId::example(),
            },
            Effect::GetDaemonStatus,
            Effect::GetProviderStatus,
            Effect::GetMergeQueueStatus,
            Effect::MergeQueuePause {
                item_id: "i1".into(),
            },
            Effect::MergeQueueResume {
                item_id: "i1".into(),
            },
            Effect::MergeQueueEvict {
                item_id: "i1".into(),
            },
            Effect::ListInitiatives,
            Effect::InitiativePause { id: "in1".into() },
            Effect::InitiativeResume { id: "in1".into() },
            Effect::GetConfig {
                scope: None,
                req_id: 0,
            },
            Effect::PreviewSettings {
                scope: SettingsScope::Person,
                source: "version: 1\n".into(),
                generation: 1,
            },
            Effect::GetPolicyStatus,
            Effect::CheckConfig {
                scope: SettingsScope::Project,
                source: "version: 1\n".into(),
                expected_revision: None,
            },
            Effect::SaveConfig {
                scope: SettingsScope::Project,
                source: "version: 1\n".into(),
                expected_revision: None,
            },
            Effect::CheckWorkflow {
                name: "w".into(),
                place: WorkflowPlace::Project,
                source: "version: 1\n".into(),
                expected_revision: None,
            },
            Effect::SaveWorkflow {
                name: "w".into(),
                place: WorkflowPlace::Project,
                source: "version: 1\n".into(),
                expected_revision: None,
            },
            Effect::GetMetricsSummary,
            Effect::GetMetricsFlaky,
            Effect::ListKnowledgeSources,
            Effect::SearchKnowledge { query: "q".into() },
            Effect::SyncKnowledge { source_id: None },
            Effect::ListLearningProposals,
            Effect::DismissLearningProposal {
                proposal_id: "p1".into(),
            },
            Effect::ListPacks { global: false },
            Effect::MarkDecisionOpened {
                run_id: RunId::example(),
                decision_id: DecisionId::example(),
                place: "overview".into(),
            },
        ];

        for effect in &all_effects {
            let method = effect.method();
            assert!(
                Method::ALL.contains(&method),
                "effect {effect:?} mapped to unknown method {method:?}"
            );
            assert!(
                !method.is_internal(),
                "effect {effect:?} must map to a public non-internal method, got {}",
                method.name()
            );
        }
    }

    /// An answer the terminal cannot read goes to whoever asked, so nobody waits for one that
    /// came.
    #[test]
    fn an_answer_that_does_not_decode_goes_to_what_asked_for_it() {
        let unread = |error: &ProtocolError| error.rule.as_deref() == Some("decode_response");
        let asked = opening_question();
        let checked = asked.decode_response(json!({ "unexpected": true }));
        let News::PreflightFailed {
            screen,
            question,
            error,
        } = checked
        else {
            panic!("{checked:?}")
        };
        assert!(unread(&error));
        assert!(matches!(
            asked,
            Effect::RunPreflight { screen: ref from, question: of, .. }
                if *from == screen && of == question
        ));
        let started = Effect::StartRun {
            screen: screen.clone(),
            params: Box::default(),
        }
        .decode_response(json!({ "unexpected": true }));
        assert!(matches!(
            started,
            News::StartRunFailed { screen: ref at, ref error } if *at == screen && unread(error)
        ));
        let applied = Effect::ApplyMigrations {
            ids: vec!["store.sqlite.schema".into()],
            include_advisory: false,
            expected_revisions: BTreeMap::new(),
        }
        .decode_response(json!("not-an-object"));
        assert!(matches!(applied, News::MigrationFailed(ref error) if unread(error)));
        let previewed = Effect::PreviewProjectInit { project: None }.decode_response(json!(null));
        assert!(matches!(
            previewed,
            News::ProjectInitFailed { project: None, dry_run: true, ref error } if unread(error)
        ));
    }
}
