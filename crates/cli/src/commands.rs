//! Command parser, method routing, and Surco terminal rendering for the `yunta` CLI.
//!
//! Every non-internal protocol [`Method`] maps to a CLI command here so CLI
//! and MCP share the exact same daemon protocol and event semantics.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use serde_json::{json, Value};
use surco_cli::{ColorWhen, EnvNames, Paint, Terminal, TerminalEnv};
use surco_core::{Cells, Doc, Glyphs, Letters, Motion, Width};
use yunta_domain::document::{Part, Passage, Receipt};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::views::{
    DaemonStatusView, DecisionSummaryView, DecisionView, ExpectedRevision, PackSummary, Page,
    PreflightReport, ProviderStatusView, RunView, StatsView, VerifyReport, WorkflowCheckView,
    WorkflowGraphView, WorkflowPlace, WorkflowSourceView, WorkflowSummaryView,
};

/// Default terminal width in columns when stdout is not a TTY and `COLUMNS` is unset.
const DEFAULT_TERMINAL_COLUMNS: usize = 100;

/// Async transport used by CLI commands to invoke daemon RPC methods.
pub trait CliTransport: Send + Sync {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>>;
}

/// Captured CLI invocation result for both `main()` and in-process parity tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: u8,
}

impl CliOutput {
    fn ok(stdout: String) -> Self {
        Self {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        }
    }

    fn err(stderr: String, exit_code: u8) -> Self {
        Self {
            stdout: String::new(),
            stderr,
            exit_code,
        }
    }
}

/// Returns the CLI command name that owns `method`, or `None` for internal
/// transport methods (`initialize`, `subscribe`, `unsubscribe`).
#[must_use]
pub const fn cli_command_for_method(method: Method) -> Option<&'static str> {
    match method {
        Method::Initialize
        | Method::Subscribe
        | Method::Unsubscribe
        | Method::WorkerRegister
        | Method::WorkerClaim
        | Method::WorkerAppendEvents
        | Method::WorkerRelease => None,
        Method::ProjectInit => Some("init"),
        Method::ProjectList => Some("project list"),
        Method::ProjectAdd => Some("project add"),
        Method::ProjectRemove => Some("project remove"),
        Method::ProjectGet => Some("project show"),
        Method::WorkflowList => Some("list"),
        Method::WorkflowGet => Some("show"),
        Method::WorkflowCheck => Some("check"),
        Method::WorkflowGraph => Some("graph"),
        Method::WorkflowSave => Some("new"),
        Method::DocumentShape => Some("schema"),
        Method::RunPreflight => Some("run"),
        Method::RunStart => Some("run"),
        Method::RunGet => Some("status"),
        Method::RunList => Some("list --runs"),
        Method::RunStop => Some("stop"),
        Method::RunResume => Some("resume"),
        Method::RunClose => Some("close"),
        Method::RunGrant => Some("grant"),
        Method::RunSync => Some("sync"),
        Method::RunEvents => Some("events"),
        Method::RunReceipt => Some("receipt"),
        Method::RunStats => Some("stats"),
        Method::RunVerify => Some("verify"),
        Method::DecisionList => Some("decide"),
        Method::DecisionGet => Some("decide"),
        Method::DecisionNote => Some("decide --note"),
        Method::DecisionResolve => Some("decide"),
        Method::SessionSteer => Some("say"),
        Method::SessionInterrupt => Some("say --interrupt"),
        Method::PackAdd => Some("pack add"),
        Method::PackUpdate => Some("pack update"),
        Method::PackRemove => Some("pack remove"),
        Method::PackList => Some("pack list"),
        Method::PackAudit => Some("pack audit"),
        Method::PackNew => Some("pack new"),
        Method::ProviderList => Some("provider list"),
        Method::ProviderModels => Some("provider models"),
        Method::ProviderStatus => Some("provider status"),
        Method::ConfigGet => Some("config"),
        Method::ConfigCheck => Some("check --config"),
        Method::ConfigSave => Some("config save"),
        Method::DaemonStatus => Some("daemon status"),
        Method::DaemonRestart => Some("daemon restart"),
        Method::DaemonStop => Some("daemon stop"),
        Method::DaemonGc => Some("gc"),
        Method::DaemonRebuild => Some("doctor --rebuild"),
        Method::DaemonBackup => Some("backup"),
        Method::DaemonDiagnose => Some("diagnose"),
        Method::BoxRun => Some("doctor --box"),
        Method::TokenCreate => Some("token create"),
        Method::TokenList => Some("token list"),
        Method::TokenRevoke => Some("token revoke"),
        Method::ScheduleList => Some("schedule list"),
        Method::ScheduleSet => Some("schedule set"),
        Method::ScheduleRemove => Some("schedule remove"),
        Method::ScheduleFire => Some("schedule fire"),
        Method::EventsSince => Some("events --public"),
        Method::EventsAck => Some("events ack"),
        Method::WebhookList => Some("webhook list"),
        Method::WebhookSet => Some("webhook set"),
        Method::WebhookRemove => Some("webhook remove"),
        Method::PolicyStatus => Some("policy status"),
        Method::PolicySave => Some("policy save"),
        Method::AuditExport => Some("audit export"),
        Method::WorkspacePreview => Some("workspace preview"),
        Method::KnowledgeSources => Some("knowledge sources"),
        Method::KnowledgeResolve => Some("knowledge resolve"),
        Method::KnowledgeSearch => Some("knowledge search"),
        Method::KnowledgeGet => Some("knowledge get"),
        Method::KnowledgeSync => Some("knowledge sync"),
        Method::IngestionSubmit => Some("ingest submit"),
        Method::AdoptionStatus => Some("adoption status"),
        Method::AdoptionPromote => Some("adoption promote"),
        Method::MetricsSummary => Some("metrics summary"),
        Method::MetricsFlaky => Some("metrics flaky"),
        Method::MetricsExport => Some("metrics export"),
        Method::LearningSignals => Some("learning signals"),
        Method::LearningProposals => Some("learning proposals"),
        Method::LearningDismiss => Some("learning dismiss"),
        Method::LearningTrigger => Some("learning trigger"),
        Method::LearningPurgeRun => Some("learning purge-run"),
        Method::LearningPurgeActor => Some("learning purge-actor"),
        Method::MergeQueueEnqueue => Some("merge-queue enqueue"),
        Method::MergeQueueStatus => Some("merge-queue status"),
        Method::MergeQueuePause => Some("merge-queue pause"),
        Method::MergeQueueResume => Some("merge-queue resume"),
        Method::MergeQueueEvict => Some("merge-queue evict"),
        Method::MergeQueueVerify => Some("verify --queue-item"),
        Method::InitiativeDefine => Some("initiative define"),
        Method::InitiativeCheck => Some("initiative check"),
        Method::InitiativeStart => Some("initiative start"),
        Method::InitiativeGet => Some("initiative get"),
        Method::InitiativeList => Some("initiative list"),
        Method::InitiativePause => Some("initiative pause"),
        Method::InitiativeResume => Some("initiative resume"),
        Method::InitiativeAbort => Some("initiative abort"),
        Method::DeploymentStatus => Some("deployment status"),
    }
}

/// Global client flags parsed from anywhere in the CLI invocation.
#[derive(Debug, Clone)]
pub struct GlobalFlags {
    pub json: bool,
    pub color: ColorWhen,
    pub socket: Option<String>,
    pub server: Option<String>,
    pub token: Option<String>,
}

/// Strips global client flags (`--json`, `--color`, `--socket`, `--server`, `--token`)
/// from `args` and returns `(flags, remaining_args)`.
#[must_use]
pub fn strip_global_flags(args: &[String]) -> (GlobalFlags, Vec<String>) {
    let mut flags = GlobalFlags {
        json: false,
        color: ColorWhen::Auto,
        socket: None,
        server: None,
        token: None,
    };
    let mut rest = Vec::new();
    let mut i = 0;
    let mut passthrough = false;
    while i < args.len() {
        let Some(arg) = args.get(i) else { break };
        if passthrough {
            rest.push(arg.clone());
            i += 1;
            continue;
        }
        match arg.as_str() {
            "--" => {
                passthrough = true;
                rest.push(arg.clone());
                i += 1;
            }
            "--json" => {
                flags.json = true;
                i += 1;
            }
            "--color" => {
                if let Some(val) = args.get(i + 1) {
                    flags.color = match val.as_str() {
                        "always" => ColorWhen::Always,
                        "never" => ColorWhen::Never,
                        _ => ColorWhen::Auto,
                    };
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--socket" => {
                if let Some(val) = args.get(i + 1) {
                    flags.socket = Some(val.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--server" => {
                if let Some(val) = args.get(i + 1) {
                    flags.server = Some(val.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--token" => {
                if let Some(val) = args.get(i + 1) {
                    flags.token = Some(val.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                rest.push(arg.clone());
                i += 1;
            }
        }
    }
    (flags, rest)
}

/// Parses a `--note` address such as `task:global-flag` or
/// `4-6@task:global-flag:crates/cli/src/pack.rs` into `(Part, Option<Passage>)`.
pub fn parse_note_address(raw: &str) -> Result<(Part, Option<Passage>), ProtocolError> {
    let (passage, part_str) = if let Some((range_str, rest)) = raw.split_once('@') {
        let passage = parse_passage(range_str)?;
        (Some(passage), rest)
    } else {
        (None, raw)
    };
    let part = Part::parse(part_str).map_err(|e| {
        ProtocolError::invalid(
            "invalid_part",
            format!("invalid note part `{part_str}`: {e}"),
        )
    })?;
    Ok((part, passage))
}

fn parse_passage(raw: &str) -> Result<Passage, ProtocolError> {
    let (start_s, end_s) = match raw.split_once('-') {
        Some((a, b)) => (a, b),
        None => (raw, raw),
    };
    let start: u32 = start_s.parse().map_err(|_| {
        ProtocolError::invalid(
            "invalid_passage",
            format!("invalid line number `{start_s}`"),
        )
    })?;
    let end: u32 = end_s.parse().map_err(|_| {
        ProtocolError::invalid("invalid_passage", format!("invalid line number `{end_s}`"))
    })?;
    Passage::new(start, end).map_err(|e| {
        ProtocolError::invalid("invalid_passage", format!("invalid passage `{raw}`: {e}"))
    })
}

/// Executes a parsed CLI command against `transport` and formats the output via
/// `yunta-render` + `surco-cli` (or raw JSON when `--json` is supplied).
pub async fn run_cli_with_transport(
    raw_args: &[String],
    transport: &dyn CliTransport,
) -> CliOutput {
    let (flags, args) = strip_global_flags(raw_args);
    let Some(cmd) = args.first().map(String::as_str) else {
        // Default `yunta` lists runs in the repository.
        return exec_and_render(
            Method::RunList,
            json!({ "all": false }),
            &flags,
            transport,
            None,
        )
        .await;
    };

    let sub = args.get(1..).unwrap_or(&[]);
    match cmd {
        "--help" | "-h" | "help" => CliOutput::ok(usage_text()),
        "init" => {
            let force = sub.iter().any(|a| a == "--force");
            exec_and_render(
                Method::ProjectInit,
                json!({ "force": force }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "project" => {
            let action = sub.first().map(String::as_str).unwrap_or("list");
            let method = match action {
                "list" => Method::ProjectList,
                "add" => Method::ProjectAdd,
                "remove" => Method::ProjectRemove,
                "show" | "get" => Method::ProjectGet,
                other => {
                    return CliOutput::err(
                        format!("yunta project: unknown subcommand `{other}`\n"),
                        2,
                    );
                }
            };
            exec_and_render(method, json!({}), &flags, transport, None).await
        }
        "new" => handle_new(sub, &flags, transport).await,
        "show" => {
            let Some(name) = sub.first() else {
                return CliOutput::err("yunta show: missing `<workflow>`\n".into(), 2);
            };
            let place = if sub.iter().any(|a| a == "--global") {
                Some(WorkflowPlace::Person)
            } else {
                None
            };
            exec_and_render(
                Method::WorkflowGet,
                json!({ "name": name, "place": place }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "check" => handle_check(sub, &flags, transport).await,
        "graph" => handle_graph(sub, &flags, transport).await,
        "list" => {
            let runs_only = sub.iter().any(|a| a == "--runs");
            let all = sub.iter().any(|a| a == "--all");
            if runs_only {
                exec_and_render(
                    Method::RunList,
                    json!({ "all": all }),
                    &flags,
                    transport,
                    None,
                )
                .await
            } else {
                exec_and_render(Method::WorkflowList, json!({}), &flags, transport, None).await
            }
        }
        "run" => handle_run(sub, &flags, transport).await,
        "status" => {
            let Some(run_id) = sub.first() else {
                return CliOutput::err("yunta status: missing `<run>`\n".into(), 2);
            };
            exec_and_render(
                Method::RunGet,
                json!({ "run_id": run_id }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "decide" => handle_decide(sub, &flags, transport).await,
        "say" => handle_say(sub, &flags, transport).await,
        "stop" => run_id_method(Method::RunStop, "stop", sub, &flags, transport).await,
        "close" => run_id_method(Method::RunClose, "close", sub, &flags, transport).await,
        "sync" => run_id_method(Method::RunSync, "sync", sub, &flags, transport).await,
        "receipt" => run_id_method(Method::RunReceipt, "receipt", sub, &flags, transport).await,
        "verify" => handle_verify(sub, &flags, transport).await,
        "events" => handle_events(sub, &flags, transport).await,
        "token" => handle_token(sub, &flags, transport).await,
        "schedule" => handle_schedule(sub, &flags, transport).await,
        "webhook" => handle_webhook(sub, &flags, transport).await,
        "policy" => handle_policy(sub, &flags, transport).await,
        "audit" => handle_audit(sub, &flags, transport).await,
        "workspace" => handle_workspace(sub, &flags, transport).await,
        "knowledge" => handle_knowledge(sub, &flags, transport).await,
        "ingest" => handle_ingest(sub, &flags, transport).await,
        "adoption" => handle_adoption(sub, &flags, transport).await,
        "metrics" => handle_metrics(sub, &flags, transport).await,
        "learning" => handle_learning(sub, &flags, transport).await,
        "merge-queue" => handle_merge_queue(sub, &flags, transport).await,
        "initiative" => handle_initiative(sub, &flags, transport).await,
        "deployment" => handle_deployment(sub, &flags, transport).await,
        "open" => handle_open(sub, &flags, transport).await,
        "backup" => {
            let Some(dest) = sub.first() else {
                return CliOutput::err("yunta backup: missing `<destination>`\n".into(), 2);
            };
            exec_and_render(
                Method::DaemonBackup,
                json!({ "destination": dest }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "diagnose" => {
            let run_id = sub.first().cloned();
            exec_and_render(
                Method::DaemonDiagnose,
                json!({ "run_id": run_id }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "grant" => handle_grant(sub, &flags, transport).await,
        "resume" => handle_resume(sub, &flags, transport).await,
        "stats" => handle_stats(sub, &flags, transport).await,
        "pack" => handle_pack(sub, &flags, transport).await,
        "provider" => handle_provider(sub, &flags, transport).await,
        "config" => handle_config(sub, &flags, transport).await,
        "doctor" => handle_doctor(sub, &flags, transport).await,
        "gc" => {
            let dry_run = sub.iter().any(|a| a == "--dry-run");
            exec_and_render(
                Method::DaemonGc,
                json!({ "dry_run": dry_run }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "daemon" => handle_daemon(sub, &flags, transport).await,
        "schema" => {
            let kind = sub.first().cloned();
            exec_and_render(
                Method::DocumentShape,
                json!({ "kind": kind }),
                &flags,
                transport,
                None,
            )
            .await
        }
        "completions" => {
            let shell = sub.first().map(String::as_str).unwrap_or("zsh");
            match completions_script(shell) {
                Ok(script) => CliOutput::ok(script),
                Err(msg) => CliOutput::err(format!("{msg}\n"), 2),
            }
        }
        other => CliOutput::err(format!("yunta: unknown command `{other}`\n"), 2),
    }
}

async fn handle_events(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    if sub.first().map(String::as_str) == Some("ack") {
        let (Some(reader), Some(cursor_s)) = (sub.get(1), sub.get(2)) else {
            return CliOutput::err(
                "yunta events ack: usage: yunta events ack <reader> <cursor>\n".into(),
                2,
            );
        };
        let Ok(cursor) = cursor_s.parse::<u64>() else {
            return CliOutput::err(
                format!("yunta events ack: invalid cursor `{cursor_s}`\n"),
                2,
            );
        };
        return exec_and_render(
            Method::EventsAck,
            json!({ "reader": reader, "cursor": cursor }),
            flags,
            transport,
            None,
        )
        .await;
    }
    if sub.iter().any(|a| a == "--public") {
        let mut since: Option<u64> = None;
        let mut reader: Option<String> = None;
        let mut i = 0;
        while i < sub.len() {
            match sub.get(i).map(String::as_str) {
                Some("--since") => {
                    if let Some(v) = sub.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                        since = Some(v);
                    }
                    i += 2;
                }
                Some("--reader") => {
                    reader = sub.get(i + 1).cloned();
                    i += 2;
                }
                _ => i += 1,
            }
        }
        return exec_and_render(
            Method::EventsSince,
            json!({ "since": since, "reader": reader }),
            flags,
            transport,
            None,
        )
        .await;
    }
    run_id_method(Method::RunEvents, "events", sub, flags, transport).await
}

async fn handle_token(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    match sub.first().map(String::as_str).unwrap_or("list") {
        "list" => exec_and_render(Method::TokenList, json!({}), flags, transport, None).await,
        "create" => {
            let Some(name) = sub.get(1) else {
                return CliOutput::err(
                    "yunta token create: usage: yunta token create <name> [--role <role>]\n".into(),
                    2,
                );
            };
            let mut role = "viewer".to_string();
            let mut i = 2;
            while i < sub.len() {
                if sub.get(i).map(String::as_str) == Some("--role") {
                    if let Some(v) = sub.get(i + 1) {
                        role = v.clone();
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            exec_and_render(
                Method::TokenCreate,
                json!({ "name": name, "role": role }),
                flags,
                transport,
                None,
            )
            .await
        }
        "revoke" => {
            let Some(id) = sub.get(1) else {
                return CliOutput::err("yunta token revoke: missing `<id>`\n".into(), 2);
            };
            exec_and_render(
                Method::TokenRevoke,
                json!({ "id": id }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(format!("yunta token: unknown subcommand `{other}`\n"), 2),
    }
}

async fn handle_schedule(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    match sub.first().map(String::as_str).unwrap_or("list") {
        "list" => exec_and_render(Method::ScheduleList, json!({}), flags, transport, None).await,
        "set" => {
            let (Some(name), Some(workflow), Some(cron)) = (sub.get(1), sub.get(2), sub.get(3))
            else {
                return CliOutput::err(
                    "yunta schedule set: usage: yunta schedule set <name> <workflow> <cron>\n"
                        .into(),
                    2,
                );
            };
            exec_and_render(
                Method::ScheduleSet,
                json!({ "name": name, "workflow": workflow, "cron": cron }),
                flags,
                transport,
                None,
            )
            .await
        }
        "remove" => {
            let Some(name) = sub.get(1) else {
                return CliOutput::err("yunta schedule remove: missing `<name>`\n".into(), 2);
            };
            exec_and_render(
                Method::ScheduleRemove,
                json!({ "name": name }),
                flags,
                transport,
                None,
            )
            .await
        }
        "fire" => {
            let Some(name) = sub.get(1) else {
                return CliOutput::err("yunta schedule fire: missing `<name>`\n".into(), 2);
            };
            exec_and_render(
                Method::ScheduleFire,
                json!({ "name": name }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(format!("yunta schedule: unknown subcommand `{other}`\n"), 2),
    }
}

async fn handle_webhook(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    match sub.first().map(String::as_str).unwrap_or("list") {
        "list" => exec_and_render(Method::WebhookList, json!({}), flags, transport, None).await,
        "set" => {
            let (Some(name), Some(url), Some(secret)) = (sub.get(1), sub.get(2), sub.get(3)) else {
                return CliOutput::err(
                    "yunta webhook set: usage: yunta webhook set <name> <url> <secret>\n".into(),
                    2,
                );
            };
            exec_and_render(
                Method::WebhookSet,
                json!({ "name": name, "url": url, "secret": secret }),
                flags,
                transport,
                None,
            )
            .await
        }
        "remove" => {
            let Some(name) = sub.get(1) else {
                return CliOutput::err("yunta webhook remove: missing `<name>`\n".into(), 2);
            };
            exec_and_render(
                Method::WebhookRemove,
                json!({ "name": name }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(format!("yunta webhook: unknown subcommand `{other}`\n"), 2),
    }
}

async fn handle_policy(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    match sub.first().map(String::as_str).unwrap_or("status") {
        "status" => exec_and_render(Method::PolicyStatus, json!({}), flags, transport, None).await,
        "save" => {
            let Some(path) = sub.get(1) else {
                return CliOutput::err(
                    "yunta policy save: usage: yunta policy save <policy.json>\n".into(),
                    2,
                );
            };
            let raw = match tokio::fs::read_to_string(path).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta policy save: cannot read `{path}`: {err}\n"),
                        1,
                    );
                }
            };
            let policy: serde_json::Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta policy save: invalid policy JSON in `{path}`: {err}\n"),
                        2,
                    );
                }
            };
            exec_and_render(
                Method::PolicySave,
                json!({ "policy": policy }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(format!("yunta policy: unknown subcommand `{other}`\n"), 2),
    }
}

async fn handle_audit(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    match sub.first().map(String::as_str).unwrap_or("export") {
        "export" => {
            let jsonl_only = sub.iter().any(|a| a == "--jsonl");
            let mut since_seq: Option<u64> = None;
            let mut i = 1;
            while i < sub.len() {
                if sub.get(i).map(String::as_str) == Some("--since") {
                    since_seq = sub.get(i + 1).and_then(|s| s.parse().ok());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if jsonl_only {
                return match transport
                    .invoke(Method::AuditExport, json!({ "since_seq": since_seq }))
                    .await
                {
                    Ok(val) => CliOutput::ok(
                        val.get("jsonl")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ),
                    Err(err) => CliOutput::err(format!("{err}\n"), 1),
                };
            }
            exec_and_render(
                Method::AuditExport,
                json!({ "since_seq": since_seq }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(format!("yunta audit: unknown subcommand `{other}`\n"), 2),
    }
}

async fn handle_workspace(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("preview");
    if action != "preview" {
        return CliOutput::err(
            format!("yunta workspace: unknown subcommand `{action}` (expected `preview`)\n"),
            2,
        );
    }
    let mut template: Option<String> = None;
    let mut fallback: Option<String> = None;
    let mut worktree_template: Option<String> = None;
    let mut work_key: Option<String> = None;
    let mut work_title: Option<String> = None;
    let mut workflow = "fragua".to_string();
    let mut run_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string();
    let mut existing_branches: Vec<String> = Vec::new();
    let mut i = 1;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--template") => {
                template = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--fallback") => {
                fallback = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--worktree") => {
                worktree_template = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--key") => {
                work_key = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--title") => {
                work_title = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--workflow") => {
                if let Some(v) = sub.get(i + 1) {
                    workflow = v.clone();
                }
                i += 2;
            }
            Some("--run") => {
                if let Some(v) = sub.get(i + 1) {
                    run_id = v.clone();
                }
                i += 2;
            }
            Some("--existing") => {
                if let Some(v) = sub.get(i + 1) {
                    existing_branches.push(v.clone());
                }
                i += 2;
            }
            _ => i += 1,
        }
    }

    let mut cfg = yunta_domain::naming::WorkspaceNamingConfig::default();
    if let Some(t) = template {
        cfg.branch.template = t;
    }
    if let Some(f) = fallback {
        cfg.branch.fallback_template = Some(f);
    }
    if let Some(wt) = worktree_template {
        cfg.worktree.rel_path = wt;
    }
    let ctx = yunta_domain::naming::NamingContext {
        run_id,
        workflow_name: workflow,
        work_item_key: work_key,
        work_item_title: work_title,
        ..Default::default()
    };
    let params = json!({
        "config": cfg,
        "context": ctx,
        "existing_branches": existing_branches,
        "existing_worktrees": [],
    });
    exec_and_render(Method::WorkspacePreview, params, flags, transport, None).await
}

async fn handle_knowledge(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("sources");
    match action {
        "sources" => {
            exec_and_render(Method::KnowledgeSources, json!({}), flags, transport, None).await
        }
        "resolve" => {
            let mut project_id: Option<String> = None;
            let mut budget_bytes: Option<usize> = None;
            let mut i = 1;
            while i < sub.len() {
                match sub.get(i).map(String::as_str) {
                    Some("--project") => {
                        project_id = sub.get(i + 1).cloned();
                        i += 2;
                    }
                    Some("--budget") => {
                        budget_bytes = sub.get(i + 1).and_then(|s| s.parse().ok());
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            exec_and_render(
                Method::KnowledgeResolve,
                json!({ "project_id": project_id, "budget_bytes": budget_bytes }),
                flags,
                transport,
                None,
            )
            .await
        }
        "search" => {
            let Some(query) = sub.get(1) else {
                return CliOutput::err("yunta knowledge search: missing `<query>`\n".into(), 2);
            };
            let mut source_id: Option<String> = None;
            let mut limit: Option<usize> = None;
            let mut i = 2;
            while i < sub.len() {
                match sub.get(i).map(String::as_str) {
                    Some("--source") => {
                        source_id = sub.get(i + 1).cloned();
                        i += 2;
                    }
                    Some("--limit") => {
                        limit = sub.get(i + 1).and_then(|s| s.parse().ok());
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            exec_and_render(
                Method::KnowledgeSearch,
                json!({ "query": query, "source_id": source_id, "limit": limit }),
                flags,
                transport,
                None,
            )
            .await
        }
        "get" => {
            let (Some(source_id), Some(path)) = (sub.get(1), sub.get(2)) else {
                return CliOutput::err(
                    "yunta knowledge get: usage: yunta knowledge get <source> <path> [--start <n>] [--max-lines <n>]\n"
                        .into(),
                    2,
                );
            };
            let mut start_line: Option<usize> = None;
            let mut max_lines: Option<usize> = None;
            let mut i = 3;
            while i < sub.len() {
                match sub.get(i).map(String::as_str) {
                    Some("--start") => {
                        start_line = sub.get(i + 1).and_then(|s| s.parse().ok());
                        i += 2;
                    }
                    Some("--max-lines") => {
                        max_lines = sub.get(i + 1).and_then(|s| s.parse().ok());
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            exec_and_render(
                Method::KnowledgeGet,
                json!({
                    "source_id": source_id,
                    "path": path,
                    "start_line": start_line,
                    "max_lines": max_lines,
                }),
                flags,
                transport,
                None,
            )
            .await
        }
        "sync" => {
            let source_id = sub.get(1).cloned();
            exec_and_render(
                Method::KnowledgeSync,
                json!({ "source_id": source_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(
            format!("yunta knowledge: unknown subcommand `{other}` (expected sources|resolve|search|get|sync)\n"),
            2,
        ),
    }
}

async fn handle_ingest(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("submit");
    if action != "submit" {
        return CliOutput::err(
            format!("yunta ingest: unknown subcommand `{action}` (expected `submit`)\n"),
            2,
        );
    }
    let Some(path) = sub.get(1) else {
        return CliOutput::err("yunta ingest submit: missing `<envelope.json>`\n".into(), 2);
    };
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(s) => s,
        Err(err) => {
            return CliOutput::err(
                format!("yunta ingest submit: cannot read `{path}`: {err}\n"),
                1,
            );
        }
    };
    let envelope: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return CliOutput::err(format!("yunta ingest submit: invalid JSON: {err}\n"), 2);
        }
    };
    exec_and_render(
        Method::IngestionSubmit,
        json!({ "envelope": envelope }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_adoption(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("status");
    match action {
        "status" => {
            let mut project_id: Option<String> = None;
            let mut pack_ref: Option<String> = None;
            let mut i = 1;
            while i < sub.len() {
                match sub.get(i).map(String::as_str) {
                    Some("--project") => {
                        project_id = sub.get(i + 1).cloned();
                        i += 2;
                    }
                    Some("--pack") => {
                        pack_ref = sub.get(i + 1).cloned();
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            exec_and_render(
                Method::AdoptionStatus,
                json!({ "project_id": project_id, "pack_ref": pack_ref }),
                flags,
                transport,
                None,
            )
            .await
        }
        "promote" => {
            let (Some(pack_ref), Some(level_s)) = (sub.get(1), sub.get(2)) else {
                return CliOutput::err(
                    "yunta adoption promote: usage: yunta adoption promote <pack_ref> <level> [--project <id>]\n"
                        .into(),
                    2,
                );
            };
            let Ok(target_level) = level_s.parse::<u8>() else {
                return CliOutput::err(
                    format!("yunta adoption promote: invalid level `{level_s}`\n"),
                    2,
                );
            };
            let mut project_id: Option<String> = None;
            let mut i = 3;
            while i < sub.len() {
                if sub.get(i).map(String::as_str) == Some("--project") {
                    project_id = sub.get(i + 1).cloned();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            exec_and_render(
                Method::AdoptionPromote,
                json!({
                    "project_id": project_id,
                    "pack_ref": pack_ref,
                    "target_level": target_level,
                }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(
            format!("yunta adoption: unknown subcommand `{other}` (expected status|promote)\n"),
            2,
        ),
    }
}

async fn handle_metrics(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("summary");
    let method = match action {
        "summary" => Method::MetricsSummary,
        "flaky" => Method::MetricsFlaky,
        "export" => Method::MetricsExport,
        other => {
            return CliOutput::err(
                format!(
                    "yunta metrics: unknown subcommand `{other}` (expected summary|flaky|export)\n"
                ),
                2,
            );
        }
    };
    exec_and_render(method, json!({}), flags, transport, None).await
}

async fn handle_learning(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("proposals");
    match action {
        "signals" => {
            exec_and_render(Method::LearningSignals, json!({}), flags, transport, None).await
        }
        "proposals" => {
            exec_and_render(Method::LearningProposals, json!({}), flags, transport, None).await
        }
        "dismiss" => {
            let Some(proposal_id) = sub.get(1) else {
                return CliOutput::err("yunta learning dismiss: missing `<proposal_id>`\n".into(), 2);
            };
            exec_and_render(
                Method::LearningDismiss,
                json!({ "proposal_id": proposal_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        "trigger" => {
            let target_source_id = sub.get(1).cloned();
            exec_and_render(
                Method::LearningTrigger,
                json!({ "target_source_id": target_source_id, "changes": [] }),
                flags,
                transport,
                None,
            )
            .await
        }
        "purge-run" => {
            let Some(run_id) = sub.get(1) else {
                return CliOutput::err("yunta learning purge-run: missing `<run_id>`\n".into(), 2);
            };
            exec_and_render(
                Method::LearningPurgeRun,
                json!({ "run_id": run_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        "purge-actor" => {
            let Some(actor_id) = sub.get(1) else {
                return CliOutput::err("yunta learning purge-actor: missing `<actor_id>`\n".into(), 2);
            };
            exec_and_render(
                Method::LearningPurgeActor,
                json!({ "actor_id": actor_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(
            format!("yunta learning: unknown subcommand `{other}` (expected signals|proposals|dismiss|trigger|purge-run|purge-actor)\n"),
            2,
        ),
    }
}

async fn handle_open(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let run_suffix = sub
        .first()
        .map(|run_id| format!("#/runs/{run_id}"))
        .unwrap_or_default();
    let res = transport
        .invoke(
            Method::TokenCreate,
            json!({
                "name": "web-open",
                "role": "approver",
                "purpose": "web",
            }),
        )
        .await;
    match res {
        Ok(val) => {
            if flags.json {
                return CliOutput::ok(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&val).unwrap_or_default()
                ));
            }
            let tok = val.get("token").and_then(|v| v.as_str()).unwrap_or("");
            let host = flags.server.as_deref().unwrap_or("127.0.0.1:8443");
            let base = if host.starts_with("http://") || host.starts_with("https://") {
                host.trim_end_matches('/').to_string()
            } else {
                format!("http://{host}")
            };
            CliOutput::ok(format!("{base}/?token={tok}{run_suffix}\n"))
        }
        Err(err) => CliOutput::err(format!("{err}\n"), 1),
    }
}

async fn run_id_method(
    method: Method,
    name: &str,
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(run_id) = sub.first() else {
        return CliOutput::err(format!("yunta {name}: missing `<run>`\n"), 2);
    };
    exec_and_render(method, json!({ "run_id": run_id }), flags, transport, None).await
}

async fn handle_new(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(name) = sub.first() else {
        return CliOutput::err("yunta new: missing `<workflow>`\n".into(), 2);
    };
    let mut shape = "one-node";
    let mut force = false;
    let mut global = false;
    let mut i = 1;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--shape") => {
                if let Some(s) = sub.get(i + 1) {
                    shape = s.as_str();
                    i += 2;
                    continue;
                }
            }
            Some("--force") => force = true,
            Some("--global") => global = true,
            _ => {}
        }
        i += 1;
    }
    let place = if global {
        WorkflowPlace::Person
    } else {
        WorkflowPlace::Project
    };
    let source = skeleton_yaml(shape);
    let expected = if force {
        match transport
            .invoke(Method::WorkflowGet, json!({ "name": name, "place": place }))
            .await
        {
            Ok(val) => {
                if let Ok(view) = serde_json::from_value::<WorkflowSourceView>(val) {
                    ExpectedRevision::Revision {
                        sha256: view.revision,
                    }
                } else {
                    ExpectedRevision::Absent
                }
            }
            Err(_) => ExpectedRevision::Absent,
        }
    } else {
        ExpectedRevision::Absent
    };
    exec_and_render(
        Method::WorkflowSave,
        json!({
            "name": name,
            "place": place,
            "source": source,
            "expected": expected,
        }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_check(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    if let Some(pos) = sub.iter().position(|a| a == "--config") {
        let path = sub.get(pos + 1).cloned();
        return exec_and_render(
            Method::ConfigCheck,
            json!({ "path": path }),
            flags,
            transport,
            None,
        )
        .await;
    }
    let mut profile: Option<String> = None;
    let mut target: Option<&String> = None;
    let mut i = 0;
    while i < sub.len() {
        if sub.get(i).map(String::as_str) == Some("--profile") {
            profile = sub.get(i + 1).cloned();
            i += 2;
        } else {
            if target.is_none() {
                target = sub.get(i);
            }
            i += 1;
        }
    }
    let Some(target) = target else {
        return CliOutput::err(
            "yunta check: missing `<workflow>` or `--config <path>`\n".into(),
            2,
        );
    };
    let params = if std::path::Path::new(target).is_file() {
        match tokio::fs::read_to_string(target).await {
            Ok(source) => json!({ "source": source, "profile": profile }),
            Err(err) => {
                return CliOutput::err(format!("yunta check: cannot read `{target}`: {err}\n"), 1);
            }
        }
    } else {
        json!({ "name": target, "profile": profile })
    };
    exec_and_render(Method::WorkflowCheck, params, flags, transport, None).await
}

async fn handle_graph(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(workflow) = sub.first() else {
        return CliOutput::err("yunta graph: missing `<workflow>`\n".into(), 2);
    };
    let mut run_id: Option<String> = None;
    let mut format: Option<String> = None;
    let mut i = 1;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--run") => {
                run_id = sub.get(i + 1).cloned();
                i += 2;
                continue;
            }
            Some("--format") => {
                format = sub.get(i + 1).cloned();
                i += 2;
                continue;
            }
            _ => i += 1,
        }
    }
    exec_and_render(
        Method::WorkflowGraph,
        json!({ "workflow": workflow, "run_id": run_id }),
        flags,
        transport,
        format.as_deref(),
    )
    .await
}

async fn handle_run(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(workflow) = sub.first() else {
        return CliOutput::err("yunta run: missing `<workflow>`\n".into(), 2);
    };
    let mut request: Option<String> = None;
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();
    let mut gates: BTreeMap<String, String> = BTreeMap::new();
    let mut runners: BTreeMap<String, String> = BTreeMap::new();
    let mut ask_always = false;
    let mut base: Option<String> = None;
    let mut with_changes = false;
    let mut idempotency_key: Option<String> = None;

    let mut i = 1;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--input") => {
                if let Some((k, v)) = sub.get(i + 1).and_then(|s| s.split_once('=')) {
                    inputs.insert(k.to_string(), v.to_string());
                }
                i += 2;
            }
            Some("--gate") => {
                if let Some((k, v)) = sub.get(i + 1).and_then(|s| s.split_once('=')) {
                    gates.insert(k.to_string(), v.to_string());
                }
                i += 2;
            }
            Some("--runner") => {
                if let Some((k, v)) = sub.get(i + 1).and_then(|s| s.split_once('=')) {
                    runners.insert(k.to_string(), v.to_string());
                }
                i += 2;
            }
            Some("--ask") => {
                if sub.get(i + 1).map(String::as_str) == Some("always") {
                    ask_always = true;
                }
                i += 2;
            }
            Some("--base") => {
                base = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--idempotency-key") => {
                idempotency_key = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--with-changes") => {
                with_changes = true;
                i += 1;
            }
            Some("--detach") => i += 1,
            Some(other) if !other.starts_with('-') && request.is_none() => {
                request = Some(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }

    let req = json!({
        "workflow": workflow,
        "request": request,
        "inputs": inputs,
        "gates": gates,
        "ask_always": ask_always,
        "base": base,
        "with_changes": with_changes,
        "runners": runners,
        "idempotency_key": idempotency_key,
    });

    match transport.invoke(Method::RunPreflight, req.clone()).await {
        Ok(val) => {
            if let Ok(preflight) = serde_json::from_value::<PreflightReport>(val) {
                if !preflight.ok {
                    let rendered = if flags.json {
                        serde_json::to_string_pretty(&preflight).unwrap_or_default()
                    } else {
                        draw_doc(&yunta_render::views::render_preflight(&preflight), flags)
                    };
                    return CliOutput::err(format!("{rendered}\n"), 1);
                }
            }
        }
        Err(err) => return render_error_output(&err, flags),
    }

    exec_and_render(Method::RunStart, req, flags, transport, None).await
}

async fn handle_decide(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(run_id) = sub.first() else {
        return CliOutput::err("yunta decide: missing `<run>`\n".into(), 2);
    };
    let mut option: Option<String> = None;
    let mut decision_id: Option<String> = None;
    let mut text: Option<String> = None;
    let mut notes: Vec<(String, String)> = Vec::new();

    let mut i = 1;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--decision") => {
                decision_id = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--text") => {
                text = sub.get(i + 1).cloned();
                i += 2;
            }
            Some("--note") => {
                let Some(addr) = sub.get(i + 1) else {
                    return CliOutput::err(
                        "yunta decide: `--note` requires `<part> <text>`\n".into(),
                        2,
                    );
                };
                let Some(body) = sub.get(i + 2) else {
                    return CliOutput::err(
                        "yunta decide: `--note` requires `<part> <text>`\n".into(),
                        2,
                    );
                };
                notes.push((addr.clone(), body.clone()));
                i += 3;
            }
            Some(other) if !other.starts_with('-') && option.is_none() => {
                option = Some(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }

    // Resolve the active decision id when omitted.
    let target_decision = match decision_id {
        Some(id) => id,
        None => {
            let list_val = match transport
                .invoke(
                    Method::DecisionList,
                    json!({ "run_id": run_id, "open_only": true }),
                )
                .await
            {
                Ok(v) => v,
                Err(err) => return render_error_output(&err, flags),
            };
            let page: Page<DecisionSummaryView> = match serde_json::from_value(list_val) {
                Ok(p) => p,
                Err(e) => {
                    return CliOutput::err(
                        format!("yunta decide: invalid decision list: {e}\n"),
                        1,
                    );
                }
            };
            match page.items.first() {
                Some(d) => d.id.as_str().to_string(),
                None => {
                    return CliOutput::err(
                        format!("yunta decide: no open decision on run `{run_id}`\n"),
                        1,
                    );
                }
            }
        }
    };

    // Record every `--note` first.
    let mut last_decision_val: Option<Value> = None;
    for (addr, body) in notes {
        let (part, passage) = match parse_note_address(&addr) {
            Ok(parsed) => parsed,
            Err(err) => return render_error_output(&err, flags),
        };
        match transport
            .invoke(
                Method::DecisionNote,
                json!({
                    "run_id": run_id,
                    "decision_id": target_decision,
                    "part": part,
                    "passage": passage,
                    "text": body,
                }),
            )
            .await
        {
            Ok(val) => last_decision_val = Some(val),
            Err(err) => return render_error_output(&err, flags),
        }
    }

    if let Some(opt) = option {
        exec_and_render(
            Method::DecisionResolve,
            json!({
                "run_id": run_id,
                "decision_id": target_decision,
                "option": opt,
                "text": text,
            }),
            flags,
            transport,
            None,
        )
        .await
    } else if let Some(val) = last_decision_val {
        format_method_output(Method::DecisionNote, &val, flags, None)
    } else {
        exec_and_render(
            Method::DecisionGet,
            json!({
                "run_id": run_id,
                "decision_id": target_decision,
            }),
            flags,
            transport,
            None,
        )
        .await
    }
}

async fn handle_say(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(run_id) = sub.first() else {
        return CliOutput::err("yunta say: missing `<run> <message>`\n".into(), 2);
    };
    let interrupt = sub.iter().any(|a| a == "--interrupt");
    let message_parts: Vec<&str> = sub
        .iter()
        .skip(1)
        .filter(|a| a.as_str() != "--interrupt")
        .map(String::as_str)
        .collect();
    if message_parts.is_empty() {
        return CliOutput::err("yunta say: missing `<message>`\n".into(), 2);
    }
    let method = if interrupt {
        Method::SessionInterrupt
    } else {
        Method::SessionSteer
    };
    exec_and_render(
        method,
        json!({ "run_id": run_id, "message": message_parts.join(" ") }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_grant(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let (Some(run_id), Some(amount_s)) = (sub.first(), sub.get(1)) else {
        return CliOutput::err("yunta grant: usage: yunta grant <run> <amount>\n".into(), 2);
    };
    let Ok(amount) = amount_s.parse::<u64>() else {
        return CliOutput::err(format!("yunta grant: invalid amount `{amount_s}`\n"), 2);
    };
    exec_and_render(
        Method::RunGrant,
        json!({ "run_id": run_id, "additional_weighted_tokens": amount }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_resume(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let Some(run_id) = sub.first() else {
        return CliOutput::err("yunta resume: missing `<run>`\n".into(), 2);
    };
    let mut grant: Option<u64> = None;
    let mut runner: Option<String> = None;
    let mut i = 1;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--grant") => {
                if let Some(val) = sub.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                    grant = Some(val);
                }
                i += 2;
            }
            Some("--runner") => {
                runner = sub.get(i + 1).cloned();
                i += 2;
            }
            _ => i += 1,
        }
    }
    if let Some(amount) = grant {
        if let Err(err) = transport
            .invoke(
                Method::RunGrant,
                json!({ "run_id": run_id, "additional_weighted_tokens": amount }),
            )
            .await
        {
            return render_error_output(&err, flags);
        }
    }
    exec_and_render(
        Method::RunResume,
        json!({ "run_id": run_id, "runner_override": runner }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_stats(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let mut run_id: Option<String> = None;
    let mut workflow: Option<String> = None;
    let mut i = 0;
    while i < sub.len() {
        match sub.get(i).map(String::as_str) {
            Some("--workflow") => {
                workflow = sub.get(i + 1).cloned();
                i += 2;
            }
            Some(other) if !other.starts_with('-') && run_id.is_none() => {
                run_id = Some(other.to_string());
                i += 1;
            }
            _ => i += 1,
        }
    }
    exec_and_render(
        Method::RunStats,
        json!({ "run_id": run_id, "workflow": workflow }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_pack(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("list");
    let global = sub.iter().any(|a| a == "--global");
    let yes = sub.iter().any(|a| a == "--yes");
    let positional: Vec<&String> = sub.iter().skip(1).filter(|a| !a.starts_with('-')).collect();
    let method = match action {
        "list" => Method::PackList,
        "add" => Method::PackAdd,
        "update" => Method::PackUpdate,
        "remove" => Method::PackRemove,
        "audit" => Method::PackAudit,
        "new" => Method::PackNew,
        other => return CliOutput::err(format!("yunta pack: unknown subcommand `{other}`\n"), 2),
    };
    let params = match method {
        Method::PackAdd | Method::PackUpdate => json!({
            "source": positional.first().copied(),
            "global": global,
            "yes": yes,
        }),
        Method::PackRemove | Method::PackNew => json!({
            "name": positional.first().copied(),
            "global": global,
        }),
        _ => json!({ "global": global }),
    };
    exec_and_render(method, params, flags, transport, None).await
}

async fn handle_verify(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    if let Some(pos) = sub.iter().position(|a| a == "--queue-item") {
        let Some(item_id) = sub.get(pos + 1) else {
            return CliOutput::err("yunta verify --queue-item: missing `<item-id>`\n".into(), 2);
        };
        return exec_and_render(
            Method::MergeQueueVerify,
            json!({ "item_id": item_id }),
            flags,
            transport,
            None,
        )
        .await;
    }
    run_id_method(Method::RunVerify, "verify", sub, flags, transport).await
}

fn find_flag(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|pos| args.get(pos + 1).cloned())
}

async fn handle_merge_queue(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("status");
    let rest = sub.get(1..).unwrap_or(&[]);
    match action {
        "status" => {
            let project_id = find_flag(rest, "--project");
            exec_and_render(
                Method::MergeQueueStatus,
                json!({ "project_id": project_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        "enqueue" => {
            let Some(pr_str) = find_flag(rest, "--pr") else {
                return CliOutput::err("yunta merge-queue enqueue: missing `--pr <number>`\n".into(), 2);
            };
            let Ok(pr_number) = pr_str.parse::<u64>() else {
                return CliOutput::err("yunta merge-queue enqueue: invalid `--pr` number\n".into(), 2);
            };
            let Some(run_id) = find_flag(rest, "--run") else {
                return CliOutput::err("yunta merge-queue enqueue: missing `--run <run-id>`\n".into(), 2);
            };
            let Some(branch_name) = find_flag(rest, "--branch") else {
                return CliOutput::err("yunta merge-queue enqueue: missing `--branch <name>`\n".into(), 2);
            };
            let target_branch = find_flag(rest, "--target").unwrap_or_else(|| "main".to_string());
            let pr_head_sha = find_flag(rest, "--sha").unwrap_or_else(|| "HEAD".to_string());
            let project_id = find_flag(rest, "--project");
            exec_and_render(
                Method::MergeQueueEnqueue,
                json!({
                    "project_id": project_id,
                    "pr_number": pr_number,
                    "run_id": run_id,
                    "branch_name": branch_name,
                    "target_branch": target_branch,
                    "pr_head_sha": pr_head_sha,
                }),
                flags,
                transport,
                None,
            )
            .await
        }
        "pause" => {
            let Some(item_id) = rest.first() else {
                return CliOutput::err("yunta merge-queue pause: missing `<item-id>`\n".into(), 2);
            };
            exec_and_render(
                Method::MergeQueuePause,
                json!({ "item_id": item_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        "resume" => {
            let Some(item_id) = rest.first() else {
                return CliOutput::err("yunta merge-queue resume: missing `<item-id>`\n".into(), 2);
            };
            exec_and_render(
                Method::MergeQueueResume,
                json!({ "item_id": item_id }),
                flags,
                transport,
                None,
            )
            .await
        }
        "evict" => {
            let Some(item_id) = rest.first() else {
                return CliOutput::err("yunta merge-queue evict: missing `<item-id>`\n".into(), 2);
            };
            let reason = find_flag(rest, "--reason").unwrap_or_else(|| "manual eviction".to_string());
            exec_and_render(
                Method::MergeQueueEvict,
                json!({ "item_id": item_id, "reason": reason }),
                flags,
                transport,
                None,
            )
            .await
        }
        other => CliOutput::err(
            format!("yunta merge-queue: unknown subcommand `{other}` (expected enqueue|status|pause|resume|evict)\n"),
            2,
        ),
    }
}

async fn handle_initiative(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("list");
    let rest = sub.get(1..).unwrap_or(&[]);
    match action {
        "list" => exec_and_render(Method::InitiativeList, json!({}), flags, transport, None).await,
        "define" | "check" => {
            let Some(path) = rest.first() else {
                return CliOutput::err(format!("yunta initiative {action}: missing `<spec.json>`\n"), 2);
            };
            let raw = match tokio::fs::read_to_string(path).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta initiative {action}: cannot read `{path}`: {err}\n"),
                        1,
                    );
                }
            };
            let spec: serde_json::Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta initiative {action}: invalid JSON spec: {err}\n"),
                        2,
                    );
                }
            };
            let method = if action == "define" {
                Method::InitiativeDefine
            } else {
                Method::InitiativeCheck
            };
            exec_and_render(method, json!({ "spec": spec }), flags, transport, None).await
        }
        "start" | "get" | "pause" | "resume" | "abort" => {
            let Some(id) = rest.first() else {
                return CliOutput::err(format!("yunta initiative {action}: missing `<id>`\n"), 2);
            };
            let method = match action {
                "start" => Method::InitiativeStart,
                "get" => Method::InitiativeGet,
                "pause" => Method::InitiativePause,
                "resume" => Method::InitiativeResume,
                _ => Method::InitiativeAbort,
            };
            exec_and_render(method, json!({ "id": id }), flags, transport, None).await
        }
        other => CliOutput::err(
            format!("yunta initiative: unknown subcommand `{other}` (expected define|check|start|get|list|pause|resume|abort)\n"),
            2,
        ),
    }
}

async fn handle_deployment(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    if sub.first().map(String::as_str) != Some("status") {
        return CliOutput::err("yunta deployment: expected `status --env <env> --sha <merge-sha> --outcome <deployed|rolled_back|failed>`\n".into(), 2);
    }
    let rest = sub.get(1..).unwrap_or(&[]);
    let environment = find_flag(rest, "--env").unwrap_or_else(|| "production".to_string());
    let Some(merge_sha) = find_flag(rest, "--sha") else {
        return CliOutput::err(
            "yunta deployment status: missing `--sha <merge-sha>`\n".into(),
            2,
        );
    };
    let outcome = find_flag(rest, "--outcome").unwrap_or_else(|| "deployed".to_string());
    let project_id = find_flag(rest, "--project");
    exec_and_render(
        Method::DeploymentStatus,
        json!({
            "project_id": project_id,
            "environment": environment,
            "merge_sha": merge_sha,
            "outcome": outcome,
        }),
        flags,
        transport,
        None,
    )
    .await
}

async fn handle_provider(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("status");
    let method = match action {
        "list" => Method::ProviderList,
        "models" => Method::ProviderModels,
        "status" => Method::ProviderStatus,
        other => {
            return CliOutput::err(format!("yunta provider: unknown subcommand `{other}`\n"), 2);
        }
    };
    exec_and_render(method, json!({}), flags, transport, None).await
}

async fn handle_config(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    if sub.first().map(String::as_str) == Some("save") {
        let Some(path) = sub.get(1) else {
            return CliOutput::err("yunta config save: missing `<file>`\n".into(), 2);
        };
        let source = match tokio::fs::read_to_string(path).await {
            Ok(s) => s,
            Err(err) => {
                return CliOutput::err(
                    format!("yunta config save: cannot read `{path}`: {err}\n"),
                    1,
                );
            }
        };
        return exec_and_render(
            Method::ConfigSave,
            json!({ "source": source }),
            flags,
            transport,
            None,
        )
        .await;
    }
    exec_and_render(Method::ConfigGet, json!({}), flags, transport, None).await
}

async fn handle_doctor(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    if sub.iter().any(|a| a == "--rebuild") {
        return exec_and_render(Method::DaemonRebuild, json!({}), flags, transport, None).await;
    }
    if let Some(pos) = sub.iter().position(|a| a == "--box") {
        let mut cmd_slice = sub.get(pos + 1..).unwrap_or(&[]);
        if cmd_slice.first().map(String::as_str) == Some("--") {
            cmd_slice = cmd_slice.get(1..).unwrap_or(&[]);
        }
        if cmd_slice.is_empty() {
            return CliOutput::err("yunta doctor --box: missing command after `--`\n".into(), 2);
        }
        return exec_and_render(
            Method::BoxRun,
            json!({ "command": cmd_slice }),
            flags,
            transport,
            None,
        )
        .await;
    }
    exec_and_render(Method::DaemonStatus, json!({}), flags, transport, None).await
}

async fn handle_daemon(
    sub: &[String],
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
) -> CliOutput {
    let action = sub.first().map(String::as_str).unwrap_or("status");
    let method = match action {
        "status" => Method::DaemonStatus,
        "stop" => Method::DaemonStop,
        "restart" => Method::DaemonRestart,
        other => {
            return CliOutput::err(format!("yunta daemon: unknown subcommand `{other}`\n"), 2);
        }
    };
    exec_and_render(method, json!({}), flags, transport, None).await
}

async fn exec_and_render(
    method: Method,
    params: Value,
    flags: &GlobalFlags,
    transport: &dyn CliTransport,
    graph_format: Option<&str>,
) -> CliOutput {
    match transport.invoke(method, params).await {
        Ok(val) => format_method_output(method, &val, flags, graph_format),
        Err(err) => render_error_output(&err, flags),
    }
}

fn format_method_output(
    method: Method,
    val: &Value,
    flags: &GlobalFlags,
    graph_format: Option<&str>,
) -> CliOutput {
    if flags.json {
        let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
        return CliOutput::ok(format!("{pretty}\n"));
    }
    if method == Method::WorkflowGraph {
        if let Ok(graph) = serde_json::from_value::<WorkflowGraphView>(val.clone()) {
            match graph_format {
                Some("mermaid") => {
                    return CliOutput::ok(format!(
                        "{}\n",
                        yunta_render::views::format_graph_mermaid(&graph)
                    ));
                }
                Some("dot") => {
                    return CliOutput::ok(format!(
                        "{}\n",
                        yunta_render::views::format_graph_dot(&graph)
                    ));
                }
                _ => {
                    return CliOutput::ok(format!(
                        "{}\n",
                        draw_doc(&yunta_render::views::render_workflow_graph(&graph), flags)
                    ));
                }
            }
        }
    }

    let doc: Option<Doc> = match method {
        Method::RunGet
        | Method::RunStart
        | Method::RunStop
        | Method::RunResume
        | Method::RunGrant
        | Method::RunClose
        | Method::RunSync => serde_json::from_value::<RunView>(val.clone())
            .ok()
            .map(|r| yunta_render::views::render_run_status(&r)),
        Method::RunList => serde_json::from_value::<Page<RunView>>(val.clone())
            .ok()
            .map(|p| yunta_render::views::render_run_list(&p.items)),
        Method::RunPreflight => serde_json::from_value::<PreflightReport>(val.clone())
            .ok()
            .map(|r| yunta_render::views::render_preflight(&r)),
        Method::RunReceipt => serde_json::from_value::<Receipt>(val.clone())
            .ok()
            .map(|r| yunta_render::views::render_receipt(&r)),
        Method::RunVerify => serde_json::from_value::<VerifyReport>(val.clone())
            .ok()
            .map(|r| yunta_render::views::render_verify(&r)),
        Method::RunStats => serde_json::from_value::<StatsView>(val.clone())
            .ok()
            .map(|s| yunta_render::views::render_stats(&s)),
        Method::DecisionGet | Method::DecisionNote => {
            serde_json::from_value::<DecisionView>(val.clone())
                .ok()
                .map(|d| yunta_render::plan::render_decision(&d))
        }
        Method::DecisionResolve => serde_json::from_value::<RunView>(val.clone())
            .ok()
            .map(|r| yunta_render::views::render_run_status(&r)),
        Method::WorkflowList => serde_json::from_value::<Page<WorkflowSummaryView>>(val.clone())
            .ok()
            .map(|p| yunta_render::views::render_workflow_list(&p.items)),
        Method::WorkflowGet => serde_json::from_value::<WorkflowSourceView>(val.clone())
            .ok()
            .map(|w| yunta_render::views::render_workflow_show(&w)),
        Method::WorkflowCheck => serde_json::from_value::<WorkflowCheckView>(val.clone())
            .ok()
            .map(|w| yunta_render::views::render_workflow_check(&w)),
        Method::DaemonStatus => serde_json::from_value::<DaemonStatusView>(val.clone())
            .ok()
            .map(|s| yunta_render::views::render_daemon_status(&s)),
        Method::PackList => serde_json::from_value::<Page<PackSummary>>(val.clone())
            .ok()
            .map(|p| yunta_render::views::render_pack_list(&p.items)),
        Method::ProviderList | Method::ProviderStatus => {
            serde_json::from_value::<Vec<ProviderStatusView>>(val.clone())
                .ok()
                .map(|p| yunta_render::views::render_provider_list(&p))
        }
        _ => None,
    };

    if let Some(d) = doc {
        CliOutput::ok(format!("{}\n", draw_doc(&d, flags)))
    } else {
        let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
        CliOutput::ok(format!("{pretty}\n"))
    }
}

fn render_error_output(err: &ProtocolError, flags: &GlobalFlags) -> CliOutput {
    let code = match err.code {
        ErrorCode::Invalid | ErrorCode::Conflict => 2,
        _ => 1,
    };
    if flags.json {
        let pretty = serde_json::to_string_pretty(err).unwrap_or_else(|_| err.to_string());
        CliOutput::err(format!("{pretty}\n"), code)
    } else {
        let rendered = draw_doc(&yunta_render::views::render_error(err), flags);
        CliOutput::err(format!("{rendered}\n"), code)
    }
}

fn draw_doc(doc: &Doc, flags: &GlobalFlags) -> String {
    let names = EnvNames::new(
        "YUNTA_LOOK",
        "YUNTA_HYPERLINKS",
        "YUNTA_GLYPHS",
        "YUNTA_MOTION",
    );
    let env = TerminalEnv::from_lookup(|k| std::env::var(k).ok(), &names, false, false);
    let cols = env.columns().unwrap_or(DEFAULT_TERMINAL_COLUMNS);
    let glyphs = env.glyphs();
    let paint = match flags.color {
        ColorWhen::Never => Paint::Plain,
        when => env.paint(false, when),
    };
    let cells = Cells {
        width: Width::exact(cols),
        glyphs,
        motion: Motion::Still,
        letters: match glyphs {
            Glyphs::Ascii => Letters::Ascii,
            Glyphs::Unicode => Letters::AsWritten,
        },
    };
    Terminal::new(cells, paint).draw(doc)
}

fn skeleton_yaml(shape: &str) -> &'static str {
    match shape {
        "lint-fix" => {
            "version: 1\ndescription: Run check and fix failures.\ndefaults:\n  runner: builder\n  on_failure: { \"*\": ask }\nnodes:\n  check:\n    kind: command\n    run: test\n  fix:\n    kind: agent\n    standby: true\n    prompt: Fix the failing test.\n"
        }
        "tasks" => {
            "version: 1\ndescription: Plan, approve, and execute tasks.\ndefaults:\n  runner: builder\n  on_failure: { \"*\": ask }\nnodes:\n  plan:\n    kind: agent\n    prompt: Write a verified task plan.\n    outputs:\n      tasks: tasks\n  approve:\n    kind: gate\n    shows: [nodes.plan.tasks]\n    options:\n      - { id: approve, label: Approve plan }\n      - { id: adjust, label: Adjust plan, to: plan, max: 3 }\n  implement:\n    kind: tasks\n    plan: nodes.plan.tasks\n    after: [approve]\n    prompt: Implement the assigned task.\n"
        }
        _ => {
            "version: 1\ndescription: Single agent workflow.\ndefaults:\n  runner: builder\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    permissions: edit\n    scope: tree\n    prompt: Complete the requested change.\n"
        }
    }
}

/// Generates a completion script for `bash`, `zsh`, or `fish`.
pub fn completions_script(shell: &str) -> Result<String, String> {
    let cmds = "init project new show check graph list run status decide say stop resume grant close sync receipt verify stats events token schedule webhook policy audit open backup restore diagnose pack provider config doctor gc daemon schema mcp tui completions";
    match shell {
        "bash" => Ok(format!(
            "_yunta_completions() {{\n  COMPREPLY=( $(compgen -W \"{cmds}\" -- \"${{COMP_WORDS[COMP_CWORD]}}\") )\n}}\ncomplete -F _yunta_completions yunta\n"
        )),
        "zsh" => Ok(format!(
            "#compdef yunta\n_yunta() {{\n  local -a commands\n  commands=({cmds})\n  _describe 'command' commands\n}}\ncompdef _yunta yunta\n"
        )),
        "fish" => Ok(format!(
            "complete -c yunta -f -a \"{cmds}\"\n"
        )),
        other => Err(format!(
            "yunta completions: unsupported shell `{other}` (expected bash, zsh, or fish)"
        )),
    }
}

/// Renders a local service unit manifest for `yunta daemon install` (launchd on
/// macOS, systemd user unit on Linux).
#[must_use]
pub fn daemon_install_manifest(bin: &std::path::Path, socket: &std::path::Path) -> String {
    if cfg!(target_os = "macos") {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>dev.yunta.daemon</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>daemon</string>\n    <string>start</string>\n    <string>--socket</string>\n    <string>{}</string>\n  </array>\n  <key>KeepAlive</key><true/>\n</dict>\n</plist>\n",
            bin.display(),
            socket.display()
        )
    } else {
        format!(
            "[Unit]\nDescription=Yunta local daemon\n\n[Service]\nExecStart={} daemon start --socket {}\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n",
            bin.display(),
            socket.display()
        )
    }
}

fn usage_text() -> String {
    format!(
        "yunta {}\n\
         Usage: yunta [global-flags] <command> [args]\n\n\
         Global flags: --json, --color <auto|always|never>, --socket <path>, --server <host:port>, --token <tok>\n\
         Commands: init, project, new, show, check, graph, list, run, status, decide, say,\n\
                   stop, resume, grant, close, sync, receipt, verify, stats, events,\n\
                   token, schedule, webhook, policy, audit, open, backup, restore, diagnose,\n\
                   pack, provider, config, doctor, gc, daemon, schema, mcp, tui, completions\n",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_non_internal_protocol_method_has_cli_and_mcp_mapping() {
        for &method in Method::ALL {
            if method.is_internal() {
                assert!(cli_command_for_method(method).is_none());
            } else {
                assert!(
                    cli_command_for_method(method).is_some(),
                    "protocol method `{}` is missing a CLI command mapping",
                    method.name()
                );
                let tool = yunta_mcp::tool_name(method);
                assert_eq!(
                    yunta_mcp::method_for_tool(&tool),
                    Some(method),
                    "protocol method `{}` is missing an MCP tool mapping",
                    method.name()
                );
            }
        }
    }

    #[test]
    fn parses_note_address_with_and_without_passage() {
        let (part, passage) =
            parse_note_address("4-6@task:global-flag:crates/cli/src/pack.rs").unwrap();
        assert_eq!(part.to_string(), "task:global-flag:crates/cli/src/pack.rs");
        let p = passage.unwrap();
        assert_eq!(p.start, 4);
        assert_eq!(p.end, 6);

        let (plain_part, no_passage) = parse_note_address("task:global-flag").unwrap();
        assert_eq!(plain_part.to_string(), "task:global-flag");
        assert!(no_passage.is_none());
    }
}
