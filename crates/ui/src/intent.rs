//! Protocol-backed side effects (`Effect`) and incoming daemon updates (`News`)
//! for [`crate::app::YuntaApp`].
//!
//! Every [`Effect`] corresponds to exactly one protocol [`Method`] so an
//! automated unit test verifies that no UI intent bypasses the protocol.
//! Shared JSON parameter encoding (`to_rpc_params`) and response decoding
//! (`decode_response`) live here so Terminal, Web, and Desktop hosts execute
//! every effect identically with zero duplicated match tables.

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use yunta_client::core::ClientCore;
use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::initiative::InitiativeView;
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_domain::learning::LearningProposal;
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    ConfigSaveParams, DecisionGetParams, DecisionNoteParams, DecisionResolveParams,
    InitiativeListResult, KnowledgeGetParams, KnowledgeGetResult, KnowledgeSearchHit,
    KnowledgeSearchParams, KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncParams,
    KnowledgeSyncResult, LearningDismissParams, LearningProposalsResult, MergeQueueStatusParams,
    MergeQueueStatusView, Method, MetricsFlakyResult, PolicySaveParams, PolicyStatusView,
    RunGrantParams, RunRequest, RunResumeParams, SessionMessageParams, WorkflowSaveParams,
    WorkflowSaveResult,
};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionView, Page, ProviderStatusView, RunView,
    VoiceMessage, WorkflowSourceView, WorkflowSummaryView,
};

/// Declarative side-effect request emitted by [`crate::app::YuntaApp`].
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    ListRuns {
        all: bool,
    },
    ListWorkflows,
    GetWorkflow {
        name: String,
    },
    GetRun {
        run_id: RunId,
    },
    StartRun(RunRequest),
    GetDecision(DecisionGetParams),
    LeaveNote(DecisionNoteParams),
    ResolveDecision(DecisionResolveParams),
    SteerSession(SessionMessageParams),
    InterruptSession(SessionMessageParams),
    StopRun {
        run_id: RunId,
    },
    ResumeRun(RunResumeParams),
    CloseRun {
        run_id: RunId,
    },
    GrantRun(RunGrantParams),
    SyncRun {
        run_id: RunId,
    },
    GetDaemonStatus,
    GetProviderStatus,
    GetConfig {
        scope: Option<String>,
    },
    SaveWorkflow(WorkflowSaveParams),
    SaveConfig(ConfigSaveParams),
    GetPolicyStatus,
    SavePolicy(PolicySaveParams),
    ListKnowledgeSources,
    GetMetricsSummary,
    GetMetricsFlaky,
    SearchKnowledge(KnowledgeSearchParams),
    GetKnowledge(KnowledgeGetParams),
    SyncKnowledge(KnowledgeSyncParams),
    ListLearningProposals,
    DismissLearningProposal(LearningDismissParams),
    GetMergeQueueStatus(MergeQueueStatusParams),
    ListInitiatives,
    ListProjects,
    /// Host-local desktop handoff opening a local worktree file in `$EDITOR` / terminal.
    OpenLocalFile {
        path: String,
        line: Option<u32>,
    },
    /// Host-local desktop multi-daemon switch targeting a configured daemon profile.
    SwitchDaemon {
        target_id: String,
    },
    /// Host-local desktop system-tray badge and title synchronization.
    SyncTray {
        pending_decisions: usize,
        title: String,
    },
}

impl Effect {
    /// Returns the exact protocol [`Method`] executed by this UI effect, or `None`
    /// for host-local desktop presentation actions (`OpenLocalFile`, `SwitchDaemon`, `SyncTray`).
    #[must_use]
    pub const fn method(&self) -> Option<Method> {
        match self {
            Self::ListRuns { .. } => Some(Method::RunList),
            Self::ListWorkflows => Some(Method::WorkflowList),
            Self::GetWorkflow { .. } => Some(Method::WorkflowGet),
            Self::GetRun { .. } => Some(Method::RunGet),
            Self::StartRun(_) => Some(Method::RunStart),
            Self::GetDecision(_) => Some(Method::DecisionGet),
            Self::LeaveNote(_) => Some(Method::DecisionNote),
            Self::ResolveDecision(_) => Some(Method::DecisionResolve),
            Self::SteerSession(_) => Some(Method::SessionSteer),
            Self::InterruptSession(_) => Some(Method::SessionInterrupt),
            Self::StopRun { .. } => Some(Method::RunStop),
            Self::ResumeRun(_) => Some(Method::RunResume),
            Self::CloseRun { .. } => Some(Method::RunClose),
            Self::GrantRun(_) => Some(Method::RunGrant),
            Self::SyncRun { .. } => Some(Method::RunSync),
            Self::GetDaemonStatus => Some(Method::DaemonStatus),
            Self::GetProviderStatus => Some(Method::ProviderStatus),
            Self::GetConfig { .. } => Some(Method::ConfigGet),
            Self::SaveWorkflow(_) => Some(Method::WorkflowSave),
            Self::SaveConfig(_) => Some(Method::ConfigSave),
            Self::GetPolicyStatus => Some(Method::PolicyStatus),
            Self::SavePolicy(_) => Some(Method::PolicySave),
            Self::ListKnowledgeSources => Some(Method::KnowledgeSources),
            Self::GetMetricsSummary => Some(Method::MetricsSummary),
            Self::GetMetricsFlaky => Some(Method::MetricsFlaky),
            Self::SearchKnowledge(_) => Some(Method::KnowledgeSearch),
            Self::GetKnowledge(_) => Some(Method::KnowledgeGet),
            Self::SyncKnowledge(_) => Some(Method::KnowledgeSync),
            Self::ListLearningProposals => Some(Method::LearningProposals),
            Self::DismissLearningProposal(_) => Some(Method::LearningDismiss),
            Self::GetMergeQueueStatus(_) => Some(Method::MergeQueueStatus),
            Self::ListInitiatives => Some(Method::InitiativeList),
            Self::ListProjects => Some(Method::ProjectList),
            Self::OpenLocalFile { .. } | Self::SwitchDaemon { .. } | Self::SyncTray { .. } => None,
        }
    }

    /// Returns the run targeted by this effect when it focuses a single run, so
    /// hosts can subscribe to that run's live update and voice topics.
    #[must_use]
    pub const fn target_run_id(&self) -> Option<&RunId> {
        match self {
            Self::GetRun { run_id }
            | Self::StopRun { run_id }
            | Self::CloseRun { run_id }
            | Self::SyncRun { run_id } => Some(run_id),
            Self::GetDecision(p) => Some(&p.run_id),
            Self::LeaveNote(p) => Some(&p.run_id),
            Self::ResolveDecision(p) => Some(&p.run_id),
            Self::SteerSession(p) | Self::InterruptSession(p) => Some(&p.run_id),
            Self::ResumeRun(p) => Some(&p.run_id),
            Self::GrantRun(p) => Some(&p.run_id),
            _ => None,
        }
    }

    /// Encodes this effect's protocol request parameters as JSON.
    #[must_use]
    pub fn to_rpc_params(&self) -> Value {
        match self {
            Self::ListRuns { all } => json!({ "all": all }),
            Self::ListWorkflows
            | Self::GetDaemonStatus
            | Self::GetProviderStatus
            | Self::GetPolicyStatus
            | Self::ListKnowledgeSources
            | Self::GetMetricsSummary
            | Self::GetMetricsFlaky
            | Self::ListLearningProposals
            | Self::ListInitiatives
            | Self::ListProjects
            | Self::OpenLocalFile { .. }
            | Self::SwitchDaemon { .. }
            | Self::SyncTray { .. } => json!({}),
            Self::GetWorkflow { name } => json!({ "name": name, "place": null }),
            Self::GetRun { run_id }
            | Self::StopRun { run_id }
            | Self::CloseRun { run_id }
            | Self::SyncRun { run_id } => json!({ "run_id": run_id }),
            Self::StartRun(req) => serde_json::to_value(req).unwrap_or_else(|_| json!({})),
            Self::GetDecision(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::LeaveNote(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::ResolveDecision(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::SteerSession(p) | Self::InterruptSession(p) => {
                serde_json::to_value(p).unwrap_or_else(|_| json!({}))
            }
            Self::ResumeRun(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::GrantRun(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::GetConfig { scope } => {
                let scope_name = scope.as_deref().unwrap_or("project");
                json!({ "scope": scope_name })
            }
            Self::SaveWorkflow(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::SaveConfig(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::SavePolicy(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::SearchKnowledge(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::GetKnowledge(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::SyncKnowledge(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
            Self::DismissLearningProposal(p) => {
                serde_json::to_value(p).unwrap_or_else(|_| json!({}))
            }
            Self::GetMergeQueueStatus(p) => serde_json::to_value(p).unwrap_or_else(|_| json!({})),
        }
    }

    /// Decodes a successful JSON-RPC result for this effect into the matching [`News`] update.
    #[must_use]
    pub fn decode_response(&self, val: Value) -> News {
        match self {
            Self::ListRuns { .. } => {
                decode_news::<Page<RunView>>(val, |p| News::RunsLoaded(p.items))
            }
            Self::ListWorkflows => {
                decode_news::<Page<WorkflowSummaryView>>(val, |p| News::WorkflowsLoaded(p.items))
            }
            Self::GetWorkflow { .. } => {
                decode_news::<WorkflowSourceView>(val, News::WorkflowLoaded)
            }
            Self::GetRun { .. }
            | Self::StopRun { .. }
            | Self::CloseRun { .. }
            | Self::SyncRun { .. }
            | Self::ResumeRun(_)
            | Self::GrantRun(_) => decode_news::<RunView>(val, News::RunLoaded),
            Self::StartRun(_) => decode_news::<RunView>(val, News::RunStarted),
            Self::GetDecision(_) => decode_news::<DecisionView>(val, News::DecisionLoaded),
            Self::LeaveNote(_) => decode_news::<DecisionView>(val, News::NoteSaved),
            Self::ResolveDecision(_) => decode_news::<RunView>(val, News::DecisionResolved),
            Self::SteerSession(p) => News::SessionSteered {
                run_id: p.run_id.clone(),
                interrupted: false,
            },
            Self::InterruptSession(p) => News::SessionSteered {
                run_id: p.run_id.clone(),
                interrupted: true,
            },
            Self::GetDaemonStatus => decode_news::<DaemonStatusView>(val, News::DaemonStatusLoaded),
            Self::GetProviderStatus => {
                decode_news::<Vec<ProviderStatusView>>(val, News::ProvidersLoaded)
            }
            Self::GetConfig { .. } => decode_news::<ConfigSourceView>(val, News::ConfigLoaded),
            Self::SaveWorkflow(_) => decode_news::<WorkflowSaveResult>(val, News::WorkflowSaved),
            Self::SaveConfig(p) => News::ConfigSaved {
                scope: p.scope.clone(),
            },
            Self::GetPolicyStatus | Self::SavePolicy(_) => {
                decode_news::<PolicyStatusView>(val, |p| News::PolicyStatusLoaded(Box::new(p)))
            }
            Self::ListKnowledgeSources => decode_news::<KnowledgeSourcesResult>(val, |r| {
                News::KnowledgeSourcesLoaded(r.sources)
            }),
            Self::GetMetricsSummary => {
                decode_news::<MetricsSummaryView>(val, News::MetricsSummaryLoaded)
            }
            Self::GetMetricsFlaky => {
                decode_news::<MetricsFlakyResult>(val, |r| News::MetricsFlakyLoaded(r.tests))
            }
            Self::SearchKnowledge(_) => {
                decode_news::<KnowledgeSearchResult>(val, |r| News::KnowledgeSearchLoaded(r.hits))
            }
            Self::GetKnowledge(_) => {
                decode_news::<KnowledgeGetResult>(val, News::KnowledgeDocLoaded)
            }
            Self::SyncKnowledge(_) => {
                decode_news::<KnowledgeSyncResult>(val, News::KnowledgeSynced)
            }
            Self::ListLearningProposals => decode_news::<LearningProposalsResult>(val, |r| {
                News::LearningProposalsLoaded(r.proposals)
            }),
            Self::DismissLearningProposal(_) => {
                decode_news::<LearningProposal>(val, News::LearningProposalDismissed)
            }
            Self::GetMergeQueueStatus(_) => {
                decode_news::<MergeQueueStatusView>(val, News::MergeQueueLoaded)
            }
            Self::ListInitiatives => {
                decode_news::<InitiativeListResult>(val, |r| News::InitiativesLoaded(r.initiatives))
            }
            Self::ListProjects => {
                decode_news::<Page<String>>(val, |p| News::ProjectsLoaded(p.items))
            }
            Self::OpenLocalFile { path, .. } => News::LocalFileOpened {
                summary: format!("Opened {path}"),
                path: path.clone(),
            },
            Self::SwitchDaemon { target_id } => News::DaemonSwitched {
                label: target_id.clone(),
                target_id: target_id.clone(),
                is_remote: false,
            },
            Self::SyncTray { .. } => News::Error(ProtocolError::new(
                ErrorCode::Internal,
                Some("host_action"),
                "SyncTray is handled locally by the desktop host",
            )),
        }
    }
}

fn decode_news<T: DeserializeOwned>(val: Value, wrap: impl FnOnce(T) -> News) -> News {
    match serde_json::from_value::<T>(val) {
        Ok(parsed) => wrap(parsed),
        Err(err) => News::Error(ProtocolError::new(
            ErrorCode::Internal,
            Some("decode"),
            err.to_string(),
        )),
    }
}

/// Outcome of decoding one server push notification against a host's [`ClientCore`].
#[derive(Debug, Clone, PartialEq)]
pub enum PushOutcome {
    /// Ready to forward straight into the UI mailbox.
    Deliver(Box<News>),
    /// A revision gap was detected on `run_id`; the host should fetch a fresh
    /// `run.get` snapshot and fall back to `fallback` if recovery fails.
    RefreshRun {
        run_id: RunId,
        fallback: Box<RunView>,
    },
}

/// Decodes one unified JSON-RPC `subscription.event` push notification while tracking
/// per-run revision continuity in `core`.
#[must_use]
pub fn decode_push_notification(
    core: &mut ClientCore,
    notif: RpcNotification,
) -> Option<PushOutcome> {
    let event = yunta_protocol::views::SubscriptionEvent::from_notification(&notif)?;
    match event {
        yunta_protocol::views::SubscriptionEvent::RunChanged { change, .. } => {
            if core.record_revision(change.run_id.as_str(), change.revision) {
                return Some(PushOutcome::RefreshRun {
                    run_id: change.run_id,
                    fallback: Box::new(change.snapshot),
                });
            }
            Some(PushOutcome::Deliver(Box::new(News::RunUpdated(
                change.snapshot,
            ))))
        }
        yunta_protocol::views::SubscriptionEvent::RunVoice { message, .. } => {
            Some(PushOutcome::Deliver(Box::new(News::VoiceReceived(message))))
        }
        yunta_protocol::views::SubscriptionEvent::DecisionsChanged {
            run_id, decisions, ..
        } => {
            if let Some(open) = decisions.into_iter().find(|d| d.open) {
                Some(PushOutcome::Deliver(Box::new(News::DecisionRequested {
                    run_id,
                    decision_id: open.id,
                })))
            } else {
                Some(PushOutcome::Deliver(Box::new(News::DecisionsCleared {
                    run_id,
                })))
            }
        }
        yunta_protocol::views::SubscriptionEvent::MergeQueueChanged { status, .. } => Some(
            PushOutcome::Deliver(Box::new(News::MergeQueueLoaded(status))),
        ),
        yunta_protocol::views::SubscriptionEvent::InitiativesChanged { .. } => None,
    }
}

/// Asynchronous updates delivered by a host performer back into [`crate::app::YuntaApp`].
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    RunsLoaded(Vec<RunView>),
    WorkflowsLoaded(Vec<WorkflowSummaryView>),
    WorkflowLoaded(WorkflowSourceView),
    RunLoaded(RunView),
    RunUpdated(RunView),
    RunStarted(RunView),
    DecisionLoaded(DecisionView),
    NoteSaved(DecisionView),
    DecisionResolved(RunView),
    SessionSteered {
        run_id: RunId,
        interrupted: bool,
    },
    DaemonStatusLoaded(DaemonStatusView),
    ProvidersLoaded(Vec<ProviderStatusView>),
    VoiceReceived(VoiceMessage),
    DecisionRequested {
        run_id: RunId,
        decision_id: DecisionId,
    },
    DecisionsCleared {
        run_id: RunId,
    },
    WorkflowSaved(WorkflowSaveResult),
    ConfigLoaded(ConfigSourceView),
    ConfigSaved {
        scope: String,
    },
    PolicyStatusLoaded(Box<PolicyStatusView>),
    KnowledgeSourcesLoaded(Vec<KnowledgeSourceSpec>),
    MetricsSummaryLoaded(MetricsSummaryView),
    MetricsFlakyLoaded(Vec<FlakyTestRecord>),
    KnowledgeSearchLoaded(Vec<KnowledgeSearchHit>),
    KnowledgeDocLoaded(KnowledgeGetResult),
    KnowledgeSynced(KnowledgeSyncResult),
    LearningProposalsLoaded(Vec<LearningProposal>),
    LearningProposalDismissed(LearningProposal),
    MergeQueueLoaded(MergeQueueStatusView),
    InitiativesLoaded(Vec<InitiativeView>),
    ProjectsLoaded(Vec<String>),
    DaemonSwitched {
        target_id: String,
        label: String,
        is_remote: bool,
    },
    LocalFileOpened {
        path: String,
        summary: String,
    },
    Error(ProtocolError),
}
