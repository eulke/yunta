//! Closed protocol method catalog, parameter/result structs, roles, capabilities,
//! and schema registry emitted into `crates/protocol/schemas/methods.json`.

use std::collections::BTreeMap;

use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use yunta_domain::cluster::{
    DeploymentOutcome, DeploymentStatusRecord, WorkerCapabilities, WorkerLeaseRecord,
    WorkerNodeRecord,
};
use yunta_domain::document::{KnowledgePin, Part, Passage, Receipt, RejudgmentReceipt};
use yunta_domain::event::{Event, EventBody, Surface};
use yunta_domain::id::{
    DecisionId, Digest, GateId, NodePath, OptionId, RunId, RunnerName, SessionId,
};
use yunta_domain::ingestion::{AdoptionLevel, WorkItemEnvelope};
use yunta_domain::initiative::{InitiativeSpec, InitiativeView};
use yunta_domain::knowledge::{CompiledKnowledge, KnowledgeSourceSpec};
use yunta_domain::learning::{
    LearningCluster, LearningProposal, LearningSignal, ProposedFileChange,
};
use yunta_domain::merge_queue::{MergeQueueEventRecord, MergeQueueItem, MergeQueueMode};
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_domain::model::{ExactModel, ModelPick};
use yunta_domain::naming::{NamingContext, ResolvedWorkspaceNames, WorkspaceNamingConfig};
use yunta_domain::organizations::{
    Organization, OrganizationListResult, OrganizationRemoveParams, OrganizationSaveParams, Team,
    TeamListParams, TeamListResult, TeamRemoveParams, TeamSaveParams,
};
use yunta_domain::policy::{OrgPolicy, SignedPolicyBundle};
use yunta_domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};

use yunta_domain::workspaces::{
    WorkItem, WorkListParams, WorkRespondParams, WorkSubmitParams, Workspace, WorkspaceListResult,
    WorkspaceRemoveParams, WorkspaceSaveParams,
};

use crate::error::ErrorCode;
use crate::views::{
    ConfigGetResult, DaemonStatusView, DecisionSummaryView, DecisionView, ExpectedRevision,
    LaunchIssueView, PackSummary, Page, PreflightReport, ProjectInitView, ProjectView,
    ProviderModelsView, ProviderStatusView, RunView, RunnerChangeView, StatsView,
    SubscriptionEvent, VerifyReport, WorkflowCheckView, WorkflowGraphView, WorkflowPlace,
    WorkflowSourceView, WorkflowSummaryView, SUBSCRIPTION_EVENT_METHOD,
};

/// Current wire protocol version negotiated during `initialize`. It is `4` because a version `3`
/// client reads the models of a provider and the runners of a preflight report in shapes this
/// protocol does not have; a breaking wire change increments it, so such a client fails at
/// `initialize`, not on the first call it cannot decode.
pub const PROTOCOL_VERSION: u32 = 4;

/// Closed set of daemon capabilities advertised during `initialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Remote,
    Web,
    Schedules,
    Webhooks,
    Policy,
    Gateway,
    Cluster,
    MergeQueue,
    Environments,
    Initiatives,
    Metrics,
    Learning,
    Knowledge,
}

/// Closed set of actor roles enforced by the method authorization table.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Runner,
    Approver,
    Admin,
    Worker,
    BridgeRelay,
    Deployer,
}

impl Role {
    /// Complete ordered list of every [`Role`].
    pub const ALL: &'static [Role] = &[
        Self::Viewer,
        Self::Runner,
        Self::Approver,
        Self::Admin,
        Self::Worker,
        Self::BridgeRelay,
        Self::Deployer,
    ];

    /// Authoritative method-by-role access control matrix enforced by remote servers.
    #[must_use]
    pub fn can_invoke(self, method: Method) -> bool {
        if matches!(
            method,
            Method::Initialize | Method::Subscribe | Method::Unsubscribe
        ) {
            return true;
        }
        match self {
            Self::Admin => true,
            Self::Approver => matches!(
                method.min_role(),
                Self::Viewer | Self::Runner | Self::Approver
            ),
            Self::Runner => matches!(method.min_role(), Self::Viewer | Self::Runner),
            Self::Viewer => matches!(method.min_role(), Self::Viewer),
            Self::BridgeRelay => matches!(
                method,
                Method::DaemonStatus
                    | Method::EventsSince
                    | Method::EventsAck
                    | Method::RunSync
                    | Method::WorkRespond
                    | Method::WorkSubmit
                    | Method::WorkList
                    | Method::WorkDiagnose
                    | Method::WorkspaceEnabled
                    | Method::WorkspaceWorkflows
                    | Method::RunGet
                    | Method::RunList
                    | Method::RunReceipt
                    | Method::DecisionList
                    | Method::DecisionGet
                    | Method::DecisionNote
                    | Method::DecisionResolve
                    | Method::DecisionMarkOpened
                    | Method::RunStop
                    | Method::RunResume
                    | Method::RunClose
                    | Method::RunGrant
                    | Method::SessionSteer
                    | Method::SessionInterrupt
                    | Method::TokenCreate
                    | Method::IngestionSubmit
                    | Method::DelegationClaim
            ),
            Self::Worker => matches!(
                method,
                Method::DaemonStatus
                    | Method::WorkerRegister
                    | Method::WorkerClaim
                    | Method::WorkerHeartbeat
                    | Method::WorkerAppendEvents
                    | Method::WorkerVoiceStream
                    | Method::WorkerControlStream
                    | Method::WorkerRelease
                    | Method::BlobPresignPut
                    | Method::BlobPresignGet
            ),
            Self::Deployer => matches!(method, Method::DaemonStatus | Method::DeploymentStatus),
        }
    }
}

/// Closed set of protocol methods supported by the local daemon and clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum Method {
    // Transport (internal)
    #[serde(rename = "initialize")]
    Initialize,
    #[serde(rename = "subscribe")]
    Subscribe,
    #[serde(rename = "unsubscribe")]
    Unsubscribe,

    // Project
    #[serde(rename = "project.init")]
    ProjectInit,
    #[serde(rename = "project.list")]
    ProjectList,
    #[serde(rename = "project.add")]
    ProjectAdd,
    #[serde(rename = "project.remove")]
    ProjectRemove,
    #[serde(rename = "project.get")]
    ProjectGet,

    // Organizations and teams
    #[serde(rename = "organization.list")]
    OrganizationList,
    #[serde(rename = "organization.save")]
    OrganizationSave,
    #[serde(rename = "organization.remove")]
    OrganizationRemove,
    #[serde(rename = "team.list")]
    TeamList,
    #[serde(rename = "team.save")]
    TeamSave,
    #[serde(rename = "team.remove")]
    TeamRemove,

    // Workflows
    #[serde(rename = "workflow.list")]
    WorkflowList,
    #[serde(rename = "workflow.get")]
    WorkflowGet,
    #[serde(rename = "workflow.check")]
    WorkflowCheck,
    #[serde(rename = "workflow.graph")]
    WorkflowGraph,
    #[serde(rename = "workflow.save")]
    WorkflowSave,
    #[serde(rename = "document.shape")]
    DocumentShape,

    // Runs
    #[serde(rename = "run.preflight")]
    RunPreflight,
    #[serde(rename = "run.start")]
    RunStart,
    #[serde(rename = "run.get")]
    RunGet,
    #[serde(rename = "run.list")]
    RunList,
    #[serde(rename = "run.stop")]
    RunStop,
    #[serde(rename = "run.resume")]
    RunResume,
    #[serde(rename = "run.close")]
    RunClose,
    #[serde(rename = "run.delete")]
    RunDelete,
    #[serde(rename = "run.prune")]
    RunPrune,
    #[serde(rename = "run.grant")]
    RunGrant,
    #[serde(rename = "run.sync")]
    RunSync,
    #[serde(rename = "run.events")]
    RunEvents,
    #[serde(rename = "run.receipt")]
    RunReceipt,
    #[serde(rename = "run.stats")]
    RunStats,
    #[serde(rename = "run.verify")]
    RunVerify,

    // Decisions
    #[serde(rename = "decision.list")]
    DecisionList,
    #[serde(rename = "decision.get")]
    DecisionGet,
    #[serde(rename = "decision.note")]
    DecisionNote,
    #[serde(rename = "decision.resolve")]
    DecisionResolve,
    #[serde(rename = "decision.mark_opened")]
    DecisionMarkOpened,

    // Sessions
    #[serde(rename = "session.steer")]
    SessionSteer,
    #[serde(rename = "session.interrupt")]
    SessionInterrupt,

    // Packs
    #[serde(rename = "pack.add")]
    PackAdd,
    #[serde(rename = "pack.update")]
    PackUpdate,
    #[serde(rename = "pack.remove")]
    PackRemove,
    #[serde(rename = "pack.list")]
    PackList,
    #[serde(rename = "pack.audit")]
    PackAudit,
    #[serde(rename = "pack.new")]
    PackNew,

    // Providers and config
    #[serde(rename = "provider.list")]
    ProviderList,
    #[serde(rename = "provider.models")]
    ProviderModels,
    #[serde(rename = "provider.status")]
    ProviderStatus,
    #[serde(rename = "provider.probe")]
    ProviderProbe,
    #[serde(rename = "config.get")]
    ConfigGet,
    #[serde(rename = "config.edit")]
    ConfigEdit,
    #[serde(rename = "config.check")]
    ConfigCheck,
    #[serde(rename = "config.save")]
    ConfigSave,

    // Daemon
    #[serde(rename = "daemon.status")]
    DaemonStatus,
    #[serde(rename = "daemon.restart")]
    DaemonRestart,
    #[serde(rename = "daemon.stop")]
    DaemonStop,
    #[serde(rename = "daemon.gc")]
    DaemonGc,
    #[serde(rename = "daemon.rebuild")]
    DaemonRebuild,
    #[serde(rename = "daemon.backup")]
    DaemonBackup,
    #[serde(rename = "daemon.diagnose")]
    DaemonDiagnose,
    #[serde(rename = "migration.plan")]
    MigrationPlan,
    #[serde(rename = "migration.apply")]
    MigrationApply,
    #[serde(rename = "box.run")]
    BoxRun,

    // Tokens
    #[serde(rename = "token.create")]
    TokenCreate,
    #[serde(rename = "token.list")]
    TokenList,
    #[serde(rename = "token.revoke")]
    TokenRevoke,

    // Schedules
    #[serde(rename = "schedule.list")]
    ScheduleList,
    #[serde(rename = "schedule.set")]
    ScheduleSet,
    #[serde(rename = "schedule.remove")]
    ScheduleRemove,
    #[serde(rename = "schedule.fire")]
    ScheduleFire,

    // Public events and webhooks
    #[serde(rename = "events.since")]
    EventsSince,
    #[serde(rename = "events.ack")]
    EventsAck,
    #[serde(rename = "webhook.list")]
    WebhookList,
    #[serde(rename = "webhook.set")]
    WebhookSet,
    #[serde(rename = "webhook.remove")]
    WebhookRemove,

    // Organization policy and audit
    #[serde(rename = "policy.status")]
    PolicyStatus,
    #[serde(rename = "policy.save")]
    PolicySave,
    #[serde(rename = "audit.export")]
    AuditExport,

    // Workspace naming and federated knowledge
    #[serde(rename = "workspace.preview")]
    WorkspacePreview,
    #[serde(rename = "workspace.workflows")]
    WorkspaceWorkflows,
    #[serde(rename = "work.diagnose")]
    WorkDiagnose,
    #[serde(rename = "work.respond")]
    WorkRespond,
    #[serde(rename = "work.submit")]
    WorkSubmit,
    #[serde(rename = "work.list")]
    WorkList,
    #[serde(rename = "workspace.remove")]
    WorkspaceRemove,
    #[serde(rename = "workspace.save")]
    WorkspaceSave,
    #[serde(rename = "workspace.enabled")]
    WorkspaceEnabled,
    #[serde(rename = "workspace.list")]
    WorkspaceList,
    #[serde(rename = "knowledge.sources")]
    KnowledgeSources,
    #[serde(rename = "knowledge.resolve")]
    KnowledgeResolve,
    #[serde(rename = "knowledge.search")]
    KnowledgeSearch,
    #[serde(rename = "knowledge.get")]
    KnowledgeGet,
    #[serde(rename = "knowledge.sync")]
    KnowledgeSync,

    // Bidirectional ingestion and gradual adoption
    #[serde(rename = "ingestion.submit")]
    IngestionSubmit,
    #[serde(rename = "adoption.status")]
    AdoptionStatus,
    #[serde(rename = "adoption.promote")]
    AdoptionPromote,

    // Toggleable organization metrics
    #[serde(rename = "metrics.summary")]
    MetricsSummary,
    #[serde(rename = "metrics.flaky")]
    MetricsFlaky,
    #[serde(rename = "metrics.export")]
    MetricsExport,

    // Continuous learning loop
    #[serde(rename = "learning.signals")]
    LearningSignals,
    #[serde(rename = "learning.proposals")]
    LearningProposals,
    #[serde(rename = "learning.dismiss")]
    LearningDismiss,
    #[serde(rename = "learning.trigger")]
    LearningTrigger,
    #[serde(rename = "learning.purge_run")]
    LearningPurgeRun,
    #[serde(rename = "learning.purge_actor")]
    LearningPurgeActor,

    // PR-only merge queue
    #[serde(rename = "merge_queue.enqueue")]
    MergeQueueEnqueue,
    #[serde(rename = "merge_queue.status")]
    MergeQueueStatus,
    #[serde(rename = "merge_queue.pause")]
    MergeQueuePause,
    #[serde(rename = "merge_queue.resume")]
    MergeQueueResume,
    #[serde(rename = "merge_queue.evict")]
    MergeQueueEvict,
    #[serde(rename = "merge_queue.verify")]
    MergeQueueVerify,

    // Multi-repo initiatives and deployment status
    #[serde(rename = "initiative.define")]
    InitiativeDefine,
    #[serde(rename = "initiative.check")]
    InitiativeCheck,
    #[serde(rename = "initiative.start")]
    InitiativeStart,
    #[serde(rename = "initiative.get")]
    InitiativeGet,
    #[serde(rename = "initiative.list")]
    InitiativeList,
    #[serde(rename = "initiative.pause")]
    InitiativePause,
    #[serde(rename = "initiative.resume")]
    InitiativeResume,
    #[serde(rename = "initiative.abort")]
    InitiativeAbort,
    #[serde(rename = "deployment.status")]
    DeploymentStatus,

    // Internal answers of a bridge (never exposed as CLI/MCP tools)
    /// Claims the delivery of a person a bridge speaks for, so that the bridge answers it once.
    /// Refused for a person the server does not know, and for a delivery a command spent or a
    /// bridge claimed before. Not a check of a role or of a run.
    #[serde(rename = "delegation.claim")]
    DelegationClaim,

    // Internal worker pool & presigned blob RPCs (never exposed as CLI/MCP tools)
    #[serde(rename = "worker.register")]
    WorkerRegister,
    #[serde(rename = "worker.claim")]
    WorkerClaim,
    #[serde(rename = "worker.heartbeat")]
    WorkerHeartbeat,
    #[serde(rename = "worker.append_events")]
    WorkerAppendEvents,
    #[serde(rename = "worker.voice_stream")]
    WorkerVoiceStream,
    #[serde(rename = "worker.control_stream")]
    WorkerControlStream,
    #[serde(rename = "worker.release")]
    WorkerRelease,
    #[serde(rename = "blob.presign_put")]
    BlobPresignPut,
    #[serde(rename = "blob.presign_get")]
    BlobPresignGet,
}

impl Method {
    /// Complete ordered list of every method in [`Method`].
    pub const ALL: &'static [Method] = &[
        Self::Initialize,
        Self::Subscribe,
        Self::Unsubscribe,
        Self::ProjectInit,
        Self::ProjectList,
        Self::ProjectAdd,
        Self::ProjectRemove,
        Self::ProjectGet,
        Self::OrganizationList,
        Self::OrganizationSave,
        Self::OrganizationRemove,
        Self::TeamList,
        Self::TeamSave,
        Self::TeamRemove,
        Self::WorkflowList,
        Self::WorkflowGet,
        Self::WorkflowCheck,
        Self::WorkflowGraph,
        Self::WorkflowSave,
        Self::DocumentShape,
        Self::RunPreflight,
        Self::RunStart,
        Self::RunGet,
        Self::RunList,
        Self::RunStop,
        Self::RunResume,
        Self::RunClose,
        Self::RunDelete,
        Self::RunPrune,
        Self::RunGrant,
        Self::RunSync,
        Self::RunEvents,
        Self::RunReceipt,
        Self::RunStats,
        Self::RunVerify,
        Self::DecisionList,
        Self::DecisionGet,
        Self::DecisionNote,
        Self::DecisionResolve,
        Self::DecisionMarkOpened,
        Self::SessionSteer,
        Self::SessionInterrupt,
        Self::PackAdd,
        Self::PackUpdate,
        Self::PackRemove,
        Self::PackList,
        Self::PackAudit,
        Self::PackNew,
        Self::ProviderList,
        Self::ProviderModels,
        Self::ProviderStatus,
        Self::ProviderProbe,
        Self::ConfigGet,
        Self::ConfigEdit,
        Self::ConfigCheck,
        Self::ConfigSave,
        Self::DaemonStatus,
        Self::DaemonRestart,
        Self::DaemonStop,
        Self::DaemonGc,
        Self::DaemonRebuild,
        Self::DaemonBackup,
        Self::DaemonDiagnose,
        Self::MigrationPlan,
        Self::MigrationApply,
        Self::BoxRun,
        Self::TokenCreate,
        Self::TokenList,
        Self::TokenRevoke,
        Self::ScheduleList,
        Self::ScheduleSet,
        Self::ScheduleRemove,
        Self::ScheduleFire,
        Self::EventsSince,
        Self::EventsAck,
        Self::WebhookList,
        Self::WebhookSet,
        Self::WebhookRemove,
        Self::PolicyStatus,
        Self::PolicySave,
        Self::AuditExport,
        Self::WorkspacePreview,
        Self::WorkspaceWorkflows,
        Self::WorkDiagnose,
        Self::WorkRespond,
        Self::WorkSubmit,
        Self::WorkList,
        Self::WorkspaceRemove,
        Self::WorkspaceSave,
        Self::WorkspaceEnabled,
        Self::WorkspaceList,
        Self::KnowledgeSources,
        Self::KnowledgeResolve,
        Self::KnowledgeSearch,
        Self::KnowledgeGet,
        Self::KnowledgeSync,
        Self::IngestionSubmit,
        Self::AdoptionStatus,
        Self::AdoptionPromote,
        Self::MetricsSummary,
        Self::MetricsFlaky,
        Self::MetricsExport,
        Self::LearningSignals,
        Self::LearningProposals,
        Self::LearningDismiss,
        Self::LearningTrigger,
        Self::LearningPurgeRun,
        Self::LearningPurgeActor,
        Self::MergeQueueEnqueue,
        Self::MergeQueueStatus,
        Self::MergeQueuePause,
        Self::MergeQueueResume,
        Self::MergeQueueEvict,
        Self::MergeQueueVerify,
        Self::InitiativeDefine,
        Self::InitiativeCheck,
        Self::InitiativeStart,
        Self::InitiativeGet,
        Self::InitiativeList,
        Self::InitiativePause,
        Self::InitiativeResume,
        Self::InitiativeAbort,
        Self::DeploymentStatus,
        Self::DelegationClaim,
        Self::WorkerRegister,
        Self::WorkerClaim,
        Self::WorkerHeartbeat,
        Self::WorkerAppendEvents,
        Self::WorkerVoiceStream,
        Self::WorkerControlStream,
        Self::WorkerRelease,
        Self::BlobPresignPut,
        Self::BlobPresignGet,
    ];

    /// Resolves a wire method name (`"run.start"`, etc.) to its closed [`Method`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|m| m.name() == name)
    }

    /// Wire method name (`"run.start"`, `"decision.note"`, etc.).
    pub fn name(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Subscribe => "subscribe",
            Self::Unsubscribe => "unsubscribe",
            Self::ProjectInit => "project.init",
            Self::ProjectList => "project.list",
            Self::ProjectAdd => "project.add",
            Self::ProjectRemove => "project.remove",
            Self::ProjectGet => "project.get",
            Self::OrganizationList => "organization.list",
            Self::OrganizationSave => "organization.save",
            Self::OrganizationRemove => "organization.remove",
            Self::TeamList => "team.list",
            Self::TeamSave => "team.save",
            Self::TeamRemove => "team.remove",
            Self::WorkflowList => "workflow.list",
            Self::WorkflowGet => "workflow.get",
            Self::WorkflowCheck => "workflow.check",
            Self::WorkflowGraph => "workflow.graph",
            Self::WorkflowSave => "workflow.save",
            Self::DocumentShape => "document.shape",
            Self::RunPreflight => "run.preflight",
            Self::RunStart => "run.start",
            Self::RunGet => "run.get",
            Self::RunList => "run.list",
            Self::RunStop => "run.stop",
            Self::RunResume => "run.resume",
            Self::RunClose => "run.close",
            Self::RunDelete => "run.delete",
            Self::RunPrune => "run.prune",
            Self::RunGrant => "run.grant",
            Self::RunSync => "run.sync",
            Self::RunEvents => "run.events",
            Self::RunReceipt => "run.receipt",
            Self::RunStats => "run.stats",
            Self::RunVerify => "run.verify",
            Self::DecisionList => "decision.list",
            Self::DecisionGet => "decision.get",
            Self::DecisionNote => "decision.note",
            Self::DecisionResolve => "decision.resolve",
            Self::DecisionMarkOpened => "decision.mark_opened",
            Self::SessionSteer => "session.steer",
            Self::SessionInterrupt => "session.interrupt",
            Self::PackAdd => "pack.add",
            Self::PackUpdate => "pack.update",
            Self::PackRemove => "pack.remove",
            Self::PackList => "pack.list",
            Self::PackAudit => "pack.audit",
            Self::PackNew => "pack.new",
            Self::ProviderList => "provider.list",
            Self::ProviderModels => "provider.models",
            Self::ProviderStatus => "provider.status",
            Self::ProviderProbe => "provider.probe",
            Self::ConfigGet => "config.get",
            Self::ConfigEdit => "config.edit",
            Self::ConfigCheck => "config.check",
            Self::ConfigSave => "config.save",
            Self::DaemonStatus => "daemon.status",
            Self::DaemonRestart => "daemon.restart",
            Self::DaemonStop => "daemon.stop",
            Self::DaemonGc => "daemon.gc",
            Self::DaemonRebuild => "daemon.rebuild",
            Self::DaemonBackup => "daemon.backup",
            Self::DaemonDiagnose => "daemon.diagnose",
            Self::MigrationPlan => "migration.plan",
            Self::MigrationApply => "migration.apply",
            Self::BoxRun => "box.run",
            Self::TokenCreate => "token.create",
            Self::TokenList => "token.list",
            Self::TokenRevoke => "token.revoke",
            Self::ScheduleList => "schedule.list",
            Self::ScheduleSet => "schedule.set",
            Self::ScheduleRemove => "schedule.remove",
            Self::ScheduleFire => "schedule.fire",
            Self::EventsSince => "events.since",
            Self::EventsAck => "events.ack",
            Self::WebhookList => "webhook.list",
            Self::WebhookSet => "webhook.set",
            Self::WebhookRemove => "webhook.remove",
            Self::PolicyStatus => "policy.status",
            Self::PolicySave => "policy.save",
            Self::AuditExport => "audit.export",
            Self::WorkspaceList => "workspace.list",
            Self::WorkspaceEnabled => "workspace.enabled",
            Self::WorkspaceSave => "workspace.save",
            Self::WorkspaceRemove => "workspace.remove",
            Self::WorkList => "work.list",
            Self::WorkSubmit => "work.submit",
            Self::WorkRespond => "work.respond",
            Self::WorkspacePreview => "workspace.preview",
            Self::WorkspaceWorkflows => "workspace.workflows",
            Self::WorkDiagnose => "work.diagnose",
            Self::KnowledgeSources => "knowledge.sources",
            Self::KnowledgeResolve => "knowledge.resolve",
            Self::KnowledgeSearch => "knowledge.search",
            Self::KnowledgeGet => "knowledge.get",
            Self::KnowledgeSync => "knowledge.sync",
            Self::IngestionSubmit => "ingestion.submit",
            Self::AdoptionStatus => "adoption.status",
            Self::AdoptionPromote => "adoption.promote",
            Self::MetricsSummary => "metrics.summary",
            Self::MetricsFlaky => "metrics.flaky",
            Self::MetricsExport => "metrics.export",
            Self::LearningSignals => "learning.signals",
            Self::LearningProposals => "learning.proposals",
            Self::LearningDismiss => "learning.dismiss",
            Self::LearningTrigger => "learning.trigger",
            Self::LearningPurgeRun => "learning.purge_run",
            Self::LearningPurgeActor => "learning.purge_actor",
            Self::MergeQueueEnqueue => "merge_queue.enqueue",
            Self::MergeQueueStatus => "merge_queue.status",
            Self::MergeQueuePause => "merge_queue.pause",
            Self::MergeQueueResume => "merge_queue.resume",
            Self::MergeQueueEvict => "merge_queue.evict",
            Self::MergeQueueVerify => "merge_queue.verify",
            Self::InitiativeDefine => "initiative.define",
            Self::InitiativeCheck => "initiative.check",
            Self::InitiativeStart => "initiative.start",
            Self::InitiativeGet => "initiative.get",
            Self::InitiativeList => "initiative.list",
            Self::InitiativePause => "initiative.pause",
            Self::InitiativeResume => "initiative.resume",
            Self::InitiativeAbort => "initiative.abort",
            Self::DeploymentStatus => "deployment.status",
            Self::DelegationClaim => "delegation.claim",
            Self::WorkerRegister => "worker.register",
            Self::WorkerClaim => "worker.claim",
            Self::WorkerHeartbeat => "worker.heartbeat",
            Self::WorkerAppendEvents => "worker.append_events",
            Self::WorkerVoiceStream => "worker.voice_stream",
            Self::WorkerControlStream => "worker.control_stream",
            Self::WorkerRelease => "worker.release",
            Self::BlobPresignPut => "blob.presign_put",
            Self::BlobPresignGet => "blob.presign_get",
        }
    }

    /// MCP tool name (`"."` replaced by `"_"`).
    pub fn mcp_tool_name(self) -> String {
        self.name().replace('.', "_")
    }

    /// Whether this method is transport-internal and exempt from CLI/MCP parity.
    pub fn is_internal(self) -> bool {
        matches!(
            self,
            Self::Initialize
                | Self::Subscribe
                | Self::Unsubscribe
                | Self::DelegationClaim
                | Self::WorkerRegister
                | Self::WorkerClaim
                | Self::WorkerHeartbeat
                | Self::WorkerAppendEvents
                | Self::WorkerVoiceStream
                | Self::WorkerControlStream
                | Self::WorkerRelease
                | Self::BlobPresignPut
                | Self::BlobPresignGet
        )
    }

    /// Minimum role authorized to call this method.
    pub fn min_role(self) -> Role {
        match self {
            Self::Initialize
            | Self::Subscribe
            | Self::Unsubscribe
            | Self::ProjectList
            | Self::ProjectGet
            | Self::OrganizationList
            | Self::OrganizationSave
            | Self::TeamList
            | Self::TeamSave
            | Self::TeamRemove
            | Self::WorkspaceSave
            | Self::WorkspaceRemove
            | Self::WorkflowList
            | Self::WorkflowGet
            | Self::WorkflowCheck
            | Self::WorkflowGraph
            | Self::DocumentShape
            | Self::RunGet
            | Self::RunList
            | Self::RunEvents
            | Self::RunReceipt
            | Self::RunStats
            | Self::RunVerify
            | Self::DecisionList
            | Self::DecisionGet
            | Self::DecisionMarkOpened
            | Self::PackList
            | Self::PackAudit
            | Self::ProviderList
            | Self::ProviderModels
            | Self::ProviderStatus
            | Self::ConfigGet
            | Self::ConfigEdit
            | Self::ConfigCheck
            | Self::DaemonStatus
            | Self::MigrationPlan
            | Self::ScheduleList
            | Self::EventsSince
            | Self::WebhookList
            | Self::PolicyStatus
            | Self::WorkspacePreview
            | Self::WorkspaceWorkflows
            | Self::WorkDiagnose
            | Self::WorkList
            | Self::WorkspaceEnabled
            | Self::WorkspaceList
            | Self::KnowledgeSources
            | Self::KnowledgeResolve
            | Self::KnowledgeSearch
            | Self::KnowledgeGet
            | Self::AdoptionStatus
            | Self::MetricsSummary
            | Self::MetricsFlaky
            | Self::MetricsExport
            | Self::LearningSignals
            | Self::LearningProposals
            | Self::MergeQueueStatus
            | Self::MergeQueueVerify
            | Self::InitiativeCheck
            | Self::InitiativeGet
            | Self::InitiativeList => Role::Viewer,

            Self::WorkflowSave
            | Self::RunPreflight
            | Self::RunStart
            | Self::RunStop
            | Self::RunResume
            | Self::RunClose
            | Self::RunSync
            | Self::SessionSteer
            | Self::SessionInterrupt
            | Self::ScheduleFire
            | Self::EventsAck
            | Self::IngestionSubmit
            | Self::WorkRespond
            | Self::WorkSubmit
            | Self::MergeQueueEnqueue
            | Self::MergeQueuePause
            | Self::MergeQueueResume
            | Self::MergeQueueEvict
            | Self::InitiativeDefine
            | Self::InitiativeStart
            | Self::InitiativePause
            | Self::InitiativeResume
            | Self::InitiativeAbort => Role::Runner,

            Self::RunGrant | Self::DecisionNote | Self::DecisionResolve | Self::LearningDismiss => {
                Role::Approver
            }

            Self::ProjectInit
            | Self::ProjectAdd
            | Self::ProjectRemove
            | Self::OrganizationRemove
            | Self::ConfigSave
            | Self::RunDelete
            | Self::RunPrune
            | Self::PackAdd
            | Self::PackUpdate
            | Self::PackRemove
            | Self::PackNew
            | Self::DaemonRestart
            | Self::DaemonStop
            | Self::DaemonGc
            | Self::DaemonRebuild
            | Self::DaemonBackup
            | Self::DaemonDiagnose
            | Self::MigrationApply
            | Self::BoxRun
            | Self::ProviderProbe
            | Self::TokenCreate
            | Self::TokenList
            | Self::TokenRevoke
            | Self::ScheduleSet
            | Self::ScheduleRemove
            | Self::WebhookSet
            | Self::WebhookRemove
            | Self::PolicySave
            | Self::AuditExport
            | Self::KnowledgeSync
            | Self::AdoptionPromote
            | Self::LearningTrigger
            | Self::LearningPurgeRun
            | Self::LearningPurgeActor
            | Self::DeploymentStatus
            | Self::DelegationClaim
            | Self::WorkerRegister
            | Self::WorkerClaim
            | Self::WorkerHeartbeat
            | Self::WorkerAppendEvents
            | Self::WorkerVoiceStream
            | Self::WorkerControlStream
            | Self::WorkerRelease
            | Self::BlobPresignPut
            | Self::BlobPresignGet => Role::Admin,
        }
    }

    /// Returns `true` when this method mutates or inspects organization-wide or host-global
    /// daemon state and therefore requires an unscoped operator token (`auth.project.is_none()`).
    ///
    /// Exhaustive over every [`Method`] variant so adding a new protocol method forces an
    /// explicit tenancy classification at compile time.
    #[must_use]
    pub fn requires_unscoped_operator(self) -> bool {
        match self {
            Self::ProjectAdd
            | Self::ProjectRemove
            | Self::OrganizationSave
            | Self::OrganizationRemove
            | Self::TeamSave
            | Self::TeamRemove
            | Self::WorkspaceRemove
            | Self::WorkspaceSave
            | Self::PackAdd
            | Self::PackUpdate
            | Self::DaemonRestart
            | Self::DaemonStop
            | Self::DaemonGc
            | Self::DaemonRebuild
            | Self::DaemonBackup
            | Self::DaemonDiagnose
            | Self::MigrationApply
            | Self::WebhookList
            | Self::WebhookSet
            | Self::WebhookRemove
            | Self::PolicySave
            | Self::AuditExport
            | Self::LearningProposals
            | Self::LearningDismiss
            | Self::LearningTrigger
            | Self::LearningPurgeActor => true,

            Self::Initialize
            | Self::Subscribe
            | Self::Unsubscribe
            | Self::ProjectInit
            | Self::ProjectList
            | Self::ProjectGet
            | Self::OrganizationList
            | Self::TeamList
            | Self::WorkflowList
            | Self::WorkflowGet
            | Self::WorkflowCheck
            | Self::WorkflowGraph
            | Self::WorkflowSave
            | Self::DocumentShape
            | Self::RunPreflight
            | Self::RunStart
            | Self::RunGet
            | Self::RunList
            | Self::RunStop
            | Self::RunResume
            | Self::RunClose
            | Self::RunDelete
            | Self::RunPrune
            | Self::RunGrant
            | Self::RunSync
            | Self::RunEvents
            | Self::RunReceipt
            | Self::RunStats
            | Self::RunVerify
            | Self::DecisionList
            | Self::DecisionGet
            | Self::DecisionNote
            | Self::DecisionResolve
            | Self::DecisionMarkOpened
            | Self::SessionSteer
            | Self::SessionInterrupt
            | Self::PackRemove
            | Self::PackList
            | Self::PackAudit
            | Self::PackNew
            | Self::ProviderList
            | Self::ProviderModels
            | Self::ProviderStatus
            | Self::ConfigGet
            | Self::ConfigEdit
            | Self::ConfigCheck
            | Self::ConfigSave
            | Self::DaemonStatus
            | Self::MigrationPlan
            | Self::BoxRun
            | Self::ProviderProbe
            | Self::TokenCreate
            | Self::TokenList
            | Self::TokenRevoke
            | Self::ScheduleList
            | Self::ScheduleSet
            | Self::ScheduleRemove
            | Self::ScheduleFire
            | Self::EventsSince
            | Self::EventsAck
            | Self::PolicyStatus
            | Self::WorkspacePreview
            | Self::WorkspaceWorkflows
            | Self::WorkDiagnose
            | Self::WorkList
            | Self::WorkspaceEnabled
            | Self::WorkspaceList
            | Self::KnowledgeSources
            | Self::KnowledgeResolve
            | Self::KnowledgeSearch
            | Self::KnowledgeGet
            | Self::KnowledgeSync
            | Self::IngestionSubmit
            | Self::WorkRespond
            | Self::WorkSubmit
            | Self::AdoptionStatus
            | Self::AdoptionPromote
            | Self::MetricsSummary
            | Self::MetricsFlaky
            | Self::MetricsExport
            | Self::LearningSignals
            | Self::LearningPurgeRun
            | Self::MergeQueueEnqueue
            | Self::MergeQueueStatus
            | Self::MergeQueuePause
            | Self::MergeQueueResume
            | Self::MergeQueueEvict
            | Self::MergeQueueVerify
            | Self::InitiativeDefine
            | Self::InitiativeCheck
            | Self::InitiativeStart
            | Self::InitiativeGet
            | Self::InitiativeList
            | Self::InitiativePause
            | Self::InitiativeResume
            | Self::InitiativeAbort
            | Self::DeploymentStatus
            | Self::DelegationClaim
            | Self::WorkerRegister
            | Self::WorkerClaim
            | Self::WorkerHeartbeat
            | Self::WorkerAppendEvents
            | Self::WorkerVoiceStream
            | Self::WorkerControlStream
            | Self::WorkerRelease
            | Self::BlobPresignPut
            | Self::BlobPresignGet => false,
        }
    }
}

/// Parameters for `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub client_name: String,
    pub client_version: String,
    pub surface: Surface,
    /// Optional local project directory root honored strictly on local Unix socket connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
}

/// Result of `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub server_version: String,
    pub capabilities: Vec<Capability>,
    /// Advertise separately so clients with a closed capability enum can still initialize.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_criterion_scopes: bool,
    pub actor_id: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance_reason: Option<String>,
}

/// Parameters for `subscribe` and `unsubscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeParams {
    pub topic: String,
    #[serde(default)]
    pub since_revision: Option<u64>,
}

/// Result of `subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeResult {
    pub subscription_id: String,
    pub topic: String,
}

/// What a start asks for: the workflow, its request, inputs, answers and overrides.
/// [`RunPreflightParams`] and [`RunStartParams`] flatten it, so one request is checked and
/// started alike. Not the params of `run.start`: those add how the start answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
    pub workflow: String,
    #[serde(default)]
    pub request: Option<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub gates: BTreeMap<GateId, OptionId>,
    #[serde(default)]
    pub ask_always: bool,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub with_changes: bool,
    #[serde(default)]
    pub runners: BTreeMap<String, RunnerName>,
    /// The models a person picks for this run, instead of what its runners stand for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelPick>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// The question `run.preflight` answers.
///
/// `Launch` (default) asks whether the request can start as it stands: every required input
/// must have a value. It is the question `run.start` is refused by. `Readiness` asks whether a
/// person can start filling the request in: the machine, the configuration, the workflow, its
/// defaults and any value already given are checked, and a required input with no value is not
/// an issue yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PreflightMode {
    #[default]
    Launch,
    Readiness,
}

impl PreflightMode {
    /// Returns `true` when `self` is [`PreflightMode::Launch`].
    #[must_use]
    pub const fn is_launch(&self) -> bool {
        matches!(self, Self::Launch)
    }
}

/// Parameter struct for `run.preflight`, extending [`RunRequest`] with an optional
/// [`PreflightMode`] (defaulting to [`PreflightMode::Launch`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunPreflightParams {
    #[serde(flatten)]
    pub run: RunRequest,
    #[serde(default, skip_serializing_if = "PreflightMode::is_launch")]
    pub mode: PreflightMode,
}

/// Parameter struct for `run.start`: the [`RunRequest`] to start, and when the call answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunStartParams {
    /// Stopped run of this workflow that the new run corrects from a fresh base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects: Option<RunId>,
    #[serde(flatten)]
    pub run: RunRequest,
    /// `true` answers as soon as the run exists, while the daemon drives it on, with the run as
    /// the daemon reads it after starting its drive: usually `running`, already further on when
    /// the drive was quick. A drive that fails after that answer records the run's stop in its
    /// log. `false` (default) answers once the run finishes, stops or waits for a decision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_after_commit: bool,
}

/// Result of `run.start`: the run's own fields, and beside them what this start warns about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunStartResult {
    #[serde(flatten)]
    pub run: RunView,
    /// The warnings of the launch report that let the run start. The start asks a provider for
    /// the models it lacks first, so they can say what an earlier `run.preflight` did not. Empty
    /// when the idempotency key gives back a run already started: that call checks nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Parameters for `run.get`, `run.sync`, `run.receipt`, `run.verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunIdParams {
    pub run_id: RunId,
}

/// Parameters for `run.events` supporting optional cursor-based pagination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunEventsParams {
    pub run_id: RunId,
    /// Exclusive event sequence cursor returned by the previous page (`next_cursor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Maximum number of events to return in this page (`None` returns all remaining events).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Parameters for `run.stop` and `run.close`, carrying an optional bridge-relayed actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunActionParams {
    pub run_id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
}

/// Parameters for `run.delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunDeleteParams {
    pub run_id: RunId,
    /// Allow permanently deleting a `stopped` run and discarding its worktree.
    #[serde(default)]
    pub force: bool,
}

/// Result of `run.delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunDeleteResult {
    pub deleted: bool,
    pub run_id: RunId,
    #[serde(default)]
    pub removed_trees: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_branch: Option<String>,
    pub removed_blobs: usize,
    pub reclaimed_bytes: u64,
}

/// Parameters for `run.prune`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunPruneParams {
    /// Also delete `finished` runs in addition to `closed` runs.
    #[serde(default)]
    pub include_finished: bool,
    /// Report what would be removed without mutating storage or worktrees.
    #[serde(default)]
    pub dry_run: bool,
}

/// Result of `run.prune`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunPruneResult {
    pub dry_run: bool,
    pub deleted_runs: Vec<RunId>,
    pub removed_trees: Vec<String>,
    pub removed_branches: Vec<String>,
    pub removed_blobs: usize,
    pub reclaimed_bytes: u64,
}

/// Parameters for `run.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunListParams {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub all: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `run.resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunResumeParams {
    pub run_id: RunId,
    #[serde(default)]
    pub grant_tokens: Option<u64>,
    #[serde(default)]
    pub runner_override: Option<RunnerName>,
    /// The model the run goes on with, in the sessions it has yet to open. Refused beside
    /// `runner_override`: both say what the next session runs with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelPick>,
    /// `true` answers as soon as the resume is recorded, while the daemon drives the run on. A
    /// drive that fails after that answer records the run's stop in its log. `false` (default)
    /// answers once the run finishes, stops or waits for a decision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_after_commit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
}

/// Result of `run.resume`: the run, and what the person gave it to go on with as the engine read
/// it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunResumeResult {
    pub run: RunView,
    /// The model the run goes on with, when the person picked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<ExactModel>,
    /// What a launch report would warn about in the model or the runner the person gave.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Parameters for `run.grant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunGrantParams {
    pub run_id: RunId,
    pub cap: yunta_domain::event::CapKind,
    /// The amount as a person wrote it, in the notation the configuration takes for the cap's
    /// limit: `20000`, `10m`, `512MiB`. The engine reads it with the cap.
    pub amount: String,
    /// The node whose cap rises. Absent for a grant to the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
}

/// Result of `run.grant`: the run the grant raised, and what it raised in a person's words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunGrantResult {
    pub run: RunView,
    /// The amount read back with its unit and its scope:
    /// `granted node sort 7m 30s more of wall time`.
    pub granted: String,
}

/// Parameters for `run.stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunStatsParams {
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default)]
    pub workflow: Option<String>,
}

/// Parameters for `decision.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionListParams {
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default)]
    pub open_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `decision.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionGetParams {
    pub run_id: RunId,
    pub decision_id: DecisionId,
}

/// Parameters for `decision.note`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionNoteParams {
    pub run_id: RunId,
    pub decision_id: DecisionId,
    pub part: Part,
    #[serde(default)]
    pub passage: Option<Passage>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
}

/// Request payload for `decision.note`, accepting either one note or a `{ batch: [...] }` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum DecisionNoteRequest {
    Batch { batch: Vec<DecisionNoteParams> },
    Single(DecisionNoteParams),
}

/// Parameters for `decision.mark_opened` recording that an actor inspected a review place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionMarkOpenedParams {
    pub run_id: RunId,
    pub decision_id: DecisionId,
    pub place: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
}

/// When `provider.models` asks each CLI for its models again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelRefresh {
    /// Answers at once with the lists the daemon has. A remote caller always gets this.
    Never,
    /// Asks the CLIs whose list is missing or old.
    #[default]
    WhenOld,
    /// Asks every CLI: a person looks for new models.
    Now,
}

/// Parameters for `provider.models`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderModelsParams {
    #[serde(default)]
    pub refresh: ModelRefresh,
}

/// Parameters for `workflow.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `metrics.summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetricsSummaryParams {
    /// Exclusive upper bound for adjacent time windows in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    /// Optional inclusive lower-bound timestamp in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    /// Optional project filter (checked against caller project scope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Bridge-relayed external actor verified server-side via `identity_mappings`
/// and `delegated_approvals` when `policy.trusted_identity_mapping` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DelegatedActor {
    pub provider: String,
    pub external_account_id: String,
    pub webhook_event_id: String,
}

/// Parameters for `decision.resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionResolveParams {
    pub run_id: RunId,
    pub decision_id: DecisionId,
    pub option: OptionId,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub answers: BTreeMap<String, serde_json::Value>,
    /// The model a failure decision's `retry` goes on with, in the sessions the run has yet to
    /// open. Refused with any other option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelPick>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// Optional early acknowledgement for interactive connections.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "DecisionResolveParams")]
pub struct DecisionSubmission {
    #[serde(flatten)]
    pub answer: DecisionResolveParams,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_after_commit: bool,
    /// The client distinguishes a waived base proof from a waived criterion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_criterion_scopes: bool,
}

impl DecisionSubmission {
    /// Submit an answer from a client that presents both criterion scopes.
    pub fn scoped(answer: DecisionResolveParams) -> Self {
        Self {
            answer,
            supports_criterion_scopes: true,
            return_after_commit: false,
        }
    }
}

/// Result of `decision.resolve`: the run once the answer is recorded, and what the answer applied
/// to it as the engine recorded it. Not what the decision showed: `rebind` applies the
/// configuration as it stands when the answer is recorded, and `grant` the amount as the engine
/// read it. An answer sent again reads the same.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionResolveResult {
    pub run: RunView,
    /// The runner definitions `rebind` applied, each beside the one the run had.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rebound: Vec<RunnerChangeView>,
    /// What `grant` raised, in the sentence `run.grant` answers with:
    /// `granted node sort 7m 30s more of wall time`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted: Option<String>,
    /// The model `retry` goes on with, when the person picked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked: Option<ExactModel>,
    /// What a launch report would warn about in the model `retry` goes on with or in what `rebind`
    /// applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// What a command a bridge relayed applied to its run. Empty when there is nothing to tell, as
/// after a note or a stop. Not whether the command ran: one that did not is an error. Not a wire
/// type: a bridge reads it off the results of the methods it calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The runner definitions `rebind` applied, each beside the one the run had.
    pub rebound: Vec<RunnerChangeView>,
    /// What a grant raised, in the words the engine wrote for it.
    pub granted: Option<String>,
    /// The model the person picked for the run to go on with.
    pub picked: Option<ExactModel>,
    /// What the person should know of what they gave the run.
    pub warnings: Vec<String>,
}

/// Parameters for `session.steer` and `session.interrupt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionMessageParams {
    pub run_id: RunId,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_actor: Option<DelegatedActor>,
}

/// Parameters for `workflow.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowGetParams {
    pub name: String,
    #[serde(default)]
    pub place: Option<WorkflowPlace>,
}

/// Parameters for `workflow.check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowCheckParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `workflow.graph`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowGraphParams {
    #[serde(default)]
    pub workflow: Option<String>,
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `workflow.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowSaveParams {
    pub name: String,
    pub place: WorkflowPlace,
    pub source: String,
    pub expected: ExpectedRevision,
}

/// Result of `workflow.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowSaveResult {
    pub name: String,
    pub place: WorkflowPlace,
    pub revision: String,
}

/// Parameters for `document.shape`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentShapeParams {
    #[serde(default)]
    pub kind: Option<String>,
}

/// Parameters for `project.init` (separated from [`ProjectParams`] so `dry_run` stays scoped to initialization).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectInitParams {
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `project.add`, `project.remove`, and `project.get`, which without a name
/// answers for the project of the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub force: bool,
}

/// Parameters for `pack.*` commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PackParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub global: bool,
    #[serde(default)]
    pub yes: bool,
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `config.get`.
///
/// When `scope` is omitted, returns the merged resolved [`yunta_domain::config::Config`].
/// When `scope` is `"project"` or `"person"`, returns [`crate::views::ConfigSourceView`]
/// holding the exact YAML text and SHA-256 revision of that layer for checked editing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigGetParams {
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Preview changes against the supplied draft. Persistence requires a separate checked save.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigEditParams {
    pub scope: String,
    pub source: String,
    #[serde(default)]
    pub edits: Vec<yunta_domain::settings::ConfigEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `config.check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigCheckParams {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `config.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigSaveParams {
    pub scope: String,
    pub source: String,
    pub expected: ExpectedRevision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `daemon.gc`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GcParams {
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for `box.run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BoxRunParams {
    pub command: Vec<String>,
    /// Optional provider profile whose network gateway confinement is applied without secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Result of `box.run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BoxRunResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub backend: String,
}

/// Parameters for `provider.probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderProbeParams {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The `loads:` the probe launches with in place of the run's default; a remote caller never
    /// gets `person`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loads: Option<yunta_domain::config::LoadsPolicy>,
    /// Sends one turn to the CLI, which spends tokens. Without it no turn is sent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turn: bool,
}

/// What `provider.probe` found: how the provider would launch on this machine, what the machine
/// imposes, and the proof of each step. Every surface paints this value as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderProbeResult {
    /// The canonical provider id.
    pub provider: String,
    pub cli: ProbeCli,
    /// What this machine's managed settings impose; `None` when the catalog names none for the
    /// CLI or the machine has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<ProbeMachine>,
    pub plan: ProbePlan,
    /// Each step in the order it ran.
    pub proof: Vec<ProbeStep>,
    /// The plan's problems plus the failed steps; the provider is ready when there are none.
    pub problems: usize,
    /// `Ready.` or `Not ready: N problems.`
    pub verdict: String,
}

impl ProviderProbeResult {
    /// Whether the provider is ready to launch on this machine.
    #[must_use]
    pub const fn ready(&self) -> bool {
        self.problems == 0
    }

    /// The rows a provider screen paints for this result, in order: the CLI, what the machine
    /// imposes, the plan part by part, the proof step by step and the verdict.
    #[must_use]
    pub fn rows(&self) -> Vec<ProbeRow> {
        use ProbeRowTone::{Body, Heading, Muted, Problem, Ready, Warning};

        let mut rows = Vec::new();
        let cli = [
            Some(self.cli.name.as_str()),
            self.cli.version.as_deref(),
            self.cli.path.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("  ");
        rows.push(ProbeRow::plain(cli, Heading));
        if let Some(machine) = &self.machine {
            rows.push(ProbeRow::plain("This machine".to_string(), Heading));
            for file in &machine.files {
                rows.push(ProbeRow::plain(format!("  managed settings  {file}"), Body));
            }
            for setting in &machine.settings {
                let value = setting.value.as_deref().unwrap_or("set, not shown");
                rows.push(ProbeRow::plain(format!("  {}  {value}", setting.key), Body));
            }
            for unreadable in &machine.unreadable {
                rows.push(ProbeRow::plain(
                    format!("  unreadable  {unreadable}"),
                    Warning,
                ));
            }
            rows.push(ProbeRow::plain(format!("  {}", machine.note), Muted));
        }
        rows.push(ProbeRow::plain(
            format!("Plan (loads: {})", self.plan.loads.as_str()),
            Heading,
        ));
        for line in &self.plan.lines {
            let part = line.part.as_str();
            match &line.problem {
                Some(problem) => {
                    rows.push(ProbeRow::marked(
                        format!("  {part:<10}  "),
                        ProbeStepState::Failed,
                        problem.message.clone(),
                        Problem,
                    ));
                    rows.push(ProbeRow::plain(
                        format!("  {:<10}  fix: {}", "", problem.fix),
                        Muted,
                    ));
                }
                None => {
                    let detail = line
                        .detail
                        .as_deref()
                        .map_or_else(String::new, |d| format!("  {d}"));
                    rows.push(ProbeRow::plain(
                        format!("  {part:<10}  {}{detail}", line.text),
                        Body,
                    ));
                }
            }
        }
        if !self.proof.is_empty() {
            rows.push(ProbeRow::plain("Proof".to_string(), Heading));
            for step in &self.proof {
                let tone = match step.state {
                    ProbeStepState::Passed => Ready,
                    ProbeStepState::Failed => Problem,
                    ProbeStepState::NotRun => Muted,
                };
                rows.push(ProbeRow::marked(
                    "  ".to_string(),
                    step.state,
                    step.text.clone(),
                    tone,
                ));
                for seen in &step.seen {
                    rows.push(ProbeRow::plain(format!("      {seen}"), Muted));
                }
                if let Some(fix) = &step.fix {
                    rows.push(ProbeRow::plain(format!("      fix: {fix}"), Muted));
                }
            }
        }
        let verdict_tone = if self.ready() { Ready } else { Problem };
        rows.push(ProbeRow::plain(self.verdict.clone(), verdict_tone));
        rows
    }
}

/// One row of a probe result as every provider screen paints it, from
/// [`ProviderProbeResult::rows`].
/// Not a render block: a surface maps `tone` to its own style and writes a marked row's step
/// state in its own glyph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRow {
    /// The row's words, or a marked row's words before its mark.
    lead: String,
    /// The step state a surface writes as a glyph after `lead`, then a space and `rest`.
    mark: Option<ProbeStepState>,
    rest: String,
    pub tone: ProbeRowTone,
}

impl ProbeRow {
    fn plain(text: String, tone: ProbeRowTone) -> Self {
        Self {
            lead: text,
            mark: None,
            rest: String::new(),
            tone,
        }
    }

    fn marked(lead: String, mark: ProbeStepState, rest: String, tone: ProbeRowTone) -> Self {
        Self {
            lead,
            mark: Some(mark),
            rest,
            tone,
        }
    }

    /// The row's words, with its mark written as `glyph` spells the step state.
    #[must_use]
    pub fn text<G: std::fmt::Display>(&self, glyph: impl FnOnce(ProbeStepState) -> G) -> String {
        match self.mark {
            Some(state) => format!("{}{} {}", self.lead, glyph(state), self.rest),
            None => self.lead.clone(),
        }
    }
}

/// How a [`ProbeRow`] is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeRowTone {
    /// The CLI and each section's title.
    Heading,
    /// A fact of the machine or the plan.
    Body,
    /// A managed settings file that could not be read.
    Warning,
    /// A part of the plan that stops the launch, a failed step, or a verdict that is not ready.
    Problem,
    /// A note, a fix, what a step saw, or a step that did not run.
    Muted,
    /// A step that passed, or a ready verdict.
    Ready,
}

/// The verdict of a provider with `problems` problems, as the probe and `yunta doctor` say it:
/// `Ready.` or `Not ready: N problems.`
#[must_use]
pub fn readiness_verdict(problems: usize) -> String {
    match problems {
        0 => "Ready.".to_string(),
        1 => "Not ready: 1 problem.".to_string(),
        n => format!("Not ready: {n} problems."),
    }
}

/// The CLI as the person would write it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeCli {
    /// The binary's name.
    pub name: String,
    /// The version the CLI printed when it started; `None` when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Where the binary is, with the home written as `~`; `None` for a remote reader or when the
    /// binary is not found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// What this machine's administrator imposes on the CLI through its managed settings, read for
/// display. The CLI applies them above anything Yunta passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeMachine {
    /// The managed settings files read, in the order the CLI merges them; empty for a remote
    /// reader.
    pub files: Vec<String>,
    /// Each value that changes a launch.
    pub settings: Vec<ProbeSetting>,
    /// Each managed settings file that exists and could not be read, with why; a remote reader
    /// gets the reason without the path. What it imposes is unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
    /// Who applies these and above what.
    pub note: String,
}

/// One value a managed settings file sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeSetting {
    /// The key as the CLI spells it.
    pub key: String,
    /// The value as the file writes it; `None` for a credential, which is never shown, and for a
    /// remote reader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// The launch the configuration resolves to on this machine, part by part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbePlan {
    pub loads: yunta_domain::config::LoadsPolicy,
    /// Each part of the launch, or the issue that stops it, in the order a screen shows them.
    pub lines: Vec<ProbePlanLine>,
}

/// One part of the launch: its words, or the issue that stops it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbePlanLine {
    pub part: yunta_domain::launch::LaunchPart,
    /// The part in words; for a problem, the issue's message.
    pub text: String,
    /// What this machine adds to the words: a path, the hosts, the CLI's flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The issue that stops this part, written for the reader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<LaunchIssueView>,
}

/// One step of the proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeStep {
    pub step: ProbeStepKind,
    pub state: ProbeStepState,
    /// What the step proved, what failed, or why it did not run.
    pub text: String,
    /// What was seen, one line each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// The steps a probe proves, in the order it runs them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeStepKind {
    /// The CLI starts inside the sandbox.
    Starts,
    /// The login the plan names is found.
    Login,
    /// The credential helper the machine's managed settings name works inside the sandbox.
    Helper,
    /// The CLI answers its protocol's handshake.
    Handshake,
    /// A host the launch reaches answers through the session's exit with a trusted certificate.
    Host { host: String },
    /// One turn, sent only when asked.
    Turn,
}

impl ProbeStepKind {
    /// The step's name as its `kind` tag spells it.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Starts => "starts",
            Self::Login => "login",
            Self::Helper => "helper",
            Self::Handshake => "handshake",
            Self::Host { .. } => "host",
            Self::Turn => "turn",
        }
    }
}

/// How a probe step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStepState {
    Passed,
    Failed,
    NotRun,
}

impl ProbeStepState {
    /// The state as its wire value spells it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NotRun => "not_run",
        }
    }
}

/// Empty parameter object for parameterless methods.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EmptyParams {}

/// Simple acknowledgment object returned by mutation methods.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AckResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Schema entry emitted for one method in `crates/protocol/schemas/methods.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodSpec {
    pub method: String,
    pub mcp_tool: Option<String>,
    pub internal: bool,
    pub min_role: Role,
    pub errors: Vec<ErrorCode>,
    pub params_schema: serde_json::Value,
    pub result_schema: serde_json::Value,
}

/// Schema entry emitted for one server-push notification envelope in `methods.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationSpec {
    pub method: String,
    pub topics: Vec<String>,
    pub params_schema: serde_json::Value,
}

/// Complete protocol schema bundle written to `crates/protocol/schemas/methods.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodsDocument {
    pub protocol_version: u32,
    pub error_codes: Vec<ErrorCode>,
    pub methods: Vec<MethodSpec>,
    pub notifications: Vec<NotificationSpec>,
}

/// Generates the authoritative [`MethodsDocument`] directly from [`Method::ALL`].
pub fn methods_document() -> MethodsDocument {
    let methods = Method::ALL
        .iter()
        .map(|&m| {
            let (params_schema, result_schema) = method_schemas(m);
            MethodSpec {
                method: m.name().to_string(),
                mcp_tool: (!m.is_internal()).then(|| m.mcp_tool_name()),
                internal: m.is_internal(),
                min_role: m.min_role(),
                errors: ErrorCode::ALL.to_vec(),
                params_schema,
                result_schema,
            }
        })
        .collect();

    let notifications = vec![NotificationSpec {
        method: SUBSCRIPTION_EVENT_METHOD.to_string(),
        topics: vec![
            "runs".to_string(),
            "run:<run_id>".to_string(),
            "run:<run_id>/voice".to_string(),
            "decisions".to_string(),
            "merge_queue".to_string(),
            "initiatives".to_string(),
        ],
        params_schema: schema_val::<SubscriptionEvent>(),
    }];

    MethodsDocument {
        protocol_version: PROTOCOL_VERSION,
        error_codes: ErrorCode::ALL.to_vec(),
        methods,
        notifications,
    }
}

fn schema_val<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schema_for!(T)).unwrap_or(serde_json::Value::Null)
}

/// The schema of a params type `T` that flattens [`RunRequest`], with `RunRequest` also named
/// in its `$defs`: a flattened struct is inlined, and a client that builds one request for
/// `run.preflight` and `run.start` still gets its type.
fn schema_flattening_run_request<T: JsonSchema>() -> serde_json::Value {
    let mut generator = schemars::SchemaGenerator::default();
    generator.subschema_for::<RunRequest>();
    serde_json::to_value(generator.into_root_schema_for::<T>()).unwrap_or(serde_json::Value::Null)
}

fn method_schemas(m: Method) -> (serde_json::Value, serde_json::Value) {
    match m {
        Method::Initialize => (
            schema_val::<InitializeParams>(),
            schema_val::<InitializeResult>(),
        ),
        Method::Subscribe | Method::Unsubscribe => (
            schema_val::<SubscribeParams>(),
            schema_val::<SubscribeResult>(),
        ),
        Method::ProjectInit => (
            schema_val::<ProjectInitParams>(),
            schema_val::<ProjectInitView>(),
        ),
        Method::ProjectAdd | Method::ProjectRemove => {
            (schema_val::<ProjectParams>(), schema_val::<AckResult>())
        }
        Method::ProjectGet => (schema_val::<ProjectParams>(), schema_val::<ProjectView>()),
        Method::ProjectList => (schema_val::<EmptyParams>(), schema_val::<Page<String>>()),
        Method::OrganizationList => (
            schema_val::<EmptyParams>(),
            schema_val::<OrganizationListResult>(),
        ),
        Method::OrganizationSave => (
            schema_val::<OrganizationSaveParams>(),
            schema_val::<Organization>(),
        ),
        Method::OrganizationRemove => (
            schema_val::<OrganizationRemoveParams>(),
            schema_val::<AckResult>(),
        ),
        Method::TeamList => (
            schema_val::<TeamListParams>(),
            schema_val::<TeamListResult>(),
        ),
        Method::TeamSave => (schema_val::<TeamSaveParams>(), schema_val::<Team>()),
        Method::TeamRemove => (schema_val::<TeamRemoveParams>(), schema_val::<AckResult>()),
        Method::WorkflowList => (
            schema_val::<WorkflowListParams>(),
            schema_val::<Page<WorkflowSummaryView>>(),
        ),
        Method::WorkflowGet => (
            schema_val::<WorkflowGetParams>(),
            schema_val::<WorkflowSourceView>(),
        ),
        Method::WorkflowCheck => (
            schema_val::<WorkflowCheckParams>(),
            schema_val::<WorkflowCheckView>(),
        ),
        Method::WorkflowGraph => (
            schema_val::<WorkflowGraphParams>(),
            schema_val::<WorkflowGraphView>(),
        ),
        Method::WorkflowSave => (
            schema_val::<WorkflowSaveParams>(),
            schema_val::<WorkflowSaveResult>(),
        ),
        Method::DocumentShape => (
            schema_val::<DocumentShapeParams>(),
            schema_val::<serde_json::Value>(),
        ),
        Method::RunPreflight => (
            schema_flattening_run_request::<RunPreflightParams>(),
            schema_val::<PreflightReport>(),
        ),
        Method::RunStart => (
            schema_flattening_run_request::<RunStartParams>(),
            schema_val::<RunStartResult>(),
        ),
        Method::RunGet | Method::RunSync => (schema_val::<RunIdParams>(), schema_val::<RunView>()),
        Method::RunStop | Method::RunClose => {
            (schema_val::<RunActionParams>(), schema_val::<RunView>())
        }
        Method::RunDelete => (
            schema_val::<RunDeleteParams>(),
            schema_val::<RunDeleteResult>(),
        ),
        Method::RunPrune => (
            schema_val::<RunPruneParams>(),
            schema_val::<RunPruneResult>(),
        ),
        Method::RunList => (schema_val::<RunListParams>(), schema_val::<Page<RunView>>()),
        Method::RunResume => (
            schema_val::<RunResumeParams>(),
            schema_val::<RunResumeResult>(),
        ),
        Method::RunGrant => (
            schema_val::<RunGrantParams>(),
            schema_val::<RunGrantResult>(),
        ),
        Method::RunEvents => (schema_val::<RunEventsParams>(), schema_val::<Page<Event>>()),
        Method::RunReceipt => (schema_val::<RunIdParams>(), schema_val::<Receipt>()),
        Method::RunStats => (schema_val::<RunStatsParams>(), schema_val::<StatsView>()),
        Method::RunVerify => (schema_val::<RunIdParams>(), schema_val::<VerifyReport>()),
        Method::DecisionList => (
            schema_val::<DecisionListParams>(),
            schema_val::<Page<DecisionSummaryView>>(),
        ),
        Method::DecisionGet => (
            schema_val::<DecisionGetParams>(),
            schema_val::<DecisionView>(),
        ),
        Method::DecisionNote => (
            schema_val::<DecisionNoteRequest>(),
            schema_val::<DecisionView>(),
        ),
        Method::DecisionResolve => (
            schema_val::<DecisionSubmission>(),
            schema_val::<DecisionResolveResult>(),
        ),
        Method::DecisionMarkOpened => (
            schema_val::<DecisionMarkOpenedParams>(),
            schema_val::<AckResult>(),
        ),
        Method::SessionSteer | Method::SessionInterrupt => (
            schema_val::<SessionMessageParams>(),
            schema_val::<AckResult>(),
        ),
        Method::PackAdd
        | Method::PackUpdate
        | Method::PackRemove
        | Method::PackAudit
        | Method::PackNew => (schema_val::<PackParams>(), schema_val::<AckResult>()),
        Method::PackList => (
            schema_val::<PackParams>(),
            schema_val::<Page<PackSummary>>(),
        ),
        Method::ProviderList | Method::ProviderStatus => (
            schema_val::<EmptyParams>(),
            schema_val::<Vec<ProviderStatusView>>(),
        ),
        Method::ProviderModels => (
            schema_val::<ProviderModelsParams>(),
            schema_val::<Vec<ProviderModelsView>>(),
        ),
        Method::ProviderProbe => (
            schema_val::<ProviderProbeParams>(),
            schema_val::<ProviderProbeResult>(),
        ),
        Method::ConfigGet => (
            schema_val::<ConfigGetParams>(),
            schema_val::<ConfigGetResult>(),
        ),
        Method::ConfigEdit => (
            schema_val::<ConfigEditParams>(),
            schema_val::<yunta_domain::settings::ConfigForm>(),
        ),
        Method::ConfigCheck => (
            schema_val::<ConfigCheckParams>(),
            schema_val::<WorkflowCheckView>(),
        ),
        Method::ConfigSave => (schema_val::<ConfigSaveParams>(), schema_val::<AckResult>()),
        Method::DaemonStatus => (
            schema_val::<EmptyParams>(),
            schema_val::<DaemonStatusView>(),
        ),
        Method::DaemonStop => (schema_val::<DaemonStopParams>(), schema_val::<AckResult>()),
        Method::DaemonRestart | Method::DaemonRebuild => {
            (schema_val::<EmptyParams>(), schema_val::<AckResult>())
        }
        Method::DaemonGc => (schema_val::<GcParams>(), schema_val::<AckResult>()),
        Method::DaemonBackup => (schema_val::<BackupParams>(), schema_val::<AckResult>()),
        Method::DaemonDiagnose => (
            schema_val::<DiagnoseParams>(),
            schema_val::<DiagnoseBundle>(),
        ),
        Method::MigrationPlan => (
            schema_val::<crate::views::MigrationPlanParams>(),
            schema_val::<crate::views::MigrationPlanView>(),
        ),
        Method::MigrationApply => (
            schema_val::<crate::views::MigrationApplyParams>(),
            schema_val::<crate::views::MigrationApplyResult>(),
        ),
        Method::BoxRun => (schema_val::<BoxRunParams>(), schema_val::<BoxRunResult>()),
        Method::TokenCreate => (
            schema_val::<TokenCreateParams>(),
            schema_val::<TokenCreatedView>(),
        ),
        Method::TokenList => (schema_val::<EmptyParams>(), schema_val::<Page<TokenView>>()),
        Method::TokenRevoke => (schema_val::<TokenRevokeParams>(), schema_val::<AckResult>()),
        Method::ScheduleList => (
            schema_val::<ScheduleListParams>(),
            schema_val::<Page<ScheduleEntry>>(),
        ),
        Method::ScheduleSet => (
            schema_val::<ScheduleSetParams>(),
            schema_val::<ScheduleEntry>(),
        ),
        Method::ScheduleRemove => (
            schema_val::<ScheduleNameParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ScheduleFire => (
            schema_val::<ScheduleFireParams>(),
            schema_val::<ScheduleFireResult>(),
        ),
        Method::EventsSince => (
            schema_val::<EventsSinceParams>(),
            schema_val::<EventsSincePage>(),
        ),
        Method::EventsAck => (schema_val::<EventsAckParams>(), schema_val::<AckResult>()),
        Method::WebhookList => (
            schema_val::<EmptyParams>(),
            schema_val::<Page<WebhookEntry>>(),
        ),
        Method::WebhookSet => (
            schema_val::<WebhookSetParams>(),
            schema_val::<WebhookEntry>(),
        ),
        Method::WebhookRemove => (schema_val::<WebhookNameParams>(), schema_val::<AckResult>()),
        Method::PolicyStatus => (
            schema_val::<EmptyParams>(),
            schema_val::<PolicyStatusView>(),
        ),
        Method::PolicySave => (
            schema_val::<PolicySaveParams>(),
            schema_val::<PolicyStatusView>(),
        ),
        Method::AuditExport => (
            schema_val::<AuditExportParams>(),
            schema_val::<AuditExportPage>(),
        ),
        Method::WorkspaceList => (
            schema_val::<EmptyParams>(),
            schema_val::<WorkspaceListResult>(),
        ),
        Method::WorkspaceEnabled => (schema_val::<EmptyParams>(), schema_val::<bool>()),
        Method::WorkspaceSave => (
            schema_val::<WorkspaceSaveParams>(),
            schema_val::<Workspace>(),
        ),
        Method::WorkspaceRemove => (
            schema_val::<WorkspaceRemoveParams>(),
            schema_val::<AckResult>(),
        ),
        Method::WorkList => (
            schema_val::<WorkListParams>(),
            schema_val::<Page<WorkItem>>(),
        ),
        Method::WorkSubmit => (schema_val::<WorkSubmitParams>(), schema_val::<WorkItem>()),
        Method::WorkRespond => (schema_val::<WorkRespondParams>(), schema_val::<WorkItem>()),
        Method::WorkspacePreview => (
            schema_val::<WorkspacePreviewParams>(),
            schema_val::<ResolvedWorkspaceNames>(),
        ),
        Method::WorkspaceWorkflows => (
            schema_val::<WorkspaceWorkflowsParams>(),
            schema_val::<WorkspaceWorkflowsResult>(),
        ),
        Method::WorkDiagnose => (
            schema_val::<WorkDiagnoseParams>(),
            schema_val::<WorkDiagnoseResult>(),
        ),
        Method::KnowledgeSources => (
            schema_val::<KnowledgeSourcesParams>(),
            schema_val::<KnowledgeSourcesResult>(),
        ),
        Method::KnowledgeResolve => (
            schema_val::<KnowledgeResolveParams>(),
            schema_val::<KnowledgeResolveResult>(),
        ),
        Method::KnowledgeSearch => (
            schema_val::<KnowledgeSearchParams>(),
            schema_val::<KnowledgeSearchResult>(),
        ),
        Method::KnowledgeGet => (
            schema_val::<KnowledgeGetParams>(),
            schema_val::<KnowledgeGetResult>(),
        ),
        Method::KnowledgeSync => (
            schema_val::<KnowledgeSyncParams>(),
            schema_val::<KnowledgeSyncResult>(),
        ),
        Method::IngestionSubmit => (
            schema_val::<IngestionSubmitParams>(),
            schema_val::<IngestionSubmitResult>(),
        ),
        Method::AdoptionStatus => (
            schema_val::<AdoptionStatusParams>(),
            schema_val::<AdoptionStatusView>(),
        ),
        Method::AdoptionPromote => (
            schema_val::<AdoptionPromoteParams>(),
            schema_val::<AdoptionStatusView>(),
        ),
        Method::MetricsSummary => (
            schema_val::<MetricsSummaryParams>(),
            schema_val::<MetricsSummaryView>(),
        ),
        Method::MetricsFlaky => (
            schema_val::<EmptyParams>(),
            schema_val::<MetricsFlakyResult>(),
        ),
        Method::MetricsExport => (
            schema_val::<EmptyParams>(),
            schema_val::<MetricsExportResult>(),
        ),
        Method::LearningSignals => (
            schema_val::<LearningSignalsParams>(),
            schema_val::<LearningSignalsResult>(),
        ),
        Method::LearningProposals => (
            schema_val::<EmptyParams>(),
            schema_val::<LearningProposalsResult>(),
        ),
        Method::LearningDismiss => (
            schema_val::<LearningDismissParams>(),
            schema_val::<LearningProposal>(),
        ),
        Method::LearningTrigger => (
            schema_val::<LearningTriggerParams>(),
            schema_val::<LearningTriggerResult>(),
        ),
        Method::LearningPurgeRun => (
            schema_val::<LearningPurgeRunParams>(),
            schema_val::<AckResult>(),
        ),
        Method::LearningPurgeActor => (
            schema_val::<LearningPurgeActorParams>(),
            schema_val::<AckResult>(),
        ),
        Method::MergeQueueEnqueue => (
            schema_val::<MergeQueueEnqueueParams>(),
            schema_val::<MergeQueueItem>(),
        ),
        Method::MergeQueueStatus => (
            schema_val::<MergeQueueStatusParams>(),
            schema_val::<MergeQueueStatusView>(),
        ),
        Method::MergeQueuePause => (
            schema_val::<MergeQueueItemIdParams>(),
            schema_val::<MergeQueueItem>(),
        ),
        Method::MergeQueueResume => (
            schema_val::<MergeQueueItemIdParams>(),
            schema_val::<MergeQueueItem>(),
        ),
        Method::MergeQueueEvict => (
            schema_val::<MergeQueueEvictParams>(),
            schema_val::<MergeQueueItem>(),
        ),
        Method::MergeQueueVerify => (
            schema_val::<MergeQueueItemIdParams>(),
            schema_val::<MergeQueueVerifyResult>(),
        ),
        Method::InitiativeDefine => (
            schema_val::<InitiativeDefineParams>(),
            schema_val::<InitiativeView>(),
        ),
        Method::InitiativeCheck => (
            schema_val::<InitiativeDefineParams>(),
            schema_val::<InitiativeCheckResult>(),
        ),
        Method::InitiativeStart => (
            schema_val::<InitiativeStartParams>(),
            schema_val::<InitiativeView>(),
        ),
        Method::InitiativeGet => (
            schema_val::<InitiativeIdParams>(),
            schema_val::<InitiativeView>(),
        ),
        Method::InitiativeList => (
            schema_val::<EmptyParams>(),
            schema_val::<InitiativeListResult>(),
        ),
        Method::InitiativePause => (
            schema_val::<InitiativeIdParams>(),
            schema_val::<InitiativeView>(),
        ),
        Method::InitiativeResume => (
            schema_val::<InitiativeIdParams>(),
            schema_val::<InitiativeView>(),
        ),
        Method::InitiativeAbort => (
            schema_val::<InitiativeIdParams>(),
            schema_val::<InitiativeAbortResult>(),
        ),
        Method::DeploymentStatus => (
            schema_val::<DeploymentStatusParams>(),
            schema_val::<DeploymentStatusResult>(),
        ),
        Method::WorkerRegister => (
            schema_val::<WorkerRegisterParams>(),
            schema_val::<WorkerNodeRecord>(),
        ),
        Method::WorkerClaim => (
            schema_val::<WorkerClaimParams>(),
            schema_val::<WorkerClaimResult>(),
        ),
        Method::DelegationClaim => (schema_val::<DelegatedActor>(), schema_val::<AckResult>()),
        Method::WorkerHeartbeat => (
            schema_val::<WorkerHeartbeatParams>(),
            schema_val::<WorkerHeartbeatResult>(),
        ),
        Method::WorkerAppendEvents => (
            schema_val::<WorkerAppendEventsParams>(),
            schema_val::<AckResult>(),
        ),
        Method::WorkerVoiceStream => (
            schema_val::<WorkerVoiceStreamParams>(),
            schema_val::<AckResult>(),
        ),
        Method::WorkerControlStream => (
            schema_val::<WorkerControlStreamParams>(),
            schema_val::<WorkerControlStreamResult>(),
        ),
        Method::WorkerRelease => (
            schema_val::<WorkerReleaseParams>(),
            schema_val::<AckResult>(),
        ),
        Method::BlobPresignPut => (
            schema_val::<BlobPresignPutParams>(),
            schema_val::<BlobPresignResult>(),
        ),
        Method::BlobPresignGet => (
            schema_val::<BlobPresignGetParams>(),
            schema_val::<BlobPresignResult>(),
        ),
    }
}

/// Purpose of a server-issued bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenPurpose {
    Service,
    GateLink,
    Web,
}

/// Parameters for `token.create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenCreateParams {
    pub name: String,
    pub role: Role,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default = "default_token_purpose")]
    pub purpose: TokenPurpose,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
}

fn default_token_purpose() -> TokenPurpose {
    TokenPurpose::Service
}

/// Public token metadata returned by `token.list` (never includes raw secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenView {
    pub id: String,
    pub name: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub purpose: TokenPurpose,
    pub revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

/// Parameters for `daemon.stop`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DaemonStopParams {
    /// When `true`, refuse shutdown with `Conflict` (`daemon_busy`) unless the daemon is
    /// atomically idle (`live_runs == 0`, `active_clients <= 1`, and no active local web sessions).
    #[serde(default)]
    pub only_if_idle: bool,
}

/// One-time response returned by `token.create` carrying the plaintext bearer token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenCreatedView {
    pub token: String,
    pub meta: TokenView,
    /// Optional loopback web URL returned when `purpose == web` starts the local web listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
    /// Populated only on local `purpose == web` tokens to report whether the daemon has a built web bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_bundle_available: Option<bool>,
}

/// Parameters for `token.revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenRevokeParams {
    pub id: String,
}

/// Overlap behavior when a schedule fires while its previous run is still alive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleOverlap {
    #[default]
    Skip,
    Queue,
    Allow,
}

/// Missed-firing policy while a daemon was stopped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleCatchup {
    #[default]
    Skip,
    Once,
}

/// Parameters for `schedule.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Configured workflow schedule entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleEntry {
    pub name: String,
    pub workflow: String,
    pub cron: String,
    #[serde(default)]
    pub overlap: ScheduleOverlap,
    #[serde(default)]
    pub catchup: ScheduleCatchup,
    #[serde(default)]
    pub last_fired_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `schedule.set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleSetParams {
    pub name: String,
    pub workflow: String,
    pub cron: String,
    #[serde(default)]
    pub overlap: ScheduleOverlap,
    #[serde(default)]
    pub catchup: ScheduleCatchup,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `schedule.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleNameParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `schedule.fire` (idempotent on `(name, fire_at_ms)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleFireParams {
    pub name: String,
    #[serde(default)]
    pub fire_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Result of `schedule.fire`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScheduleFireResult {
    pub fired: bool,
    pub skipped_reason: Option<String>,
    pub run_id: Option<RunId>,
}

/// Parameters for `events.since`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsSinceParams {
    #[serde(default)]
    pub since: Option<u64>,
    #[serde(default)]
    pub reader: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// One public outward event returned by `events.since` and signed webhook payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PublicEventRecord {
    pub position: u64,
    pub kind: String,
    pub run_id: RunId,
    pub payload: serde_json::Value,
}

/// Paged public events response from `events.since`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsSincePage {
    pub events: Vec<PublicEventRecord>,
    pub next_cursor: u64,
}

/// Parameters for `events.ack`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsAckParams {
    pub reader: String,
    pub cursor: u64,
}

/// Registered outbound webhook receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WebhookEntry {
    pub name: String,
    pub url: String,
    pub failed_deliveries: u64,
}

/// Parameters for `webhook.set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WebhookSetParams {
    pub name: String,
    pub url: String,
    pub secret: String,
}

/// Parameters for `webhook.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WebhookNameParams {
    pub name: String,
}

/// Parameters for `daemon.backup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackupParams {
    pub destination: String,
}

/// Parameters for `daemon.diagnose`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnoseParams {
    #[serde(default)]
    pub run_id: Option<RunId>,
}

/// Redacted diagnostic bundle returned by `daemon.diagnose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnoseBundle {
    pub version: String,
    pub sandbox_backend: String,
    pub config_redacted: String,
    pub daemon_log_tail: Vec<String>,
    pub run_event_kinds: Vec<String>,
}

/// Active organization policy status returned by `policy.status` and `policy.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicyStatusView {
    pub active: bool,
    pub policy: OrgPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<SignedPolicyBundle>,
    pub gateway_enabled: bool,
}

/// Parameters for `policy.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicySaveParams {
    pub policy: OrgPolicy,
    #[serde(default)]
    pub ttl_ms: Option<i64>,
}

/// One protocol command audit record stored separately from per-run event logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditRecord {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub actor_id: String,
    pub role: Role,
    pub surface: Surface,
    pub method: String,
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
}

/// Parameters for `audit.export`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditExportParams {
    #[serde(default)]
    pub since_seq: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Paged audit export response including ready-to-stream JSON Lines representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditExportPage {
    pub records: Vec<AuditRecord>,
    pub jsonl: String,
    pub next_seq: u64,
}

/// Parameters for `workspace.preview`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspacePreviewParams {
    #[serde(default)]
    pub config: WorkspaceNamingConfig,
    #[serde(default)]
    pub context: NamingContext,
    #[serde(default)]
    pub existing_branches: Vec<String>,
    #[serde(default)]
    pub existing_worktrees: Vec<String>,
}

/// Select the project whose federated sources the caller can browse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSourcesParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// Result of `knowledge.sources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSourcesResult {
    pub sources: Vec<KnowledgeSourceSpec>,
}

/// Parameters for `knowledge.resolve`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeResolveParams {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub actor_groups: Vec<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub budget_bytes: Option<usize>,
}

/// Result of `knowledge.resolve` with compiled markdown and pinned source provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeResolveResult {
    pub compiled: CompiledKnowledge,
    pub pins: Vec<KnowledgePin>,
}

/// Parameters for `knowledge.search`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSearchParams {
    pub query: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub actor_groups: Vec<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// One RBAC-authorized search hit returned by `knowledge.search` and `search_knowledge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSearchHit {
    pub source_id: String,
    pub path: String,
    pub precedence: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<String>,
    pub snippet: String,
    pub score: u32,
}

/// Result of `knowledge.search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSearchResult {
    pub hits: Vec<KnowledgeSearchHit>,
}

/// Parameters for `knowledge.get` and `read_knowledge` (1-based line-range slicing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeGetParams {
    pub source_id: String,
    pub path: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub max_lines: Option<usize>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub actor_groups: Vec<String>,
}

/// Result of `knowledge.get` and `read_knowledge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeGetResult {
    pub source_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
    pub content: String,
}

/// Parameters for `knowledge.sync`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSyncParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
}

/// Result of `knowledge.sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeSyncResult {
    pub synced: Vec<KnowledgePin>,
}

/// Parameters for `ingestion.submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IngestionSubmitParams {
    pub envelope: WorkItemEnvelope,
    #[serde(default)]
    pub cooldown_ms: Option<i64>,
}

/// Result of `ingestion.submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IngestionSubmitResult {
    pub accepted: bool,
    pub deduplicated: bool,
    pub occurrence_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub gated_untrusted: bool,
    pub effective_level: AdoptionLevel,
}

/// Parameters for `adoption.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdoptionStatusParams {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub pack_ref: Option<String>,
}

/// Current and effective gradual adoption level for a project/pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdoptionStatusView {
    pub project_id: String,
    pub pack_ref: String,
    pub current_level: AdoptionLevel,
    pub policy_max_level: AdoptionLevel,
    pub effective_level: AdoptionLevel,
}

/// Parameters for `adoption.promote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdoptionPromoteParams {
    #[serde(default)]
    pub project_id: Option<String>,
    pub pack_ref: String,
    pub target_level: u8,
}

/// Result of `metrics.flaky`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetricsFlakyResult {
    pub tests: Vec<FlakyTestRecord>,
}

/// Result of `metrics.export` (Prometheus exposition text + JSON summary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetricsExportResult {
    pub prometheus: String,
    pub summary: MetricsSummaryView,
}

/// Parameters for `learning.signals`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningSignalsParams {
    #[serde(default)]
    pub since_seq: Option<u64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Result of `learning.signals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningSignalsResult {
    pub signals: Vec<LearningSignal>,
    pub clusters: Vec<LearningCluster>,
}

/// Result of `learning.proposals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningProposalsResult {
    pub proposals: Vec<LearningProposal>,
}

/// Parameters for `learning.dismiss`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningDismissParams {
    pub proposal_id: String,
    #[serde(default)]
    pub cooldown_ms: Option<i64>,
}

/// Parameters for `learning.trigger` (with optional explicit proposed changes for guard evaluation).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningTriggerParams {
    #[serde(default)]
    pub target_source_id: Option<String>,
    #[serde(default)]
    pub changes: Vec<ProposedFileChange>,
}

/// Result of `learning.trigger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningTriggerResult {
    pub clusters_considered: usize,
    pub proposals_opened: Vec<LearningProposal>,
    pub skipped_cooldown: usize,
}

/// Parameters for `learning.purge_run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningPurgeRunParams {
    pub run_id: RunId,
}

/// Parameters for `learning.purge_actor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LearningPurgeActorParams {
    pub actor_id: String,
}

/// Parameters for `merge_queue.enqueue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueEnqueueParams {
    #[serde(default)]
    pub project_id: Option<String>,
    pub pr_number: u64,
    pub run_id: RunId,
    pub branch_name: String,
    #[serde(default = "default_main_branch")]
    pub target_branch: String,
    pub pr_head_sha: String,
}

fn default_main_branch() -> String {
    "main".to_string()
}

/// Parameters for `merge_queue.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueStatusParams {
    #[serde(default)]
    pub project_id: Option<String>,
}

/// Status view returned by `merge_queue.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueStatusView {
    pub mode: MergeQueueMode,
    pub paused: bool,
    pub items: Vec<MergeQueueItem>,
}

/// Parameters targeting one merge queue item (`merge_queue.pause`, `resume`, `verify`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueItemIdParams {
    pub item_id: String,
}

/// Parameters for `merge_queue.evict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueEvictParams {
    pub item_id: String,
    pub reason: String,
}

/// Verification report returned by `merge_queue.verify` (`yunta verify --queue-item <id>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MergeQueueVerifyResult {
    pub ok: bool,
    pub item: MergeQueueItem,
    #[serde(default)]
    pub rejudgment_receipt: Option<RejudgmentReceipt>,
    pub events: Vec<MergeQueueEventRecord>,
    pub problems: Vec<String>,
}

/// Parameters for `initiative.define` and `initiative.check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeDefineParams {
    pub spec: InitiativeSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// Result of `initiative.check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeCheckResult {
    pub ok: bool,
    pub errors: Vec<String>,
}

/// Launch an initiative in one workspace, or resolve each stage from its project grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeStartParams {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Existing work item to continue into this initiative while preserving work identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item: Option<String>,
}

/// Parameters targeting one initiative by `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeIdParams {
    pub id: String,
}

/// Result of `initiative.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeListResult {
    pub initiatives: Vec<InitiativeView>,
}

/// Result of `initiative.abort`, including merged stages requiring revert compensation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InitiativeAbortResult {
    pub initiative: InitiativeView,
    pub compensation_reverts: Vec<(String, String)>,
}

/// Parameters for `deployment.status` (`deployer` token).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeploymentStatusParams {
    #[serde(default)]
    pub project_id: Option<String>,
    pub environment: String,
    pub merge_sha: String,
    pub outcome: DeploymentOutcome,
}

/// Result of `deployment.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeploymentStatusResult {
    pub record: DeploymentStatusRecord,
    pub demoted_packs: usize,
}

/// Internal parameters for `worker.register`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerRegisterParams {
    pub worker_id: String,
    pub capabilities: WorkerCapabilities,
}

/// Internal parameters for `worker.claim`.
///
/// When `run_id` is omitted, the Control Plane selects the next queued run for `pool`
/// (or the worker's advertised pool) using Weighted Fair Queuing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerClaimParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

// A peer omitting its timeout may use the shortest configurable server lease.
fn minimum_worker_lease_ms() -> i64 {
    1_000
}

/// Internal result for `worker.claim`, flattening [`WorkerLeaseRecord`] with optional
/// source bundle, checkpoint recovery digest, and work execution payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerClaimResult {
    /// Control plane reaping threshold measured from the last successful lease renewal.
    #[serde(default = "minimum_worker_lease_ms")]
    pub lease_ttl_ms: i64,
    #[serde(flatten)]
    pub lease: WorkerLeaseRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_bundle_digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_spec: Option<yunta_domain::cluster::WorkerWorkSpec>,
    /// The current step resumes a durable interruption, even without a checkpoint.
    #[serde(default)]
    pub retry_required: bool,
    /// The latest checkpoint predates completion or an explicit human acceptance.
    #[serde(default)]
    pub checkpoint_settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_authorization: Option<yunta_domain::cluster::WorkerRetryAuthorization>,
}

/// Internal parameters for `worker.heartbeat` updating liveness and checking active lease fencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerHeartbeatParams {
    pub worker_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
}

/// Internal result for `worker.heartbeat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerHeartbeatResult {
    /// Control plane reaping threshold measured from the last successful lease renewal.
    #[serde(default = "minimum_worker_lease_ms")]
    pub lease_ttl_ms: i64,
    pub ok: bool,
    pub server_time_ms: i64,
    pub lease_valid: bool,
    #[serde(default)]
    pub control_signals: Vec<yunta_domain::cluster::WorkerControlSignal>,
}

/// Internal parameters for `worker.append_events` fenced by `(run_id, lease_epoch)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerAppendEventsParams {
    pub run_id: RunId,
    pub worker_id: String,
    pub lease_epoch: u64,
    pub bodies: Vec<EventBody>,
}

/// Internal parameters for `worker.voice_stream` fenced by `(run_id, lease_epoch)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerVoiceStreamParams {
    pub run_id: RunId,
    pub worker_id: String,
    pub lease_epoch: u64,
    pub message: crate::views::VoiceMessage,
}

/// Internal parameters for `worker.control_stream` polling steer/interrupt/preempt signals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerControlStreamParams {
    pub run_id: RunId,
    pub worker_id: String,
    pub lease_epoch: u64,
}

/// Internal result for `worker.control_stream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerControlStreamResult {
    #[serde(default)]
    pub signals: Vec<yunta_domain::cluster::WorkerControlSignal>,
}

/// Internal parameters for `worker.release` fenced by `(run_id, lease_epoch)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkerReleaseParams {
    pub run_id: RunId,
    pub worker_id: String,
    pub lease_epoch: u64,
    pub reason: String,
}

/// Internal parameters for `blob.presign_put` requesting a short-lived signed upload URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlobPresignPutParams {
    pub digest: Digest,
    pub max_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

/// Internal parameters for `blob.presign_get` requesting a short-lived signed download URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlobPresignGetParams {
    pub digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

/// Internal result for `blob.presign_put` and `blob.presign_get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BlobPresignResult {
    pub method: String,
    pub url: String,
    pub object_key: String,
    pub expires_at_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_has_unique_name_and_non_internal_has_mcp_tool() {
        let doc = methods_document();
        assert_eq!(doc.methods.len(), Method::ALL.len());
        let mut names = std::collections::BTreeSet::new();
        for m in &doc.methods {
            assert!(
                names.insert(m.method.clone()),
                "duplicate method {}",
                m.method
            );
            if m.internal {
                assert!(m.mcp_tool.is_none());
            } else {
                assert!(m.mcp_tool.is_some());
            }
        }
    }

    #[test]
    fn run_preflight_params_round_trips_modes() {
        // Omitted `mode` defaults to `Launch`.
        let omitted: RunPreflightParams =
            serde_json::from_value(serde_json::json!({ "workflow": "yunta/fix" })).unwrap();
        assert_eq!(omitted.run.workflow, "yunta/fix");
        assert_eq!(omitted.mode, PreflightMode::Launch);
        let serialized_launch = serde_json::to_value(&omitted).unwrap();
        assert!(
            serialized_launch.get("mode").is_none(),
            "default Launch mode must be omitted when serializing: {serialized_launch}"
        );

        // Explicit `"launch"` deserializes as `Launch`.
        let explicit_launch: RunPreflightParams = serde_json::from_value(serde_json::json!({
            "workflow": "yunta/fix",
            "request": "Fix bug",
            "mode": "launch",
        }))
        .unwrap();
        assert_eq!(explicit_launch.mode, PreflightMode::Launch);
        assert_eq!(explicit_launch.run.request.as_deref(), Some("Fix bug"));

        // Explicit `"readiness"` round-trips with `"mode": "readiness"`.
        let readiness = RunPreflightParams {
            run: RunRequest {
                workflow: "yunta/fix".into(),
                project: Some("demo".into()),
                ..RunRequest::default()
            },
            mode: PreflightMode::Readiness,
        };
        let encoded = serde_json::to_value(&readiness).unwrap();
        assert_eq!(encoded["mode"], "readiness");
        assert_eq!(encoded["workflow"], "yunta/fix");
        assert_eq!(encoded["project"], "demo");
        let decoded: RunPreflightParams = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, readiness);
    }

    /// `run.start` reads a request as every caller sends it, flat, and answers when the run
    /// settles unless `return_after_commit` says otherwise; a client builds one request for both methods
    /// from the type the catalog names.
    #[test]
    fn run_start_params_flatten_the_request_and_return_after_commit_only_when_asked() {
        let plain: RunStartParams =
            serde_json::from_value(serde_json::json!({ "workflow": "ship", "request": "Go" }))
                .unwrap();
        assert!(!plain.return_after_commit);
        assert_eq!(plain.run.request.as_deref(), Some("Go"));
        assert!(serde_json::to_value(&plain)
            .unwrap()
            .get("return_after_commit")
            .is_none());

        let detached = RunStartParams {
            run: RunRequest {
                workflow: "ship".into(),
                ..RunRequest::default()
            },
            return_after_commit: true,
            corrects: None,
        };
        let encoded = serde_json::to_value(&detached).unwrap();
        assert_eq!(encoded["return_after_commit"], true);
        assert_eq!(encoded["workflow"], "ship");
        assert_eq!(
            serde_json::from_value::<RunStartParams>(encoded).unwrap(),
            detached
        );

        for method in [Method::RunStart, Method::RunPreflight] {
            let (params, _) = method_schemas(method);
            assert!(
                params["properties"].get("workflow").is_some(),
                "{method:?}: {params}"
            );
            assert!(
                params["$defs"].get("RunRequest").is_some(),
                "{method:?} names the request it flattens: {params}"
            );
        }
        let (start, _) = method_schemas(Method::RunStart);
        assert!(
            start["properties"].get("return_after_commit").is_some(),
            "{start}"
        );
    }
}
