//! Protocol method routing and Surco terminal rendering for the `yunta` CLI.
//!
//! Every non-internal protocol [`Method`] maps to a typed `clap` subcommand in
//! [`crate::cli`] so CLI and MCP share the exact same daemon protocol and event
//! semantics.

mod ops;
mod platform;
mod runs;
#[cfg(test)]
mod tests;
mod workflows;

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
use yunta_protocol::views::WorkflowGraphView;

pub use self::runs::open_in_system_browser;
pub use crate::cli::{completions_script, GlobalFlags};
use crate::cli::{Cli, Command, MetricsAction, ProviderAction};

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

/// Execution context threaded through command handlers to avoid repeating
/// transport, stream, and flag arguments.
pub(crate) struct CommandCtx<'a> {
    pub flags: &'a GlobalFlags,
    pub stream: StreamContext,
    pub transport: &'a dyn CliTransport,
}

impl<'a> CommandCtx<'a> {
    pub(crate) async fn invoke(
        &self,
        method: Method,
        params: Value,
    ) -> Result<Value, ProtocolError> {
        self.transport.invoke(method, params).await
    }

    pub(crate) async fn exec(&self, method: Method, params: Value) -> CliOutput {
        self.exec_with_graph_format(method, params, None).await
    }

    pub(crate) async fn exec_with_graph_format(
        &self,
        method: Method,
        params: Value,
        graph_format: Option<&str>,
    ) -> CliOutput {
        match self.invoke(method, params).await {
            Ok(val) => self.format_output(method, &val, graph_format),
            Err(err) => self.render_error(&err),
        }
    }

    pub(crate) fn format_output(
        &self,
        method: Method,
        val: &Value,
        graph_format: Option<&str>,
    ) -> CliOutput {
        format_method_output(method, val, self.flags, self.stream, graph_format)
    }

    pub(crate) fn render_error(&self, err: &ProtocolError) -> CliOutput {
        render_error_output(err, self.flags, self.stream)
    }

    pub(crate) fn draw(&self, doc: &Doc, is_stderr: bool) -> String {
        draw_doc(doc, self.flags, is_stderr, self.stream)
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
    let ctx = CommandCtx {
        flags: &flags,
        stream,
        transport,
    };

    let Some(command) = cli.command else {
        return ctx.exec(Method::RunList, json!({ "all": false })).await;
    };

    match command {
        Command::Init { force } => ctx.exec(Method::ProjectInit, json!({ "force": force })).await,
        Command::Project { action } => workflows::handle_project(&ctx, action).await,
        Command::New {
            workflow,
            shape,
            force,
            global,
            project,
        } => workflows::handle_new(&ctx, &workflow, shape.as_str(), force, global, project).await,
        Command::Show {
            workflow,
            global,
            project,
        } => workflows::handle_show(&ctx, workflow, global, project).await,
        Command::Check(args) => workflows::handle_check(&ctx, args).await,
        Command::Graph {
            workflow,
            run,
            format,
        } => workflows::handle_graph(&ctx, workflow, run, format).await,
        Command::List { runs, all } => {
            if runs {
                ctx.exec(Method::RunList, json!({ "all": all })).await
            } else {
                ctx.exec(Method::WorkflowList, json!({})).await
            }
        }
        Command::Run(args) => runs::handle_run(&ctx, args).await,
        Command::Status { run, follow, node } => runs::handle_status(&ctx, run, follow, node).await,
        Command::Decide(args) => runs::handle_decide(&ctx, args).await,
        Command::Say {
            run,
            interrupt,
            session,
            message,
        } => runs::handle_say(&ctx, run, interrupt, session, message).await,
        Command::Stop { run } => ctx.exec(Method::RunStop, json!({ "run_id": run })).await,
        Command::Resume {
            run,
            grant,
            cap,
            runner,
        } => runs::handle_resume(&ctx, run, grant, cap, runner).await,
        Command::Grant { run, amount, cap } => {
            ctx.exec(
                Method::RunGrant,
                json!({ "run_id": run, "cap": cap.as_str(), "amount": amount }),
            )
            .await
        }
        Command::Close { run } => ctx.exec(Method::RunClose, json!({ "run_id": run })).await,
        Command::Sync { run } => ctx.exec(Method::RunSync, json!({ "run_id": run })).await,
        Command::Receipt { run } => ctx.exec(Method::RunReceipt, json!({ "run_id": run })).await,
        Command::Verify { run, queue_item } => {
            if let Some(item_id) = queue_item {
                ctx.exec(Method::MergeQueueVerify, json!({ "item_id": item_id }))
                    .await
            } else if let Some(run_id) = run {
                ctx.exec(Method::RunVerify, json!({ "run_id": run_id }))
                    .await
            } else {
                CliOutput::err("yunta verify: specify `<run>` or `--queue-item <id>`\n".into(), 2)
            }
        }
        Command::Stats { run, workflow } => {
            ctx.exec(
                Method::RunStats,
                json!({ "run_id": run, "workflow": workflow }),
            )
            .await
        }
        Command::Events(args) => runs::handle_events(&ctx, args).await,
        Command::Open { run } => runs::handle_open(&ctx, run.as_deref()).await,
        Command::Pack { action } => ops::handle_pack(&ctx, action).await,
        Command::Provider { action } => {
            let method = match action {
                ProviderAction::List => Method::ProviderList,
                ProviderAction::Models => Method::ProviderModels,
                ProviderAction::Status => Method::ProviderStatus,
            };
            ctx.exec(method, json!({})).await
        }
        Command::Config { action } => ops::handle_config(&ctx, action).await,
        Command::Schedule { action } => ops::handle_schedule(&ctx, action).await,
        Command::Webhook { action } => ops::handle_webhook(&ctx, action).await,
        Command::Policy { action } => ops::handle_policy(&ctx, action).await,
        Command::Audit { action } => ops::handle_audit(&ctx, action).await,
        Command::Doctor {
            session,
            rebuild,
            box_mode,
            command,
        } => ops::handle_doctor(&ctx, session, rebuild, box_mode, command).await,
        Command::Gc { dry_run } => {
            ctx.exec(Method::DaemonGc, json!({ "dry_run": dry_run }))
                .await
        }
        Command::Diagnose { run } => {
            ctx.exec(Method::DaemonDiagnose, json!({ "run_id": run }))
                .await
        }
        Command::Backup { destination } => {
            ctx.exec(
                Method::DaemonBackup,
                json!({ "destination": destination.to_string_lossy() }),
            )
            .await
        }
        Command::Daemon { action } => ops::handle_daemon(&ctx, action).await,
        Command::Token { action } => ops::handle_token(&ctx, action).await,
        Command::Schema { document } => {
            ctx.exec(Method::DocumentShape, json!({ "kind": document }))
                .await
        }
        Command::Workspace { action } => platform::handle_workspace(&ctx, action).await,
        Command::Ingest { action } => platform::handle_ingest(&ctx, action).await,
        Command::Knowledge { action } => platform::handle_knowledge(&ctx, action).await,
        Command::Learning { action } => platform::handle_learning(&ctx, action).await,
        Command::Metrics { action } => {
            let method = match action {
                MetricsAction::Summary => Method::MetricsSummary,
                MetricsAction::Flaky => Method::MetricsFlaky,
                MetricsAction::Export => Method::MetricsExport,
            };
            ctx.exec(method, json!({})).await
        }
        Command::MergeQueue { action } => platform::handle_merge_queue(&ctx, action).await,
        Command::Initiative { action } => platform::handle_initiative(&ctx, action).await,
        Command::Adoption { action } => platform::handle_adoption(&ctx, action).await,
        Command::Deployment { action } => platform::handle_deployment(&ctx, action).await,
        Command::Completions { shell } => match completions_script(shell) {
            Ok(script) => CliOutput::ok(script),
            Err(msg) => CliOutput::err(format!("{msg}\n"), 2),
        },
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

/// Formats a successful RPC response via `yunta-render` + `surco-cli`, or raw JSON
/// when `--json` is set.
pub fn format_method_output(
    method: Method,
    val: &Value,
    flags: &GlobalFlags,
    stream: StreamContext,
    graph_format: Option<&str>,
) -> CliOutput {
    let check_failed = matches!(
        method,
        Method::WorkflowCheck
            | Method::ConfigCheck
            | Method::RunVerify
            | Method::MergeQueueVerify
            | Method::InitiativeCheck
            | Method::PackAudit
    ) && val.get("ok").and_then(Value::as_bool) == Some(false);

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
