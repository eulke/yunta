//! Protocol method routing and Surco terminal rendering for the `yunta` CLI.
//!
//! Every non-internal protocol [`Method`] maps to a typed `clap` subcommand in
//! [`crate::cli`] so CLI and MCP share the exact same daemon protocol and event
//! semantics.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::io::IsTerminal;
use std::pin::Pin;

use serde_json::{json, Value};
use surco_cli::{ColorWhen, EnvNames, Paint, Terminal, TerminalEnv};
use surco_core::Doc;
use yunta_domain::document::{Part, Passage};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::views::{
    DecisionSummaryView, ExpectedRevision, Page, PreflightReport, WorkflowCheckView,
    WorkflowGraphView, WorkflowPlace, WorkflowSourceView,
};

pub use crate::cli::{completions_script, GlobalFlags};
use crate::cli::{
    AdoptionAction, AskArg, AuditAction, CheckArgs, Cli, Command, ConfigAction, DaemonAction,
    DecideArgs, DeploymentAction, EventsAction, EventsArgs, GraphFormat, IngestAction,
    InitiativeAction, KnowledgeAction, LearningAction, MergeQueueAction, MetricsAction, PackAction,
    PolicyAction, ProjectAction, ProviderAction, RunArgs, ScheduleAction, TokenAction,
    WebhookAction, WorkspaceAction,
};

/// Environment variable names consulted for Surco terminal policy detection.
pub const YUNTA_ENV_NAMES: EnvNames = EnvNames::new(
    "YUNTA_LOOK",
    "YUNTA_HYPERLINKS",
    "YUNTA_GLYPHS",
    "YUNTA_MOTION",
);

/// Measured TTY status and terminal column width for stdout and stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamContext {
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    pub measured_columns: Option<usize>,
}

impl StreamContext {
    /// Probes real process stdout/stderr TTY state and terminal column width.
    #[must_use]
    pub fn detect() -> Self {
        let stdout_tty = std::io::stdout().is_terminal();
        let stderr_tty = std::io::stderr().is_terminal();
        let measured_columns = if stdout_tty || stderr_tty {
            surco_tty::terminal_size()
                .ok()
                .map(|(cols, _rows)| usize::from(cols))
                .filter(|&c| c > 0)
        } else {
            None
        };
        Self {
            stdout_tty,
            stderr_tty,
            measured_columns,
        }
    }

    /// Non-interactive stream context for deterministic unit tests.
    #[must_use]
    pub const fn non_tty() -> Self {
        Self {
            stdout_tty: false,
            stderr_tty: false,
            measured_columns: None,
        }
    }

    /// Computes `(stdout_paint, stderr_paint)` honoring `color` and environment variables.
    #[must_use]
    pub fn stream_paints(self, color: ColorWhen) -> (Paint, Paint) {
        let env = TerminalEnv::from_lookup(
            |k| std::env::var(k).ok(),
            &YUNTA_ENV_NAMES,
            self.stdout_tty,
            self.stderr_tty,
        );
        (
            env.paint(self.stdout_tty, color),
            env.paint(self.stderr_tty, color),
        )
    }
}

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
    pub(crate) fn ok(stdout: String) -> Self {
        Self {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        }
    }

    pub(crate) fn err(stderr: String, exit_code: u8) -> Self {
        Self {
            stdout: String::new(),
            stderr,
            exit_code,
        }
    }
}

/// Returns the CLI command name that owns `method`, or `None` for internal
/// transport and worker methods.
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
        Method::ConfigGet => Some("config show"),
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

/// Pre-scans argv for `--color <when>` or `--color=<when>` so clap help and
/// usage errors use the caller's color preference before full parsing completes.
#[must_use]
pub fn prescan_color_when(args: &[OsString]) -> ColorWhen {
    let mut i = 0;
    while i < args.len() {
        let Some(raw) = args.get(i).and_then(|s| s.to_str()) else {
            i += 1;
            continue;
        };
        if raw == "--" {
            break;
        }
        if let Some(val) = raw.strip_prefix("--color=") {
            return parse_color_value(val);
        }
        if raw == "--color" {
            if let Some(val) = args.get(i + 1).and_then(|s| s.to_str()) {
                return parse_color_value(val);
            }
        }
        i += 1;
    }
    ColorWhen::Auto
}

fn parse_color_value(val: &str) -> ColorWhen {
    match val {
        "always" => ColorWhen::Always,
        "never" => ColorWhen::Never,
        _ => ColorWhen::Auto,
    }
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

/// Parses `raw_args` (without `argv[0]`) through `clap` and executes the command
/// against `transport` using detected process TTY state.
pub async fn run_cli_with_transport(
    raw_args: &[String],
    transport: &dyn CliTransport,
) -> CliOutput {
    run_cli_with_context(raw_args, transport, StreamContext::detect()).await
}

/// Parses `raw_args` (without `argv[0]`) through `clap` and executes the command
/// against `transport` under an explicit [`StreamContext`].
pub async fn run_cli_with_context(
    raw_args: &[String],
    transport: &dyn CliTransport,
    stream: StreamContext,
) -> CliOutput {
    let mut argv: Vec<OsString> = Vec::with_capacity(raw_args.len() + 1);
    argv.push(OsString::from("yunta"));
    argv.extend(raw_args.iter().map(OsString::from));

    let color = prescan_color_when(&argv);
    let (stdout_paint, stderr_paint) = stream.stream_paints(color);
    match crate::help::parse_cli(&argv, stdout_paint, stderr_paint) {
        Ok(cli) => execute_parsed(cli, transport, stream).await,
        Err(err) => {
            let rendered = err.render().ansi().to_string();
            let code = u8::try_from(err.exit_code()).unwrap_or(2);
            if err.use_stderr() {
                CliOutput::err(rendered, code)
            } else {
                CliOutput::ok(rendered)
            }
        }
    }
}

/// Executes an already-parsed [`Cli`] command against `transport`.
pub async fn execute_parsed(
    cli: Cli,
    transport: &dyn CliTransport,
    stream: StreamContext,
) -> CliOutput {
    let flags = cli.global_flags();
    let Some(command) = cli.command else {
        return exec_and_render(
            Method::RunList,
            json!({ "all": false }),
            &flags,
            stream,
            transport,
            None,
        )
        .await;
    };

    match command {
        Command::Init { force } => {
            exec_and_render(
                Method::ProjectInit,
                json!({ "force": force }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Project { action } => match action {
            ProjectAction::List => {
                exec_and_render(Method::ProjectList, json!({}), &flags, stream, transport, None)
                    .await
            }
            ProjectAction::Add { name, path } => {
                exec_and_render(
                    Method::ProjectAdd,
                    json!({ "name": name, "path": path }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            }
            ProjectAction::Remove { name } => {
                exec_and_render(
                    Method::ProjectRemove,
                    json!({ "name": name }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            }
            ProjectAction::Show { name } => {
                exec_and_render(
                    Method::ProjectGet,
                    json!({ "name": name }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            }
        },
        Command::New {
            workflow,
            shape,
            force,
            global,
            project,
        } => {
            let place = if global {
                WorkflowPlace::Person
            } else if let Some(proj) = project {
                WorkflowPlace::OtherProject { project: proj }
            } else {
                WorkflowPlace::Project
            };
            handle_new(&workflow, shape.as_str(), force, place, &flags, stream, transport).await
        }
        Command::Show {
            workflow,
            global,
            project,
        } => {
            let place = if global {
                Some(WorkflowPlace::Person)
            } else {
                project.map(|p| WorkflowPlace::OtherProject { project: p })
            };
            exec_and_render(
                Method::WorkflowGet,
                json!({ "name": workflow, "place": place }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Check(args) => handle_check(args, &flags, stream, transport).await,
        Command::Graph {
            workflow,
            run,
            format,
        } => {
            let fmt = match format {
                GraphFormat::Diagram => None,
                GraphFormat::Mermaid => Some("mermaid"),
                GraphFormat::Dot => Some("dot"),
            };
            exec_and_render(
                Method::WorkflowGraph,
                json!({ "workflow": workflow, "run_id": run }),
                &flags,
                stream,
                transport,
                fmt,
            )
            .await
        }
        Command::List { runs, all } => {
            if runs {
                exec_and_render(
                    Method::RunList,
                    json!({ "all": all }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            } else {
                exec_and_render(Method::WorkflowList, json!({}), &flags, stream, transport, None)
                    .await
            }
        }
        Command::Run(args) => handle_run(args, &flags, stream, transport).await,
        Command::Status { run, .. } => {
            exec_and_render(
                Method::RunGet,
                json!({ "run_id": run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Decide(args) => handle_decide(args, &flags, stream, transport).await,
        Command::Say {
            run,
            interrupt,
            session,
            message,
        } => {
            let msg_text = message.join(" ");
            if !interrupt && msg_text.trim().is_empty() {
                return CliOutput::err("yunta say: missing `<message>`\n".into(), 2);
            }
            let method = if interrupt {
                Method::SessionInterrupt
            } else {
                Method::SessionSteer
            };
            let msg_val = if msg_text.trim().is_empty() {
                None
            } else {
                Some(msg_text)
            };
            exec_and_render(
                method,
                json!({ "run_id": run, "session_id": session, "message": msg_val }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Stop { run } => {
            exec_and_render(
                Method::RunStop,
                json!({ "run_id": run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Resume {
            run,
            grant,
            cap,
            runner,
        } => {
            if let Some(amount) = grant {
                if let Err(err) = transport
                    .invoke(
                        Method::RunGrant,
                        json!({ "run_id": run, "cap": cap.as_str(), "amount": amount }),
                    )
                    .await
                {
                    return render_error_output(&err, &flags, stream);
                }
            }
            exec_and_render(
                Method::RunResume,
                json!({ "run_id": run, "grant_tokens": grant, "runner_override": runner }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Grant { run, amount, cap } => {
            exec_and_render(
                Method::RunGrant,
                json!({ "run_id": run, "cap": cap.as_str(), "amount": amount }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Close { run } => {
            exec_and_render(
                Method::RunClose,
                json!({ "run_id": run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Sync { run } => {
            exec_and_render(
                Method::RunSync,
                json!({ "run_id": run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Receipt { run } => {
            exec_and_render(
                Method::RunReceipt,
                json!({ "run_id": run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Verify { run, queue_item } => {
            if let Some(item_id) = queue_item {
                exec_and_render(
                    Method::MergeQueueVerify,
                    json!({ "item_id": item_id }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            } else if let Some(run_id) = run {
                exec_and_render(
                    Method::RunVerify,
                    json!({ "run_id": run_id }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            } else {
                CliOutput::err("yunta verify: specify `<run>` or `--queue-item <id>`\n".into(), 2)
            }
        }
        Command::Stats { run, workflow } => {
            exec_and_render(
                Method::RunStats,
                json!({ "run_id": run, "workflow": workflow }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Events(args) => handle_events(args, &flags, stream, transport).await,
        Command::Open { run } => handle_open(run.as_deref(), &flags, stream, transport).await,
        Command::Pack { action } => handle_pack(action, &flags, stream, transport).await,
        Command::Provider { action } => {
            let method = match action {
                ProviderAction::List => Method::ProviderList,
                ProviderAction::Models => Method::ProviderModels,
                ProviderAction::Status => Method::ProviderStatus,
            };
            exec_and_render(method, json!({}), &flags, stream, transport, None).await
        }
        Command::Config { action } => handle_config(action, &flags, stream, transport).await,
        Command::Schedule { action } => handle_schedule(action, &flags, stream, transport).await,
        Command::Webhook { action } => handle_webhook(action, &flags, stream, transport).await,
        Command::Policy { action } => handle_policy(action, &flags, stream, transport).await,
        Command::Audit { action } => handle_audit(action, &flags, stream, transport).await,
        Command::Doctor {
            session,
            rebuild,
            box_mode,
            command,
        } => {
            if rebuild {
                return exec_and_render(
                    Method::DaemonRebuild,
                    json!({}),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await;
            }
            if box_mode {
                if command.is_empty() {
                    return CliOutput::err(
                        "yunta doctor --box: missing command after `--`\n".into(),
                        2,
                    );
                }
                return exec_and_render(
                    Method::BoxRun,
                    json!({ "command": command }),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await;
            }
            if session {
                return exec_and_render(
                    Method::ProviderStatus,
                    json!({}),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await;
            }
            exec_and_render(
                Method::DaemonStatus,
                json!({}),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Gc { dry_run } => {
            exec_and_render(
                Method::DaemonGc,
                json!({ "dry_run": dry_run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Diagnose { run } => {
            exec_and_render(
                Method::DaemonDiagnose,
                json!({ "run_id": run }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Backup { destination } => {
            exec_and_render(
                Method::DaemonBackup,
                json!({ "destination": destination.to_string_lossy() }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Daemon { action } => match action {
            DaemonAction::Status => {
                exec_and_render(Method::DaemonStatus, json!({}), &flags, stream, transport, None)
                    .await
            }
            DaemonAction::Stop => {
                exec_and_render(Method::DaemonStop, json!({}), &flags, stream, transport, None)
                    .await
            }
            DaemonAction::Restart => {
                exec_and_render(
                    Method::DaemonRestart,
                    json!({}),
                    &flags,
                    stream,
                    transport,
                    None,
                )
                .await
            }
            #[cfg(unix)]
            DaemonAction::Start { .. } | DaemonAction::Install => CliOutput::err(
                "daemon start and install run locally via the `yunta` binary\n".into(),
                2,
            ),
        },
        Command::Token { action } => handle_token(action, &flags, stream, transport).await,
        Command::Schema { document } => {
            exec_and_render(
                Method::DocumentShape,
                json!({ "kind": document }),
                &flags,
                stream,
                transport,
                None,
            )
            .await
        }
        Command::Workspace { action } => handle_workspace(action, &flags, stream, transport).await,
        Command::Ingest { action } => handle_ingest(action, &flags, stream, transport).await,
        Command::Knowledge { action } => handle_knowledge(action, &flags, stream, transport).await,
        Command::Learning { action } => handle_learning(action, &flags, stream, transport).await,
        Command::Metrics { action } => {
            let method = match action {
                MetricsAction::Summary => Method::MetricsSummary,
                MetricsAction::Flaky => Method::MetricsFlaky,
                MetricsAction::Export => Method::MetricsExport,
            };
            exec_and_render(method, json!({}), &flags, stream, transport, None).await
        }
        Command::MergeQueue { action } => {
            handle_merge_queue(action, &flags, stream, transport).await
        }
        Command::Initiative { action } => handle_initiative(action, &flags, stream, transport).await,
        Command::Adoption { action } => handle_adoption(action, &flags, stream, transport).await,
        Command::Deployment { action } => handle_deployment(action, &flags, stream, transport).await,
        Command::Completions { shell } => {
            let name = match shell {
                crate::cli::CompletionShell::Bash => "bash",
                crate::cli::CompletionShell::Zsh => "zsh",
                crate::cli::CompletionShell::Fish => "fish",
                crate::cli::CompletionShell::PowerShell => "powershell",
                crate::cli::CompletionShell::Elvish => "elvish",
            };
            match completions_script(name) {
                Ok(script) => CliOutput::ok(script),
                Err(msg) => CliOutput::err(format!("{msg}\n"), 2),
            }
        }
        Command::Login { .. } => CliOutput::err(
            "yunta login: configure `--server <url>` and `--token <tok>` (or OIDC issuer on a remote server)\n"
                .into(),
            2,
        ),
        Command::Tui | Command::Mcp => CliOutput::err(
            "interactive `tui` and `mcp` commands must be started via the `yunta` binary\n".into(),
            2,
        ),
        #[cfg(unix)]
        Command::Restore { .. }
        | Command::Bridge { .. }
        | Command::SessionBridge
        | Command::SandboxHelper { .. } => CliOutput::err(
            "host-local commands must be started via the `yunta` binary\n".into(),
            2,
        ),
    }
}

async fn handle_new(
    name: &str,
    shape: &str,
    force: bool,
    place: WorkflowPlace,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    let source = skeleton_yaml(shape);
    let expected = if force {
        match transport
            .invoke(Method::WorkflowGet, json!({ "name": name, "place": place }))
            .await
        {
            Ok(val) => match serde_json::from_value::<WorkflowSourceView>(val) {
                Ok(view) => ExpectedRevision::Revision {
                    sha256: view.revision,
                },
                Err(_) => ExpectedRevision::Absent,
            },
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
        stream,
        transport,
        None,
    )
    .await
}

async fn handle_check(
    args: CheckArgs,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    if let Some(path) = args.config {
        let params = json!({
            "path": path.to_string_lossy(),
            "scope": args.scope.map(crate::cli::ConfigScopeArg::as_str),
        });
        return exec_and_render(Method::ConfigCheck, params, flags, stream, transport, None).await;
    }
    let Some(target) = args.workflow else {
        return CliOutput::err(
            "yunta check: specify `<workflow>` or `--config <path>`\n".into(),
            2,
        );
    };
    let is_file = tokio::fs::metadata(&target)
        .await
        .is_ok_and(|meta| meta.is_file());
    let params = if is_file {
        match tokio::fs::read_to_string(&target).await {
            Ok(source) => json!({ "source": source, "profile": args.profile.as_str() }),
            Err(err) => {
                return CliOutput::err(format!("yunta check: cannot read `{target}`: {err}\n"), 1);
            }
        }
    } else {
        json!({ "name": target, "profile": args.profile.as_str() })
    };
    exec_and_render(
        Method::WorkflowCheck,
        params,
        flags,
        stream,
        transport,
        None,
    )
    .await
}

async fn handle_run(
    args: RunArgs,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();
    for kv in args.inputs {
        if let Some(path) = kv.value.strip_prefix('@') {
            match tokio::fs::read_to_string(path).await {
                Ok(content) => {
                    inputs.insert(kv.key, content);
                }
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta run: cannot read input file `{path}`: {err}\n"),
                        1,
                    );
                }
            }
        } else {
            inputs.insert(kv.key, kv.value);
        }
    }
    let gates: BTreeMap<String, String> = args
        .gates
        .into_iter()
        .map(|kv| (kv.key, kv.value))
        .collect();
    let runners: BTreeMap<String, String> = args
        .runners
        .into_iter()
        .map(|kv| (kv.key, kv.value))
        .collect();
    let ask_always = matches!(args.ask, Some(AskArg::Always));

    let req = json!({
        "workflow": args.workflow,
        "request": args.request,
        "inputs": inputs,
        "gates": gates,
        "ask_always": ask_always,
        "base": args.base,
        "with_changes": args.with_changes,
        "runners": runners,
        "idempotency_key": args.idempotency_key,
    });

    match transport.invoke(Method::RunPreflight, req.clone()).await {
        Ok(val) => {
            if let Ok(preflight) = serde_json::from_value::<PreflightReport>(val) {
                if !preflight.ok {
                    let rendered = if flags.json {
                        format!(
                            "{}\n",
                            serde_json::to_string_pretty(&preflight).unwrap_or_default()
                        )
                    } else {
                        draw_doc(
                            &yunta_render::views::render_preflight(&preflight),
                            flags,
                            true,
                            stream,
                        )
                    };
                    return CliOutput::err(rendered, 1);
                }
            }
        }
        Err(err) => return render_error_output(&err, flags, stream),
    }

    exec_and_render(Method::RunStart, req, flags, stream, transport, None).await
}

async fn handle_decide(
    args: DecideArgs,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    let target_decision = match args.decision {
        Some(id) => id,
        None => {
            let list_val = match transport
                .invoke(
                    Method::DecisionList,
                    json!({ "run_id": args.run, "open_only": true }),
                )
                .await
            {
                Ok(v) => v,
                Err(err) => return render_error_output(&err, flags, stream),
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
                        format!("yunta decide: no open decision on run `{}`\n", args.run),
                        1,
                    );
                }
            }
        }
    };

    let mut last_decision_val: Option<Value> = None;
    let (note_pairs, _) = args.notes.as_chunks::<2>();
    for [addr, body] in note_pairs {
        let (part, passage) = match parse_note_address(addr) {
            Ok(parsed) => parsed,
            Err(err) => return render_error_output(&err, flags, stream),
        };
        match transport
            .invoke(
                Method::DecisionNote,
                json!({
                    "run_id": args.run,
                    "decision_id": target_decision,
                    "part": part,
                    "passage": passage,
                    "text": body,
                }),
            )
            .await
        {
            Ok(val) => last_decision_val = Some(val),
            Err(err) => return render_error_output(&err, flags, stream),
        }
    }

    let answers: BTreeMap<String, Value> = if let Some(path) = args.answers {
        let raw = match tokio::fs::read_to_string(&path).await {
            Ok(s) => s,
            Err(err) => {
                return CliOutput::err(
                    format!(
                        "yunta decide: cannot read answers `{}`: {err}\n",
                        path.display()
                    ),
                    1,
                );
            }
        };
        match serde_json::from_str(&raw) {
            Ok(map) => map,
            Err(err) => {
                return CliOutput::err(format!("yunta decide: invalid answers JSON: {err}\n"), 2);
            }
        }
    } else {
        BTreeMap::new()
    };

    if let Some(opt) = args.option {
        exec_and_render(
            Method::DecisionResolve,
            json!({
                "run_id": args.run,
                "decision_id": target_decision,
                "option": opt,
                "text": args.text,
                "answers": answers,
            }),
            flags,
            stream,
            transport,
            None,
        )
        .await
    } else if let Some(val) = last_decision_val {
        format_method_output(Method::DecisionNote, &val, flags, stream, None)
    } else {
        exec_and_render(
            Method::DecisionGet,
            json!({
                "run_id": args.run,
                "decision_id": target_decision,
            }),
            flags,
            stream,
            transport,
            None,
        )
        .await
    }
}

async fn handle_events(
    args: EventsArgs,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    if let Some(EventsAction::Ack { reader, cursor }) = args.action {
        return exec_and_render(
            Method::EventsAck,
            json!({ "reader": reader, "cursor": cursor }),
            flags,
            stream,
            transport,
            None,
        )
        .await;
    }
    if args.public {
        if let (Some(cursor), Some(reader)) = (args.ack, args.reader.as_deref()) {
            return exec_and_render(
                Method::EventsAck,
                json!({ "reader": reader, "cursor": cursor }),
                flags,
                stream,
                transport,
                None,
            )
            .await;
        }
        return exec_and_render(
            Method::EventsSince,
            json!({ "since": args.since, "reader": args.reader, "limit": args.limit }),
            flags,
            stream,
            transport,
            None,
        )
        .await;
    }
    let Some(run_id) = args.run else {
        return CliOutput::err(
            "yunta events: specify `<run>`, `--public`, or `ack <reader> <cursor>`\n".into(),
            2,
        );
    };
    exec_and_render(
        Method::RunEvents,
        json!({ "run_id": run_id }),
        flags,
        stream,
        transport,
        None,
    )
    .await
}

async fn handle_open(
    run: Option<&str>,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    let run_suffix = run.map(|id| format!("#/runs/{id}")).unwrap_or_default();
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
            CliOutput::ok(format!("{base}/?t={tok}{run_suffix}\n"))
        }
        Err(err) => render_error_output(&err, flags, stream),
    }
}

async fn handle_pack(
    action: PackAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        PackAction::List { global } => {
            exec_and_render(
                Method::PackList,
                json!({ "global": global }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        PackAction::Add {
            source,
            global,
            yes,
        } => {
            exec_and_render(
                Method::PackAdd,
                json!({ "source": source, "global": global, "yes": yes }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        PackAction::Update {
            source,
            from,
            global,
            yes,
        } => {
            let resolved = from.or(source);
            let Some(src) = resolved else {
                return CliOutput::err(
                    "yunta pack update: specify `<source>` or `--from <source>`\n".into(),
                    2,
                );
            };
            exec_and_render(
                Method::PackUpdate,
                json!({ "source": src, "global": global, "yes": yes }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        PackAction::Remove { name, global } => {
            exec_and_render(
                Method::PackRemove,
                json!({ "name": name, "global": global }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        PackAction::Audit { global, run } => {
            exec_and_render(
                Method::PackAudit,
                json!({ "global": global, "run_id": run }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        PackAction::New { name, global } => {
            exec_and_render(
                Method::PackNew,
                json!({ "name": name, "global": global }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_config(
    action: Option<ConfigAction>,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action.unwrap_or(ConfigAction::Show) {
        ConfigAction::Show => {
            exec_and_render(Method::ConfigGet, json!({}), flags, stream, transport, None).await
        }
        ConfigAction::Save {
            file,
            scope,
            expected,
        } => {
            let source = match tokio::fs::read_to_string(&file).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta config save: cannot read `{}`: {err}\n",
                            file.display()
                        ),
                        1,
                    );
                }
            };
            let expected_rev = match expected {
                Some(sha256) => ExpectedRevision::Revision { sha256 },
                None => ExpectedRevision::Absent,
            };
            exec_and_render(
                Method::ConfigSave,
                json!({
                    "scope": scope.as_str(),
                    "source": source,
                    "expected": expected_rev,
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_schedule(
    action: ScheduleAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        ScheduleAction::List => {
            exec_and_render(
                Method::ScheduleList,
                json!({}),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        ScheduleAction::Set {
            name,
            workflow,
            cron,
            overlap,
            catchup,
        } => {
            exec_and_render(
                Method::ScheduleSet,
                json!({
                    "name": name,
                    "workflow": workflow,
                    "cron": cron,
                    "overlap": overlap.as_str(),
                    "catchup": catchup.as_str(),
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        ScheduleAction::Remove { name } => {
            exec_and_render(
                Method::ScheduleRemove,
                json!({ "name": name }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        ScheduleAction::Fire { name, fire_at_ms } => {
            exec_and_render(
                Method::ScheduleFire,
                json!({ "name": name, "fire_at_ms": fire_at_ms }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_webhook(
    action: WebhookAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        WebhookAction::List => {
            exec_and_render(
                Method::WebhookList,
                json!({}),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        WebhookAction::Set { name, url, secret } => {
            exec_and_render(
                Method::WebhookSet,
                json!({ "name": name, "url": url, "secret": secret }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        WebhookAction::Remove { name } => {
            exec_and_render(
                Method::WebhookRemove,
                json!({ "name": name }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_policy(
    action: Option<PolicyAction>,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action.unwrap_or(PolicyAction::Status) {
        PolicyAction::Status => {
            exec_and_render(
                Method::PolicyStatus,
                json!({}),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        PolicyAction::Save { file, ttl_ms } => {
            let raw = match tokio::fs::read_to_string(&file).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta policy save: cannot read `{}`: {err}\n",
                            file.display()
                        ),
                        1,
                    );
                }
            };
            let policy: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta policy save: invalid policy JSON in `{}`: {err}\n",
                            file.display()
                        ),
                        2,
                    );
                }
            };
            exec_and_render(
                Method::PolicySave,
                json!({ "policy": policy, "ttl_ms": ttl_ms }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_audit(
    action: AuditAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        AuditAction::Export {
            since,
            limit,
            jsonl,
        } => {
            if jsonl {
                return match transport
                    .invoke(
                        Method::AuditExport,
                        json!({ "since_seq": since, "limit": limit }),
                    )
                    .await
                {
                    Ok(val) => CliOutput::ok(
                        val.get("jsonl")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ),
                    Err(err) => render_error_output(&err, flags, stream),
                };
            }
            exec_and_render(
                Method::AuditExport,
                json!({ "since_seq": since, "limit": limit }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_token(
    action: TokenAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        TokenAction::List => {
            exec_and_render(Method::TokenList, json!({}), flags, stream, transport, None).await
        }
        TokenAction::Create {
            name,
            role,
            project,
            purpose,
            expires,
        } => {
            exec_and_render(
                Method::TokenCreate,
                json!({
                    "name": name,
                    "role": role.as_str(),
                    "project": project,
                    "purpose": purpose.as_str(),
                    "expires_at_ms": expires,
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        TokenAction::Revoke { id } => {
            exec_and_render(
                Method::TokenRevoke,
                json!({ "id": id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_workspace(
    action: WorkspaceAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        WorkspaceAction::Preview {
            template,
            fallback,
            worktree,
            work_key,
            work_title,
            workflow,
            run,
            existing,
        } => {
            let mut cfg = yunta_domain::naming::WorkspaceNamingConfig::default();
            if let Some(t) = template {
                cfg.branch.template = t;
            }
            if let Some(f) = fallback {
                cfg.branch.fallback_template = Some(f);
            }
            if let Some(wt) = worktree {
                cfg.worktree.rel_path = wt;
            }
            let ctx = yunta_domain::naming::NamingContext {
                run_id: run,
                workflow_name: workflow,
                work_item_key: work_key,
                work_item_title: work_title,
                ..Default::default()
            };
            exec_and_render(
                Method::WorkspacePreview,
                json!({
                    "config": cfg,
                    "context": ctx,
                    "existing_branches": existing,
                    "existing_worktrees": [],
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_ingest(
    action: IngestAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        IngestAction::Submit {
            envelope,
            cooldown_ms,
        } => {
            let raw = match tokio::fs::read_to_string(&envelope).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta ingest submit: cannot read `{}`: {err}\n",
                            envelope.display()
                        ),
                        1,
                    );
                }
            };
            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta ingest submit: invalid JSON: {err}\n"),
                        2,
                    );
                }
            };
            exec_and_render(
                Method::IngestionSubmit,
                json!({ "envelope": parsed, "cooldown_ms": cooldown_ms }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_knowledge(
    action: KnowledgeAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        KnowledgeAction::Sources => {
            exec_and_render(
                Method::KnowledgeSources,
                json!({}),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        KnowledgeAction::Resolve { project, budget } => {
            exec_and_render(
                Method::KnowledgeResolve,
                json!({ "project_id": project, "budget_bytes": budget }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        KnowledgeAction::Search {
            query,
            source,
            limit,
            project,
        } => {
            exec_and_render(
                Method::KnowledgeSearch,
                json!({
                    "query": query,
                    "source_id": source,
                    "limit": limit,
                    "project_id": project,
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        KnowledgeAction::Get {
            source,
            path,
            start,
            max_lines,
            project,
        } => {
            exec_and_render(
                Method::KnowledgeGet,
                json!({
                    "source_id": source,
                    "path": path,
                    "start_line": start,
                    "max_lines": max_lines,
                    "project_id": project,
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        KnowledgeAction::Sync { source } => {
            exec_and_render(
                Method::KnowledgeSync,
                json!({ "source_id": source }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_learning(
    action: LearningAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        LearningAction::Signals { since, limit } => {
            exec_and_render(
                Method::LearningSignals,
                json!({ "since_seq": since, "limit": limit }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        LearningAction::Proposals => {
            exec_and_render(
                Method::LearningProposals,
                json!({}),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        LearningAction::Dismiss {
            proposal_id,
            cooldown_ms,
        } => {
            exec_and_render(
                Method::LearningDismiss,
                json!({ "proposal_id": proposal_id, "cooldown_ms": cooldown_ms }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        LearningAction::Trigger { target_source_id } => {
            exec_and_render(
                Method::LearningTrigger,
                json!({ "target_source_id": target_source_id, "changes": [] }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        LearningAction::PurgeRun { run_id } => {
            exec_and_render(
                Method::LearningPurgeRun,
                json!({ "run_id": run_id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        LearningAction::PurgeActor { actor_id } => {
            exec_and_render(
                Method::LearningPurgeActor,
                json!({ "actor_id": actor_id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_merge_queue(
    action: MergeQueueAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        MergeQueueAction::Status { project } => {
            exec_and_render(
                Method::MergeQueueStatus,
                json!({ "project_id": project }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        MergeQueueAction::Enqueue {
            pr,
            run,
            branch,
            target,
            sha,
            project,
        } => {
            exec_and_render(
                Method::MergeQueueEnqueue,
                json!({
                    "project_id": project,
                    "pr_number": pr,
                    "run_id": run,
                    "branch_name": branch,
                    "target_branch": target,
                    "pr_head_sha": sha,
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        MergeQueueAction::Pause { item_id } => {
            exec_and_render(
                Method::MergeQueuePause,
                json!({ "item_id": item_id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        MergeQueueAction::Resume { item_id } => {
            exec_and_render(
                Method::MergeQueueResume,
                json!({ "item_id": item_id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        MergeQueueAction::Evict { item_id, reason } => {
            exec_and_render(
                Method::MergeQueueEvict,
                json!({ "item_id": item_id, "reason": reason }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_initiative(
    action: InitiativeAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        InitiativeAction::List => {
            exec_and_render(
                Method::InitiativeList,
                json!({}),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        InitiativeAction::Define { ref spec } | InitiativeAction::Check { ref spec } => {
            let is_define = matches!(action, InitiativeAction::Define { .. });
            let label = if is_define { "define" } else { "check" };
            let raw = match tokio::fs::read_to_string(spec).await {
                Ok(s) => s,
                Err(err) => {
                    return CliOutput::err(
                        format!(
                            "yunta initiative {label}: cannot read `{}`: {err}\n",
                            spec.display()
                        ),
                        1,
                    );
                }
            };
            let parsed: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    return CliOutput::err(
                        format!("yunta initiative {label}: invalid JSON spec: {err}\n"),
                        2,
                    );
                }
            };
            let method = if is_define {
                Method::InitiativeDefine
            } else {
                Method::InitiativeCheck
            };
            exec_and_render(
                method,
                json!({ "spec": parsed }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        InitiativeAction::Start { id } => {
            exec_and_render(
                Method::InitiativeStart,
                json!({ "id": id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        InitiativeAction::Get { id } => {
            exec_and_render(
                Method::InitiativeGet,
                json!({ "id": id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        InitiativeAction::Pause { id } => {
            exec_and_render(
                Method::InitiativePause,
                json!({ "id": id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        InitiativeAction::Resume { id } => {
            exec_and_render(
                Method::InitiativeResume,
                json!({ "id": id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        InitiativeAction::Abort { id } => {
            exec_and_render(
                Method::InitiativeAbort,
                json!({ "id": id }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_adoption(
    action: AdoptionAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        AdoptionAction::Status { project, pack } => {
            exec_and_render(
                Method::AdoptionStatus,
                json!({ "project_id": project, "pack_ref": pack }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
        AdoptionAction::Promote {
            pack_ref,
            level,
            project,
        } => {
            exec_and_render(
                Method::AdoptionPromote,
                json!({
                    "project_id": project,
                    "pack_ref": pack_ref,
                    "target_level": level,
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn handle_deployment(
    action: DeploymentAction,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
) -> CliOutput {
    match action {
        DeploymentAction::Status {
            sha,
            environment,
            outcome,
            project,
        } => {
            exec_and_render(
                Method::DeploymentStatus,
                json!({
                    "project_id": project,
                    "environment": environment,
                    "merge_sha": sha,
                    "outcome": outcome.as_str(),
                }),
                flags,
                stream,
                transport,
                None,
            )
            .await
        }
    }
}

async fn exec_and_render(
    method: Method,
    params: Value,
    flags: &GlobalFlags,
    stream: StreamContext,
    transport: &dyn CliTransport,
    graph_format: Option<&str>,
) -> CliOutput {
    match transport.invoke(method, params).await {
        Ok(val) => format_method_output(method, &val, flags, stream, graph_format),
        Err(err) => render_error_output(&err, flags, stream),
    }
}

/// Formats a successful RPC response via `yunta-render` + `surco-cli`, or raw JSON
/// when `--json` is set.
pub fn format_method_output(
    method: Method,
    val: &Value,
    flags: &GlobalFlags,
    stream: StreamContext,
    graph_format: Option<&str>,
) -> CliOutput {
    let check_failed = matches!(method, Method::WorkflowCheck | Method::ConfigCheck)
        && serde_json::from_value::<WorkflowCheckView>(val.clone())
            .ok()
            .is_some_and(|rep| !rep.ok);

    if flags.json {
        let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
        return CliOutput {
            stdout: format!("{pretty}\n"),
            stderr: String::new(),
            exit_code: u8::from(check_failed),
        };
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
                    return CliOutput::ok(draw_doc(
                        &yunta_render::views::render_workflow_graph(&graph),
                        flags,
                        false,
                        stream,
                    ));
                }
            }
        }
    }

    if let Some(doc) = yunta_render::views::render_method_result(method, val) {
        let rendered = draw_doc(&doc, flags, check_failed, stream);
        if check_failed {
            return CliOutput::err(rendered, 1);
        }
        return CliOutput::ok(rendered);
    }

    let pretty = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
    CliOutput::ok(format!("{pretty}\n"))
}

fn render_error_output(
    err: &ProtocolError,
    flags: &GlobalFlags,
    stream: StreamContext,
) -> CliOutput {
    let code = match err.code {
        ErrorCode::Invalid | ErrorCode::Conflict => 2,
        _ => 1,
    };
    if flags.json {
        let pretty = serde_json::to_string_pretty(err).unwrap_or_else(|_| err.to_string());
        CliOutput::err(format!("{pretty}\n"), code)
    } else {
        let rendered = draw_doc(&yunta_render::views::render_error(err), flags, true, stream);
        CliOutput::err(rendered, code)
    }
}

/// Renders a Surco [`Doc`] using real TTY detection, terminal width, and `--color`.
#[must_use]
pub fn draw_doc(doc: &Doc, flags: &GlobalFlags, is_stderr: bool, stream: StreamContext) -> String {
    let env = TerminalEnv::from_lookup(
        |k| std::env::var(k).ok(),
        &YUNTA_ENV_NAMES,
        stream.stdout_tty,
        stream.stderr_tty,
    );
    let tty = if is_stderr {
        stream.stderr_tty
    } else {
        stream.stdout_tty
    };
    let paint = env.paint(tty, flags.color);
    let cells = env.cells(stream.measured_columns);
    let rendered = Terminal::new(cells, paint).draw(doc);
    if rendered.is_empty() || rendered.ends_with('\n') {
        rendered
    } else {
        format!("{rendered}\n")
    }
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct RecordingTransport {
        calls: Mutex<Vec<(Method, Value)>>,
        response: Value,
    }

    impl RecordingTransport {
        fn new(response: Value) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                response,
            }
        }

        fn recorded(&self) -> Vec<(Method, Value)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CliTransport for RecordingTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
            self.calls.lock().unwrap().push((method, params));
            let resp = self.response.clone();
            Box::pin(async move { Ok(resp) })
        }
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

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
                assert!(
                    yunta_render::views::render_method_result(method, &json!({})).is_some(),
                    "protocol method `{}` must produce a Surco Doc instead of raw JSON",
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

    #[test]
    fn completions_include_all_platform_and_client_commands() {
        for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
            let script = completions_script(shell).unwrap();
            for cmd in [
                "workspace",
                "knowledge",
                "ingest",
                "adoption",
                "metrics",
                "learning",
                "merge-queue",
                "initiative",
                "deployment",
                "login",
            ] {
                assert!(script.contains(cmd), "{shell} completion missing `{cmd}`");
            }
            #[cfg(unix)]
            assert!(
                script.contains("bridge"),
                "{shell} completion missing `bridge`"
            );
        }
    }

    #[tokio::test]
    async fn rejects_unknown_flags_and_malformed_key_values() {
        let tx = RecordingTransport::new(json!({}));
        let unknown = run_cli_with_context(
            &argv(&["list", "--bogus-flag"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(unknown.exit_code, 2);
        assert!(unknown.stderr.contains("--bogus-flag"));

        let bad_kv = run_cli_with_context(
            &argv(&["run", "starter", "--input", "not-a-pair"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(bad_kv.exit_code, 2);
        assert!(bad_kv.stderr.contains("KEY=VALUE"));
    }

    #[tokio::test]
    async fn grant_resume_config_save_and_project_send_exact_protocol_payloads() {
        let tx = RecordingTransport::new(json!({ "ok": true, "detail": "done" }));

        // `yunta grant` sends `{ run_id, cap, amount }`.
        let out = run_cli_with_context(
            &argv(&[
                "grant",
                "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "50000",
                "--cap=visits",
            ]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // `yunta resume --grant` sends `run.grant` (`cap`, `amount`) then `run.resume` (`runner_override`).
        let out = run_cli_with_context(
            &argv(&[
                "resume",
                "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "--grant=25000",
                "--runner=reviewer",
            ]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        // `yunta project add/remove/show` pass real arguments, never `{}`.
        let _ = run_cli_with_context(
            &argv(&["project", "add", "demo", "/tmp/demo"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        let _ = run_cli_with_context(
            &argv(&["project", "show", "demo"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        let _ = run_cli_with_context(
            &argv(&["project", "remove", "demo"]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;

        // `yunta config save` sends `{ scope, source, expected }`.
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg_file = tmp.path().join("cfg.yaml");
        std::fs::write(&cfg_file, "version: 1\n").unwrap();
        let out = run_cli_with_context(
            &argv(&[
                "config",
                "save",
                cfg_file.to_str().unwrap(),
                "--scope=person",
                "--expected=abc123",
            ]),
            &tx,
            StreamContext::non_tty(),
        )
        .await;
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

        let calls = tx.recorded();
        assert_eq!(calls[0].0, Method::RunGrant);
        assert_eq!(
            calls[0].1,
            json!({
                "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "cap": "visits",
                "amount": 50000
            })
        );
        assert_eq!(calls[1].0, Method::RunGrant);
        assert_eq!(
            calls[1].1,
            json!({
                "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "cap": "tokens",
                "amount": 25000
            })
        );
        assert_eq!(calls[2].0, Method::RunResume);
        assert_eq!(
            calls[2].1,
            json!({
                "run_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "grant_tokens": 25000,
                "runner_override": "reviewer"
            })
        );
        assert_eq!(calls[3].0, Method::ProjectAdd);
        assert_eq!(calls[3].1, json!({ "name": "demo", "path": "/tmp/demo" }));
        assert_eq!(calls[4].0, Method::ProjectGet);
        assert_eq!(calls[4].1, json!({ "name": "demo" }));
        assert_eq!(calls[5].0, Method::ProjectRemove);
        assert_eq!(calls[5].1, json!({ "name": "demo" }));
        assert_eq!(calls[6].0, Method::ConfigSave);
        assert_eq!(
            calls[6].1,
            json!({
                "scope": "person",
                "source": "version: 1\n",
                "expected": { "kind": "revision", "sha256": "abc123" }
            })
        );
    }

    #[test]
    fn draw_doc_emits_ansi_on_tty_and_plain_when_piped() {
        let doc = yunta_render::views::render_workflow_list(&[
            yunta_protocol::views::WorkflowSummaryView {
                name: "yunta/fix".into(),
                place: WorkflowPlace::Project,
                description: "Fix with proof".into(),
                node_count: 4,
            },
        ]);
        let auto_flags = GlobalFlags {
            json: false,
            color: ColorWhen::Auto,
            socket: None,
            server: None,
            token: None,
        };
        let always_flags = GlobalFlags {
            color: ColorWhen::Always,
            ..auto_flags.clone()
        };
        let piped = draw_doc(&doc, &auto_flags, false, StreamContext::non_tty());
        assert!(
            !piped.contains("\x1b["),
            "piped auto should be plain: {piped:?}"
        );
        assert!(piped.contains("yunta/fix"));

        let forced = draw_doc(&doc, &always_flags, false, StreamContext::non_tty());
        assert!(
            forced.contains("\x1b["),
            "--color always must emit ANSI: {forced:?}"
        );
    }
}
