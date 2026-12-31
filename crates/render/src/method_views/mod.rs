//! Surco [`Document`] builders for protocol method responses across core workflow,
//! operational, and platform domains.

mod bridges;
mod core;
mod labels;
mod ops;
mod organizations;
mod platform;
mod reading;
mod side_chat;
mod thread;
pub(crate) mod usage;
mod workspaces;

use serde_json::Value;
use surco_core::{Document, IconKind};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::bridges::AccountLink;
use yunta_domain::document::Receipt;
use yunta_domain::event::Event;
use yunta_domain::initiative::InitiativeView;
use yunta_domain::learning::LearningProposal;
use yunta_domain::merge_queue::MergeQueueItem;
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::naming::ResolvedWorkspaceNames;
use yunta_domain::organizations::{Organization, OrganizationListResult, Team, TeamListResult};
use yunta_domain::routing::{WorkDiagnoseResult, WorkspaceWorkflowsResult};
use yunta_domain::workspaces::{WorkItem, Workspace, WorkspaceListResult};
use yunta_protocol::bridges::{BridgeListResult, IdentityListResult};
use yunta_protocol::methods::{
    AckResult, AdoptionStatusView, AuditExportPage, BoxRunResult, DecisionResolveResult,
    DeploymentStatusResult, DiagnoseBundle, EventsSincePage, IngestionSubmitResult,
    InitiativeAbortResult, InitiativeCheckResult, InitiativeListResult, KnowledgeGetResult,
    KnowledgeResolveResult, KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncResult,
    LearningProposalsResult, LearningSignalsResult, LearningTriggerResult, MergeQueueStatusView,
    MergeQueueVerifyResult, Method, MetricsExportResult, MetricsFlakyResult, PolicyStatusView,
    ProviderProbeResult, RunDeleteResult, RunGrantResult, RunPruneResult, RunResumeResult,
    RunStartResult, ScheduleEntry, ScheduleFireResult, TokenCreatedView, TokenView, WebhookEntry,
    WorkflowSaveResult,
};
use yunta_protocol::settings::{SettingsDirectory, SharedSettingsSource};
use yunta_protocol::side_chat::SideChat;
use yunta_protocol::thread::{RunChanges, RunPlan, RunThread};
use yunta_protocol::usage::{ProviderPricesView, ProviderQuotasView, StatsView, WorkflowUsageView};
use yunta_protocol::views::{
    DaemonStatusView, DecisionSummaryView, DecisionView, GrantProposalView, MigrationApplyResult,
    MigrationPlanView, PackSummary, Page, PreflightReport, ProjectInitView, ProjectView,
    ProviderModelsView, ProviderStatusView, RunView, VerifyReport, VoiceMessage, WorkflowCheckView,
    WorkflowGraphView, WorkflowSourceView, WorkflowSummaryView,
};

use crate::blocks::{headline_doc, kv, kv_block, kv_code, note, prose, titled_doc};
use crate::plan::card::Reading;
use crate::plan::{render_decision, render_run_plan};
use crate::views::{
    render_config_check, render_daemon_status, render_migration_apply, render_migration_plan,
    render_pack_list, render_preflight, render_provider_list, render_receipt, render_run_list,
    render_run_status, render_stats, render_verify, render_workflow_check, render_workflow_graph,
    render_workflow_list, render_workflow_show,
};

pub use self::bridges::{render_account_link, render_account_links, render_bridge_list};
pub use self::core::{
    format_utc_timestamp_ms, render_config_value, render_decision_list, render_decision_resolve,
    render_doctor_maintenance_report, render_doctor_report, render_document_shape, render_project,
    render_project_init, render_project_list, render_provider_models, render_run_delete,
    render_run_events, render_run_grant, render_run_node_status, render_run_prune,
    render_run_resume, render_run_start, render_workflow_save,
};
pub(crate) use self::labels::workflow_place_label;
pub use self::ops::{
    render_audit_export, render_box_run, render_diagnose, render_policy_status,
    render_provider_probe, render_public_events, render_schedule_entry, render_schedule_fire,
    render_schedule_list, render_token_created, render_token_list, render_webhook_entry,
    render_webhook_list, settings_owner, settings_projects,
};
pub use self::organizations::{
    render_organization, render_organization_list, render_team, render_team_list,
};
pub use self::platform::{
    render_adoption_status, render_deployment_status, render_ingestion_submit, render_initiative,
    render_initiative_abort, render_initiative_check, render_initiative_list, render_knowledge_get,
    render_knowledge_resolve, render_knowledge_search, render_knowledge_sources,
    render_knowledge_sync, render_learning_proposal, render_learning_proposals,
    render_learning_signals, render_learning_trigger, render_merge_queue_item,
    render_merge_queue_status, render_merge_queue_verify, render_metrics_export,
    render_metrics_flaky, render_metrics_summary, render_workspace_preview,
};
pub use self::reading::{render_run_changes, render_run_voice};
pub use self::side_chat::{render_side_answer, render_side_chat};
pub use self::thread::{render_run_thread, render_run_visit, render_step_with_no_visit};
pub use self::usage::{
    render_grant_preview, render_provider_prices, render_provider_quotas, render_workflow_usage,
};
pub use self::workspaces::{
    render_work_diagnose, render_work_item, render_work_list, render_workspace,
    render_workspace_enabled, render_workspace_list, render_workspace_workflows,
};

/// Renders the protocol result JSON of any non-internal [`Method`] as a Surco
/// [`Document`], guaranteeing aligned human output instead of raw JSON dumps.
#[must_use]
pub fn render_method_result(method: Method, val: &Value, reading: Reading) -> Option<Document> {
    if method.is_internal() {
        return None;
    }
    Some(
        render_method_typed(method, val, reading)
            .unwrap_or_else(|| render_generic_value(method.name(), val)),
    )
}

/// Attempts typed Surco [`Document`] rendering for `method` without falling back to
/// the generic key/value renderer. Returns `None` for internal methods or when
/// `val` does not match the method's typed protocol result schema.
#[must_use]
pub fn render_method_typed(method: Method, val: &Value, reading: Reading) -> Option<Document> {
    if method.is_internal() {
        return None;
    }
    match method {
        Method::Initialize
        | Method::Subscribe
        | Method::Unsubscribe
        | Method::DeliveryClaim
        | Method::BridgeRegister
        | Method::ConnectorList
        | Method::ConnectorProjectSources
        | Method::ConnectorSetProjectSources
        | Method::ConnectorDeliveryProvider
        | Method::ConnectorSetDeliveryProvider
        | Method::ConnectorDelivery
        | Method::ConnectorSetDelivery
        | Method::ConnectorInstall
        | Method::ConnectorAuthorize
        | Method::ConnectorComplete
        | Method::ConnectorConfigure
        | Method::ConnectorControl
        | Method::ConnectorAccess
        | Method::ConnectorPreview
        | Method::ConnectorRemove
        | Method::ConnectorChoices
        | Method::ConnectorPullRequestChanged
        | Method::RunLink
        | Method::WorkerRegister
        | Method::WorkerClaim
        | Method::WorkerHeartbeat
        | Method::WorkerAppendEvents
        | Method::WorkerVoiceStream
        | Method::WorkerControlStream
        | Method::WorkerRelease
        | Method::BlobPresignPut
        | Method::BlobPresignGet => None,

        Method::RunGet | Method::RunStop | Method::RunClose | Method::RunSync => {
            serde_json::from_value::<RunView>(val.clone())
                .ok()
                .map(|r| render_run_status(&r))
        }
        Method::RunStart => serde_json::from_value::<RunStartResult>(val.clone())
            .ok()
            .map(|r| render_run_start(&r)),
        Method::DecisionResolve => serde_json::from_value::<DecisionResolveResult>(val.clone())
            .ok()
            .map(|r| render_decision_resolve(&r)),
        Method::RunResume => serde_json::from_value::<RunResumeResult>(val.clone())
            .ok()
            .map(|r| render_run_resume(&r)),
        Method::RunGrant => serde_json::from_value::<RunGrantResult>(val.clone())
            .ok()
            .map(|r| render_run_grant(&r)),
        Method::RunGrantPreview => serde_json::from_value::<GrantProposalView>(val.clone())
            .ok()
            .map(|p| render_grant_preview(&p)),
        Method::RunDelete => serde_json::from_value::<RunDeleteResult>(val.clone())
            .ok()
            .map(|r| render_run_delete(&r)),
        Method::RunPrune => serde_json::from_value::<RunPruneResult>(val.clone())
            .ok()
            .map(|r| render_run_prune(&r)),
        Method::RunList => serde_json::from_value::<Page<RunView>>(val.clone())
            .ok()
            .map(|p| render_run_list(&p.items)),
        Method::RunPreflight => serde_json::from_value::<PreflightReport>(val.clone())
            .ok()
            .map(|r| render_preflight(&r)),
        Method::RunReceipt => serde_json::from_value::<Receipt>(val.clone())
            .ok()
            .map(|r| render_receipt(&r)),
        Method::RunVerify => serde_json::from_value::<VerifyReport>(val.clone())
            .ok()
            .map(|r| render_verify(&r)),
        Method::RunStats => serde_json::from_value::<StatsView>(val.clone())
            .ok()
            .map(|s| render_stats(&s)),
        Method::RunEvents => serde_json::from_value::<Page<Event>>(val.clone())
            .ok()
            .map(|p| render_run_events(&p.items)),
        Method::RunVoice => serde_json::from_value::<Page<VoiceMessage>>(val.clone())
            .ok()
            .map(|p| render_run_voice(&p.items, &[], |_| true)),
        Method::RunPlan => serde_json::from_value::<RunPlan>(val.clone())
            .ok()
            .map(|p| render_run_plan(&p, reading)),
        Method::RunChanges => serde_json::from_value::<RunChanges>(val.clone())
            .ok()
            .map(|c| render_run_changes(&c)),
        Method::RunThread => serde_json::from_value::<RunThread>(val.clone())
            .ok()
            .map(|t| render_run_thread(&t, reading)),
        Method::SideChatGet | Method::SideChatAsk | Method::SideChatStop => {
            serde_json::from_value::<SideChat>(val.clone())
                .ok()
                .map(|chat| render_side_chat(&chat))
        }
        Method::DecisionList => serde_json::from_value::<Page<DecisionSummaryView>>(val.clone())
            .ok()
            .map(|p| render_decision_list(&p.items)),
        Method::DecisionGet | Method::DecisionNote => {
            serde_json::from_value::<DecisionView>(val.clone())
                .ok()
                .map(|d| render_decision(&d, reading))
        }
        Method::WorkflowList => serde_json::from_value::<Page<WorkflowSummaryView>>(val.clone())
            .ok()
            .map(|p| render_workflow_list(&p.items)),
        Method::WorkflowGet => serde_json::from_value::<WorkflowSourceView>(val.clone())
            .ok()
            .map(|w| render_workflow_show(&w)),
        Method::WorkflowCheck => serde_json::from_value::<WorkflowCheckView>(val.clone())
            .ok()
            .map(|w| render_workflow_check(&w)),
        Method::WorkflowGraph => serde_json::from_value::<WorkflowGraphView>(val.clone())
            .ok()
            .map(|g| render_workflow_graph(&g)),
        Method::WorkflowSave => serde_json::from_value::<WorkflowSaveResult>(val.clone())
            .ok()
            .map(|w| render_workflow_save(&w)),
        Method::WorkflowUsage => serde_json::from_value::<WorkflowUsageView>(val.clone())
            .ok()
            .map(|u| render_workflow_usage(&u)),
        Method::DocumentShape => Some(render_document_shape(val)),
        Method::ProjectList => serde_json::from_value::<Page<String>>(val.clone())
            .ok()
            .map(|p| render_project_list(&p.items)),
        Method::ProjectGet => serde_json::from_value::<ProjectView>(val.clone())
            .ok()
            .map(|p| render_project(&p)),
        Method::OrganizationList => serde_json::from_value::<OrganizationListResult>(val.clone())
            .ok()
            .map(|res| render_organization_list(&res)),
        Method::OrganizationSave => serde_json::from_value::<Organization>(val.clone())
            .ok()
            .map(|org| render_organization(&org)),
        Method::TeamList => serde_json::from_value::<TeamListResult>(val.clone())
            .ok()
            .map(|res| render_team_list(&res)),
        Method::TeamSave => serde_json::from_value::<Team>(val.clone())
            .ok()
            .map(|team| render_team(&team)),
        Method::ProjectInit => serde_json::from_value::<ProjectInitView>(val.clone())
            .ok()
            .map(|v| render_project_init(&v)),
        Method::ProjectAdd
        | Method::ProjectRemove
        | Method::OrganizationRemove
        | Method::TeamRemove
        | Method::DecisionMarkOpened
        | Method::SessionSteer
        | Method::SessionInterrupt
        | Method::PackAdd
        | Method::PackUpdate
        | Method::PackRemove
        | Method::PackAudit
        | Method::PackNew
        | Method::SettingsSave
        | Method::ConfigSave
        | Method::DaemonRestart
        | Method::DaemonStop
        | Method::DaemonGc
        | Method::DaemonRebuild
        | Method::DaemonBackup
        | Method::TokenRevoke
        | Method::ScheduleRemove
        | Method::EventsAck
        | Method::WebhookRemove
        | Method::BridgeForget
        | Method::IdentityUnlink
        | Method::LearningPurgeRun
        | Method::LearningPurgeActor => serde_json::from_value::<AckResult>(val.clone())
            .ok()
            .map(|a| render_ack(ack_heading(method), &a)),
        Method::PackList => serde_json::from_value::<Page<PackSummary>>(val.clone())
            .ok()
            .map(|p| render_pack_list(&p.items)),
        Method::ProviderList | Method::ProviderStatus => {
            serde_json::from_value::<Vec<ProviderStatusView>>(val.clone())
                .ok()
                .map(|p| render_provider_list(&p))
        }
        Method::ProviderModels => serde_json::from_value::<Vec<ProviderModelsView>>(val.clone())
            .ok()
            .map(|m| render_provider_models(&m)),
        Method::ProviderPrices => serde_json::from_value::<ProviderPricesView>(val.clone())
            .ok()
            .map(|p| render_provider_prices(&p)),
        Method::ProviderQuotas => serde_json::from_value::<ProviderQuotasView>(val.clone())
            .ok()
            .map(|q| render_provider_quotas(&q)),
        Method::ProviderProbe => serde_json::from_value::<ProviderProbeResult>(val.clone())
            .ok()
            .map(|r| render_provider_probe(&r)),
        Method::SettingsList => serde_json::from_value::<SettingsDirectory>(val.clone())
            .ok()
            .map(|directory| ops::render_settings_list(&directory)),
        Method::SettingsGet => serde_json::from_value::<SharedSettingsSource>(val.clone())
            .ok()
            .map(|layer| ops::render_settings_source(&layer)),
        Method::ConfigGet => Some(render_config_value(val)),
        Method::SettingsEdit | Method::ConfigEdit => Some(titled_doc("Settings preview").with(
            note("Nothing saved. Review the changed fields before saving."),
        )),
        Method::ConfigCheck => serde_json::from_value::<WorkflowCheckView>(val.clone())
            .ok()
            .map(|r| render_config_check(&r))
            .or_else(|| Some(render_config_value(val))),
        Method::DaemonStatus => serde_json::from_value::<DaemonStatusView>(val.clone())
            .ok()
            .map(|s| render_daemon_status(&s)),
        Method::DaemonDiagnose => serde_json::from_value::<DiagnoseBundle>(val.clone())
            .ok()
            .map(|b| render_diagnose(&b)),
        Method::MigrationPlan => serde_json::from_value::<MigrationPlanView>(val.clone())
            .ok()
            .map(|p| render_migration_plan(&p)),
        Method::MigrationApply => serde_json::from_value::<MigrationApplyResult>(val.clone())
            .ok()
            .map(|r| render_migration_apply(&r)),
        Method::BoxRun => serde_json::from_value::<BoxRunResult>(val.clone())
            .ok()
            .map(|r| render_box_run(&r)),
        Method::TokenCreate => serde_json::from_value::<TokenCreatedView>(val.clone())
            .ok()
            .map(|t| render_token_created(&t)),
        Method::TokenList => serde_json::from_value::<Page<TokenView>>(val.clone())
            .ok()
            .map(|p| render_token_list(&p.items)),
        Method::ScheduleList => serde_json::from_value::<Page<ScheduleEntry>>(val.clone())
            .ok()
            .map(|p| render_schedule_list(&p.items)),
        Method::ScheduleSet => serde_json::from_value::<ScheduleEntry>(val.clone())
            .ok()
            .map(|e| render_schedule_entry(&e)),
        Method::ScheduleFire => serde_json::from_value::<ScheduleFireResult>(val.clone())
            .ok()
            .map(|r| render_schedule_fire(&r)),
        Method::EventsSince => serde_json::from_value::<EventsSincePage>(val.clone())
            .ok()
            .map(|p| render_public_events(&p)),
        Method::WebhookList => serde_json::from_value::<Page<WebhookEntry>>(val.clone())
            .ok()
            .map(|p| render_webhook_list(&p.items)),
        Method::WebhookSet => serde_json::from_value::<WebhookEntry>(val.clone())
            .ok()
            .map(|e| render_webhook_entry(&e)),
        Method::BridgeList => serde_json::from_value::<BridgeListResult>(val.clone())
            .ok()
            .map(|known| render_bridge_list(&known.items, &[])),
        Method::IdentityLink => serde_json::from_value::<AccountLink>(val.clone())
            .ok()
            .map(|link| render_account_link(&link)),
        Method::IdentityList => serde_json::from_value::<IdentityListResult>(val.clone())
            .ok()
            .map(|links| render_account_links(&links.items)),
        Method::PolicyStatus | Method::PolicySave => {
            serde_json::from_value::<PolicyStatusView>(val.clone())
                .ok()
                .map(|p| render_policy_status(&p))
        }
        Method::AuditExport => serde_json::from_value::<AuditExportPage>(val.clone())
            .ok()
            .map(|p| render_audit_export(&p)),
        Method::WorkspaceList => serde_json::from_value::<WorkspaceListResult>(val.clone())
            .ok()
            .map(|res| render_workspace_list(&res)),
        Method::WorkspaceEnabled => serde_json::from_value::<bool>(val.clone())
            .ok()
            .map(render_workspace_enabled),
        Method::WorkspaceSave => serde_json::from_value::<Workspace>(val.clone())
            .ok()
            .map(|ws| render_workspace(&ws)),
        Method::WorkspaceRemove => serde_json::from_value::<AckResult>(val.clone())
            .ok()
            .map(|a| render_ack(ack_heading(method), &a)),
        Method::WorkSubmit | Method::WorkRespond => serde_json::from_value::<WorkItem>(val.clone())
            .ok()
            .map(|item| render_work_item(&item)),
        Method::WorkList => serde_json::from_value::<Page<WorkItem>>(val.clone())
            .ok()
            .map(|p| render_work_list(&p.items)),
        Method::WorkspacePreview => serde_json::from_value::<ResolvedWorkspaceNames>(val.clone())
            .ok()
            .map(|w| render_workspace_preview(&w)),
        Method::WorkspaceWorkflows => {
            serde_json::from_value::<WorkspaceWorkflowsResult>(val.clone())
                .ok()
                .map(|res| render_workspace_workflows(&res))
        }
        Method::WorkDiagnose => serde_json::from_value::<WorkDiagnoseResult>(val.clone())
            .ok()
            .map(|res| render_work_diagnose(&res)),
        Method::KnowledgeSources => serde_json::from_value::<KnowledgeSourcesResult>(val.clone())
            .ok()
            .map(|k| render_knowledge_sources(&k)),
        Method::KnowledgeResolve => serde_json::from_value::<KnowledgeResolveResult>(val.clone())
            .ok()
            .map(|k| render_knowledge_resolve(&k)),
        Method::KnowledgeSearch => serde_json::from_value::<KnowledgeSearchResult>(val.clone())
            .ok()
            .map(|k| render_knowledge_search(&k)),
        Method::KnowledgeGet => serde_json::from_value::<KnowledgeGetResult>(val.clone())
            .ok()
            .map(|k| render_knowledge_get(&k)),
        Method::KnowledgeSync => serde_json::from_value::<KnowledgeSyncResult>(val.clone())
            .ok()
            .map(|k| render_knowledge_sync(&k)),
        Method::IngestionSubmit => serde_json::from_value::<IngestionSubmitResult>(val.clone())
            .ok()
            .map(|r| render_ingestion_submit(&r)),
        Method::AdoptionStatus | Method::AdoptionPromote => {
            serde_json::from_value::<AdoptionStatusView>(val.clone())
                .ok()
                .map(|a| render_adoption_status(&a))
        }
        Method::MetricsSummary => serde_json::from_value::<MetricsSummaryView>(val.clone())
            .ok()
            .map(|m| render_metrics_summary(&m)),
        Method::MetricsFlaky => serde_json::from_value::<MetricsFlakyResult>(val.clone())
            .ok()
            .map(|m| render_metrics_flaky(&m)),
        Method::MetricsExport => serde_json::from_value::<MetricsExportResult>(val.clone())
            .ok()
            .map(|m| render_metrics_export(&m)),
        Method::LearningSignals => serde_json::from_value::<LearningSignalsResult>(val.clone())
            .ok()
            .map(|l| render_learning_signals(&l)),
        Method::LearningProposals => serde_json::from_value::<LearningProposalsResult>(val.clone())
            .ok()
            .map(|l| render_learning_proposals(&l)),
        Method::LearningDismiss => serde_json::from_value::<LearningProposal>(val.clone())
            .ok()
            .map(|p| render_learning_proposal(&p)),
        Method::LearningTrigger => serde_json::from_value::<LearningTriggerResult>(val.clone())
            .ok()
            .map(|r| render_learning_trigger(&r)),
        Method::MergeQueueStatus => serde_json::from_value::<MergeQueueStatusView>(val.clone())
            .ok()
            .map(|s| render_merge_queue_status(&s)),
        Method::MergeQueueEnqueue
        | Method::MergeQueuePause
        | Method::MergeQueueResume
        | Method::MergeQueueEvict => serde_json::from_value::<MergeQueueItem>(val.clone())
            .ok()
            .map(|i| render_merge_queue_item(&i)),
        Method::MergeQueueVerify => serde_json::from_value::<MergeQueueVerifyResult>(val.clone())
            .ok()
            .map(|v| render_merge_queue_verify(&v)),
        Method::InitiativeDefine
        | Method::InitiativeStart
        | Method::InitiativeGet
        | Method::InitiativePause
        | Method::InitiativeResume => serde_json::from_value::<InitiativeView>(val.clone())
            .ok()
            .map(|i| render_initiative(&i)),
        Method::InitiativeCheck => serde_json::from_value::<InitiativeCheckResult>(val.clone())
            .ok()
            .map(|c| render_initiative_check(&c)),
        Method::InitiativeList => serde_json::from_value::<InitiativeListResult>(val.clone())
            .ok()
            .map(|l| render_initiative_list(&l)),
        Method::InitiativeAbort => serde_json::from_value::<InitiativeAbortResult>(val.clone())
            .ok()
            .map(|a| render_initiative_abort(&a)),
        Method::DeploymentStatus => serde_json::from_value::<DeploymentStatusResult>(val.clone())
            .ok()
            .map(|d| render_deployment_status(&d)),
    }
}

fn ack_heading(method: Method) -> &'static str {
    match method {
        Method::ProjectInit => "Project initialized",
        Method::ProjectAdd => "Project added",
        Method::ProjectRemove => "Project removed",
        Method::OrganizationRemove => "Organization removed",
        Method::TeamRemove => "Team removed",
        Method::WorkspaceRemove => "Workspace removed",
        Method::DecisionMarkOpened => "Review place recorded",
        Method::SessionSteer => "Message queued",
        Method::SessionInterrupt => "Interrupt sent",
        Method::PackAdd => "Pack installed",
        Method::PackUpdate => "Pack updated",
        Method::PackRemove => "Pack removed",
        Method::PackAudit => "Pack audit",
        Method::PackNew => "Pack scaffolded",
        Method::SettingsSave => "Shared defaults saved",
        Method::ConfigSave => "Configuration saved",
        Method::DaemonRestart => "Daemon restarting",
        Method::DaemonStop => "Daemon stopping",
        Method::DaemonGc => "Garbage collection",
        Method::DaemonRebuild => "Projections rebuilt",
        Method::DaemonBackup => "Backup created",
        Method::TokenRevoke => "Token revoked",
        Method::ScheduleRemove => "Schedule removed",
        Method::EventsAck => "Cursor acknowledged",
        Method::WebhookRemove => "Webhook removed",
        Method::BridgeForget => "Bridge forgotten",
        Method::IdentityUnlink => "Account unlinked",
        Method::LearningPurgeRun => "Run signals purged",
        Method::LearningPurgeActor => "Actor signals purged",
        _ => "Done",
    }
}

/// Renders a standard [`AckResult`] headline with optional detail text.
#[must_use]
pub fn render_ack(label: &str, ack: &AckResult) -> Document {
    let (tone, icon, status) = if ack.ok {
        (Tone::Success, Some(IconKind::Check), "ok")
    } else {
        (Tone::Danger, Some(IconKind::Danger), "failed")
    };
    let mut doc = headline_doc(tone, icon, label, status);
    if let Some(detail) = &ack.detail {
        if !detail.is_empty() {
            doc = doc.with(kv_block(vec![kv_code("detail", detail)]));
        }
    }
    doc
}

pub(super) fn render_generic_value(title: &str, val: &Value) -> Document {
    let mut doc = titled_doc(title);
    match val {
        Value::Object(map) => {
            if map.is_empty() {
                return doc.with(prose("Empty response."));
            }
            let rows = map.iter().map(|(k, v)| kv(k, compact_scalar(v))).collect();
            doc.with(kv_block(rows))
        }
        Value::Array(items) => {
            if items.is_empty() {
                return doc.with(prose("No items."));
            }
            for item in items {
                doc = doc.with(note(compact_scalar(item)));
            }
            doc
        }
        other => doc.with(prose(compact_scalar(other))),
    }
}

fn compact_scalar(val: &Value) -> String {
    match val {
        Value::Null => "none".to_string(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(a) => counted(a.len(), "item", "items"),
        Value::Object(o) => counted(o.len(), "field", "fields"),
    }
}

pub(crate) fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.replace(['\n', '\r'], " ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}
