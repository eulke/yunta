//! Protocol-backed side effects (`Effect`) and incoming daemon updates (`News`)
//! for [`crate::app::YuntaApp`].
//!
//! Every [`Effect`] corresponds to exactly one protocol [`Method`] so an
//! automated unit test verifies that no UI intent bypasses the protocol.

use yunta_domain::id::{DecisionId, RunId};
use yunta_domain::knowledge::KnowledgeSourceSpec;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    ConfigSaveParams, DecisionGetParams, DecisionNoteParams, DecisionResolveParams, Method,
    PolicySaveParams, PolicyStatusView, RunGrantParams, RunRequest, RunResumeParams,
    SessionMessageParams, WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionView, ProviderStatusView, RunView, VoiceMessage,
    WorkflowSourceView, WorkflowSummaryView,
};

/// Declarative side-effect request emitted by [`crate::app::YuntaApp`].
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    ListRuns { all: bool },
    ListWorkflows,
    GetWorkflow { name: String },
    GetRun { run_id: RunId },
    StartRun(RunRequest),
    GetDecision(DecisionGetParams),
    LeaveNote(DecisionNoteParams),
    ResolveDecision(DecisionResolveParams),
    SteerSession(SessionMessageParams),
    InterruptSession(SessionMessageParams),
    StopRun { run_id: RunId },
    ResumeRun(RunResumeParams),
    CloseRun { run_id: RunId },
    GrantRun(RunGrantParams),
    SyncRun { run_id: RunId },
    GetDaemonStatus,
    GetProviderStatus,
    GetConfig { scope: Option<String> },
    SaveWorkflow(WorkflowSaveParams),
    SaveConfig(ConfigSaveParams),
    GetPolicyStatus,
    SavePolicy(PolicySaveParams),
    ListKnowledgeSources,
}

impl Effect {
    /// Returns the exact protocol [`Method`] executed by this UI effect.
    #[must_use]
    pub const fn method(&self) -> Method {
        match self {
            Self::ListRuns { .. } => Method::RunList,
            Self::ListWorkflows => Method::WorkflowList,
            Self::GetWorkflow { .. } => Method::WorkflowGet,
            Self::GetRun { .. } => Method::RunGet,
            Self::StartRun(_) => Method::RunStart,
            Self::GetDecision(_) => Method::DecisionGet,
            Self::LeaveNote(_) => Method::DecisionNote,
            Self::ResolveDecision(_) => Method::DecisionResolve,
            Self::SteerSession(_) => Method::SessionSteer,
            Self::InterruptSession(_) => Method::SessionInterrupt,
            Self::StopRun { .. } => Method::RunStop,
            Self::ResumeRun(_) => Method::RunResume,
            Self::CloseRun { .. } => Method::RunClose,
            Self::GrantRun(_) => Method::RunGrant,
            Self::SyncRun { .. } => Method::RunSync,
            Self::GetDaemonStatus => Method::DaemonStatus,
            Self::GetProviderStatus => Method::ProviderStatus,
            Self::GetConfig { .. } => Method::ConfigGet,
            Self::SaveWorkflow(_) => Method::WorkflowSave,
            Self::SaveConfig(_) => Method::ConfigSave,
            Self::GetPolicyStatus => Method::PolicyStatus,
            Self::SavePolicy(_) => Method::PolicySave,
            Self::ListKnowledgeSources => Method::KnowledgeSources,
        }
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
    WorkflowSaved(WorkflowSaveResult),
    ConfigLoaded(ConfigSourceView),
    ConfigSaved {
        scope: String,
    },
    PolicyStatusLoaded(Box<PolicyStatusView>),
    KnowledgeSourcesLoaded(Vec<KnowledgeSourceSpec>),
    Error(ProtocolError),
}
