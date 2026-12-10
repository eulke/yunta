//! Surco [`Doc`] builders for protocol method responses across projects,
//! configuration, schedules, webhooks, tokens, policy, audit, knowledge,
//! ingestion, metrics, learning, merge queue, initiatives, and deployments.

use std::collections::BTreeMap;

use serde_json::Value;
use surco_core::components::{
    Cell, Code, Column, Fields, Fix, Heading, Headline, Holds, Note as SurcoNote, Problem, Prose,
    Row, Section, Severity, Table,
};
use surco_core::{Doc, Line, Mark, Tone};
use yunta_domain::cluster::DeploymentOutcome;
use yunta_domain::config::{AskPolicy, Config, LoadsPolicy, ReadMode};
use yunta_domain::document::Receipt;
use yunta_domain::event::Event;
use yunta_domain::ingestion::AdoptionLevel;
use yunta_domain::initiative::{InitiativeStageStatus, InitiativeState, InitiativeView};
use yunta_domain::knowledge::{KnowledgeMode, KnowledgeSourceKind};
use yunta_domain::learning::{LearningProposal, LearningProposalStatus, LearningSignalKind};
use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueMode};
use yunta_domain::metrics::MetricsSummaryView;
use yunta_domain::naming::ResolvedWorkspaceNames;
use yunta_protocol::methods::{
    AckResult, AdoptionStatusView, AuditExportPage, BoxRunResult, DeploymentStatusResult,
    DiagnoseBundle, EventsSincePage, IngestionSubmitResult, InitiativeAbortResult,
    InitiativeCheckResult, InitiativeListResult, KnowledgeGetResult, KnowledgeResolveResult,
    KnowledgeSearchResult, KnowledgeSourcesResult, KnowledgeSyncResult, LearningProposalsResult,
    LearningSignalsResult, LearningTriggerResult, MergeQueueStatusView, MergeQueueVerifyResult,
    Method, MetricsExportResult, MetricsFlakyResult, PolicyStatusView, Role, ScheduleCatchup,
    ScheduleEntry, ScheduleFireResult, ScheduleOverlap, TokenCreatedView, TokenPurpose, TokenView,
    WebhookEntry, WorkflowSaveResult,
};
use yunta_protocol::views::{
    DaemonStatusView, DecisionSummaryView, DecisionView, PackSummary, Page, PreflightReport,
    ProviderStatusView, RunView, StatsView, VerifyReport, WorkflowCheckView, WorkflowGraphView,
    WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};

use crate::plan::render_decision;
use crate::views::{
    decision_kind_label, render_config_check, render_daemon_status, render_pack_list,
    render_preflight, render_provider_list, render_receipt, render_run_list, render_run_status,
    render_stats, render_verify, render_workflow_check, render_workflow_graph,
    render_workflow_list, render_workflow_show,
};

/// Maximum characters shown per snippet cell in search or event tables.
const SNIPPET_PREVIEW_LIMIT: usize = 96;

/// Maximum log lines displayed inline in a diagnostic bundle view.
const DIAGNOSE_LOG_PREVIEW_LINES: usize = 20;

/// Basis points divisor (`100.00% = 10_000 bps`) used when formatting rates.
const BASIS_POINTS_DIVISOR: f64 = 100.0;

/// Renders the protocol result JSON of any non-internal [`Method`] as a Surco
/// [`Doc`], guaranteeing aligned human output instead of raw JSON dumps.
#[must_use]
pub fn render_method_result(method: Method, val: &Value) -> Option<Doc> {
    if method.is_internal() {
        return None;
    }
    let doc = match method {
        Method::Initialize
        | Method::Subscribe
        | Method::Unsubscribe
        | Method::WorkerRegister
        | Method::WorkerClaim
        | Method::WorkerAppendEvents
        | Method::WorkerRelease => return None,

        Method::RunGet
        | Method::RunStart
        | Method::RunStop
        | Method::RunResume
        | Method::RunGrant
        | Method::RunClose
        | Method::RunSync
        | Method::DecisionResolve => serde_json::from_value::<RunView>(val.clone())
            .ok()
            .map(|r| render_run_status(&r)),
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
        Method::DecisionList => serde_json::from_value::<Page<DecisionSummaryView>>(val.clone())
            .ok()
            .map(|p| render_decision_list(&p.items)),
        Method::DecisionGet | Method::DecisionNote => {
            serde_json::from_value::<DecisionView>(val.clone())
                .ok()
                .map(|d| render_decision(&d))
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
        Method::DocumentShape => Some(render_document_shape(val)),
        Method::ProjectList => serde_json::from_value::<Page<String>>(val.clone())
            .ok()
            .map(|p| render_project_list(&p.items)),
        Method::ProjectInit
        | Method::ProjectAdd
        | Method::ProjectRemove
        | Method::ProjectGet
        | Method::SessionSteer
        | Method::SessionInterrupt
        | Method::PackAdd
        | Method::PackUpdate
        | Method::PackRemove
        | Method::PackAudit
        | Method::PackNew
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
        Method::ProviderModels => {
            serde_json::from_value::<BTreeMap<String, Vec<String>>>(val.clone())
                .ok()
                .map(|m| render_provider_models(&m))
        }
        Method::ConfigGet => Some(render_config_value(val)),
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
        Method::PolicyStatus | Method::PolicySave => {
            serde_json::from_value::<PolicyStatusView>(val.clone())
                .ok()
                .map(|p| render_policy_status(&p))
        }
        Method::AuditExport => serde_json::from_value::<AuditExportPage>(val.clone())
            .ok()
            .map(|p| render_audit_export(&p)),
        Method::WorkspacePreview => serde_json::from_value::<ResolvedWorkspaceNames>(val.clone())
            .ok()
            .map(|w| render_workspace_preview(&w)),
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
    };

    Some(doc.unwrap_or_else(|| render_generic_value(method.name(), val)))
}

fn ack_heading(method: Method) -> &'static str {
    match method {
        Method::ProjectInit => "Project initialized",
        Method::ProjectAdd => "Project added",
        Method::ProjectRemove => "Project removed",
        Method::ProjectGet => "Project",
        Method::SessionSteer => "Message queued",
        Method::SessionInterrupt => "Interrupt sent",
        Method::PackAdd => "Pack installed",
        Method::PackUpdate => "Pack updated",
        Method::PackRemove => "Pack removed",
        Method::PackAudit => "Pack audit",
        Method::PackNew => "Pack scaffolded",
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
        Method::LearningPurgeRun => "Run signals purged",
        Method::LearningPurgeActor => "Actor signals purged",
        _ => "Done",
    }
}

/// Renders a standard [`AckResult`] headline with optional detail text.
#[must_use]
pub fn render_ack(label: &str, ack: &AckResult) -> Doc {
    let mark = if ack.ok { Mark::Done } else { Mark::Failed };
    let status = if ack.ok { "ok" } else { "failed" };
    let mut doc = Doc::new().with(Headline::new(mark, label, status));
    if let Some(detail) = &ack.detail {
        if !detail.is_empty() {
            doc = doc.with(Fields::new().push_literal("detail", detail));
        }
    }
    doc
}

/// Renders registered projects (`yunta project list`).
#[must_use]
pub fn render_project_list(items: &[String]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No projects registered."));
    }
    let mut table = Table::new(vec![
        Column::new("Project", Holds::Id),
        Column::new("Path", Holds::Rest),
    ]);
    for item in items {
        let (name, path) = item.split_once('=').unwrap_or((item.as_str(), ""));
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, name),
            Cell::plain(path),
        ]));
    }
    Doc::new().with(Heading::new("Projects")).with(table)
}

/// Renders `workflow.save` result (`yunta new`).
#[must_use]
pub fn render_workflow_save(res: &WorkflowSaveResult) -> Doc {
    Doc::new()
        .with(Headline::new(Mark::Done, "Workflow saved", &res.name))
        .with(
            Fields::new()
                .push_literal("workflow", &res.name)
                .push_if("layer", workflow_place_label(&res.place))
                .push_literal("revision", &res.revision),
        )
}

/// Renders `document.shape` (`yunta schema`).
#[must_use]
pub fn render_document_shape(val: &Value) -> Doc {
    let doc = Doc::new().with(Heading::new("Document schemas"));
    if let Some(obj) = val.as_object() {
        if obj.contains_key("$schema")
            || obj.contains_key("properties")
            || obj.contains_key("title")
        {
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Document");
            let mut fields = Fields::new().push_if("title", title);
            if let Some(desc) = obj.get("description").and_then(Value::as_str) {
                fields = fields.push_if("description", desc);
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                let keys: Vec<&str> = props.keys().map(String::as_str).collect();
                fields = fields.push_if("fields", keys.join(", "));
            }
            if let Some(req) = obj.get("required").and_then(Value::as_array) {
                let names: Vec<&str> = req.iter().filter_map(Value::as_str).collect();
                if !names.is_empty() {
                    fields = fields.push_if("required", names.join(", "));
                }
            }
            return doc.with(fields);
        }
        let mut table = Table::new(vec![
            Column::new("Document", Holds::Id),
            Column::new("Fields", Holds::Figure),
            Column::new("Title", Holds::Prose),
        ]);
        for (name, schema) in obj {
            let title = schema
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(name.as_str());
            let prop_count = schema
                .get("properties")
                .and_then(Value::as_object)
                .map_or(0, serde_json::Map::len);
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, name),
                Cell::plain(prop_count.to_string()),
                Cell::plain(title),
            ]));
        }
        return doc.with(table);
    }
    doc.with(Prose::new("No document schemas available."))
}

/// Renders raw run event log rows (`yunta events <run>`).
#[must_use]
pub fn render_run_events(events: &[Event]) -> Doc {
    if events.is_empty() {
        return Doc::new().with(Prose::new("No events recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Seq", Holds::Figure),
        Column::new("Event", Holds::Words),
        Column::new("Actor", Holds::Words),
        Column::new("At", Holds::Rest),
    ]);
    for ev in events {
        table = table.row(Row::new(vec![
            Cell::plain(ev.seq.get().to_string()),
            Cell::toned(Tone::Strong, ev.body.kind_name()),
            Cell::plain(ev.actor.id.as_str()),
            Cell::toned(Tone::Muted, ev.at.as_millis().to_string()),
        ]));
    }
    Doc::new().with(Heading::new("Run events")).with(table)
}

/// Renders open or closed decisions for a run (`decision.list`).
#[must_use]
pub fn render_decision_list(items: &[DecisionSummaryView]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No decisions recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Decision", Holds::Id),
        Column::new("Kind", Holds::Words),
        Column::new("Node", Holds::Words),
        Column::new("State", Holds::State),
        Column::new("Notes", Holds::Figure),
    ]);
    for d in items {
        let (mark, state, tone) = if d.open {
            (Mark::NeedsYou, "open".to_string(), Tone::Caution)
        } else {
            let opt = d
                .resolved_option
                .as_ref()
                .map(|o| format!("resolved ({})", o.as_str()))
                .unwrap_or_else(|| "resolved".to_string());
            (Mark::Done, opt, Tone::Done)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, d.id.as_str()),
                Cell::plain(decision_kind_label(d.kind)),
                Cell::plain(d.node.as_str()),
                Cell::toned(tone, state),
                Cell::plain(d.note_count.to_string()),
            ],
        ));
    }
    Doc::new().with(Heading::new("Decisions")).with(table)
}

/// Renders provider model catalogs (`yunta provider models`).
#[must_use]
pub fn render_provider_models(models: &BTreeMap<String, Vec<String>>) -> Doc {
    if models.is_empty() {
        return Doc::new().with(Prose::new("No provider models registered."));
    }
    let mut fields = Fields::new();
    for (provider, list) in models {
        fields = fields.push_if(provider, list.join(", "));
    }
    Doc::new()
        .with(Heading::new("Provider models"))
        .with(fields)
}

/// Renders resolved configuration (`yunta config show`).
#[must_use]
pub fn render_config_value(val: &Value) -> Doc {
    let Ok(cfg) = serde_json::from_value::<Config>(val.clone()) else {
        return render_generic_value("Configuration", val);
    };
    let mut doc = Doc::new().with(Heading::new("Configuration"));
    let summary = Fields::new()
        .push_if("base", &cfg.project_base)
        .push_if("ask", ask_policy_label(cfg.default_ask))
        .push_if("loads", loads_policy_label(cfg.default_loads))
        .push_if("read mode", read_mode_label(cfg.permissions.read_mode))
        .push_if(
            "run token cap",
            cfg.limits.weighted_tokens_per_run.to_string(),
        )
        .push_if(
            "session token cap",
            cfg.limits.weighted_tokens_per_session.to_string(),
        )
        .push_if("parallel runs", cfg.limits.parallel_runs.to_string())
        .push_if(
            "parallel sessions",
            cfg.limits.parallel_sessions.to_string(),
        );
    doc = doc.with(summary);

    if !cfg.runners.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Runner", Holds::Id),
            Column::new("Provider", Holds::Words),
            Column::new("Model", Holds::Words),
            Column::new("Effort", Holds::Rest),
        ]);
        for (name, runner) in &cfg.runners {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, name.as_str()),
                Cell::plain(runner.provider.as_str()),
                Cell::plain(&runner.model),
                Cell::toned(Tone::Muted, runner.effort.as_deref().unwrap_or("default")),
            ]));
        }
        doc = doc.with(Section::new(Line::new().push(Tone::Strong, "Runners")).with(table));
    }

    if !cfg.commands.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Command", Holds::Id),
            Column::new("Shell", Holds::Prose),
        ]);
        for (name, spec) in &cfg.commands {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, name.as_str()),
                Cell::plain(&spec.cmd),
            ]));
        }
        doc = doc.with(Section::new(Line::new().push(Tone::Strong, "Commands")).with(table));
    }

    if !cfg.network_hosts.is_empty() {
        doc = doc.with(Fields::new().push_if("network hosts", cfg.network_hosts.join(", ")));
    }

    doc
}

/// Renders a diagnostic bundle (`yunta diagnose`).
#[must_use]
pub fn render_diagnose(bundle: &DiagnoseBundle) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Diagnostic bundle")).with(
        Fields::new()
            .push_if("version", &bundle.version)
            .push_if("sandbox", &bundle.sandbox_backend)
            .push_if("log lines", bundle.daemon_log_tail.len().to_string())
            .push_if("run events", bundle.run_event_kinds.len().to_string()),
    );
    if !bundle.config_redacted.trim().is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Redacted configuration"))
                .with(Code::whole("config.yaml", None, &bundle.config_redacted)),
        );
    }
    if !bundle.daemon_log_tail.is_empty() {
        let start = bundle
            .daemon_log_tail
            .len()
            .saturating_sub(DIAGNOSE_LOG_PREVIEW_LINES);
        let tail = bundle
            .daemon_log_tail
            .get(start..)
            .unwrap_or(&[])
            .join("\n");
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Daemon log tail")).with(Code::whole(
                "daemon.log",
                None,
                &tail,
            )),
        );
    }
    doc
}

/// Renders confined `yunta doctor --box` command output (`box.run`).
#[must_use]
pub fn render_box_run(res: &BoxRunResult) -> Doc {
    let ok = res.exit_code == Some(0);
    let exit_text = res
        .exit_code
        .map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
    let mut doc = Doc::new()
        .with(Headline::new(
            if ok { Mark::Done } else { Mark::Failed },
            "Box execution",
            &exit_text,
        ))
        .with(Fields::new().push_if("sandbox", &res.backend));
    if !res.stdout.is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Stdout")).with(Code::whole(
                "stdout",
                None,
                res.stdout.trim_end(),
            )),
        );
    }
    if !res.stderr.is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Caution, "Stderr")).with(Code::whole(
                "stderr",
                None,
                res.stderr.trim_end(),
            )),
        );
    }
    doc
}

/// Renders one-time created token output (`yunta token create`).
#[must_use]
pub fn render_token_created(created: &TokenCreatedView) -> Doc {
    let mut fields = Fields::new()
        .push_literal("id", &created.meta.id)
        .push_literal("name", &created.meta.name)
        .push_if("role", role_label(created.meta.role))
        .push_if("purpose", token_purpose_label(created.meta.purpose))
        .push_literal("token", &created.token);
    if let Some(proj) = &created.meta.project {
        fields = fields.push_if("project", proj);
    }
    Doc::new()
        .with(Headline::new(
            Mark::Done,
            "Token created",
            &created.meta.name,
        ))
        .with(fields)
        .with(SurcoNote::new(
            "Store this bearer token now; it is shown only once.",
        ))
}

/// Renders active and revoked access tokens (`yunta token list`).
#[must_use]
pub fn render_token_list(items: &[TokenView]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No tokens registered."));
    }
    let mut table = Table::new(vec![
        Column::new("Id", Holds::Id),
        Column::new("Name", Holds::Words),
        Column::new("Role", Holds::Words),
        Column::new("Purpose", Holds::Words),
        Column::new("State", Holds::State),
    ]);
    for t in items {
        let (mark, state, tone) = if t.revoked {
            (Mark::Failed, "revoked", Tone::Failed)
        } else {
            (Mark::Done, "active", Tone::Done)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, &t.id),
                Cell::plain(&t.name),
                Cell::plain(role_label(t.role)),
                Cell::plain(token_purpose_label(t.purpose)),
                Cell::toned(tone, state),
            ],
        ));
    }
    Doc::new().with(Heading::new("Tokens")).with(table)
}

/// Renders configured schedules (`yunta schedule list`).
#[must_use]
pub fn render_schedule_list(items: &[ScheduleEntry]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No schedules configured."));
    }
    let mut table = Table::new(vec![
        Column::new("Schedule", Holds::Id),
        Column::new("Workflow", Holds::Words),
        Column::new("Cron", Holds::Words),
        Column::new("Overlap", Holds::Words),
        Column::new("Catchup", Holds::Words),
    ]);
    for s in items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &s.name),
            Cell::plain(&s.workflow),
            Cell::plain(&s.cron),
            Cell::plain(schedule_overlap_label(s.overlap)),
            Cell::plain(schedule_catchup_label(s.catchup)),
        ]));
    }
    Doc::new().with(Heading::new("Schedules")).with(table)
}

/// Renders a single schedule entry (`yunta schedule set`).
#[must_use]
pub fn render_schedule_entry(entry: &ScheduleEntry) -> Doc {
    Doc::new()
        .with(Headline::new(Mark::Done, "Schedule saved", &entry.name))
        .with(
            Fields::new()
                .push_literal("name", &entry.name)
                .push_if("workflow", &entry.workflow)
                .push_literal("cron", &entry.cron)
                .push_if("overlap", schedule_overlap_label(entry.overlap))
                .push_if("catchup", schedule_catchup_label(entry.catchup)),
        )
}

/// Renders a manual schedule firing result (`yunta schedule fire`).
#[must_use]
pub fn render_schedule_fire(res: &ScheduleFireResult) -> Doc {
    let mut fields = Fields::new().push_if("fired", if res.fired { "yes" } else { "no" });
    if let Some(run_id) = &res.run_id {
        fields = fields.push_literal("run", run_id.as_str());
    }
    if let Some(reason) = &res.skipped_reason {
        fields = fields.push_if("skipped", reason);
    }
    Doc::new()
        .with(Headline::new(
            if res.fired { Mark::Done } else { Mark::Absent },
            "Schedule fire",
            if res.fired { "started" } else { "skipped" },
        ))
        .with(fields)
}

/// Renders outward public events (`yunta events --public`).
#[must_use]
pub fn render_public_events(page: &EventsSincePage) -> Doc {
    let doc = Doc::new()
        .with(Heading::new("Public events"))
        .with(Fields::new().push_if("next cursor", page.next_cursor.to_string()));
    if page.events.is_empty() {
        return doc.with(Prose::new("No public events available."));
    }
    let mut table = Table::new(vec![
        Column::new("Pos", Holds::Figure),
        Column::new("Kind", Holds::Words),
        Column::new("Run", Holds::Id),
    ]);
    for ev in &page.events {
        table = table.row(Row::new(vec![
            Cell::plain(ev.position.to_string()),
            Cell::toned(Tone::Strong, &ev.kind),
            Cell::plain(ev.run_id.as_str()),
        ]));
    }
    doc.with(table)
}

/// Renders configured webhooks (`yunta webhook list`).
#[must_use]
pub fn render_webhook_list(items: &[WebhookEntry]) -> Doc {
    if items.is_empty() {
        return Doc::new().with(Prose::new("No webhooks configured."));
    }
    let mut table = Table::new(vec![
        Column::new("Webhook", Holds::Id),
        Column::new("Failures", Holds::Figure),
        Column::new("URL", Holds::Rest),
    ]);
    for w in items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &w.name),
            Cell::plain(w.failed_deliveries.to_string()),
            Cell::plain(&w.url),
        ]));
    }
    Doc::new().with(Heading::new("Webhooks")).with(table)
}

/// Renders a single configured webhook (`yunta webhook set`).
#[must_use]
pub fn render_webhook_entry(entry: &WebhookEntry) -> Doc {
    Doc::new()
        .with(Headline::new(Mark::Done, "Webhook saved", &entry.name))
        .with(
            Fields::new()
                .push_literal("name", &entry.name)
                .push_literal("url", &entry.url)
                .push_if("failed deliveries", entry.failed_deliveries.to_string()),
        )
}

/// Renders active organization policy (`yunta policy status|save`).
#[must_use]
pub fn render_policy_status(view: &PolicyStatusView) -> Doc {
    let mut fields = Fields::new()
        .push_if("active", if view.active { "yes" } else { "no" })
        .push_if(
            "gateway",
            if view.gateway_enabled {
                "enabled"
            } else {
                "disabled"
            },
        )
        .push_if(
            "metrics allowed",
            if view.policy.metrics_allowed {
                "yes"
            } else {
                "no"
            },
        )
        .push_if(
            "learning allowed",
            if view.policy.learning_allowed {
                "yes"
            } else {
                "no"
            },
        )
        .push_if(
            "no self approval",
            if view.policy.no_self_approval {
                "yes"
            } else {
                "no"
            },
        );
    if let Some(key_id) = &view.key_id {
        fields = fields.push_literal("key id", key_id);
    }
    Doc::new()
        .with(Heading::new("Organization policy"))
        .with(fields)
}

/// Renders protocol audit records (`yunta audit export`).
#[must_use]
pub fn render_audit_export(page: &AuditExportPage) -> Doc {
    let doc = Doc::new()
        .with(Heading::new("Audit export"))
        .with(Fields::new().push_if("next seq", page.next_seq.to_string()));
    if page.records.is_empty() {
        return doc.with(Prose::new("No audit records found."));
    }
    let mut table = Table::new(vec![
        Column::new("Seq", Holds::Figure),
        Column::new("Actor", Holds::Words),
        Column::new("Role", Holds::Words),
        Column::new("Method", Holds::Id),
        Column::new("Result", Holds::State),
    ]);
    for r in &page.records {
        let (mark, state, tone) = if r.allowed {
            (Mark::Done, "allowed", Tone::Done)
        } else {
            (Mark::Failed, "denied", Tone::Failed)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::plain(r.seq.to_string()),
                Cell::plain(&r.actor_id),
                Cell::plain(role_label(r.role)),
                Cell::toned(Tone::Strong, &r.method),
                Cell::toned(tone, state),
            ],
        ));
    }
    doc.with(table)
}

/// Renders workspace naming preview (`yunta workspace preview`).
#[must_use]
pub fn render_workspace_preview(names: &ResolvedWorkspaceNames) -> Doc {
    let mut fields = Fields::new()
        .push_literal("branch", &names.branch_name)
        .push_literal("worktree", &names.worktree_rel_path)
        .push_if(
            "used fallback",
            if names.used_fallback { "yes" } else { "no" },
        )
        .push_if(
            "used tiebreaker",
            if names.used_tiebreaker { "yes" } else { "no" },
        );
    for (k, v) in &names.resolved_vars {
        fields = fields.push_if(format!("var {k}"), v);
    }
    Doc::new()
        .with(Heading::new("Workspace preview"))
        .with(fields)
}

/// Renders federated knowledge sources (`yunta knowledge sources`).
#[must_use]
pub fn render_knowledge_sources(res: &KnowledgeSourcesResult) -> Doc {
    if res.sources.is_empty() {
        return Doc::new().with(Prose::new("No knowledge sources configured."));
    }
    let mut table = Table::new(vec![
        Column::new("Source", Holds::Id),
        Column::new("Kind", Holds::Words),
        Column::new("Mode", Holds::Words),
        Column::new("Precedence", Holds::Figure),
        Column::new("Location", Holds::Rest),
    ]);
    for s in &res.sources {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &s.source_id),
            Cell::plain(knowledge_kind_label(s.kind)),
            Cell::plain(knowledge_mode_label(s.mode)),
            Cell::plain(s.precedence.to_string()),
            Cell::plain(&s.location),
        ]));
    }
    Doc::new()
        .with(Heading::new("Knowledge sources"))
        .with(table)
}

/// Renders compiled knowledge resolution (`yunta knowledge resolve`).
#[must_use]
pub fn render_knowledge_resolve(res: &KnowledgeResolveResult) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Resolved knowledge")).with(
        Fields::new()
            .push_if("pins", res.pins.len().to_string())
            .push_if("bytes", res.compiled.markdown.len().to_string())
            .push_if("documents", res.compiled.injected_docs.len().to_string()),
    );
    if !res.pins.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Source", Holds::Id),
            Column::new("Kind", Holds::Words),
            Column::new("Docs", Holds::Figure),
            Column::new("Pin", Holds::Rest),
        ]);
        for pin in &res.pins {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, &pin.source_id),
                Cell::plain(&pin.kind),
                Cell::plain(pin.doc_count.to_string()),
                Cell::plain(pin.pinned_sha.as_deref().unwrap_or("local")),
            ]));
        }
        doc = doc.with(table);
    }
    doc
}

/// Renders federated knowledge search hits (`yunta knowledge search`).
#[must_use]
pub fn render_knowledge_search(res: &KnowledgeSearchResult) -> Doc {
    if res.hits.is_empty() {
        return Doc::new().with(Prose::new("No matching knowledge documents found."));
    }
    let mut table = Table::new(vec![
        Column::new("Source", Holds::Words),
        Column::new("Path", Holds::Id),
        Column::new("Score", Holds::Figure),
        Column::new("Snippet", Holds::Prose),
    ]);
    for h in &res.hits {
        table = table.row(Row::new(vec![
            Cell::plain(&h.source_id),
            Cell::toned(Tone::Strong, &h.path),
            Cell::plain(h.score.to_string()),
            Cell::plain(truncate_preview(&h.snippet, SNIPPET_PREVIEW_LIMIT)),
        ]));
    }
    Doc::new().with(Heading::new("Knowledge hits")).with(table)
}

/// Renders one knowledge document slice (`yunta knowledge get`).
#[must_use]
pub fn render_knowledge_get(res: &KnowledgeGetResult) -> Doc {
    let mut fields = Fields::new()
        .push_literal("source", &res.source_id)
        .push_literal("path", &res.path)
        .push_if(
            "lines",
            format!("{}-{} of {}", res.start_line, res.end_line, res.total_lines),
        );
    if let Some(sha) = &res.pinned_sha {
        fields = fields.push_literal("pinned sha", sha);
    }
    Doc::new()
        .with(Heading::new(format!("{}:{}", res.source_id, res.path)))
        .with(fields)
        .with(Code::whole(&res.path, None, &res.content))
}

/// Renders knowledge mirror synchronization pins (`yunta knowledge sync`).
#[must_use]
pub fn render_knowledge_sync(res: &KnowledgeSyncResult) -> Doc {
    if res.synced.is_empty() {
        return Doc::new().with(Prose::new("No knowledge sources synchronized."));
    }
    let mut table = Table::new(vec![
        Column::new("Source", Holds::Id),
        Column::new("Kind", Holds::Words),
        Column::new("Docs", Holds::Figure),
        Column::new("Pin", Holds::Rest),
    ]);
    for pin in &res.synced {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &pin.source_id),
            Cell::plain(&pin.kind),
            Cell::plain(pin.doc_count.to_string()),
            Cell::plain(pin.pinned_sha.as_deref().unwrap_or("local")),
        ]));
    }
    Doc::new()
        .with(Heading::new("Synchronized knowledge"))
        .with(table)
}

/// Renders work-item ingestion outcome (`yunta ingest submit`).
#[must_use]
pub fn render_ingestion_submit(res: &IngestionSubmitResult) -> Doc {
    let mut fields = Fields::new()
        .push_if("accepted", if res.accepted { "yes" } else { "no" })
        .push_if("deduplicated", if res.deduplicated { "yes" } else { "no" })
        .push_if("occurrences", res.occurrence_count.to_string())
        .push_if(
            "untrusted gated",
            if res.gated_untrusted { "yes" } else { "no" },
        )
        .push_if("adoption level", adoption_level_label(res.effective_level));
    if let Some(run_id) = &res.run_id {
        fields = fields.push_literal("run", run_id.as_str());
    }
    Doc::new()
        .with(Headline::new(
            if res.accepted {
                Mark::Done
            } else {
                Mark::Absent
            },
            "Work item ingested",
            if res.deduplicated {
                "deduplicated"
            } else if res.accepted {
                "accepted"
            } else {
                "ignored"
            },
        ))
        .with(fields)
}

/// Renders gradual adoption status (`yunta adoption status|promote`).
#[must_use]
pub fn render_adoption_status(view: &AdoptionStatusView) -> Doc {
    Doc::new().with(Heading::new("Adoption status")).with(
        Fields::new()
            .push_literal("project", &view.project_id)
            .push_literal("pack", &view.pack_ref)
            .push_if("current", adoption_level_label(view.current_level))
            .push_if(
                "policy ceiling",
                adoption_level_label(view.policy_max_level),
            )
            .push_if("effective", adoption_level_label(view.effective_level)),
    )
}

/// Renders the four-quadrant metrics summary (`yunta metrics summary`).
#[must_use]
pub fn render_metrics_summary(view: &MetricsSummaryView) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Factory health metrics"));
    if let Some(f) = &view.flow {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Flow")).with(
                Fields::new()
                    .push_if("total runs", f.total_runs.to_string())
                    .push_if("running", f.running_runs.to_string())
                    .push_if("waiting", f.waiting_runs.to_string())
                    .push_if("finished", f.finished_runs.to_string())
                    .push_if("delivered", f.delivered_runs.to_string())
                    .push_if("median duration", format!("{} ms", f.median_duration_ms)),
            ),
        );
    }
    if let Some(q) = &view.quality_rework {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Quality and rework")).with(
                Fields::new()
                    .push_if("reroutes", q.total_reroutes.to_string())
                    .push_if("open findings", q.open_findings.to_string())
                    .push_if("quarantined flaky", q.quarantined_flaky_tests.to_string())
                    .push_if(
                        "clean delivery rate",
                        format!(
                            "{:.1}%",
                            f64::from(q.clean_delivery_rate_bps) / BASIS_POINTS_DIVISOR
                        ),
                    ),
            ),
        );
    }
    if let Some(h) = &view.harness_health {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Harness health")).with(
                Fields::new()
                    .push_if("confined runs", h.confined_runs.to_string())
                    .push_if("untrusted gated", h.untrusted_gated_runs.to_string())
                    .push_if("policy refusals", h.policy_refusals.to_string())
                    .push_if("engine faults", h.engine_faults.to_string()),
            ),
        );
    }
    if let Some(e) = &view.economics {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "Economics")).with(
                Fields::new()
                    .push_if("weighted tokens", e.total_weighted_tokens.to_string())
                    .push_if("cache read tokens", e.total_cache_read_tokens.to_string())
                    .push_if(
                        "avg tokens per run",
                        e.avg_weighted_tokens_per_run.to_string(),
                    )
                    .push_if(
                        "estimated cost",
                        format!(
                            "${:.2}",
                            e.estimated_cost_cents as f64 / BASIS_POINTS_DIVISOR
                        ),
                    ),
            ),
        );
    }
    if view.flow.is_none()
        && view.quality_rework.is_none()
        && view.harness_health.is_none()
        && view.economics.is_none()
    {
        doc = doc.with(Prose::new("All metric quadrants are hidden by policy."));
    }
    doc
}

/// Renders flaky test observations (`yunta metrics flaky`).
#[must_use]
pub fn render_metrics_flaky(res: &MetricsFlakyResult) -> Doc {
    if res.tests.is_empty() {
        return Doc::new().with(Prose::new("No flaky tests recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Test", Holds::Id),
        Column::new("Project", Holds::Words),
        Column::new("Failures", Holds::Figure),
        Column::new("Runs", Holds::Figure),
        Column::new("Rate", Holds::Figure),
        Column::new("State", Holds::State),
    ]);
    for t in &res.tests {
        let (mark, state, tone) = if t.quarantined {
            (Mark::NeedsYou, "quarantined", Tone::Caution)
        } else {
            (Mark::Absent, "observed", Tone::Muted)
        };
        table = table.row(Row::marked(
            mark,
            vec![
                Cell::toned(Tone::Strong, &t.test_id),
                Cell::plain(&t.project_id),
                Cell::plain(t.failures.to_string()),
                Cell::plain(t.total_runs.to_string()),
                Cell::plain(format!(
                    "{:.1}%",
                    f64::from(t.failure_rate_bps) / BASIS_POINTS_DIVISOR
                )),
                Cell::toned(tone, state),
            ],
        ));
    }
    Doc::new().with(Heading::new("Flaky tests")).with(table)
}

/// Renders Prometheus export plus summary (`yunta metrics export`).
#[must_use]
pub fn render_metrics_export(res: &MetricsExportResult) -> Doc {
    let mut doc = render_metrics_summary(&res.summary);
    if !res.prometheus.trim().is_empty() {
        doc = doc.with(
            Section::new(Line::new().push(Tone::Strong, "OpenMetrics exposition"))
                .with(Code::whole("metrics.prom", None, res.prometheus.trim_end())),
        );
    }
    doc
}

/// Renders continuous learning signals and clusters (`yunta learning signals`).
#[must_use]
pub fn render_learning_signals(res: &LearningSignalsResult) -> Doc {
    let mut doc = Doc::new().with(Heading::new("Learning signals")).with(
        Fields::new()
            .push_if("signals", res.signals.len().to_string())
            .push_if("clusters", res.clusters.len().to_string()),
    );
    if !res.signals.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Seq", Holds::Figure),
            Column::new("Kind", Holds::Words),
            Column::new("Area", Holds::Words),
            Column::new("Run", Holds::Id),
        ]);
        for s in &res.signals {
            table = table.row(Row::new(vec![
                Cell::plain(s.signal_seq.to_string()),
                Cell::toned(Tone::Strong, learning_signal_label(s.kind)),
                Cell::plain(&s.area),
                Cell::plain(&s.run_id),
            ]));
        }
        doc = doc.with(table);
    }
    doc
}

/// Renders learning Draft PR proposals (`yunta learning proposals`).
#[must_use]
pub fn render_learning_proposals(res: &LearningProposalsResult) -> Doc {
    if res.proposals.is_empty() {
        return Doc::new().with(Prose::new("No learning proposals recorded."));
    }
    let mut table = Table::new(vec![
        Column::new("Proposal", Holds::Id),
        Column::new("Status", Holds::State),
        Column::new("Target", Holds::Words),
        Column::new("Title", Holds::Prose),
    ]);
    for p in &res.proposals {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &p.proposal_id),
            Cell::plain(learning_proposal_status_label(p.status)),
            Cell::plain(format!("{}:{}", p.target_source_id, p.target_path)),
            Cell::plain(&p.title),
        ]));
    }
    Doc::new()
        .with(Heading::new("Learning proposals"))
        .with(table)
}

/// Renders a single learning proposal (`yunta learning dismiss`).
#[must_use]
pub fn render_learning_proposal(p: &LearningProposal) -> Doc {
    let mut fields = Fields::new()
        .push_literal("proposal", &p.proposal_id)
        .push_if("status", learning_proposal_status_label(p.status))
        .push_literal(
            "target",
            format!("{}:{}", p.target_source_id, p.target_path),
        )
        .push_if("title", &p.title)
        .push_if("summary", &p.summary);
    if let Some(url) = &p.pr_url {
        fields = fields.push_literal("pull request", url);
    }
    Doc::new()
        .with(Heading::new("Learning proposal"))
        .with(fields)
}

/// Renders a manual learning cycle trigger (`yunta learning trigger`).
#[must_use]
pub fn render_learning_trigger(res: &LearningTriggerResult) -> Doc {
    Doc::new().with(Heading::new("Learning cycle")).with(
        Fields::new()
            .push_if("clusters considered", res.clusters_considered.to_string())
            .push_if("proposals opened", res.proposals_opened.len().to_string())
            .push_if("skipped cooldown", res.skipped_cooldown.to_string()),
    )
}

/// Renders the PR-only merge queue (`yunta merge-queue status`).
#[must_use]
pub fn render_merge_queue_status(view: &MergeQueueStatusView) -> Doc {
    let doc = Doc::new().with(Heading::new("Merge queue")).with(
        Fields::new()
            .push_if("mode", merge_queue_mode_label(view.mode))
            .push_if("paused", if view.paused { "yes" } else { "no" })
            .push_if("items", view.items.len().to_string()),
    );
    if view.items.is_empty() {
        return doc.with(Prose::new("Merge queue is empty."));
    }
    let mut table = Table::new(vec![
        Column::new("Item", Holds::Id),
        Column::new("PR", Holds::Figure),
        Column::new("State", Holds::State),
        Column::new("Branch", Holds::Rest),
    ]);
    for item in &view.items {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &item.item_id),
            Cell::plain(format!("#{}", item.pr_number)),
            Cell::plain(item.state.as_str()),
            Cell::plain(format!("{} -> {}", item.branch_name, item.target_branch)),
        ]));
    }
    doc.with(table)
}

/// Renders one merge queue item (`enqueue`, `pause`, `resume`, `evict`).
#[must_use]
pub fn render_merge_queue_item(item: &MergeQueueItem) -> Doc {
    let mut fields = Fields::new()
        .push_literal("item", &item.item_id)
        .push_literal("project", &item.project_id)
        .push_if("pull request", format!("#{}", item.pr_number))
        .push_literal("run", &item.run_id)
        .push_literal("branch", &item.branch_name)
        .push_literal("target", &item.target_branch)
        .push_if("state", item.state.as_str())
        .push_if("repairs", item.repair_count.to_string());
    if let Some(sha) = &item.merge_sha {
        fields = fields.push_literal("merge sha", sha);
    }
    Doc::new()
        .with(Heading::new("Merge queue item"))
        .with(fields)
}

/// Renders merge queue rejudgment receipt verification (`yunta verify --queue-item`).
#[must_use]
pub fn render_merge_queue_verify(res: &MergeQueueVerifyResult) -> Doc {
    let mut fields = Fields::new()
        .push_literal("item", &res.item.item_id)
        .push_if("verdict", if res.ok { "verified" } else { "invalid" })
        .push_if("state", res.item.state.as_str())
        .push_if("events", res.events.len().to_string());
    if let Some(receipt) = &res.rejudgment_receipt {
        fields = fields
            .push_literal("parent receipt", receipt.parent_receipt.as_str())
            .push_literal("head sha", &receipt.head_sha);
    }
    let mut doc = Doc::new()
        .with(Heading::new("Merge queue verification"))
        .with(fields);
    for p in &res.problems {
        doc = doc.with(Problem::new(Severity::Error, p));
    }
    doc
}

/// Renders one multi-repository initiative (`yunta initiative get|start|pause|resume|define`).
#[must_use]
pub fn render_initiative(view: &InitiativeView) -> Doc {
    let mut doc = Doc::new()
        .with(Heading::new(format!("Initiative {}", view.id)))
        .with(
            Fields::new()
                .push_if("state", initiative_state_label(view.state))
                .push_if("description", &view.description),
        );
    if !view.stages.is_empty() {
        let mut table = Table::new(vec![
            Column::new("Stage", Holds::Id),
            Column::new("Project", Holds::Words),
            Column::new("Workflow", Holds::Words),
            Column::new("Status", Holds::State),
        ]);
        for s in &view.stages {
            table = table.row(Row::new(vec![
                Cell::toned(Tone::Strong, &s.id),
                Cell::plain(&s.project_id),
                Cell::plain(&s.workflow),
                Cell::plain(initiative_stage_label(s.status)),
            ]));
        }
        doc = doc.with(table);
    }
    doc
}

/// Renders static initiative DAG check (`yunta initiative check`).
#[must_use]
pub fn render_initiative_check(res: &InitiativeCheckResult) -> Doc {
    if res.ok {
        return Doc::new().with(Prose::new("Initiative check passed with zero errors."));
    }
    let mut doc = Doc::new().with(Heading::new("Initiative check failed"));
    for e in &res.errors {
        doc = doc.with(Problem::new(Severity::Error, e).fix(Fix::said("update initiative spec")));
    }
    doc
}

/// Renders all defined initiatives (`yunta initiative list`).
#[must_use]
pub fn render_initiative_list(res: &InitiativeListResult) -> Doc {
    if res.initiatives.is_empty() {
        return Doc::new().with(Prose::new("No initiatives defined."));
    }
    let mut table = Table::new(vec![
        Column::new("Initiative", Holds::Id),
        Column::new("State", Holds::State),
        Column::new("Stages", Holds::Figure),
        Column::new("Description", Holds::Prose),
    ]);
    for i in &res.initiatives {
        table = table.row(Row::new(vec![
            Cell::toned(Tone::Strong, &i.id),
            Cell::plain(initiative_state_label(i.state)),
            Cell::plain(i.stages.len().to_string()),
            Cell::plain(&i.description),
        ]));
    }
    Doc::new().with(Heading::new("Initiatives")).with(table)
}

/// Renders initiative abort with any required compensation reverts (`yunta initiative abort`).
#[must_use]
pub fn render_initiative_abort(res: &InitiativeAbortResult) -> Doc {
    let mut doc = render_initiative(&res.initiative);
    if !res.compensation_reverts.is_empty() {
        let mut fields = Fields::new();
        for (stage, sha) in &res.compensation_reverts {
            fields = fields.push_literal(stage, sha);
        }
        doc = doc.with(
            Section::new(Line::new().push(Tone::Caution, "Compensation reverts required"))
                .with(fields),
        );
    }
    doc
}

/// Renders deployment status correlation (`yunta deployment status`).
#[must_use]
pub fn render_deployment_status(res: &DeploymentStatusResult) -> Doc {
    Doc::new().with(Heading::new("Deployment status")).with(
        Fields::new()
            .push_literal("project", &res.record.project_id)
            .push_if("environment", &res.record.environment)
            .push_literal("merge sha", &res.record.merge_sha)
            .push_if("outcome", deployment_outcome_label(res.record.outcome))
            .push_if("demoted packs", res.demoted_packs.to_string()),
    )
}

fn render_generic_value(title: &str, val: &Value) -> Doc {
    let mut doc = Doc::new().with(Heading::new(title));
    match val {
        Value::Object(map) => {
            if map.is_empty() {
                return doc.with(Prose::new("Empty response."));
            }
            let mut fields = Fields::new();
            for (k, v) in map {
                fields = fields.push_if(k, compact_scalar(v));
            }
            doc.with(fields)
        }
        Value::Array(items) => {
            if items.is_empty() {
                return doc.with(Prose::new("No items."));
            }
            for item in items {
                doc = doc.with(SurcoNote::new(compact_scalar(item)));
            }
            doc
        }
        other => doc.with(Prose::new(compact_scalar(other))),
    }
}

fn compact_scalar(val: &Value) -> String {
    match val {
        Value::Null => "none".to_string(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(a) => format!("{} items", a.len()),
        Value::Object(o) => format!("{} fields", o.len()),
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.replace(['\n', '\r'], " ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

pub(crate) fn workflow_place_label(place: &WorkflowPlace) -> String {
    match place {
        WorkflowPlace::Project => "project".to_string(),
        WorkflowPlace::Person => "person".to_string(),
        WorkflowPlace::OtherProject { project } => format!("project:{project}"),
    }
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Runner => "runner",
        Role::Approver => "approver",
        Role::Admin => "admin",
        Role::Worker => "worker",
        Role::BridgeRelay => "bridge_relay",
        Role::Deployer => "deployer",
    }
}

fn token_purpose_label(purpose: TokenPurpose) -> &'static str {
    match purpose {
        TokenPurpose::Service => "service",
        TokenPurpose::GateLink => "gate_link",
        TokenPurpose::Web => "web",
    }
}

fn schedule_overlap_label(overlap: ScheduleOverlap) -> &'static str {
    match overlap {
        ScheduleOverlap::Skip => "skip",
        ScheduleOverlap::Queue => "queue",
        ScheduleOverlap::Allow => "allow",
    }
}

fn schedule_catchup_label(catchup: ScheduleCatchup) -> &'static str {
    match catchup {
        ScheduleCatchup::Skip => "skip",
        ScheduleCatchup::Once => "once",
    }
}

fn ask_policy_label(ask: AskPolicy) -> &'static str {
    match ask {
        AskPolicy::WhenNeeded => "when_needed",
        AskPolicy::Always => "always",
    }
}

fn loads_policy_label(loads: LoadsPolicy) -> &'static str {
    match loads {
        LoadsPolicy::Run => "run",
        LoadsPolicy::Person => "person",
    }
}

fn read_mode_label(mode: ReadMode) -> &'static str {
    match mode {
        ReadMode::Open => "open",
        ReadMode::PrivateHome => "private-home",
        ReadMode::Allowlist => "allowlist",
    }
}

fn knowledge_kind_label(kind: KnowledgeSourceKind) -> &'static str {
    match kind {
        KnowledgeSourceKind::Local => "local",
        KnowledgeSourceKind::Git => "git",
        KnowledgeSourceKind::Rag => "rag",
    }
}

fn knowledge_mode_label(mode: KnowledgeMode) -> &'static str {
    match mode {
        KnowledgeMode::Inject => "inject",
        KnowledgeMode::OnDemand => "on_demand",
        KnowledgeMode::Both => "both",
    }
}

fn adoption_level_label(level: AdoptionLevel) -> &'static str {
    match level {
        AdoptionLevel::ReproOnly => "level 0 (repro_only)",
        AdoptionLevel::GuardedUnproven => "level 1 (guarded_unproven)",
        AdoptionLevel::FullEvidence => "level 2 (full_evidence)",
        AdoptionLevel::SelectiveAutoMerge => "level 3 (selective_auto_merge)",
    }
}

fn learning_signal_label(kind: LearningSignalKind) -> &'static str {
    match kind {
        LearningSignalKind::RunCompleted => "run_completed",
        LearningSignalKind::PrMergedClean => "pr_merged_clean",
        LearningSignalKind::PrMergeRepaired => "pr_merge_repaired",
        LearningSignalKind::PrHumanRework => "pr_human_rework",
        LearningSignalKind::PrReverted => "pr_reverted",
    }
}

fn learning_proposal_status_label(status: LearningProposalStatus) -> &'static str {
    match status {
        LearningProposalStatus::DraftPrOpen => "draft_pr_open",
        LearningProposalStatus::Merged => "merged",
        LearningProposalStatus::Dismissed => "dismissed",
        LearningProposalStatus::EvaluatedEffective => "effective",
        LearningProposalStatus::EvaluatedConfounded => "confounded",
        LearningProposalStatus::Reverted => "reverted",
    }
}

fn merge_queue_mode_label(mode: MergeQueueMode) -> &'static str {
    match mode {
        MergeQueueMode::PrApiStrict => "pr_api_strict",
        MergeQueueMode::External => "external",
        MergeQueueMode::ManualPrMerge => "manual_pr_merge",
    }
}

fn initiative_state_label(state: InitiativeState) -> &'static str {
    match state {
        InitiativeState::Defined => "defined",
        InitiativeState::Running => "running",
        InitiativeState::Paused => "paused",
        InitiativeState::Completed => "completed",
        InitiativeState::Aborted => "aborted",
        InitiativeState::Failed => "failed",
    }
}

fn initiative_stage_label(status: InitiativeStageStatus) -> &'static str {
    match status {
        InitiativeStageStatus::Pending => "pending",
        InitiativeStageStatus::Running => "running",
        InitiativeStageStatus::Succeeded => "succeeded",
        InitiativeStageStatus::NoChanges => "no_changes",
        InitiativeStageStatus::Skipped => "skipped",
        InitiativeStageStatus::Failed => "failed",
        InitiativeStageStatus::MergedNeedsCompensation => "merged_needs_compensation",
    }
}

fn deployment_outcome_label(outcome: DeploymentOutcome) -> &'static str {
    match outcome {
        DeploymentOutcome::Deployed => "deployed",
        DeploymentOutcome::RolledBack => "rolled_back",
        DeploymentOutcome::Failed => "failed",
    }
}
