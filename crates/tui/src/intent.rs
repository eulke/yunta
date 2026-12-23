//! Protocol-only side effects (`Effect`), daemon responses (`News`), live
//! `SubscriptionEvent` decoding with revision-gap recovery, grapheme-safe text
//! editing, and smart-case fuzzy ranking (`nucleo-matcher`).
//!
//! Every [`Effect`] maps 1:1 to a non-internal `yunta-protocol` [`Method`] so
//! every TUI mutation enters exclusively through the daemon protocol.

use std::cell::RefCell;
use std::collections::BTreeMap;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as NucleoConfig, Matcher, Utf32Str};
use serde_json::{json, Value};
use unicode_segmentation::UnicodeSegmentation;
use yunta_client::core::ClientCore;
use yunta_domain::document::{Part, Passage, Receipt};
use yunta_domain::event::Event;
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    ConfigCheckParams, ConfigSaveParams, DecisionGetParams, DecisionMarkOpenedParams,
    DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, InitiativeIdParams,
    InitiativeListResult, KnowledgeSearchHit, KnowledgeSearchParams, KnowledgeSearchResult,
    KnowledgeSourcesResult, KnowledgeSyncParams, KnowledgeSyncResult, LearningDismissParams,
    LearningProposalsResult, MergeQueueEvictParams, MergeQueueItemIdParams, MergeQueueStatusView,
    Method, MetricsFlakyResult, PackParams, PolicyStatusView, PreflightMode, ProjectInitParams,
    ProviderProbeParams, ProviderProbeResult, Role, RunDeleteParams, RunGrantParams,
    RunGrantResult, RunListParams, RunPreflightParams, RunPruneParams, RunPruneResult, RunRequest,
    RunResumeParams, RunStartParams, SessionMessageParams, WorkflowCheckParams, WorkflowGetParams,
    WorkflowGraphParams, WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionSummaryView, DecisionView, ExpectedRevision,
    MigrationApplyParams, MigrationApplyResult, MigrationPlanParams, MigrationPlanView,
    PackSummary, Page, PreflightReport, ProjectInitView, ProviderModelCatalogView,
    ProviderStatusView, RunView, SubscriptionEvent, VoiceMessage, WorkflowCheckView,
    WorkflowGraphView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};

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

/// Protocol side effect emitted by [`crate::state::TuiApp`] and executed by
/// [`crate::runtime::DaemonPerformer`].
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    ListRuns {
        all: bool,
    },
    ListWorkflows,
    GetWorkflow {
        name: String,
    },
    GetWorkflowGraph {
        workflow: String,
        run_id: Option<RunId>,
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
    /// Asks `run.preflight` in readiness mode with what the start form holds; `request_id`
    /// tells its answer from the answer to an older ask.
    RunPreflight {
        request_id: u64,
        run: RunRequest,
    },
    PreviewProjectInit,
    InitProject {
        force: bool,
    },
    LoadMigrationPlan,
    ApplyMigrations {
        ids: Vec<String>,
        include_advisory: bool,
        expected_revisions: BTreeMap<String, String>,
    },
    GetProviderModels,
    /// Proves how one provider would launch on the daemon's machine; no turn is sent.
    ProbeProvider {
        provider: String,
    },
    /// Starts a run with what the start form holds, the values its last `run.preflight` carried,
    /// asking for the answer as soon as the run exists: the form holds still until it lands, and
    /// the run then goes on live.
    StartRun {
        corrects: Option<RunId>,
        run: RunRequest,
    },
    StopRun {
        run_id: RunId,
    },
    ResumeRun {
        run_id: RunId,
        runner: Option<String>,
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
            Self::ListRuns { .. } => Method::RunList,
            Self::ListWorkflows => Method::WorkflowList,
            Self::GetWorkflow { .. } => Method::WorkflowGet,
            Self::GetWorkflowGraph { .. } => Method::WorkflowGraph,
            Self::GetRun { .. } => Method::RunGet,
            Self::VerifyRun { .. } => Method::RunVerify,
            Self::GetRunReceipt { .. } => Method::RunReceipt,
            Self::GetRunEvents { .. } => Method::RunEvents,
            Self::RunPreflight { .. } => Method::RunPreflight,
            Self::PreviewProjectInit | Self::InitProject { .. } => Method::ProjectInit,
            Self::LoadMigrationPlan => Method::MigrationPlan,
            Self::ApplyMigrations { .. } => Method::MigrationApply,
            Self::GetProviderModels => Method::ProviderModels,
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
            | Self::InterruptSession { run_id, .. } => Some(run_id),
            Self::GetWorkflowGraph { run_id, .. } => run_id.as_ref(),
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
            Self::ListWorkflows => json!({}),
            Self::GetWorkflow { name } => to_json(WorkflowGetParams {
                name: name.clone(),
                place: None,
            }),
            Self::GetWorkflowGraph { workflow, run_id } => to_json(WorkflowGraphParams {
                workflow: Some(workflow.clone()),
                run_id: run_id.clone(),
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
            Self::RunPreflight { run, .. } => to_json(RunPreflightParams {
                run: run.clone(),
                mode: PreflightMode::Readiness,
            }),
            Self::PreviewProjectInit => to_json(ProjectInitParams {
                force: false,
                dry_run: true,
                project: None,
            }),
            Self::InitProject { force } => to_json(ProjectInitParams {
                force: *force,
                dry_run: false,
                project: None,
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
            Self::GetProviderModels => json!({}),
            Self::ProbeProvider { provider } => to_json(ProviderProbeParams {
                provider: provider.clone(),
                project: None,
                loads: None,
                turn: false,
            }),
            Self::StartRun { run, corrects } => to_json(RunStartParams {
                run: run.clone(),
                corrects: corrects.clone(),
                return_after_commit: true,
            }),
            Self::ResumeRun { run_id, runner } => to_json(RunResumeParams {
                run_id: run_id.clone(),
                grant_tokens: None,
                runner_override: runner
                    .as_deref()
                    .and_then(|s| yunta_domain::id::RunnerName::parse(s).ok()),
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
            Self::GetDaemonStatus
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
            Self::ListWorkflows => {
                decode_or_err::<Page<WorkflowSummaryView>>(val, |p| News::WorkflowsLoaded(p.items))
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
            Self::RunPreflight { request_id, .. } => {
                let req_id = *request_id;
                decode_or_map::<PreflightReport>(
                    val,
                    |report| News::PreflightLoaded {
                        request_id: req_id,
                        report,
                    },
                    |error| News::PreflightFailed {
                        request_id: req_id,
                        error,
                    },
                )
            }
            Self::PreviewProjectInit => {
                decode_or_map::<ProjectInitView>(val, News::ProjectInitPreviewed, |error| {
                    News::ProjectInitFailed {
                        dry_run: true,
                        error,
                    }
                })
            }
            Self::InitProject { .. } => {
                decode_or_map::<ProjectInitView>(val, News::ProjectInitialized, |error| {
                    News::ProjectInitFailed {
                        dry_run: false,
                        error,
                    }
                })
            }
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
            Self::GetProviderModels => decode_or_map::<Vec<ProviderModelCatalogView>>(
                val,
                News::ProviderModelsLoaded,
                News::ProviderModelsFailed,
            ),
            Self::ProbeProvider { provider } => {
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
            Self::StartRun { .. } => {
                decode_or_map::<RunView>(val, News::RunStarted, News::StartRunFailed)
            }
            Self::StopRun { .. }
            | Self::ResumeRun { .. }
            | Self::CloseRun { .. }
            | Self::SyncRun { .. } => decode_or_err::<RunView>(val, News::RunUpdated),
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
        request_id: u64,
        report: PreflightReport,
    },
    PreflightFailed {
        request_id: u64,
        error: ProtocolError,
    },
    StartRunFailed(ProtocolError),
    ProjectInitPreviewed(ProjectInitView),
    ProjectInitialized(ProjectInitView),
    ProjectInitFailed {
        dry_run: bool,
        error: ProtocolError,
    },
    MigrationPlanLoaded(MigrationPlanView),
    MigrationsApplied(MigrationApplyResult),
    MigrationFailed(ProtocolError),
    ProviderModelsLoaded(Vec<ProviderModelCatalogView>),
    ProviderModelsFailed(ProtocolError),
    ProviderProbed {
        provider: String,
        result: Box<ProviderProbeResult>,
    },
    ProviderProbeFailed {
        provider: String,
        error: ProtocolError,
    },
    RunsLoaded(Vec<RunView>),
    WorkflowsLoaded(Vec<WorkflowSummaryView>),
    WorkflowLoaded(WorkflowSourceView),
    WorkflowGraphLoaded {
        run_id: Option<RunId>,
        graph: WorkflowGraphView,
        revision: Option<u64>,
    },
    RunStarted(RunView),
    RunLoaded(RunView),
    RunUpdated(RunView),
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

/// Grapheme-safe single-line text input buffer with cursor movement and safe paste.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextEditBuffer {
    text: String,
    /// Byte offset of the editing cursor (always on a grapheme cluster boundary).
    cursor: usize,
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
        let text = initial.into();
        let cursor = text.len();
        Self { text, cursor }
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
        self.cursor = self.text.len();
    }

    /// Clears the buffer completely.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    /// Inserts a printable character at the cursor position.
    pub fn insert_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        let pos = self.cursor.min(self.text.len());
        self.text.insert(pos, ch);
        self.cursor = pos + ch.len_utf8();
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
        let pos = self.cursor.min(self.text.len());
        self.text.insert_str(pos, &clean);
        self.cursor = pos + clean.len();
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
        let pos = self.cursor.min(self.text.len());
        self.text.insert_str(pos, &text);
        self.cursor = pos + text.len();
        true
    }

    /// Deletes one extended UAX #29 grapheme cluster before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 || self.text.is_empty() {
            return;
        }
        let pos = self.cursor.min(self.text.len());
        let before = self.text.get(..pos).unwrap_or("");
        if let Some((start, _)) = before.grapheme_indices(true).next_back() {
            self.text.drain(start..pos);
            self.cursor = start;
        }
    }

    /// Moves the cursor one grapheme cluster left.
    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = self.text.get(..self.cursor).unwrap_or("");
        if let Some((start, _)) = before.grapheme_indices(true).next_back() {
            self.cursor = start;
        }
    }

    /// Moves the cursor one grapheme cluster right.
    pub fn move_right(&mut self) {
        let after = self.text.get(self.cursor..).unwrap_or("");
        if let Some(first) = after.graphemes(true).next() {
            self.cursor += first.len();
        }
    }

    /// Returns `(before_cursor, after_cursor)` slices for rendering a visual caret.
    #[must_use]
    pub fn split_at_cursor(&self) -> (&str, &str) {
        let pos = self.cursor.min(self.text.len());
        (
            self.text.get(..pos).unwrap_or(""),
            self.text.get(pos..).unwrap_or(""),
        )
    }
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
    use yunta_domain::id::GateId;

    #[test]
    fn grapheme_backspace_and_paste_sanitization_are_safe() {
        let mut buf = TextEditBuffer::from_text("ok e\u{0301}");
        buf.backspace();
        assert_eq!(buf.as_str(), "ok ");
        buf.insert_paste("line1\r\nline2\t\x1b[31m!");
        assert_eq!(buf.as_str(), "ok line1 line2 !");
    }

    #[test]
    fn fuzzy_rank_preserves_order_when_empty_and_ranks_best_matches() {
        let items = ["payments-api", "auth-svc", "ledger-core"];
        assert_eq!(fuzzy_rank("", &items, |s| (*s).to_string()), vec![0, 1, 2]);
        let ranked = fuzzy_rank("auth", &items, |s| (*s).to_string());
        assert_eq!(ranked, vec![1]);
    }

    #[test]
    fn every_tui_effect_maps_to_a_non_internal_protocol_method() {
        let run_id = RunId::example();
        let dec_id = DecisionId::example();
        let opt_id = OptionId::parse("approve").expect("valid option");
        let all_effects = vec![
            Effect::ListRuns { all: false },
            Effect::ListWorkflows,
            Effect::GetWorkflow { name: "w".into() },
            Effect::GetWorkflowGraph {
                workflow: "w".into(),
                run_id: Some(run_id.clone()),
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
            Effect::RunPreflight {
                request_id: 1,
                run: RunRequest {
                    workflow: "w".into(),
                    ..RunRequest::default()
                },
            },
            Effect::PreviewProjectInit,
            Effect::InitProject { force: false },
            Effect::LoadMigrationPlan,
            Effect::ApplyMigrations {
                ids: vec!["store.schema".into()],
                include_advisory: false,
                expected_revisions: BTreeMap::new(),
            },
            Effect::GetProviderModels,
            Effect::ProbeProvider {
                provider: "codex".into(),
            },
            Effect::StartRun {
                corrects: None,
                run: RunRequest {
                    workflow: "w".into(),
                    ..RunRequest::default()
                },
            },
            Effect::StopRun {
                run_id: run_id.clone(),
            },
            Effect::ResumeRun {
                run_id: run_id.clone(),
                runner: None,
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

    #[test]
    fn run_preflight_and_run_start_carry_the_same_request_and_decode_errors_map_to_typed_failures()
    {
        let run = RunRequest {
            workflow: "fragua".into(),
            request: Some("Fix it".into()),
            inputs: BTreeMap::from([("ticket".to_string(), "T-1".to_string())]),
            gates: BTreeMap::from([(
                GateId::parse("plan").expect("gate"),
                OptionId::parse("approve").expect("option"),
            )]),
            ..RunRequest::default()
        };
        let eff = Effect::RunPreflight {
            request_id: 7,
            run: run.clone(),
        };
        let parsed: RunPreflightParams = serde_json::from_value(eff.to_rpc_params())
            .expect("RunPreflight params must parse as RunPreflightParams");
        assert_eq!(parsed.mode, PreflightMode::Readiness);
        assert_eq!(parsed.run, run);
        let started: RunStartParams = serde_json::from_value(
            Effect::StartRun {
                run: run.clone(),
                corrects: None,
            }
            .to_rpc_params(),
        )
        .expect("StartRun params must parse as RunStartParams");
        assert_eq!(started.run, run);
        assert!(
            started.return_after_commit,
            "a start asks for the answer as soon as the run exists"
        );

        let bad_preflight = eff.decode_response(json!({ "unexpected": true }));
        assert!(matches!(
            bad_preflight,
            News::PreflightFailed { request_id: 7, ref error }
                if error.rule.as_deref() == Some("decode_response")
        ));

        let bad_apply = Effect::ApplyMigrations {
            ids: vec!["store.sqlite.schema".into()],
            include_advisory: false,
            expected_revisions: BTreeMap::new(),
        }
        .decode_response(json!("not-an-object"));
        assert!(matches!(
            bad_apply,
            News::MigrationFailed(ref error) if error.rule.as_deref() == Some("decode_response")
        ));

        let bad_preview = Effect::PreviewProjectInit.decode_response(json!(null));
        assert!(matches!(
            bad_preview,
            News::ProjectInitFailed { dry_run: true, ref error }
                if error.rule.as_deref() == Some("decode_response")
        ));
    }
}
