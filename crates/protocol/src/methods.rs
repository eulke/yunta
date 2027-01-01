//! Closed protocol method catalog, parameter/result structs, roles, capabilities,
//! and schema registry emitted into `crates/protocol/schemas/methods.json`.

use std::collections::BTreeMap;

use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use yunta_domain::breakdown::Breakdown;
use yunta_domain::bridges::{AccountLink, BridgeDescription, KnownBridge};
use yunta_domain::cluster::{
    DeploymentOutcome, DeploymentStatusRecord, WorkerCapabilities, WorkerLeaseRecord,
    WorkerNodeRecord,
};
use yunta_domain::document::{KnowledgePin, Part, Passage, Receipt, RejudgmentReceipt};
use yunta_domain::event::{CapKind, Event, EventBody, Surface};
use yunta_domain::id::{
    AgentName, DecisionId, Digest, GateId, NodePath, OptionId, RunId, SessionId,
};
use yunta_domain::ingestion::{AdoptionLevel, WorkItemEnvelope};
use yunta_domain::initiative::{InitiativeSpec, InitiativeView};
use yunta_domain::knowledge::{CompiledKnowledge, KnowledgeSourceSpec};
use yunta_domain::learning::{
    LearningCluster, LearningProposal, LearningSignal, ProposedFileChange,
};
use yunta_domain::merge_queue::{
    MergeQueueEventRecord, MergeQueueItem, MergeQueueItemState, MergeQueueMode,
};
use yunta_domain::meter::Meter;
use yunta_domain::metrics::{FlakyTestRecord, MetricsSummaryView};
use yunta_domain::model::{ExactModel, ModelPick};
use yunta_domain::naming::{NamingContext, ResolvedWorkspaceNames, WorkspaceNamingConfig};
use yunta_domain::organizations::{
    Organization, OrganizationListResult, OrganizationRemoveParams, OrganizationSaveParams, Team,
    TeamListParams, TeamListResult, TeamRemoveParams, TeamSaveParams,
};
use yunta_domain::outside_plan::OutsidePlan;
use yunta_domain::policy::{OrgPolicy, SignedPolicyBundle};
use yunta_domain::routing::{
    WorkDiagnoseParams, WorkDiagnoseResult, WorkspaceWorkflowsParams, WorkspaceWorkflowsResult,
};

use yunta_domain::spend::{Measure, WrittenLimit};
use yunta_domain::workspaces::{
    WorkItem, WorkListParams, WorkRespondParams, WorkSubmitParams, Workspace, WorkspaceListResult,
    WorkspaceRemoveParams, WorkspaceSaveParams,
};

use crate::bridges::{
    BridgeListResult, BridgeNameParams, BridgeUse, IdentityListParams, IdentityListResult,
    IdentityUnlinkParams, OnBehalfOf,
};
use crate::connectors::*;
use crate::error::{ErrorCode, ProtocolError};
use crate::settings::*;
use crate::side_chat::{RunReference, SideChat};
use crate::thread::{RunChanges, RunPlan, RunThread};
use crate::usage::{ProviderPricesView, ProviderQuotasView, StatsView, WorkflowUsageView};
use crate::views::{
    AgentProfileChangeView, ConfigGetResult, DaemonStatusView, DecisionSummaryView, DecisionView,
    ExpectedRevision, GrantProposalView, LaunchIssueView, PackSummary, Page, PreflightReport,
    ProjectInitView, ProjectView, ProviderModelsView, ProviderStatusView, RunView,
    SubscriptionEvent, VerifyReport, VoiceMessage, WorkflowCheckView, WorkflowGraphView,
    WorkflowPlace, WorkflowSourceView, WorkflowSummaryView, SUBSCRIPTION_EVENT_METHOD,
};

/// Version 11 separates workflow role selectors from configured agent profiles.
/// Reject clients that can silently discard an override before they submit work.
pub const PROTOCOL_VERSION: u32 = 11;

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

    /// Whether whoever has it is a program and never a person, so it opens no browser.
    #[must_use]
    pub const fn is_of_a_program(self) -> bool {
        match self {
            Self::Viewer | Self::Runner | Self::Approver | Self::Admin => false,
            Self::Worker | Self::BridgeRelay | Self::Deployer => true,
        }
    }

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
            // A human role cannot act as a repository listener.
            Self::Admin => method.min_role() != Self::BridgeRelay,
            Self::Approver => matches!(
                method.min_role(),
                Self::Viewer | Self::Runner | Self::Approver
            ),
            Self::Runner => matches!(method.min_role(), Self::Viewer | Self::Runner),
            Self::Viewer => matches!(method.min_role(), Self::Viewer),
            Self::BridgeRelay => method.for_bridges().is_some(),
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

/// Declares [`Method`] from one table of `Variant => "wire.name"` rows, so the variant, its wire
/// name and its place in [`Method::ALL`] cannot disagree. A method missing from the list would
/// compile, answer `unknown_method`, and skip the authorization that starts by finding it there.
macro_rules! method_table {
    ($($variant:ident => $name:literal,)+) => {
        /// Closed set of protocol methods supported by the local daemon and clients.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        pub enum Method {
            $(#[serde(rename = $name)] $variant,)+
        }

        impl Method {
            pub const ALL: &'static [Method] = &[$(Self::$variant,)+];

            /// Wire method name (`"run.start"`, `"decision.note"`, etc.).
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

method_table! {
    // Transport (internal)
    Initialize => "initialize",
    Subscribe => "subscribe",
    Unsubscribe => "unsubscribe",

    // Project
    ProjectInit => "project.init",
    ProjectList => "project.list",
    ProjectAdd => "project.add",
    ProjectRemove => "project.remove",
    ProjectGet => "project.get",

    // Organizations and teams
    OrganizationList => "organization.list",
    OrganizationSave => "organization.save",
    OrganizationRemove => "organization.remove",
    TeamList => "team.list",
    TeamSave => "team.save",
    TeamRemove => "team.remove",

    // Workflows
    WorkflowList => "workflow.list",
    WorkflowGet => "workflow.get",
    WorkflowCheck => "workflow.check",
    WorkflowGraph => "workflow.graph",
    WorkflowSave => "workflow.save",
    WorkflowUsage => "workflow.usage",
    DocumentShape => "document.shape",

    // Runs
    RunPreflight => "run.preflight",
    RunStart => "run.start",
    RunGet => "run.get",
    RunList => "run.list",
    RunStop => "run.stop",
    RunResume => "run.resume",
    RunClose => "run.close",
    RunDelete => "run.delete",
    RunPrune => "run.prune",
    RunGrant => "run.grant",
    RunGrantPreview => "run.grant_preview",
    RunSync => "run.sync",
    RunEvents => "run.events",
    RunReceipt => "run.receipt",
    RunStats => "run.stats",
    RunVerify => "run.verify",
    RunThread => "run.thread",
    RunVoice => "run.voice",
    RunPlan => "run.plan",
    RunChanges => "run.changes",

    // Decisions
    DecisionList => "decision.list",
    DecisionGet => "decision.get",
    DecisionNote => "decision.note",
    DecisionResolve => "decision.resolve",
    DecisionMarkOpened => "decision.mark_opened",

    // Sessions
    SessionSteer => "session.steer",
    SessionInterrupt => "session.interrupt",

    // A person's own questions about a run
    SideChatGet => "side_chat.get",
    SideChatAsk => "side_chat.ask",
    SideChatStop => "side_chat.stop",

    // Packs
    PackAdd => "pack.add",
    PackUpdate => "pack.update",
    PackRemove => "pack.remove",
    PackList => "pack.list",
    PackAudit => "pack.audit",
    PackNew => "pack.new",

    // Providers and config
    ProviderList => "provider.list",
    ProviderModels => "provider.models",
    ProviderStatus => "provider.status",
    ProviderProbe => "provider.probe",
    ProviderPrices => "provider.prices",
    ProviderQuotas => "provider.quotas",
    SettingsList => "settings.list",
    SettingsGet => "settings.get",
    SettingsEdit => "settings.edit",
    SettingsSave => "settings.save",
    ConfigGet => "config.get",
    ConfigEdit => "config.edit",
    ConfigCheck => "config.check",
    ConfigSave => "config.save",

    // Daemon
    DaemonStatus => "daemon.status",
    DaemonRestart => "daemon.restart",
    DaemonStop => "daemon.stop",
    DaemonGc => "daemon.gc",
    DaemonRebuild => "daemon.rebuild",
    DaemonBackup => "daemon.backup",
    DaemonDiagnose => "daemon.diagnose",
    MigrationPlan => "migration.plan",
    MigrationApply => "migration.apply",
    BoxRun => "box.run",

    // Tokens
    TokenCreate => "token.create",
    TokenList => "token.list",
    TokenRevoke => "token.revoke",

    // Schedules
    ScheduleList => "schedule.list",
    ScheduleSet => "schedule.set",
    ScheduleRemove => "schedule.remove",
    ScheduleFire => "schedule.fire",

    // Public events and webhooks
    EventsSince => "events.since",
    EventsAck => "events.ack",
    WebhookList => "webhook.list",
    WebhookSet => "webhook.set",
    WebhookRemove => "webhook.remove",

    // Organization policy and audit
    PolicyStatus => "policy.status",
    PolicySave => "policy.save",
    AuditExport => "audit.export",

    // Workspace naming and federated knowledge
    WorkspacePreview => "workspace.preview",
    WorkspaceWorkflows => "workspace.workflows",
    WorkDiagnose => "work.diagnose",
    WorkRespond => "work.respond",
    WorkSubmit => "work.submit",
    WorkList => "work.list",
    WorkspaceRemove => "workspace.remove",
    WorkspaceSave => "workspace.save",
    WorkspaceEnabled => "workspace.enabled",
    WorkspaceList => "workspace.list",
    KnowledgeSources => "knowledge.sources",
    KnowledgeResolve => "knowledge.resolve",
    KnowledgeSearch => "knowledge.search",
    KnowledgeGet => "knowledge.get",
    KnowledgeSync => "knowledge.sync",

    // Bridges, in their own words, and whose accounts in their tools are whose
    BridgeList => "bridge.list",
    BridgeForget => "bridge.forget",
    ConnectorList => "connector.list",
    ConnectorProjectSources => "connector.project_sources",
    ConnectorSetProjectSources => "connector.set_project_sources",
    ConnectorDeliveryProvider => "connector.delivery_provider",
    ConnectorSetDeliveryProvider => "connector.set_delivery_provider",
    ConnectorDelivery => "connector.delivery",
    ConnectorSetDelivery => "connector.set_delivery",
    ConnectorInstall => "connector.install",
    ConnectorAuthorize => "connector.authorize",
    ConnectorComplete => "connector.complete",
    ConnectorConfigure => "connector.configure",
    ConnectorControl => "connector.control",
    ConnectorAccess => "connector.access",
    ConnectorPreview => "connector.preview",
    ConnectorRemove => "connector.remove",
    ConnectorChoices => "connector.choices",
    ConnectorPullRequestChanged => "connector.pull_request_changed",
    IdentityLink => "identity.link",
    IdentityUnlink => "identity.unlink",
    IdentityList => "identity.list",

    // Bidirectional ingestion and gradual adoption
    IngestionSubmit => "ingestion.submit",
    AdoptionStatus => "adoption.status",
    AdoptionPromote => "adoption.promote",

    // Toggleable organization metrics
    MetricsSummary => "metrics.summary",
    MetricsFlaky => "metrics.flaky",
    MetricsExport => "metrics.export",

    // Continuous learning loop
    LearningSignals => "learning.signals",
    LearningProposals => "learning.proposals",
    LearningDismiss => "learning.dismiss",
    LearningTrigger => "learning.trigger",
    LearningPurgeRun => "learning.purge_run",
    LearningPurgeActor => "learning.purge_actor",

    // PR-only merge queue
    MergeQueueEnqueue => "merge_queue.enqueue",
    MergeQueueStatus => "merge_queue.status",
    MergeQueuePause => "merge_queue.pause",
    MergeQueueResume => "merge_queue.resume",
    MergeQueueEvict => "merge_queue.evict",
    MergeQueueVerify => "merge_queue.verify",

    // Multi-repo initiatives and deployment status
    InitiativeDefine => "initiative.define",
    InitiativeCheck => "initiative.check",
    InitiativeStart => "initiative.start",
    InitiativeGet => "initiative.get",
    InitiativeList => "initiative.list",
    InitiativePause => "initiative.pause",
    InitiativeResume => "initiative.resume",
    InitiativeAbort => "initiative.abort",
    DeploymentStatus => "deployment.status",

    // Internal: uses up the delivery of whoever a bridge speaks for, so that the bridge answers it
    // once. Refused for a person the server does not know, and for a delivery that a command or
    // another claim used before. Not a check of a role or of a run.
    DeliveryClaim => "delivery.claim",

    // Internal: a bridge says what it is when it starts. Not a permission: a work item of a bridge
    // that never called this goes through as any other.
    BridgeRegister => "bridge.register",

    // Internal: one more reference of a bridge for a run that is there. Only a bridge writes one.
    RunLink => "run.link",

    // Internal worker pool & presigned blob RPCs (never exposed as CLI/MCP tools)
    WorkerRegister => "worker.register",
    WorkerClaim => "worker.claim",
    WorkerHeartbeat => "worker.heartbeat",
    WorkerAppendEvents => "worker.append_events",
    WorkerVoiceStream => "worker.voice_stream",
    WorkerControlStream => "worker.control_stream",
    WorkerRelease => "worker.release",
    BlobPresignPut => "blob.presign_put",
    BlobPresignGet => "blob.presign_get",
}

impl Method {
    /// Resolves a wire method name (`"run.start"`, etc.) to its closed [`Method`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|m| m.name() == name)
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
                | Self::DeliveryClaim
                | Self::BridgeRegister
                | Self::ConnectorList
                | Self::ConnectorProjectSources
                | Self::ConnectorDeliveryProvider
                | Self::ConnectorDelivery
                | Self::ConnectorSetProjectSources
                | Self::ConnectorSetDeliveryProvider
                | Self::ConnectorSetDelivery
                | Self::ConnectorInstall
                | Self::ConnectorAuthorize
                | Self::ConnectorComplete
                | Self::ConnectorConfigure
                | Self::ConnectorControl
                | Self::ConnectorAccess
                | Self::ConnectorPreview
                | Self::ConnectorRemove
                | Self::ConnectorChoices
                | Self::ConnectorPullRequestChanged
                | Self::RunLink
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
            | Self::WorkflowUsage
            | Self::DocumentShape
            | Self::RunGet
            | Self::RunList
            | Self::RunEvents
            | Self::RunReceipt
            | Self::RunStats
            | Self::RunVerify
            | Self::RunThread
            | Self::RunVoice
            | Self::RunPlan
            | Self::RunChanges
            | Self::SideChatGet
            | Self::DecisionList
            | Self::DecisionGet
            | Self::DecisionMarkOpened
            | Self::PackList
            | Self::PackAudit
            | Self::ProviderList
            | Self::ProviderModels
            | Self::ProviderStatus
            | Self::ProviderPrices
            | Self::ProviderQuotas
            | Self::SettingsList
            | Self::SettingsGet
            | Self::SettingsEdit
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
            | Self::BridgeList
            | Self::ConnectorList
            | Self::ConnectorProjectSources
            | Self::ConnectorDeliveryProvider
            | Self::ConnectorDelivery
            | Self::ConnectorSetProjectSources
            | Self::SettingsSave
            | Self::ConnectorSetDeliveryProvider
            | Self::ConnectorSetDelivery
            | Self::ConnectorAuthorize
            | Self::ConnectorComplete
            | Self::ConnectorConfigure
            | Self::ConnectorControl
            | Self::ConnectorAccess
            | Self::ConnectorPreview
            | Self::DeliveryClaim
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
            | Self::RunLink
            | Self::SessionSteer
            | Self::SessionInterrupt
            | Self::SideChatAsk
            | Self::SideChatStop
            | Self::ScheduleFire
            | Self::EventsAck
            | Self::IngestionSubmit
            | Self::WorkRespond
            | Self::WorkSubmit
            | Self::ConnectorChoices
            | Self::MergeQueueEnqueue
            | Self::MergeQueuePause
            | Self::MergeQueueResume
            | Self::MergeQueueEvict
            | Self::InitiativeDefine
            | Self::InitiativeStart
            | Self::InitiativePause
            | Self::InitiativeResume
            | Self::InitiativeAbort => Role::Runner,

            Self::ConnectorPullRequestChanged => Role::BridgeRelay,

            Self::RunGrant
            | Self::RunGrantPreview
            | Self::DecisionNote
            | Self::DecisionResolve
            | Self::LearningDismiss => Role::Approver,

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
            | Self::BridgeForget
            | Self::ConnectorInstall
            | Self::ConnectorRemove
            | Self::IdentityLink
            | Self::IdentityUnlink
            | Self::IdentityList
            | Self::AdoptionPromote
            | Self::LearningTrigger
            | Self::LearningPurgeRun
            | Self::LearningPurgeActor
            | Self::DeploymentStatus
            | Self::BridgeRegister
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
            | Self::BridgeForget
            | Self::ConnectorInstall
            | Self::ConnectorSetProjectSources
            | Self::SettingsSave
            | Self::ConnectorSetDeliveryProvider
            | Self::ConnectorSetDelivery
            | Self::ConnectorAuthorize
            | Self::ConnectorComplete
            | Self::ConnectorConfigure
            | Self::ConnectorControl
            | Self::ConnectorAccess
            | Self::ConnectorPreview
            | Self::ConnectorRemove
            | Self::IdentityLink
            | Self::IdentityUnlink
            | Self::IdentityList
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
            | Self::WorkflowUsage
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
            | Self::RunGrantPreview
            | Self::RunSync
            | Self::RunLink
            | Self::RunEvents
            | Self::RunReceipt
            | Self::RunStats
            | Self::RunVerify
            | Self::RunThread
            | Self::RunVoice
            | Self::RunPlan
            | Self::RunChanges
            | Self::DecisionList
            | Self::DecisionGet
            | Self::DecisionNote
            | Self::DecisionResolve
            | Self::DecisionMarkOpened
            | Self::SessionSteer
            | Self::SessionInterrupt
            | Self::SideChatGet
            | Self::SideChatAsk
            | Self::SideChatStop
            | Self::PackRemove
            | Self::PackList
            | Self::PackAudit
            | Self::PackNew
            | Self::ProviderList
            | Self::ProviderModels
            | Self::ProviderStatus
            | Self::ProviderPrices
            | Self::ProviderQuotas
            | Self::SettingsList
            | Self::SettingsGet
            | Self::SettingsEdit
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
            | Self::BridgeList
            | Self::ConnectorList
            | Self::ConnectorProjectSources
            | Self::ConnectorDeliveryProvider
            | Self::ConnectorDelivery
            | Self::ConnectorChoices
            | Self::ConnectorPullRequestChanged
            | Self::BridgeRegister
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
            | Self::DeliveryClaim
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

impl InitializeParams {
    /// Both normal and maintenance connections negotiate the protocol before any other work.
    pub fn check_protocol_version(&self) -> Result<(), ProtocolError> {
        if self.protocol_version == PROTOCOL_VERSION {
            return Ok(());
        }
        Err(ProtocolError::version_mismatch(format!(
            "Client protocol {} does not match daemon protocol {PROTOCOL_VERSION}.",
            self.protocol_version
        )))
    }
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
    /// A project administrator can edit a project without controlling account links for the host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_link_accounts: bool,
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
#[serde(deny_unknown_fields)]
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
    pub agent_profiles: BTreeMap<String, AgentName>,
    /// The models a person picks for this run, instead of what its agent profiles stand for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelPick>,
    /// What this run may use, as the person wrote it, instead of what its workflow and the
    /// configuration say. An organization's limit holds over it.
    #[serde(default, skip_serializing_if = "WrittenLimit::is_empty")]
    pub limit: WrittenLimit,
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
#[serde(deny_unknown_fields)]
pub struct RunPreflightParams {
    /// The earlier run the start would follow, as [`RunStartParams::follows`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<RunId>,
    #[serde(flatten)]
    pub run: RunRequest,
    #[serde(default, skip_serializing_if = "PreflightMode::is_launch")]
    pub mode: PreflightMode,
}

/// Parameter struct for `run.start`: the [`RunRequest`] to start, and when the call answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunStartParams {
    /// The run of this project, workspace and workflow the new run follows, stopped or finished.
    /// A base the request names wins. Without one, a run that finished with a change the
    /// project's base does not have yet is where the new run starts, and any other leaves it at
    /// the project's base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows: Option<RunId>,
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

impl RunStartResult {
    /// The same for who may not see prices. The engine words `warnings` for their reader.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            run: self.run.without_prices(),
            ..self
        }
    }
}

/// Parameters for a method that takes one run and nothing else.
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

/// Parameters for `run.voice`: a page of what one session said and did, the latest by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunVoiceParams {
    pub run_id: RunId,
    /// Required because a frame's `seq` orders the frames of one session, never those of two.
    pub session_id: SessionId,
    /// The `next_cursor` of the page read before: reads what came earlier than that page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The most messages in the page. Without it, 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Parameters for `run.plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunPlanParams {
    pub run_id: RunId,
    /// The digest of a plan a step of this run wrote.
    pub document: Digest,
}

/// Parameters for `run.changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunChangesParams {
    pub run_id: RunId,
    /// The file whose lines come with the answer. Without it, every file comes with its counts
    /// and no lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Parameters for `side_chat.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideChatGetParams {
    pub run_id: RunId,
    /// The `mark` of the chat the caller has: answers as soon as the chat differs from it, or
    /// after 20 seconds. Without it, answers at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// Parameters for `side_chat.ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideChatAskParams {
    pub run_id: RunId,
    pub question: String,
    /// What the question is about, when the person asks from a place of the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<RunReference>,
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
    /// Only the runs that one of these names from outside Yunta: a reference of the run, or the web
    /// address of the pull request it opened. Each is compared as it is written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_refs: Vec<String>,
}

/// What a stopped run goes on with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunResumeParams {
    pub run_id: RunId,
    /// What the run's limit rises by before it goes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<GrantAmount>,
    #[serde(default)]
    pub agent_profile_override: Option<AgentName>,
    /// The model the run goes on with, in the sessions it has yet to open. Refused beside
    /// `agent_profile_override`: both say what the next session runs with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelPick>,
}

/// More room for a run that goes on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GrantAmount {
    /// Which of its two limits rises. The run has to have it: a grant sets none.
    pub cap: Measure,
    /// The amount as a person wrote it, as the configuration takes it: `$7`, `10M`.
    pub amount: String,
}

/// Parameters for `run.resume`, with whether the call waits for the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "RunResumeParams")]
#[serde(deny_unknown_fields)]
pub struct ResumeSubmission {
    #[serde(flatten)]
    pub resume: RunResumeParams,
    /// `true` answers as soon as the run goes on, while the daemon drives it, with the run as the
    /// daemon reads it then. `false` (default) answers once the run finishes, stops or waits for a
    /// decision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_after_commit: bool,
}

/// Result of `run.resume`: the run, and what the person gave it to go on with as the engine read
/// it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunResumeResult {
    pub run: RunView,
    /// The model the run goes on with: the one the person picked, or the one the agent profile they named
    /// starts on. Absent when they gave neither.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ExactModel>,
    /// What a launch report would warn about in the model or the agent profile the person gave.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl RunResumeResult {
    /// The same for who may not see prices. The engine words `warnings` for their reader.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            run: self.run.without_prices(),
            ..self
        }
    }
}

/// Parameters for `run.sync`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunSyncParams {
    pub run_id: RunId,
    /// `true` answers as soon as the forge's answer is recorded, while the daemon drives the run it
    /// moved, with the run as the daemon reads it then. `false` (default) answers once a run that
    /// moved finishes, stops or waits for a decision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_after_commit: bool,
}

/// Parameters for `run.link`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunLinkParams {
    pub run_id: RunId,
    /// It starts with the name of the bridge and `:`, as every reference of a bridge.
    pub external_ref: String,
}

/// Parameters for `run.grant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunGrantParams {
    pub run_id: RunId,
    pub cap: CapKind,
    /// The amount as a person wrote it, in the notation the configuration takes for the cap's
    /// limit: `$7`, `10M`, `10m`, `512MiB`. The engine reads it with the cap.
    pub amount: String,
    /// The node whose cap rises. Absent for a grant to the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
}

/// Parameters for `run.grant_preview`: what a grant could be, before anyone signs it. Nothing is
/// recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunGrantPreviewParams {
    pub run_id: RunId,
    /// The run has to have a limit of it: a grant sets none.
    pub cap: CapKind,
    /// The node whose cap would rise. Absent for a grant to the whole run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodePath>,
    /// What a person wrote as the amount so far, for `written` to say what it would do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Result of `run.grant`: the run the grant raised, and what it raised in a person's words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunGrantResult {
    pub run: RunView,
    /// The amount read back with its unit and its scope:
    /// `Granted sort 7m 30s more of wall time`.
    pub granted: String,
}

impl RunGrantResult {
    /// The same for who may not see prices. The engine words `granted` for its reader.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            run: self.run.without_prices(),
            ..self
        }
    }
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
    /// The text the reader is about to answer with. Each option of the menu then says where it
    /// would go, under the part `decision`, and a `grant` what it would add with it as the amount.
    /// Nothing is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The notes the reader is about to answer with, checked as `decision.resolve` checks them.
    /// Each option of the menu then says where they would go. Nothing is recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<PartNote>,
}

/// What a person writes about one part of what a gate shows. Empty text takes back the note the
/// same person left on the same part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PartNote {
    pub part: Part,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage: Option<Passage>,
    pub text: String,
}

/// Reads where a note goes as people write it, such as `step:global-flag`, or
/// `4-6@step:global-flag:crates/cli/src/pack.rs` for some lines of a file.
pub fn parse_note_address(raw: &str) -> Result<(Part, Option<Passage>), ProtocolError> {
    let (passage, part) = Passage::parse_address(raw).map_err(|e| {
        ProtocolError::invalid(
            "invalid_note_address",
            format!("note address `{raw}` is invalid: {e}"),
        )
        .with_fix("Use a note address such as `plan`, `step:global-flag`, or `4-6@step:global-flag:crates/cli/src/pack.rs`.")
    })?;
    Ok((part, passage))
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
}

impl DecisionNoteParams {
    #[must_use]
    pub fn part_note(&self) -> PartNote {
        PartNote {
            part: self.part.clone(),
            passage: self.passage,
            text: self.text.clone(),
        }
    }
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
}

/// When a call asks again whoever knows it, instead of answering with what the daemon has: the
/// CLIs for their models and their plans, the published list for prices.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Refresh {
    /// Answers at once with what the daemon has. A remote caller always gets this.
    Never,
    /// Asks for what is missing or old.
    #[default]
    WhenOld,
    /// Asks for all of it: a person looks for what is new.
    Now,
}

/// Parameters for `provider.models`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderModelsParams {
    #[serde(default)]
    pub refresh: Refresh,
}

/// Parameters for `provider.prices`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderPricesParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub refresh: Refresh,
}

/// Parameters for `provider.quotas`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderQuotasParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub refresh: Refresh,
}

/// Parameters for `workflow.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Parameters for `workflow.usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkflowUsageParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub workflow: String,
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
    /// Notes recorded with the answer, all or none, under the rules of `decision.note`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<PartNote>,
    /// The model a failure decision's `retry` goes on with, in the sessions the run has yet to
    /// open. Refused with any other option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelPick>,
    /// What the steps of the plan do with a file the plan does not name, chosen with the yes to
    /// it. Refused with any other answer, and when it is looser than the machine or the
    /// organization allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_plan: Option<OutsidePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// Optional early acknowledgement for interactive connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    /// The agent profile definitions `rebind` applied, each beside the one the run had.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rebound: Vec<AgentProfileChangeView>,
    /// What `grant` raised, in the sentence `run.grant` answers with:
    /// `Granted sort 7m 30s more of wall time`.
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

impl DecisionResolveResult {
    /// The same for who may not see prices. The engine words `granted` and `warnings` for their
    /// reader.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            run: self.run.without_prices(),
            ..self
        }
    }
}

/// Parameters for `session.steer` and `session.interrupt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionMessageParams {
    pub run_id: RunId,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    #[serde(default)]
    pub message: Option<String>,
    /// What its sender calls it. Sent again under the same key it is recorded once, and the thread
    /// gives the key back to its sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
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

/// Parameters for `project.add`. Interactive registration can require an unused name
/// so a choice made from an older list cannot replace an existing checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectAddParams {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub create_only: bool,
}

/// Parameters for `project.remove` and `project.get`, which without a name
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
    /// The project whose settings `source` holds, or the one a person looks at while they edit their
    /// own: a field can then say what that project picked over it.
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
    /// What the sandbox refused to a command that failed, where something says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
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

impl AckResult {
    /// What `decision.mark_opened` answers: every place its person opened of the decision, on any
    /// screen.
    #[must_use]
    pub fn opened_places(&self) -> Vec<String> {
        let places = self.detail.iter().flat_map(|places| places.split(','));
        places
            .filter(|place| !place.is_empty())
            .map(str::to_string)
            .collect()
    }
}

/// Schema entry emitted for one method in `crates/protocol/schemas/methods.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodSpec {
    pub method: String,
    pub mcp_tool: Option<String>,
    pub internal: bool,
    pub min_role: Role,
    /// How a bridge uses it. Absent when it cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_bridges: Option<BridgeUse>,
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
    /// What a bridge says beside the parameters of a method, as `on_behalf_of`, when it uses the
    /// method for a person.
    pub on_behalf_of: serde_json::Value,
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
                for_bridges: m.for_bridges(),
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
        on_behalf_of: schema_val::<OnBehalfOf>(),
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
        Method::ProjectAdd => (schema_val::<ProjectAddParams>(), schema_val::<AckResult>()),
        Method::ProjectRemove => (schema_val::<ProjectParams>(), schema_val::<AckResult>()),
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
        Method::WorkflowUsage => (
            schema_val::<WorkflowUsageParams>(),
            schema_val::<WorkflowUsageView>(),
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
        Method::RunGet | Method::RunStop | Method::RunClose => {
            (schema_val::<RunIdParams>(), schema_val::<RunView>())
        }
        Method::RunSync => (schema_val::<RunSyncParams>(), schema_val::<RunView>()),
        Method::RunLink => (schema_val::<RunLinkParams>(), schema_val::<RunView>()),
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
            schema_val::<ResumeSubmission>(),
            schema_val::<RunResumeResult>(),
        ),
        Method::RunGrant => (
            schema_val::<RunGrantParams>(),
            schema_val::<RunGrantResult>(),
        ),
        Method::RunGrantPreview => (
            schema_val::<RunGrantPreviewParams>(),
            schema_val::<GrantProposalView>(),
        ),
        Method::RunEvents => (schema_val::<RunEventsParams>(), schema_val::<Page<Event>>()),
        Method::RunReceipt => (schema_val::<RunIdParams>(), schema_val::<Receipt>()),
        Method::RunThread => (schema_val::<RunIdParams>(), schema_val::<RunThread>()),
        Method::RunVoice => (
            schema_val::<RunVoiceParams>(),
            schema_val::<Page<VoiceMessage>>(),
        ),
        Method::RunPlan => (schema_val::<RunPlanParams>(), schema_val::<RunPlan>()),
        Method::RunChanges => (schema_val::<RunChangesParams>(), schema_val::<RunChanges>()),
        Method::SideChatGet => (schema_val::<SideChatGetParams>(), schema_val::<SideChat>()),
        Method::SideChatAsk => (schema_val::<SideChatAskParams>(), schema_val::<SideChat>()),
        Method::SideChatStop => (schema_val::<RunIdParams>(), schema_val::<SideChat>()),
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
        Method::ProviderPrices => (
            schema_val::<ProviderPricesParams>(),
            schema_val::<ProviderPricesView>(),
        ),
        Method::ProviderQuotas => (
            schema_val::<ProviderQuotasParams>(),
            schema_val::<ProviderQuotasView>(),
        ),
        Method::SettingsList => (
            schema_val::<EmptyParams>(),
            schema_val::<SettingsDirectory>(),
        ),
        Method::SettingsGet => (
            schema_val::<SettingsParams>(),
            schema_val::<SharedSettingsSource>(),
        ),
        Method::SettingsEdit => (
            schema_val::<EditSettingsParams>(),
            schema_val::<yunta_domain::settings::ConfigForm>(),
        ),
        Method::SettingsSave => (
            schema_val::<SaveSettingsParams>(),
            schema_val::<AckResult>(),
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
        Method::BridgeRegister => (
            schema_val::<BridgeDescription>(),
            schema_val::<KnownBridge>(),
        ),
        Method::BridgeList => (
            schema_val::<EmptyParams>(),
            schema_val::<BridgeListResult>(),
        ),
        Method::BridgeForget => (schema_val::<BridgeNameParams>(), schema_val::<AckResult>()),
        Method::ConnectorList => (
            schema_val::<ConnectorListParams>(),
            schema_val::<ConnectorListResult>(),
        ),
        Method::ConnectorProjectSources => (
            schema_val::<ConnectorProjectParams>(),
            schema_val::<ProjectSources>(),
        ),
        Method::ConnectorSetProjectSources => (
            schema_val::<SetProjectSourcesParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ConnectorDeliveryProvider => (
            schema_val::<DeliveryProviderParams>(),
            schema_val::<DeliveryProviderSettings>(),
        ),
        Method::ConnectorSetDeliveryProvider => (
            schema_val::<SetDeliveryProviderParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ConnectorDelivery => (
            schema_val::<ConnectorProjectParams>(),
            schema_val::<PullRequestDelivery>(),
        ),
        Method::ConnectorSetDelivery => {
            (schema_val::<SetDeliveryParams>(), schema_val::<AckResult>())
        }
        Method::ConnectorInstall | Method::ConnectorRemove => {
            (schema_val::<ConnectorChange>(), schema_val::<AckResult>())
        }
        Method::ConnectorAuthorize => (
            schema_val::<ConnectorAuthorizeParams>(),
            schema_val::<ConnectorAuthorization>(),
        ),
        Method::ConnectorComplete => (
            schema_val::<ConnectorCompleteParams>(),
            schema_val::<ConnectorAuthorization>(),
        ),
        Method::ConnectorConfigure => (
            schema_val::<ConnectorConfigureParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ConnectorControl => (
            schema_val::<ConnectorControlParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ConnectorAccess => (
            schema_val::<ConnectorAccessParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ConnectorPreview => (
            schema_val::<ConnectorPreviewParams>(),
            schema_val::<ConnectorPreviewResult>(),
        ),
        Method::ConnectorPullRequestChanged => (
            schema_val::<ConnectorPullRequestChangedParams>(),
            schema_val::<AckResult>(),
        ),
        Method::ConnectorChoices => (
            schema_val::<ConnectorChoicesParams>(),
            schema_val::<ConnectorChoicesResult>(),
        ),
        Method::IdentityLink => (schema_val::<AccountLink>(), schema_val::<AccountLink>()),
        Method::IdentityUnlink => (
            schema_val::<IdentityUnlinkParams>(),
            schema_val::<AckResult>(),
        ),
        Method::IdentityList => (
            schema_val::<IdentityListParams>(),
            schema_val::<IdentityListResult>(),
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
        Method::DeliveryClaim => (schema_val::<EmptyParams>(), schema_val::<AckResult>()),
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
    /// atomically idle (`live_runs == 0`, `active_clients <= 1`, no other request under way, and
    /// no active local web sessions).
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
    /// When it happened. With `position` it tells the event from every other one, also from the one
    /// that had that position before the server went back to a backup.
    pub at_ms: i64,
    pub kind: String,
    pub run_id: RunId,
    /// What happened, in the words for whoever reads it now. They change when the organization hides
    /// its prices.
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
    /// The organization hides prices from who reads this, so `policy` leaves its limits in
    /// dollars out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prices_hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_hex: Option<String>,
    /// When the policy ends. From then on nothing starts until an administrator saves it again.
    /// Absent for one that holds until another is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<SignedPolicyBundle>,
    pub gateway_enabled: bool,
    /// The project closest to what the organization lets each one use in a day, since the day
    /// began in UTC, of the ones the reader may see. Absent when no day has a limit, and while no
    /// project used any of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<ProjectUsageView>,
    /// The same since the month began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub this_month: Option<ProjectUsageView>,
}

/// What a project used of what the organization lets each one use in a day or in a month.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectUsageView {
    /// The name it is registered by. `default` for a repository nobody registered.
    pub project: String,
    pub meter: Meter,
}

impl ProjectUsageView {
    /// The same for who may not see prices.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            meter: self.meter.without_prices(),
            ..self
        }
    }
}

impl PolicyStatusView {
    /// The same for who may not see prices: neither what was used nor the limits of the policy are
    /// in dollars. Its signed copy goes too, since it holds them.
    #[must_use]
    pub fn without_prices(self) -> Self {
        Self {
            policy: self.policy.without_prices(),
            prices_hidden: true,
            bundle: None,
            today: self.today.map(ProjectUsageView::without_prices),
            this_month: self.this_month.map(ProjectUsageView::without_prices),
            ..self
        }
    }
}

/// Parameters for `policy.save`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PolicySaveParams {
    pub policy: OrgPolicy,
    /// How long the policy holds. Without it, the policy holds until another is saved.
    #[serde(default)]
    pub ttl_ms: Option<i64>,
}

/// One protocol command audit record stored separately from per-run event logs. A command that
/// sends work to several places leaves one for each, which names the place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuditRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector: Option<ConnectorAudit>,
    pub seq: u64,
    pub timestamp_ms: i64,
    pub actor_id: String,
    /// The bridge that carried the command, when it was for a person of its tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relayed_by: Option<String>,
    pub role: Role,
    pub surface: Surface,
    pub method: String,
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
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

/// Result of `ingestion.submit`. Both lists are empty when the event brings nothing new to do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IngestionSubmitResult {
    /// One per destination that has a run, started by this request or joined.
    pub runs: Vec<IngestedRun>,
    /// Destinations left without a run, each with its reason.
    pub refused: Vec<RefusedDestination>,
}

/// The run that does the work of an event in one destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IngestedRun {
    pub run_id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub project: String,
    /// What the run does. A run that was already there can do another workflow than the one that
    /// was asked for.
    pub workflow: String,
    /// Whether this request started the run, also when it is sent again. `false` when a run was
    /// already doing this work and the request joined it.
    pub started: bool,
    /// Which of the events that asked for the work of this run this one is, `1` for the one that
    /// started it.
    pub occurrence_count: u64,
    /// Whether the run waits for a person before any agent reads what came from outside.
    pub gated_untrusted: bool,
    pub effective_level: AdoptionLevel,
}

/// A destination an event asked for that has no run, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RefusedDestination {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub project: String,
    pub workflow: String,
    pub error: ProtocolError,
}

impl RefusedDestination {
    /// The destinations that `error` leaves without a run. None when it is about anything else.
    #[must_use]
    pub fn of_refusal(error: &ProtocolError) -> Vec<Self> {
        let refused = error.data.get("refused").cloned();
        let refused = refused.and_then(|refused| serde_json::from_value(refused).ok());
        refused.unwrap_or_default()
    }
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
    /// Whether everything that is still to merge is paused.
    pub paused: bool,
    /// The one that moved last goes last.
    pub items: Vec<MergeQueueItem>,
}

impl MergeQueueStatusView {
    #[must_use]
    pub fn new(mode: MergeQueueMode, items: Vec<MergeQueueItem>) -> Self {
        let states = items.iter().map(|item| item.state);
        let mut to_merge = states.filter(|state| !state.is_over()).peekable();
        let paused =
            to_merge.peek().is_some() && to_merge.all(|state| state == MergeQueueItemState::Paused);
        Self {
            mode,
            paused,
            items,
        }
    }

    /// Everything that is still to merge, by how each one stands.
    #[must_use]
    pub fn to_merge(&self) -> Breakdown {
        let states = self.items.iter().map(|item| item.state);
        Breakdown::of(states.filter(|state| !state.is_over()))
    }

    /// The queue of every project once the one of `project` is `now`.
    #[must_use]
    pub fn with_project(self, project: &str, now: Self) -> Self {
        let others = self.items.into_iter();
        let others = others.filter(|item| item.project_id != project);
        let mut items: Vec<_> = others.chain(now.items).collect();
        items.sort_by(|a, b| (a.updated_at_ms, &a.item_id).cmp(&(b.updated_at_ms, &b.item_id)));
        Self::new(self.mode, items)
    }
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

    /// Ignoring an unknown selector silently starts a run with a different model.
    /// Reached by: `crates/domain/src/model.rs`
    #[test]
    fn a_profile_override_or_role_selector_cannot_be_silently_discarded() {
        use serde_json::{from_value, json, to_value};
        let input = json!({"workflow":"ship", "agent_profiles":{"default":"builder"}});
        let request: RunStartParams = from_value(input.clone()).unwrap();
        assert_eq!(
            to_value(request).unwrap()["agent_profiles"],
            input["agent_profiles"]
        );
        let preflight: RunPreflightParams = from_value(input).unwrap();
        assert_eq!(
            to_value(preflight).unwrap()["agent_profiles"]["default"],
            "builder"
        );
        let invalid = json!({"workflow":"ship", "runners":{"default":"builder"}});
        assert!(from_value::<RunRequest>(invalid.clone()).is_err());
        assert!(from_value::<RunStartParams>(invalid.clone()).is_err());
        assert!(from_value::<RunPreflightParams>(invalid).is_err());
        let id = RunId::from_parts(1_767_225_600_000, 42);
        let resume = json!({"run_id":id,"agent_profile_override":"builder"});
        let params: RunResumeParams = from_value(resume).unwrap();
        assert_eq!(
            to_value(params).unwrap()["agent_profile_override"],
            "builder"
        );
        assert!(
            from_value::<RunResumeParams>(json!({"run_id":id,"runner_override":"builder"}))
                .is_err()
        );
        assert!(
            from_value::<ResumeSubmission>(json!({"run_id":id,"runner_override":"builder"}))
                .is_err()
        );
        let submission: ResumeSubmission = from_value(
            json!({"run_id":id,"return_after_commit":true, "agent_profile_override":"builder"}),
        )
        .unwrap();
        assert!(submission.return_after_commit);
        assert_eq!(
            submission.resume.agent_profile_override.unwrap().as_str(),
            "builder"
        );
        let pick: ModelPick = from_value(json!({"role":"reviewer","model":"sonnet"})).unwrap();
        assert_eq!(to_value(pick).unwrap()["role"], "reviewer");
        assert!(from_value::<ModelPick>(json!({"runner":"reviewer","model":"sonnet"})).is_err());
        assert_eq!(from_value::<Role>(json!("runner")).unwrap(), Role::Runner);
    }

    #[test]
    fn the_examples_offered_for_an_invalid_note_are_valid_addresses() {
        let error = parse_note_address("unknown").unwrap_err();
        let fix = error.fix.as_deref().unwrap();
        let examples = fix.split('`').skip(1).step_by(2).collect::<Vec<_>>();
        assert!(!examples.is_empty());
        for example in examples {
            assert!(parse_note_address(example).is_ok(), "{example}");
        }
    }

    #[test]
    fn a_queue_holds_what_is_still_to_merge_and_is_paused_while_all_of_it_is() {
        use MergeQueueItemState::{Evicted, Merged, Paused, Queued};
        let item = |state| MergeQueueItem {
            item_id: "mq-build-pr7".into(),
            project_id: "build".into(),
            pr_number: 7,
            run_id: RunId::example().to_string(),
            branch_name: "yunta/retry-backoff".into(),
            target_branch: "main".into(),
            pr_head_sha: "a".repeat(40),
            parent_receipt: yunta_domain::id::Digest::example(),
            rejudgment_receipt: None,
            state,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: 1,
        };
        for (states, to_merge, paused) in [
            (vec![], 0, false),
            (vec![Merged, Evicted], 0, false),
            (vec![Merged, Paused], 1, true),
            (vec![Queued, Paused], 2, false),
        ] {
            let items = states.iter().copied().map(item).collect();
            let queue = MergeQueueStatusView::new(MergeQueueMode::default(), items);
            assert_eq!(queue.to_merge().total(), to_merge, "{states:?}");
            assert_eq!(queue.paused, paused, "{states:?}");
        }
    }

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

    /// A read takes the permission of what it is a part of: whoever sees models sees what they cost
    /// and what is left of their plans, whoever lists workflows sees what their runs used, and the
    /// amounts of a grant are for whoever can sign it.
    #[test]
    fn a_read_of_usage_has_the_permission_of_what_it_belongs_to() {
        for (read, like) in [
            (Method::ProviderPrices, Method::ProviderModels),
            (Method::ProviderQuotas, Method::ProviderModels),
            (Method::WorkflowUsage, Method::WorkflowList),
            (Method::RunGrantPreview, Method::RunGrant),
        ] {
            for role in Role::ALL {
                assert_eq!(
                    role.can_invoke(read),
                    role.can_invoke(like),
                    "{read:?} {role:?}"
                );
            }
            assert!(!read.requires_unscoped_operator(), "{read:?}");
        }
    }

    #[test]
    fn what_an_organization_used_is_a_share_of_its_limit_without_prices() {
        use yunta_domain::meter::Metered;
        use yunta_domain::spend::{SpendLimit, Usd, Used};
        let used = |limit| {
            let meter = Meter::read(Metered {
                spent: Used {
                    cost: Usd::parse("$45").unwrap(),
                    tokens: 30_000_000,
                    unpriced_tokens: 0,
                },
                limit,
                ..Metered::default()
            });
            let project = "shop".to_string();
            meter.map(|meter| ProjectUsageView { project, meter })
        };
        let cost = SpendLimit::only(Measure::Cost, 50_000_000);
        let tokens = SpendLimit::only(Measure::Tokens, 100_000_000);
        let policy = OrgPolicy {
            per_day: cost,
            per_month: tokens,
            ..OrgPolicy::default()
        };
        let status = PolicyStatusView {
            prices_hidden: false,
            active: true,
            bundle: Some(SignedPolicyBundle {
                signed_payload_json: serde_json::to_string(&policy).ok(),
                policy: policy.clone(),
                issued_at_ms: 0,
                expires_at_ms: Some(1),
                key_id: String::new(),
                signature_hex: String::new(),
            }),
            policy,
            key_id: None,
            public_key_hex: None,
            expires_at_ms: None,
            gateway_enabled: false,
            today: used(cost),
            this_month: used(tokens),
        };
        let hidden = status.clone().without_prices();
        let words = |used: &Option<ProjectUsageView>| Some(used.as_ref()?.meter.reader.clone());
        assert_eq!(
            words(&status.today).as_deref(),
            Some("$45.00 of $50, $5 left")
        );
        assert_eq!(words(&hidden.today).as_deref(), Some("90% of its limit"));
        assert_eq!(
            words(&hidden.this_month).as_deref(),
            Some("30.0M of 100M tokens")
        );
        let limits = [hidden.policy.per_day, hidden.policy.per_month];
        assert_eq!(limits, [SpendLimit::NONE, tokens]);
        let says = serde_json::to_string(&hidden).unwrap();
        assert!(!says.contains("max_cost"), "{says}");
        assert_eq!(hidden.clone().without_prices(), hidden);
    }

    #[test]
    fn a_request_carries_the_limit_as_it_was_written() {
        let request = |limit: serde_json::Value| -> RunRequest {
            serde_json::from_value(serde_json::json!({ "workflow": "ship", "limit": limit }))
                .unwrap()
        };
        let written = request(serde_json::json!({ "cost": "$25", "tokens": "none" }));
        assert_eq!(written.limit.cost.as_deref(), Some("$25"));
        assert_eq!(written.limit.tokens.as_deref(), Some("none"));
        let nothing = serde_json::to_value(request(serde_json::json!({}))).unwrap();
        assert_eq!(nothing.get("limit"), None);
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
            follows: None,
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
            follows: None,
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
