//! Yunta command-line binary, local/remote daemon launcher, control MCP server,
//! interactive TUI host, and internal confined session helpers.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use yunta::cli::{Cli, Command};
#[cfg(unix)]
use yunta::cli::{DaemonAction, DaemonStartArgs};
use yunta::commands::{
    completions_script, determine_auto_open_tui, execute_parsed, prescan_color_when,
    prescan_json_flag, render_clap_error_output, render_error_output, AutoOpenTarget, GlobalFlags,
    StreamContext,
};
#[cfg(unix)]
use yunta::commands::{
    daemon_install_manifest_with_spec, resolve_stable_service_binary, DaemonServiceSpec,
    DAEMON_SERVICE_LABEL, DAEMON_SUPERVISED_ENV, FALLBACK_SERVICE_PATH,
};
use yunta::help::parse_cli;
#[cfg(unix)]
use yunta::{default_data_dir, default_person_dir};
use yunta::{default_socket_path, HttpRpcTransport};

/// How long the work a command left behind may still take once the command ended. A daemon that
/// stops gave its own the time it needs, so what is left waits for a program that may never end.
const LEFTOVERS_END_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("yunta: cannot start its threads: {err}");
            return ExitCode::from(1);
        }
    };
    let code = runtime.block_on(run_command());
    runtime.shutdown_timeout(LEFTOVERS_END_WITHIN);
    code
}

/// Stops the daemon of this process and leaves its locks to the system, which frees them once the
/// process is gone. Work the daemon did not wait for can write until then.
#[cfg(unix)]
async fn stop_for_good(daemon: yunta_server::socket::LocalDaemon) {
    std::mem::forget(daemon.stop().await);
}

async fn run_command() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let stream = StreamContext::detect();
    let prescan_color = prescan_color_when(&raw_args);
    let (stdout_paint, stderr_paint) = stream.stream_paints(prescan_color);

    let cli = match parse_cli(&raw_args, stdout_paint, stderr_paint) {
        Ok(parsed) => parsed,
        Err(err) => {
            let out = render_clap_error_output(&err, prescan_json_flag(&raw_args));
            return emit_cli_output(&out);
        }
    };

    let flags = cli.global_flags();

    match &cli.command {
        #[cfg(unix)]
        Some(Command::SessionBridge) => {
            let Some(tool_socket) = flags.socket.as_deref().map(PathBuf::from) else {
                eprintln!("yunta session-bridge: missing required `--socket <path>`");
                return ExitCode::from(2);
            };
            return run_session_bridge_cmd(tool_socket).await;
        }
        #[cfg(unix)]
        Some(Command::SandboxHelper {
            proxy_socket,
            proxy_token,
            env_endpoints,
            loopback_forwards,
            command,
        }) => {
            return run_sandbox_helper_cmd(
                proxy_socket.clone(),
                proxy_token.clone(),
                env_endpoints.clone(),
                loopback_forwards.clone(),
                command.clone(),
            )
            .await;
        }
        #[cfg(unix)]
        Some(Command::Daemon {
            action: DaemonAction::Start(opts),
        }) => {
            return run_daemon_start(&flags, opts.as_ref().clone()).await;
        }
        #[cfg(unix)]
        Some(Command::Daemon {
            action: DaemonAction::Restart,
        }) if resolve_remote_target(&flags).is_none() => {
            return run_local_daemon_restart(&flags, stream).await;
        }
        #[cfg(unix)]
        Some(Command::Daemon {
            action: DaemonAction::Install { apply, uninstall },
        }) => {
            return run_daemon_install(&flags, stream, *apply, *uninstall).await;
        }
        #[cfg(unix)]
        Some(Command::Restore { source }) => {
            return run_restore_cmd(&flags, source.clone());
        }
        Some(Command::Migrate {
            check,
            apply,
            include_advisory,
            id,
            offline,
            postgres_url,
            postgres_schema,
        }) => {
            return run_migrate_cmd(
                &flags,
                stream,
                *check,
                *apply,
                *include_advisory,
                id.clone(),
                *offline,
                postgres_url.clone(),
                postgres_schema.clone(),
            )
            .await;
        }
        #[cfg(unix)]
        Some(Command::Bridge { target }) => {
            return run_bridge_cmd(&flags, target).await;
        }
        Some(Command::Mcp) => return run_mcp_stdio(&flags).await,
        Some(Command::Tui) => return run_tui_target(&flags, AutoOpenTarget::Inbox, stream).await,
        Some(Command::Login {
            issuer,
            client_id,
            device,
            no_browser,
            scope,
        }) => {
            return run_login_cmd(
                &flags,
                stream,
                issuer.clone(),
                client_id.clone(),
                *device,
                *no_browser,
                scope.clone(),
            )
            .await;
        }
        Some(Command::Logout) => {
            return run_logout_cmd(&flags, stream);
        }
        Some(Command::Completions { shell }) => {
            return match completions_script(*shell) {
                Ok(script) => emit_cli_output(&yunta::commands::CliOutput {
                    stdout: script,
                    stderr: String::new(),
                    exit_code: 0,
                }),
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(2)
                }
            };
        }
        _ => {}
    }

    let auto_open = determine_auto_open_tui(
        &cli,
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        |k| std::env::var(k).ok(),
    );
    if auto_open != AutoOpenTarget::None {
        return run_tui_target(&flags, auto_open, stream).await;
    }

    run_client_command(cli, stream).await
}

fn resolve_remote_target(flags: &GlobalFlags) -> Option<(String, String)> {
    let server = flags
        .server
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("YUNTA_SERVER")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })?;
    let token = flags
        .token
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("YUNTA_TOKEN").ok().filter(|s| !s.is_empty()))
        .or_else(|| {
            let path = yunta_client::credentials::default_credentials_path();
            yunta_client::credentials::load_credential(&path, &server, current_epoch_ms())
                .map(|cred| cred.token)
        })
        .unwrap_or_default();
    Some((server, token))
}

fn current_epoch_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

async fn run_login_cmd(
    flags: &GlobalFlags,
    stream: StreamContext,
    issuer: Option<String>,
    client_id: Option<String>,
    device_flow: bool,
    no_browser: bool,
    scope: Option<String>,
) -> ExitCode {
    let emit_login_err = |err: yunta_protocol::error::ProtocolError, code: u8| -> ExitCode {
        if flags.json {
            let mut out = render_error_output(&err, flags, stream);
            out.exit_code = code;
            emit_cli_output(&out)
        } else {
            eprintln!("yunta login: {err}");
            ExitCode::from(code)
        }
    };

    let Some(server) = flags
        .server
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("YUNTA_SERVER")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
    else {
        let err = yunta_protocol::error::ProtocolError::invalid(
            "missing_server",
            "specify `--server <url>` (or set `YUNTA_SERVER`) to authenticate with a remote server",
        );
        return emit_login_err(err, 2);
    };

    let mut opts = yunta_client::oidc::OidcLoginOptions::new(server);
    opts.issuer = issuer;
    opts.client_id = client_id;
    opts.device_flow = device_flow;
    opts.scope = scope;

    let res = yunta_client::oidc::run_oidc_login(
        opts,
        |auth_url| {
            eprintln!("Open this URL to sign in:\n  {auth_url}");
            if !no_browser {
                yunta::commands::open_in_system_browser(auth_url);
            }
        },
        |prompt| {
            eprintln!(
                "Visit {} and enter code: {}",
                prompt.verification_uri, prompt.user_code
            );
            if let Some(ref complete) = prompt.verification_uri_complete {
                eprintln!("Direct link: {complete}");
                if !no_browser {
                    yunta::commands::open_in_system_browser(complete);
                }
            }
        },
    )
    .await;

    let login = match res {
        Ok(ok) => ok,
        Err(err) => {
            return emit_login_err(err, 1);
        }
    };

    let creds_path = yunta_client::credentials::default_credentials_path();
    let cred = yunta_client::credentials::StoredCredential {
        token: login.token,
        issuer: login.issuer.clone(),
        client_id: login.client_id.clone(),
        expires_at_ms: login.expires_at_ms,
        updated_at_ms: current_epoch_ms(),
    };
    if let Err(err) = yunta_client::credentials::save_credential(&creds_path, &login.server, cred) {
        return emit_login_err(
            yunta_protocol::error::ProtocolError::internal(format!(
                "failed saving credentials: {err}"
            )),
            1,
        );
    }

    if flags.json {
        let out = serde_json::json!({
            "ok": true,
            "server": login.server,
            "issuer": login.issuer,
            "client_id": login.client_id,
            "expires_at_ms": login.expires_at_ms,
            "credentials_path": creds_path.display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!(
            "Logged in to {} via {} (credentials saved to {})",
            login.server,
            login.issuer,
            creds_path.display()
        );
    }
    ExitCode::SUCCESS
}

fn run_logout_cmd(flags: &GlobalFlags, stream: StreamContext) -> ExitCode {
    let emit_logout_err = |err: yunta_protocol::error::ProtocolError, code: u8| -> ExitCode {
        if flags.json {
            let mut out = render_error_output(&err, flags, stream);
            out.exit_code = code;
            emit_cli_output(&out)
        } else {
            eprintln!("yunta logout: {err}");
            ExitCode::from(code)
        }
    };

    let Some(server) = flags
        .server
        .clone()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("YUNTA_SERVER")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
    else {
        let err = yunta_protocol::error::ProtocolError::invalid(
            "missing_server",
            "specify `--server <url>` (or set `YUNTA_SERVER`) to clear stored credentials",
        );
        return emit_logout_err(err, 2);
    };

    let creds_path = yunta_client::credentials::default_credentials_path();
    let removed = match yunta_client::credentials::clear_credential(&creds_path, &server) {
        Ok(removed) => removed,
        Err(err) => {
            return emit_logout_err(err, 1);
        }
    };

    if flags.json {
        let out = serde_json::json!({
            "ok": true,
            "server": server,
            "removed": removed,
            "credentials_path": creds_path.display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else if removed {
        println!(
            "Cleared stored credentials for {} (from {})",
            server,
            creds_path.display()
        );
    } else {
        println!("No stored credentials found for {server}");
    }
    ExitCode::SUCCESS
}

async fn run_client_command(cli: Cli, stream: StreamContext) -> ExitCode {
    let flags = cli.global_flags();

    if let Some((endpoint, token)) = resolve_remote_target(&flags) {
        let transport = HttpRpcTransport::new(endpoint, token, yunta_domain::event::Surface::Cli);
        let out = execute_parsed(cli, &transport, stream).await;
        return emit_cli_output(&out);
    }

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    {
        let is_stop = matches!(
            cli.command,
            Some(Command::Daemon {
                action: DaemonAction::Stop
            })
        );
        let transport =
            yunta::SocketRpcTransport::new(socket, yunta_domain::event::Surface::Cli, !is_stop)
                .with_quiet_notices(flags.json || flags.tsv)
                .with_skip_upgrade_check(is_stop);
        let mut cli = cli;
        let mut practice = None;
        let transport = if let Some(Command::Practice(args)) = cli.command {
            let (root, run) = match yunta::commands::prepare_practice(
                args,
                &flags,
                stream,
                &yunta_sandbox::host_paths::HostPaths::from_process().path_var,
            ) {
                Ok(project) => project,
                Err(output) => return emit_cli_output(&output),
            };
            if !flags.json && !flags.tsv {
                practice = Some(format!("Practice project in {}\n", root.display()));
            }
            cli.command = Some(Command::Run(run));
            transport.with_project_root(Some(root))
        } else {
            transport.with_cwd_project_root()
        };
        let mut out = execute_parsed(cli, &transport, stream).await;
        if let Some(location) = practice {
            out.stdout.insert_str(0, &location);
        }
        emit_cli_output(&out)
    }

    #[cfg(not(unix))]
    {
        drop((socket, cli, stream));
        eprintln!(
            "yunta: specify `--server https://<host>` (or `YUNTA_SERVER`) and run `yunta login --server https://<host>` (or set `YUNTA_TOKEN`) to connect from Windows"
        );
        ExitCode::from(1)
    }
}

/// Writes `out.stdout` and `out.stderr` directly, treating `SIGPIPE`/`BrokenPipe`
/// on a closed downstream pipe as clean cancellation rather than panicking.
fn emit_cli_output(out: &yunta::commands::CliOutput) -> ExitCode {
    use std::io::Write;
    if !out.stdout.is_empty() {
        let mut stdout = std::io::stdout().lock();
        if let Err(err) = stdout.write_all(out.stdout.as_bytes()) {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                return ExitCode::SUCCESS;
            }
        }
    }
    if !out.stderr.is_empty() {
        let mut stderr = std::io::stderr().lock();
        // best-effort: ignore BrokenPipe on stderr during shutdown.
        let _ = stderr.write_all(out.stderr.as_bytes());
    }
    ExitCode::from(out.exit_code)
}

async fn run_mcp_stdio(flags: &GlobalFlags) -> ExitCode {
    if let Some((endpoint, token)) = resolve_remote_target(flags) {
        let transport = HttpRpcTransport::new(endpoint, token, yunta_domain::event::Surface::Mcp);
        let server = yunta_mcp::McpServer::new(transport);
        return match server.serve_stdio().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("yunta mcp: {err}");
                ExitCode::from(1)
            }
        };
    }

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    {
        let transport =
            yunta::SocketRpcTransport::new(socket, yunta_domain::event::Surface::Mcp, true)
                .with_cwd_project_root()
                .with_quiet_notices(true);
        let server = yunta_mcp::McpServer::new(transport);
        match server.serve_stdio().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("yunta mcp: {err}");
                ExitCode::from(1)
            }
        }
    }

    #[cfg(not(unix))]
    {
        drop(socket);
        eprintln!(
            "yunta mcp: specify `--server https://<host>` (or `YUNTA_SERVER`) and run `yunta login --server https://<host>` to connect from Windows"
        );
        ExitCode::from(1)
    }
}

async fn resolve_initial_tui_view<T: yunta_tui::TuiTransport>(
    transport: &T,
    target: AutoOpenTarget,
    flags: &GlobalFlags,
    stream: StreamContext,
) -> Result<yunta_tui::InitialView, ExitCode> {
    match target {
        AutoOpenTarget::None | AutoOpenTarget::Inbox => Ok(yunta_tui::InitialView::Inbox),
        AutoOpenTarget::Run(ref raw) | AutoOpenTarget::Decide(ref raw) => {
            let is_decide = matches!(target, AutoOpenTarget::Decide(_));
            match transport
                .invoke(
                    yunta_protocol::methods::Method::RunGet,
                    serde_json::json!({ "run_id": raw }),
                )
                .await
            {
                Ok(val) => match serde_json::from_value::<yunta_protocol::views::RunView>(val) {
                    Ok(view) => Ok(if is_decide {
                        yunta_tui::InitialView::Decide(view.id)
                    } else {
                        yunta_tui::InitialView::Run(view.id)
                    }),
                    Err(err) => {
                        eprintln!("yunta: invalid run payload: {err}");
                        Err(ExitCode::from(1))
                    }
                },
                Err(err) => {
                    let out = render_error_output(&err, flags, stream);
                    if !out.stderr.is_empty() {
                        eprint!("{}", out.stderr);
                    }
                    Err(ExitCode::from(out.exit_code))
                }
            }
        }
    }
}

async fn run_tui_target(
    flags: &GlobalFlags,
    target: AutoOpenTarget,
    stream: StreamContext,
) -> ExitCode {
    if let Some((endpoint, token)) = resolve_remote_target(flags) {
        let transport = std::sync::Arc::new(HttpRpcTransport::new(
            endpoint,
            token,
            yunta_domain::event::Surface::Tui,
        ));
        let initial =
            match resolve_initial_tui_view(transport.as_ref(), target, flags, stream).await {
                Ok(v) => v,
                Err(code) => return code,
            };
        let handle = tokio::runtime::Handle::current();
        let color = flags.color;
        let glyphs = flags.glyphs;
        let res = tokio::task::spawn_blocking(move || {
            yunta_tui::run_tui_with_options(transport, handle, color, glyphs, initial)
        })
        .await;
        return match res {
            Ok(Ok(yunta_tui::TuiExit::Normal)) => ExitCode::SUCCESS,
            Ok(Ok(yunta_tui::TuiExit::Interrupted)) => ExitCode::from(130),
            Ok(Err(err)) => {
                eprintln!("yunta tui: {err}");
                ExitCode::from(1)
            }
            Err(err) => {
                eprintln!("yunta tui: {err}");
                ExitCode::from(1)
            }
        };
    }

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    {
        let transport = std::sync::Arc::new(
            yunta::SocketRpcTransport::new(socket, yunta_domain::event::Surface::Tui, true)
                .with_cwd_project_root()
                .with_quiet_notices(true),
        );
        let initial =
            match resolve_initial_tui_view(transport.as_ref(), target, flags, stream).await {
                Ok(v) => v,
                Err(code) => return code,
            };
        let handle = tokio::runtime::Handle::current();
        let color = flags.color;
        let glyphs = flags.glyphs;
        let res = tokio::task::spawn_blocking(move || {
            yunta_tui::run_tui_with_options(transport, handle, color, glyphs, initial)
        })
        .await;
        match res {
            Ok(Ok(yunta_tui::TuiExit::Normal)) => ExitCode::SUCCESS,
            Ok(Ok(yunta_tui::TuiExit::Interrupted)) => ExitCode::from(130),
            Ok(Err(err)) => {
                eprintln!("yunta tui: {err}");
                ExitCode::from(1)
            }
            Err(err) => {
                eprintln!("yunta tui: {err}");
                ExitCode::from(1)
            }
        }
    }

    #[cfg(not(unix))]
    {
        drop((socket, flags, target, stream));
        eprintln!(
            "yunta tui: specify `--server https://<host>` (or `YUNTA_SERVER`) and run `yunta login --server https://<host>` to connect from Windows"
        );
        ExitCode::from(1)
    }
}

#[cfg(unix)]
fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(unix)]
fn spawn_bridge_shutdown_signal() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        use tokio::signal::unix::{signal as unix_signal, SignalKind};
        let mut sigterm = unix_signal(SignalKind::terminate()).ok();
        let wait_sigterm = async {
            match sigterm.as_mut() {
                Some(stream) => {
                    // best-effort: wait for POSIX SIGTERM for graceful bridge exit.
                    let _ = stream.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = wait_sigterm => {}
        }
        // best-effort: notify bridge server and event poller to shut down.
        let _ = tx.send(true);
    });
    rx
}

/// The roots a bridge's HTTP clients trust, from `YUNTA_CA_CERT`. A value that does not load
/// stops the bridge with exit code 2 after naming it.
#[cfg(unix)]
async fn bridge_ca_bundle(bridge: &str) -> Result<yunta_client::http::ClientCaBundle, ExitCode> {
    yunta_client::http::ClientCaBundle::from_env()
        .await
        .map_err(|err| {
            eprintln!("yunta bridge {bridge}: invalid `YUNTA_CA_CERT`: {err}");
            ExitCode::from(2)
        })
}

/// The file `name` of the bridge that reads events as `reader`. Two bridges of one machine, such as
/// those of two repositories, would write over each other in a file they shared.
#[cfg(unix)]
fn bridge_file(reader: &str, name: &str) -> PathBuf {
    default_data_dir().join(format!("{reader}-{name}"))
}

#[cfg(unix)]
async fn run_bridge_cmd(flags: &GlobalFlags, target: &yunta::cli::BridgeTarget) -> ExitCode {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use yunta_client::http::HttpClient;
    use yunta_domain::event::Surface;

    let _log_guard = yunta_server::logging::init_daemon_logging(&default_data_dir()).ok();

    let Some((server, token)) = resolve_remote_target(flags) else {
        eprintln!(
            "yunta bridge: configure `--server <url>` (or `YUNTA_SERVER`) and `--token <service-token>` (or `YUNTA_TOKEN`)"
        );
        return ExitCode::from(2);
    };
    if token.trim().is_empty() {
        eprintln!(
            "yunta bridge: a service bearer token (`--token` or `YUNTA_TOKEN`, role `bridge_relay`) is required"
        );
        return ExitCode::from(2);
    }

    let shutdown_rx = spawn_bridge_shutdown_signal();

    match target {
        yunta::cli::BridgeTarget::Github {
            listen,
            webhook_secret,
            repo,
            github_token,
            github_api_url,
            reader,
            bot_account,
            trigger_label,
            project,
            workflow,
            public_url,
            poll_interval_ms,
        } => {
            let listen_addr: SocketAddr = match listen.parse() {
                Ok(addr) => addr,
                Err(err) => {
                    eprintln!("yunta bridge github: invalid `--listen` address `{listen}`: {err}");
                    return ExitCode::from(2);
                }
            };
            let secret = webhook_secret
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_GITHUB_WEBHOOK_SECRET"))
                .unwrap_or_default();
            if secret.trim().is_empty() {
                eprintln!(
                    "yunta bridge github: `--webhook-secret` (or `YUNTA_GITHUB_WEBHOOK_SECRET`) is required"
                );
                return ExitCode::from(2);
            }
            let repo_val = repo
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_GITHUB_REPO"));
            let gh_token = github_token
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("GITHUB_TOKEN"));
            let api_url = github_api_url
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("GITHUB_API_URL"));

            let normalized_repo = match repo_val.as_deref() {
                Some(repo_spec) => {
                    let Some((owner, name)) =
                        yunta_forge::github::parse_github_owner_repo(repo_spec)
                    else {
                        eprintln!(
                            "yunta bridge github: invalid `--repo` `{repo_spec}` (expected `owner/repo`)"
                        );
                        return ExitCode::from(2);
                    };
                    Some((owner, name))
                }
                None => None,
            };
            let configured_repo = normalized_repo
                .as_ref()
                .map(|(owner, name)| format!("{owner}/{name}"));

            let forge: Arc<dyn yunta_forge::port::ForgePort> = match (normalized_repo, gh_token) {
                (Some((owner, name)), Some(tok)) => {
                    let mut cfg = yunta_forge::github::GitHubForgeConfig::new(owner, name, tok);
                    if let Some(base) = api_url {
                        cfg = cfg.with_api_base_url(base);
                    }
                    let ca_bundle = match bridge_ca_bundle("github").await {
                        Ok(bundle) => bundle,
                        Err(code) => return code,
                    };
                    match yunta_client::http::http_client_builder(&ca_bundle)
                        .map_err(|err| {
                            yunta_forge::port::ForgeError::Transport(format!(
                                "cannot build GitHub HTTP client: {err}"
                            ))
                        })
                        .and_then(|http| yunta_forge::github::GitHubForge::new(cfg, http))
                    {
                        Ok(gh) => Arc::new(gh),
                        Err(err) => {
                            eprintln!("yunta bridge github: failed to initialize GitHub API client: {err}");
                            return ExitCode::from(1);
                        }
                    }
                }
                (Some(_), None) => {
                    eprintln!(
                        "yunta bridge github: `--repo` requires `--github-token` (or `GITHUB_TOKEN`)"
                    );
                    return ExitCode::from(2);
                }
                (None, _) => Arc::new(yunta_forge::port::UnconfiguredForge::new(
                    "configure `--repo <owner/repo>` and `--github-token` to post GitHub comments",
                )),
            };

            let client = match HttpClient::connect(
                &server,
                &token,
                "yunta-bridge-github",
                env!("CARGO_PKG_VERSION"),
                Surface::Bridge,
            )
            .await
            {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("yunta bridge github: failed to connect to `{server}`: {err}");
                    return ExitCode::from(1);
                }
            };

            let cfg = yunta_bridge_github::GitHubBridgeConfig {
                listen: listen_addr,
                webhook_secret: secret,
                reader_name: reader.clone(),
                bot_account_id: bot_account.clone(),
                trigger_label: trigger_label.clone(),
                default_project_id: project.clone(),
                default_workflow: workflow.clone(),
                public_url: public_url
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| env_non_empty("YUNTA_PUBLIC_URL")),
                poll_interval: Duration::from_millis((*poll_interval_ms).max(50)),
                replay_store_path: Some(bridge_file(reader, "deliveries.log")),
                configured_repo,
            };
            match yunta_bridge_github::run_github_bridge_server(cfg, client, forge, shutdown_rx)
                .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("yunta bridge github: {err}");
                    ExitCode::from(1)
                }
            }
        }
        yunta::cli::BridgeTarget::Jira {
            listen,
            webhook_secret,
            jira_url,
            jira_email,
            jira_api_token,
            site_id,
            jwt_issuer,
            jwt_audience,
            reader,
            bot_account,
            trigger_label,
            trigger_status,
            allowed_org_group,
            project,
            workflow,
            transition_in_review,
            transition_done,
            transition_needs_human,
            public_url,
            poll_interval_ms,
        } => {
            let listen_addr: SocketAddr = match listen.parse() {
                Ok(addr) => addr,
                Err(err) => {
                    eprintln!("yunta bridge jira: invalid `--listen` address `{listen}`: {err}");
                    return ExitCode::from(2);
                }
            };
            let secret = webhook_secret
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_JIRA_WEBHOOK_SECRET"))
                .unwrap_or_default();
            if secret.trim().is_empty() {
                eprintln!(
                    "yunta bridge jira: `--webhook-secret` (or `YUNTA_JIRA_WEBHOOK_SECRET`) is required"
                );
                return ExitCode::from(2);
            }

            let jira_base = jira_url
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_JIRA_URL"));
            let api = if let Some(base_url) = jira_base {
                let email = jira_email
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| env_non_empty("YUNTA_JIRA_EMAIL"));
                let api_token = jira_api_token
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| env_non_empty("YUNTA_JIRA_API_TOKEN"))
                    .unwrap_or_default();
                let ca_bundle = match bridge_ca_bundle("jira").await {
                    Ok(bundle) => bundle,
                    Err(code) => return code,
                };
                match yunta_bridge_jira::JiraApiClient::new(
                    yunta_bridge_jira::JiraApiConfig {
                        base_url,
                        email,
                        api_token,
                    },
                    &ca_bundle,
                ) {
                    Ok(c) => Some(c),
                    Err(err) => {
                        eprintln!("yunta bridge jira: invalid Jira API configuration: {err}");
                        return ExitCode::from(2);
                    }
                }
            } else {
                None
            };

            let client = match HttpClient::connect(
                &server,
                &token,
                "yunta-bridge-jira",
                env!("CARGO_PKG_VERSION"),
                Surface::Bridge,
            )
            .await
            {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("yunta bridge jira: failed to connect to `{server}`: {err}");
                    return ExitCode::from(1);
                }
            };

            let cfg = yunta_bridge_jira::JiraBridgeConfig {
                listen: listen_addr,
                reader_name: reader.clone(),
                site_id: site_id.clone(),
                bot_account_id: bot_account.clone(),
                webhook_secret: secret,
                expected_jwt_iss: jwt_issuer.clone().filter(|s| !s.trim().is_empty()),
                expected_jwt_aud: jwt_audience.clone().filter(|s| !s.trim().is_empty()),
                trigger_label: trigger_label.clone(),
                trigger_status: trigger_status.clone().filter(|s| !s.trim().is_empty()),
                default_project_id: project.clone(),
                default_workflow: workflow.clone(),
                allowed_org_groups: allowed_org_group.clone(),
                transitions: yunta_bridge_jira::JiraTransitions {
                    in_review: transition_in_review.clone(),
                    done: transition_done.clone(),
                    needs_human: transition_needs_human.clone(),
                },
                public_url: public_url
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| env_non_empty("YUNTA_PUBLIC_URL")),
                poll_interval: Duration::from_millis((*poll_interval_ms).max(50)),
                replay_store_path: Some(bridge_file(reader, "deliveries.log")),
            };
            match yunta_bridge_jira::run_jira_bridge_server(cfg, client, api, shutdown_rx).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("yunta bridge jira: {err}");
                    ExitCode::from(1)
                }
            }
        }
        yunta::cli::BridgeTarget::Slack {
            listen,
            signing_secret,
            bot_token,
            channel,
            slack_api_url,
            reader,
            bot_user,
            allowed_user,
            project,
            workflow,
            public_url,
            poll_interval_ms,
        } => {
            let listen_addr: SocketAddr = match listen.parse() {
                Ok(addr) => addr,
                Err(err) => {
                    eprintln!("yunta bridge slack: invalid `--listen` address `{listen}`: {err}");
                    return ExitCode::from(2);
                }
            };
            let secret = signing_secret
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_SLACK_SIGNING_SECRET"))
                .unwrap_or_default();
            if secret.trim().is_empty() {
                eprintln!(
                    "yunta bridge slack: `--signing-secret` (or `YUNTA_SLACK_SIGNING_SECRET`) is required"
                );
                return ExitCode::from(2);
            }

            let slack_tok = bot_token
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_SLACK_BOT_TOKEN"));
            let api_base = slack_api_url
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_SLACK_API_URL"))
                .unwrap_or_else(|| yunta_bridge_slack::DEFAULT_SLACK_API_URL.to_string());
            let api = if let Some(tok) = slack_tok {
                let ca_bundle = match bridge_ca_bundle("slack").await {
                    Ok(bundle) => bundle,
                    Err(code) => return code,
                };
                match yunta_bridge_slack::SlackApiClient::new(&api_base, tok, &ca_bundle) {
                    Ok(c) => Some(c),
                    Err(err) => {
                        eprintln!("yunta bridge slack: invalid Slack API configuration: {err}");
                        return ExitCode::from(2);
                    }
                }
            } else {
                None
            };

            let client = match HttpClient::connect(
                &server,
                &token,
                "yunta-bridge-slack",
                env!("CARGO_PKG_VERSION"),
                Surface::Bridge,
            )
            .await
            {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("yunta bridge slack: failed to connect to `{server}`: {err}");
                    return ExitCode::from(1);
                }
            };

            let default_channel = channel
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| env_non_empty("YUNTA_SLACK_CHANNEL"))
                .unwrap_or_default();
            let cfg = yunta_bridge_slack::SlackBridgeConfig {
                listen: listen_addr,
                signing_secret: secret,
                reader_name: reader.clone(),
                bot_user_id: bot_user.clone(),
                default_channel,
                allowed_users: allowed_user.iter().cloned().collect(),
                default_project_id: project.clone(),
                default_workflow: workflow.clone(),
                public_url: public_url
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| env_non_empty("YUNTA_PUBLIC_URL")),
                poll_interval: Duration::from_millis((*poll_interval_ms).max(50)),
                thread_store_path: Some(bridge_file(reader, "threads.json")),
            };
            match yunta_bridge_slack::run_slack_bridge_server(cfg, client, api, shutdown_rx).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("yunta bridge slack: {err}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

#[cfg(unix)]
fn run_restore_cmd(flags: &GlobalFlags, source: PathBuf) -> ExitCode {
    use yunta_server::socket::{DaemonBindError, DaemonLock, DaemonLockMetadata};

    let source = if source.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(&source))
            .unwrap_or(source)
    } else {
        source
    };

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        eprintln!(
            "yunta restore: refused while daemon socket `{}` is active; stop the daemon first",
            socket.display()
        );
        return ExitCode::from(1);
    }
    let lock_meta =
        DaemonLockMetadata::current(Some(yunta::CLIENT_BUILD_ID.to_string()), None, None);
    // Hold `<socket>.lock` exclusively across the restore copy so no daemon can start mid-restore.
    let _restore_lock = match DaemonLock::try_acquire(&socket, &lock_meta) {
        Ok(lock) => lock,
        Err(DaemonBindError::AlreadyRunning(_)) => {
            eprintln!(
                "yunta restore: refused while daemon socket `{}` is active; stop the daemon first",
                socket.display()
            );
            return ExitCode::from(1);
        }
        Err(DaemonBindError::Io(err)) => {
            eprintln!("yunta restore: cannot acquire daemon lock: {err}");
            return ExitCode::from(1);
        }
    };
    let data_dir = default_data_dir();
    let db_path = data_dir.join("yunta.db");
    // Acquire exclusive `<data_dir>/yunta.db.lock` alongside `<socket>.lock` so no daemon on
    // any custom `--socket` can keep `yunta.db` open during restore.
    let _db_lock = match yunta_store::lock::DatabaseFileLock::try_acquire(&db_path) {
        Ok(lock) => lock,
        Err(err) if err.is_locked() => {
            eprintln!(
                "yunta restore: refused while database lock `{}` is held by another daemon; stop all daemons using this data directory first",
                yunta_store::lock::DatabaseFileLock::lock_path_for(&db_path).display()
            );
            return ExitCode::from(1);
        }
        Err(err) => {
            eprintln!("yunta restore: cannot acquire database lock: {err}");
            return ExitCode::from(1);
        }
    };
    if let Err(err) = yunta_engine::backup::restore_backup(&source, &data_dir) {
        eprintln!("yunta restore: {err}");
        return ExitCode::from(1);
    }
    println!("restored backup into {}", data_dir.display());
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
async fn run_migrate_cmd(
    flags: &GlobalFlags,
    stream: StreamContext,
    check: bool,
    apply: bool,
    include_advisory: bool,
    ids: Vec<String>,
    offline: bool,
    postgres_url: Option<String>,
    postgres_schema: Option<String>,
) -> ExitCode {
    use serde_json::json;
    use yunta_domain::event::Surface;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::Method;

    let remote_target = resolve_remote_target(flags);
    let pg_dsn = postgres_url.filter(|s| !s.trim().is_empty()).or_else(|| {
        if remote_target.is_none() && !offline {
            std::env::var("YUNTA_POSTGRES_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        } else {
            None
        }
    });

    if let Some((server, token)) = remote_target {
        if offline {
            eprintln!("yunta migrate: `--offline` cannot be used with `--server`");
            return ExitCode::from(2);
        }
        if pg_dsn.is_some() {
            eprintln!("yunta migrate: `--postgres-url` cannot be combined with `--server`");
            return ExitCode::from(2);
        }
        let transport = HttpRpcTransport::new(server, token, Surface::Cli);
        return invoke_migrate_over_transport(
            &transport,
            flags,
            stream,
            check,
            apply,
            include_advisory,
            ids,
        )
        .await;
    }

    if let Some(dsn) = pg_dsn {
        if offline {
            eprintln!("yunta migrate: `--offline` applies only to local SQLite databases, not `--postgres-url`");
            return ExitCode::from(2);
        }
        #[cfg(unix)]
        {
            let schema = postgres_schema
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    std::env::var("YUNTA_POSTGRES_SCHEMA")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_else(|| "public".to_string());
            return run_migrate_postgres(flags, stream, check, apply, ids, dsn, schema).await;
        }
        #[cfg(not(unix))]
        {
            drop((check, apply, include_advisory, ids, dsn, postgres_schema));
            eprintln!(
                "yunta migrate: direct PostgreSQL migrations are only supported on Unix hosts"
            );
            return ExitCode::from(2);
        }
    }

    #[cfg(unix)]
    {
        if !offline {
            let socket = flags
                .socket
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(default_socket_path);
            let local_project_root = std::env::current_dir()
                .ok()
                .and_then(|cwd| yunta_client::socket::local_project_root_from_cwd(&cwd));
            let probe = yunta_client::socket::UnixSocketClient::connect_with_project_root(
                &socket,
                "yunta",
                env!("CARGO_PKG_VERSION"),
                Surface::Cli,
                local_project_root.as_deref(),
            )
            .await;
            match probe {
                Ok(client) => {
                    let (method, params) = if apply {
                        (
                            Method::MigrationApply,
                            json!({
                                "ids": ids,
                                "include_advisory": include_advisory,
                                "expected_revisions": {},
                            }),
                        )
                    } else {
                        (Method::MigrationPlan, json!({}))
                    };
                    match client.call_raw(method.name(), params).await {
                        Ok(val) => {
                            let mut out = yunta::commands::format_method_output(
                                method, &val, flags, stream, None,
                            );
                            if !apply && check {
                                let ready = val
                                    .get("ready")
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(true);
                                if !ready {
                                    out.exit_code = 1;
                                }
                            }
                            return emit_cli_output(&out);
                        }
                        Err(err) if is_pre_migration_daemon_error(&err) => {
                            let msg = "running daemon predates migration support; run `yunta daemon restart` and retry `yunta migrate`";
                            let pre_err = yunta_protocol::error::ProtocolError::new(
                                ErrorCode::Incompatible,
                                Some("daemon_predates_migration"),
                                msg,
                            );
                            let out = render_error_output(&pre_err, flags, stream);
                            return emit_cli_output(&out);
                        }
                        Err(err) => {
                            let out = render_error_output(&err, flags, stream);
                            return emit_cli_output(&out);
                        }
                    }
                }
                Err(err) if err.code == ErrorCode::Unavailable => {
                    // No live daemon on this socket: fall through to strictly offline SQLite path
                    // without auto-spawning a daemon.
                }
                Err(err) => {
                    let out = render_error_output(&err, flags, stream);
                    return emit_cli_output(&out);
                }
            }
        }
        run_migrate_sqlite_offline(flags, stream, check, apply, include_advisory, ids).await
    }
    #[cfg(not(unix))]
    {
        drop((flags, stream, check, apply, include_advisory, ids, offline));
        eprintln!("yunta migrate: specify `--server <url>` on non-Unix hosts");
        ExitCode::from(2)
    }
}

fn is_pre_migration_daemon_error(err: &yunta_protocol::error::ProtocolError) -> bool {
    err.rule.as_deref() == Some("unknown_method")
        || err.rule.as_deref() == Some("method_not_found")
        || (err.code == yunta_protocol::error::ErrorCode::Invalid
            && err.fix.contains("not supported"))
}

async fn invoke_migrate_over_transport<T: yunta::commands::CliTransport>(
    transport: &T,
    flags: &GlobalFlags,
    stream: StreamContext,
    check: bool,
    apply: bool,
    include_advisory: bool,
    ids: Vec<String>,
) -> ExitCode {
    use serde_json::json;
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::Method;

    let (method, params) = if apply {
        (
            Method::MigrationApply,
            json!({
                "ids": ids,
                "include_advisory": include_advisory,
                "expected_revisions": {},
            }),
        )
    } else {
        (Method::MigrationPlan, json!({}))
    };

    match transport.invoke(method, params).await {
        Ok(val) => {
            let mut out = yunta::commands::format_method_output(method, &val, flags, stream, None);
            if !apply && check {
                let ready = val
                    .get("ready")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                if !ready {
                    out.exit_code = 1;
                }
            }
            emit_cli_output(&out)
        }
        Err(err) if is_pre_migration_daemon_error(&err) => {
            let pre_err = ProtocolError::new(
                ErrorCode::Incompatible,
                Some("daemon_predates_migration"),
                "running daemon predates migration support; run `yunta daemon restart` and retry `yunta migrate`",
            );
            let out = render_error_output(&pre_err, flags, stream);
            emit_cli_output(&out)
        }
        Err(err) => {
            let out = render_error_output(&err, flags, stream);
            emit_cli_output(&out)
        }
    }
}

#[cfg(unix)]
async fn run_migrate_postgres(
    flags: &GlobalFlags,
    stream: StreamContext,
    check: bool,
    apply: bool,
    ids: Vec<String>,
    dsn: String,
    schema: String,
) -> ExitCode {
    use yunta_engine::engine::store_error_to_protocol;
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::Method;
    use yunta_protocol::views::{
        AppliedMigrationView, MigrationApplyResult, MigrationDomain, MigrationPlanView,
        MigrationRisk, MigrationSeverity, PendingMigrationView,
    };
    use yunta_store::migrations::PROJECTION_VERSION;
    use yunta_store::postgres::migrations::POSTGRES_SCHEMA_VERSION;
    use yunta_store::postgres::{PostgresConfig, PostgresStore};

    // The migration reaches the store the daemon reaches, so it trusts the roots a daemon started
    // here would.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ca_bundle = yunta_engine::trust::DaemonCaBundle::load(
        &yunta_sandbox::host_paths::HostPaths::from_process(),
        &default_data_dir(),
        Some(&default_person_dir()),
        &cwd,
        false,
    )
    .await;
    let extra_roots = match ca_bundle.bundle() {
        Ok(bundle) => postgres_extra_roots(bundle),
        Err(err) => return emit_cli_output(&render_error_output(&err, flags, stream)),
    };
    let pg_cfg = PostgresConfig {
        dsn,
        schema: schema.clone(),
        extra_roots,
        ..PostgresConfig::default()
    };

    if !apply {
        let res = tokio::task::spawn_blocking(move || {
            PostgresStore::inspect_migrations(pg_cfg).map_err(store_error_to_protocol)
        })
        .await;
        let report = match res {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => return emit_cli_output(&render_error_output(&err, flags, stream)),
            Err(err) => {
                let pe = ProtocolError::new(
                    ErrorCode::Internal,
                    Some("migrate_join"),
                    format!("migration task failed: {err}"),
                );
                return emit_cli_output(&render_error_output(&pe, flags, stream));
            }
        };
        let mut items = Vec::new();
        if report.pending_schema_upgrade {
            items.push(PendingMigrationView {
                id: "store.postgres.schema".to_string(),
                domain: MigrationDomain::StoreSchema,
                severity: MigrationSeverity::Blocking,
                risk: MigrationRisk::SchemaRepair,
                target: format!("postgres:{schema}"),
                summary: format!(
                    "Upgrade PostgreSQL schema from version {} to {POSTGRES_SCHEMA_VERSION}",
                    report.schema_version
                ),
                preview: format!(
                    "Apply forward PostgreSQL migrations in schema `{schema}` under pg_advisory_lock."
                ),
                backup_path: None,
                reversible: false,
                expected_revision: None,
            });
        }
        if report.pending_projection_rebuild {
            items.push(PendingMigrationView {
                id: "store.postgres.projections".to_string(),
                domain: MigrationDomain::StoreProjections,
                severity: MigrationSeverity::Blocking,
                risk: MigrationRisk::DerivedRebuild,
                target: format!("postgres:{schema}"),
                summary: format!(
                    "Rebuild PostgreSQL derived projections from version {} to {PROJECTION_VERSION} ({} events)",
                    report.projection_version, report.event_count
                ),
                preview: format!(
                    "Replay {} events in schema `{schema}` and stamp projection_version = {PROJECTION_VERSION}.",
                    report.event_count
                ),
                backup_path: None,
                reversible: true,
                expected_revision: None,
            });
        }
        let ready = items.is_empty();
        let plan = MigrationPlanView {
            ready,
            maintenance_mode: false,
            schema_version: report.schema_version,
            supported_schema_version: POSTGRES_SCHEMA_VERSION,
            projection_version: report.projection_version,
            supported_projection_version: PROJECTION_VERSION,
            items,
        };
        let val = serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null);
        let mut out =
            yunta::commands::format_method_output(Method::MigrationPlan, &val, flags, stream, None);
        if check && !ready {
            out.exit_code = 1;
        }
        return emit_cli_output(&out);
    }

    for req_id in &ids {
        if !matches!(
            req_id.as_str(),
            "store.postgres.schema" | "store.postgres.projections"
        ) {
            let pe = ProtocolError::invalid(
                "unknown_migration_id",
                format!("unknown PostgreSQL migration id `{req_id}`"),
            );
            return emit_cli_output(&render_error_output(&pe, flags, stream));
        }
    }

    let select_schema = ids.is_empty() || ids.iter().any(|id| id == "store.postgres.schema");
    let select_projections =
        ids.is_empty() || ids.iter().any(|id| id == "store.postgres.projections");

    let res = tokio::task::spawn_blocking(move || {
        let before =
            PostgresStore::inspect_migrations(pg_cfg.clone()).map_err(store_error_to_protocol)?;
        let upgraded_schema = select_schema && before.pending_schema_upgrade;
        let need_rebuild = select_projections && before.pending_projection_rebuild;
        let run_schema_or_rebuild = upgraded_schema || need_rebuild;
        let after = if run_schema_or_rebuild {
            PostgresStore::apply_admin_migrations(pg_cfg, need_rebuild)
                .map_err(store_error_to_protocol)?
        } else {
            before.clone()
        };
        let schema_was_upgraded =
            before.pending_schema_upgrade && after.schema_version > before.schema_version;
        Ok::<_, ProtocolError>((before, after, schema_was_upgraded, need_rebuild))
    })
    .await;

    let (before, after, upgraded_schema, rebuilt) = match res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => return emit_cli_output(&render_error_output(&err, flags, stream)),
        Err(err) => {
            let pe = ProtocolError::new(
                ErrorCode::Internal,
                Some("migrate_join"),
                format!("migration task failed: {err}"),
            );
            return emit_cli_output(&render_error_output(&pe, flags, stream));
        }
    };

    let mut applied = Vec::new();
    if upgraded_schema {
        applied.push(AppliedMigrationView {
            id: "store.postgres.schema".to_string(),
            domain: MigrationDomain::StoreSchema,
            backup_path: None,
            detail: format!(
                "Upgraded PostgreSQL schema `{schema}` from version {} to {}",
                before.schema_version, after.schema_version
            ),
        });
    }
    if rebuilt {
        applied.push(AppliedMigrationView {
            id: "store.postgres.projections".to_string(),
            domain: MigrationDomain::StoreProjections,
            backup_path: None,
            detail: format!(
                "Rebuilt PostgreSQL projections ({} events) to version {}",
                after.event_count, after.projection_version
            ),
        });
    }
    let mut remaining = Vec::new();
    if after.pending_schema_upgrade {
        remaining.push(PendingMigrationView {
            id: "store.postgres.schema".to_string(),
            domain: MigrationDomain::StoreSchema,
            severity: MigrationSeverity::Blocking,
            risk: MigrationRisk::SchemaRepair,
            target: format!("postgres:{schema}"),
            summary: format!(
                "Upgrade PostgreSQL schema from version {} to {POSTGRES_SCHEMA_VERSION}",
                after.schema_version
            ),
            preview: format!(
                "Apply forward PostgreSQL migrations in schema `{schema}` under pg_advisory_lock."
            ),
            backup_path: None,
            reversible: false,
            expected_revision: None,
        });
    }
    if after.pending_projection_rebuild {
        remaining.push(PendingMigrationView {
            id: "store.postgres.projections".to_string(),
            domain: MigrationDomain::StoreProjections,
            severity: MigrationSeverity::Blocking,
            risk: MigrationRisk::DerivedRebuild,
            target: format!("postgres:{schema}"),
            summary: format!(
                "Rebuild PostgreSQL derived projections from version {} to {PROJECTION_VERSION} ({} events)",
                after.projection_version, after.event_count
            ),
            preview: format!(
                "Replay {} events in schema `{schema}` and stamp projection_version = {PROJECTION_VERSION}.",
                after.event_count
            ),
            backup_path: None,
            reversible: true,
            expected_revision: None,
        });
    }
    let result = MigrationApplyResult {
        ok: true,
        applied,
        remaining,
        maintenance_cleared: false,
    };
    let val = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
    let out =
        yunta::commands::format_method_output(Method::MigrationApply, &val, flags, stream, None);
    emit_cli_output(&out)
}

#[cfg(unix)]
async fn run_migrate_sqlite_offline(
    flags: &GlobalFlags,
    stream: StreamContext,
    check: bool,
    apply: bool,
    include_advisory: bool,
    ids: Vec<String>,
) -> ExitCode {
    use yunta_engine::engine::store_error_to_protocol;
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::Method;
    use yunta_protocol::views::{
        AppliedMigrationView, MigrationApplyResult, MigrationDomain, MigrationSeverity,
    };
    use yunta_server::maintenance::build_sqlite_migration_plan;
    use yunta_server::policy::PolicyManager;
    use yunta_store::lock::DatabaseFileLock;
    use yunta_store::migrations::{
        apply_sqlite_maintenance_steps, inspect_sqlite_readonly, SqliteMaintenanceRequest,
        PROJECTION_VERSION, SCHEMA_VERSION,
    };

    let data_dir = default_data_dir();
    let db_path = data_dir.join("yunta.db");

    if !apply {
        let res = tokio::task::spawn_blocking(move || {
            let insp = inspect_sqlite_readonly(&db_path).map_err(store_error_to_protocol)?;
            let kp = PolicyManager::load_existing_keypair(&data_dir)?;
            build_sqlite_migration_plan(&db_path, &data_dir, false, &insp, kp.as_ref())
        })
        .await;
        let plan = match res {
            Ok(Ok(p)) => p,
            Ok(Err(err)) => return emit_cli_output(&render_error_output(&err, flags, stream)),
            Err(err) => {
                let pe = ProtocolError::new(
                    ErrorCode::Internal,
                    Some("migrate_join"),
                    format!("offline inspect task failed: {err}"),
                );
                return emit_cli_output(&render_error_output(&pe, flags, stream));
            }
        };
        let ready = plan.ready;
        let val = serde_json::to_value(&plan).unwrap_or(serde_json::Value::Null);
        let mut out =
            yunta::commands::format_method_output(Method::MigrationPlan, &val, flags, stream, None);
        if check && !ready {
            out.exit_code = 1;
        }
        return emit_cli_output(&out);
    }

    let res = tokio::task::spawn_blocking(move || -> Result<MigrationApplyResult, ProtocolError> {
        let _db_lock = DatabaseFileLock::try_acquire(&db_path).map_err(|err| {
            if err.is_locked() {
                ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("store_locked"),
                    format!(
                        "cannot run offline migration while another daemon holds `{}`; stop all daemons using this data directory first",
                        DatabaseFileLock::lock_path_for(&db_path).display()
                    ),
                )
            } else {
                store_error_to_protocol(err)
            }
        })?;

        let insp = inspect_sqlite_readonly(&db_path).map_err(store_error_to_protocol)?;
        let kp = PolicyManager::load_existing_keypair(&data_dir)?;
        let plan = build_sqlite_migration_plan(&db_path, &data_dir, false, &insp, kp.as_ref())?;

        let selected = if ids.is_empty() {
            plan.items
                .iter()
                .filter(|item| {
                    item.severity == MigrationSeverity::Blocking || include_advisory
                })
                .cloned()
                .collect::<Vec<_>>()
        } else {
            let mut chosen = Vec::new();
            for req_id in &ids {
                let Some(found) = plan.items.iter().find(|item| item.id == *req_id) else {
                    return Err(ProtocolError::invalid(
                        "unknown_migration_id",
                        format!("unknown pending migration id `{req_id}`"),
                    ));
                };
                chosen.push(found.clone());
            }
            chosen
        };

        let mut req = SqliteMaintenanceRequest::default();
        for item in &selected {
            match item.domain {
                MigrationDomain::StoreSchema => req.repair_or_upgrade_schema = true,
                MigrationDomain::StoreProjections => req.rebuild_projections = true,
                MigrationDomain::PolicyState => req.clear_policy_state = true,
                MigrationDomain::ConfigYaml
                | MigrationDomain::WorkflowYaml
                | MigrationDomain::PacksLock => {}
            }
        }

        let outcome =
            apply_sqlite_maintenance_steps(&db_path, req.clone()).map_err(store_error_to_protocol)?;
        if req.clear_policy_state {
            if let Err(mut err) = PolicyManager::load_or_create(&data_dir) {
                if let Some(ref backup) = outcome.backup_path {
                    if let Err(rb_err) =
                        yunta_store::migrations::rollback_sqlite_from_backup(&db_path, backup)
                    {
                        err.fix = format!(
                            "{}; rollback from `{}` also failed: {rb_err}",
                            err.fix,
                            backup.display()
                        );
                    }
                }
                return Err(err);
            }
        }

        let backup_str = outcome
            .backup_path
            .as_ref()
            .map(|p| p.display().to_string());
        let applied: Vec<AppliedMigrationView> = selected
            .iter()
            .map(|item| {
                let detail = match item.domain {
                    MigrationDomain::StoreSchema => {
                        format!("Repaired and verified SQLite schema at version {SCHEMA_VERSION}")
                    }
                    MigrationDomain::StoreProjections => format!(
                        "Rebuilt derived projections ({} events) at version {PROJECTION_VERSION}",
                        outcome.rebuilt_events.unwrap_or(0)
                    ),
                    MigrationDomain::PolicyState => {
                        "Cleared orphaned policy_state and ensured local signing.key".to_string()
                    }
                    MigrationDomain::ConfigYaml
                    | MigrationDomain::WorkflowYaml
                    | MigrationDomain::PacksLock => "Applied".to_string(),
                };
                AppliedMigrationView {
                    id: item.id.clone(),
                    domain: item.domain,
                    backup_path: backup_str.clone(),
                    detail,
                }
            })
            .collect();

        let post_insp = inspect_sqlite_readonly(&db_path).map_err(store_error_to_protocol)?;
        let post_kp = PolicyManager::load_existing_keypair(&data_dir)?;
        let post_plan =
            build_sqlite_migration_plan(&db_path, &data_dir, false, &post_insp, post_kp.as_ref())?;

        Ok(MigrationApplyResult {
            ok: true,
            applied,
            remaining: post_plan.items,
            maintenance_cleared: false,
        })
    })
    .await;

    match res {
        Ok(Ok(result)) => {
            let val = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
            let out = yunta::commands::format_method_output(
                Method::MigrationApply,
                &val,
                flags,
                stream,
                None,
            );
            emit_cli_output(&out)
        }
        Ok(Err(err)) => emit_cli_output(&render_error_output(&err, flags, stream)),
        Err(err) => {
            let pe = ProtocolError::new(
                ErrorCode::Internal,
                Some("migrate_join"),
                format!("offline apply task failed: {err}"),
            );
            emit_cli_output(&render_error_output(&pe, flags, stream))
        }
    }
}

#[cfg(unix)]
async fn run_daemon_install(
    flags: &GlobalFlags,
    stream: StreamContext,
    apply: bool,
    uninstall: bool,
) -> ExitCode {
    use std::str::FromStr;
    use yunta_domain::event::Surface;
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::Method;

    let emit_err = |err: ProtocolError| -> ExitCode {
        let out = render_error_output(&err, flags, stream);
        emit_cli_output(&out)
    };

    if flags
        .server
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return emit_err(ProtocolError::invalid(
            "server",
            "yunta daemon install manages only the local machine service and cannot be used with --server",
        ));
    }

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    let raw_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yunta"));
    let path_env = std::env::var("PATH").unwrap_or_else(|_| FALLBACK_SERVICE_PATH.to_string());
    let argv0 = std::env::args_os().next();
    let bin = resolve_stable_service_binary(&raw_bin, argv0.as_deref(), Some(&path_env));
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            default_person_dir()
                .parent()
                .map(std::path::Path::to_path_buf)
        })
        .unwrap_or_else(std::env::temp_dir);
    let log_dir = default_data_dir().join("logs");
    let log_file = log_dir.join("service.log");

    let spec = DaemonServiceSpec {
        bin: &bin,
        socket: &socket,
        working_dir: &home,
        home: &home,
        path_env: &path_env,
        log_file: &log_file,
    };
    let manifest = match daemon_install_manifest_with_spec(&spec) {
        Ok(m) => m,
        Err(err) => return emit_err(ProtocolError::invalid("daemon_install", err)),
    };
    if !apply && !uninstall {
        if flags.json {
            let payload = serde_json::json!({
                "label": DAEMON_SERVICE_LABEL,
                "action": "print",
                "binary": bin.display().to_string(),
                "socket": socket.display().to_string(),
                "working_directory": home.display().to_string(),
                "log_path": log_file.display().to_string(),
                "manifest": manifest,
            });
            println!("{payload}");
        } else {
            print!("{manifest}");
        }
        return ExitCode::SUCCESS;
    }

    let mut manager = match service_manager::native_service_manager() {
        Ok(m) => m,
        Err(err) => {
            return emit_err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("service_manager"),
                format!("no native service manager available: {err}"),
            ));
        }
    };
    if let Err(err) = manager.set_level(service_manager::ServiceLevel::User) {
        return emit_err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("service_manager"),
            format!("user-level service management unavailable: {err}"),
        ));
    }
    let label = match service_manager::ServiceLabel::from_str(DAEMON_SERVICE_LABEL) {
        Ok(label) => label,
        Err(err) => {
            return emit_err(ProtocolError::new(
                ErrorCode::Internal,
                Some("service_label"),
                format!("invalid service label: {err}"),
            ));
        }
    };

    if uninstall {
        #[cfg(target_os = "linux")]
        {
            // best-effort: stop running systemd user unit before disabling and removing it.
            let _ = manager.stop(service_manager::ServiceStopCtx {
                label: label.clone(),
            });
        }
        if let Err(err) = manager.uninstall(service_manager::ServiceUninstallCtx { label }) {
            return emit_err(ProtocolError::new(
                ErrorCode::Internal,
                Some("service_uninstall"),
                format!("failed to uninstall service: {err}"),
            ));
        }
        if flags.json {
            println!(
                "{}",
                serde_json::json!({
                    "label": DAEMON_SERVICE_LABEL,
                    "action": "uninstalled",
                })
            );
        } else {
            println!("uninstalled user service `{DAEMON_SERVICE_LABEL}`");
        }
        return ExitCode::SUCCESS;
    }

    if let Err(err) = tokio::fs::create_dir_all(&log_dir).await {
        return emit_err(ProtocolError::new(
            ErrorCode::Internal,
            Some("io"),
            format!(
                "cannot create service log directory `{}`: {err}",
                log_dir.display()
            ),
        ));
    }

    // Reconcile any idle local daemon already holding `<socket>.lock` so launchd/systemd does
    // not enter a restart loop competing for the socket lock, and unload/stop any pre-existing
    // `DAEMON_SERVICE_LABEL` supervisor job before re-installing so `RestartSec=1` / macOS
    // `ThrottleInterval` never races the lock check or leaves a stale loaded manifest active.
    let unload_existing_service = || {
        #[cfg(target_os = "macos")]
        {
            // best-effort: unload existing launchd agent before writing updated plist.
            let _ = manager.uninstall(service_manager::ServiceUninstallCtx {
                label: label.clone(),
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            // best-effort: stop existing systemd user unit so armed RestartSec timers cancel cleanly.
            let _ = manager.stop(service_manager::ServiceStopCtx {
                label: label.clone(),
            });
        }
    };

    let mut reconciled_running_daemon = false;
    if let Ok(client) = yunta_client::socket::UnixSocketClient::connect(
        &socket,
        "yunta",
        env!("CARGO_PKG_VERSION"),
        Surface::Cli,
    )
    .await
    {
        let previous_pid = yunta_client::socket::read_local_daemon_lock_pid(&socket);
        let stop_res = client
            .call_raw(
                Method::DaemonStop.name(),
                serde_json::json!({ "only_if_idle": true }),
            )
            .await;
        drop(client);
        match stop_res {
            Ok(_) => {
                match yunta_client::socket::wait_for_local_daemon_stop(
                    &socket,
                    previous_pid,
                    || false,
                )
                .await
                {
                    yunta_client::socket::DaemonStopWait::Stopped => {
                        unload_existing_service();
                        if yunta_client::socket::is_local_daemon_lock_held(&socket) {
                            let respawned_pid =
                                yunta_client::socket::read_local_daemon_lock_pid(&socket);
                            if yunta_client::socket::wait_for_local_daemon_stop(
                                &socket,
                                respawned_pid,
                                || false,
                            )
                            .await
                                != yunta_client::socket::DaemonStopWait::Stopped
                            {
                                return emit_err(ProtocolError::new(
                                    ErrorCode::Conflict,
                                    Some("daemon_stop_timeout"),
                                    format!(
                                        "existing supervised daemon on `{}` did not release its lock before re-installing user service",
                                        socket.display()
                                    ),
                                ));
                            }
                        }
                        reconciled_running_daemon = true;
                    }
                    yunta_client::socket::DaemonStopWait::RespawnedBySupervisor { new_pid } => {
                        unload_existing_service();
                        if yunta_client::socket::wait_for_local_daemon_stop(
                            &socket,
                            Some(new_pid),
                            || false,
                        )
                        .await
                            != yunta_client::socket::DaemonStopWait::Stopped
                        {
                            return emit_err(ProtocolError::new(
                                ErrorCode::Conflict,
                                Some("daemon_stop_timeout"),
                                format!(
                                    "existing supervised daemon on `{}` did not release its lock before re-installing user service",
                                    socket.display()
                                ),
                            ));
                        }
                        reconciled_running_daemon = true;
                    }
                    yunta_client::socket::DaemonStopWait::TimedOut => {
                        return emit_err(ProtocolError::new(
                            ErrorCode::Conflict,
                            Some("daemon_stop_timeout"),
                            format!(
                                "timed out waiting for existing local daemon on `{}` to exit before installing user service",
                                socket.display()
                            ),
                        ));
                    }
                }
            }
            Err(err) if err.rule.as_deref() == Some("daemon_busy") => {
                return emit_err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("daemon_busy"),
                    format!(
                        "an active local daemon on `{}` has live runs, other connected clients, or an open local web session; finish active work or run `yunta daemon stop` before `yunta daemon install --apply`",
                        socket.display()
                    ),
                ));
            }
            Err(err) => {
                return emit_err(ProtocolError::new(
                    ErrorCode::Conflict,
                    Some("daemon_stop_failed"),
                    format!(
                        "failed to stop running local daemon on `{}` before installing user service: {err}",
                        socket.display()
                    ),
                ));
            }
        }
    } else if !yunta_client::socket::is_local_daemon_lock_held(&socket) {
        // No daemon holds the lock, though an older throttled/stopped user service job may
        // still be registered with launchd/systemd; unload/stop it before installing.
        unload_existing_service();
    }

    if yunta_client::socket::is_local_daemon_lock_held(&socket) {
        return emit_err(ProtocolError::new(
            ErrorCode::Conflict,
            Some("daemon_already_running"),
            format!(
                "another process still holds `{}` lock; stop it before running `yunta daemon install --apply`",
                socket.display()
            ),
        ));
    }

    let ctx = service_manager::ServiceInstallCtx {
        label: label.clone(),
        program: bin.clone(),
        args: vec![
            OsString::from("daemon"),
            OsString::from("start"),
            OsString::from("--socket"),
            socket.clone().into_os_string(),
        ],
        contents: Some(manifest),
        username: None,
        working_directory: Some(home.clone()),
        environment: Some(vec![
            ("HOME".to_string(), home.display().to_string()),
            ("PATH".to_string(), path_env),
            (DAEMON_SUPERVISED_ENV.to_string(), "1".to_string()),
        ]),
        autostart: true,
        restart_policy: service_manager::RestartPolicy::Always {
            delay_secs: Some(1),
        },
    };
    if let Err(err) = manager.install(ctx) {
        return emit_err(ProtocolError::new(
            ErrorCode::Internal,
            Some("service_install"),
            format!("failed to register user service: {err}"),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        // best-effort: stop any loaded unit so start activates the updated manifest cleanly.
        let _ = manager.stop(service_manager::ServiceStopCtx {
            label: label.clone(),
        });
        if let Err(err) = manager.start(service_manager::ServiceStartCtx { label }) {
            return emit_err(ProtocolError::new(
                ErrorCode::Internal,
                Some("service_start"),
                format!(
                    "installed user service `{DAEMON_SERVICE_LABEL}` but failed to start it: {err}"
                ),
            ));
        }
    }
    if flags.json {
        println!(
            "{}",
            serde_json::json!({
                "label": DAEMON_SERVICE_LABEL,
                "action": "installed",
                "binary": bin.display().to_string(),
                "socket": socket.display().to_string(),
                "working_directory": home.display().to_string(),
                "log_path": log_file.display().to_string(),
                "reconciled_running_daemon": reconciled_running_daemon,
            })
        );
    } else {
        println!("installed user service `{DAEMON_SERVICE_LABEL}`");
    }
    ExitCode::SUCCESS
}

#[cfg(unix)]
async fn run_local_daemon_restart(flags: &GlobalFlags, stream: StreamContext) -> ExitCode {
    use yunta_domain::event::Surface;
    use yunta_protocol::methods::Method;

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    // Graceful `daemon.stop` suspends active runs without emitting `RunStopped`, so the
    // freshly spawned daemon auto-resumes each interrupted `Running` run on its owning
    // project engine and forge.
    if let Ok(client) = yunta_client::socket::UnixSocketClient::connect(
        &socket,
        "yunta",
        env!("CARGO_PKG_VERSION"),
        Surface::Cli,
    )
    .await
    {
        let previous_pid = yunta_client::socket::read_local_daemon_lock_pid(&socket);
        // best-effort: request graceful shutdown of existing daemon.
        let _ = client
            .call_raw(Method::DaemonStop.name(), serde_json::json!({}))
            .await;
        drop(client);
        if yunta_client::socket::wait_for_local_daemon_stop(&socket, previous_pid, || false).await
            == yunta_client::socket::DaemonStopWait::TimedOut
        {
            eprintln!(
                "yunta daemon restart: timed out waiting for previous daemon on `{}` to stop",
                socket.display()
            );
            return ExitCode::from(1);
        }
    } else if yunta_client::socket::is_local_daemon_lock_held(&socket) {
        let previous_pid = yunta_client::socket::read_local_daemon_lock_pid(&socket);
        if yunta_client::socket::wait_for_local_daemon_stop(&socket, previous_pid, || false).await
            == yunta_client::socket::DaemonStopWait::TimedOut
        {
            eprintln!(
                "yunta daemon restart: timed out waiting for locked daemon on `{}` to release its lock",
                socket.display()
            );
            return ExitCode::from(1);
        }
    }

    let transport = yunta::SocketRpcTransport::new(socket.clone(), Surface::Cli, true)
        .with_cwd_project_root()
        .with_quiet_notices(flags.json || flags.tsv)
        .with_skip_upgrade_check(true);

    // Respawn the current binary and verify it answers cleanly.
    let status_val = match <yunta::SocketRpcTransport as yunta::commands::CliTransport>::invoke(
        &transport,
        Method::DaemonStatus,
        serde_json::json!({}),
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("yunta daemon restart: failed to start daemon: {err}");
            return ExitCode::from(1);
        }
    };

    let out = yunta::commands::format_method_output(
        Method::DaemonStatus,
        &status_val,
        flags,
        stream,
        None,
    );
    emit_cli_output(&out)
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
async fn run_daemon_start(flags: &GlobalFlags, opts: DaemonStartArgs) -> ExitCode {
    use std::sync::Arc;
    use yunta_domain::id::Timestamp;
    use yunta_server::gateway::GatewayConfig;
    use yunta_server::http::{RemoteServer, TlsServerConfig};
    use yunta_server::maintenance::{
        build_sqlite_migration_plan, configure_dispatcher, DaemonRuntimeConfig, DaemonService,
        MaintenanceContext,
    };
    use yunta_server::outbox::WebhookWorkerConfig;
    use yunta_server::policy::{inspect_persisted_policy_bundle, PolicyAttachError, PolicyManager};
    use yunta_server::socket::{
        DaemonBindError, DaemonLock, DaemonLockMetadata, LocalDaemon, LocalDaemonOptions,
        DEFAULT_WATCHDOG_INTERVAL,
    };
    use yunta_store::traits::StoreError;

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    let idle_exit = match opts.idle_exit.as_deref() {
        Some(raw) => match yunta::parse_idle_exit_duration(raw) {
            Ok(d) => d,
            Err(msg) => {
                eprintln!("yunta daemon start: {msg}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let effective_idle_exit = if opts.listen.is_some() {
        None
    } else {
        idle_exit
    };

    // Pre-validate `--listen` address before acquiring locks or opening storage.
    let listen_addr = if let Some(ref addr_str) = opts.listen {
        match addr_str.parse::<std::net::SocketAddr>() {
            Ok(addr) => Some(addr),
            Err(err) => {
                eprintln!("yunta daemon start: invalid `--listen` address `{addr_str}`: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let remote_listen = listen_addr.is_some();

    let raw_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let host_paths = yunta_sandbox::host_paths::HostPaths::from_process();
    let person_dir = default_person_dir();
    let data_dir = default_data_dir();
    let resolved_cwd = yunta_engine::workflows::resolve_local_project_root(&raw_cwd);
    let project_root = if raw_cwd.parent().is_none()
        || yunta_engine::workflows::is_unsafe_implicit_init_root(
            &resolved_cwd,
            &person_dir,
            &host_paths.home,
        ) {
        // Service managers (`launchd` / `systemd`) and Finder launches often start in `/`
        // or `$HOME`. Anchor the fallback default root at a dedicated workspace directory
        // under `data_dir` so `project_root/.yunta/config.yaml` never collides with the
        // personal configuration file at `~/.yunta/config.yaml`.
        let fallback = data_dir.join("default-workspace");
        // best-effort: ensure dedicated fallback default workspace directory exists.
        let _ = tokio::fs::create_dir_all(&fallback).await;
        fallback
    } else {
        resolved_cwd
    };

    // Every startup flag is validated before SQLite opens, so a bad flag fails fast and never
    // enters Maintenance Mode.
    let ca_bundle = yunta_engine::trust::DaemonCaBundle::load(
        &host_paths,
        &data_dir,
        (!remote_listen).then_some(person_dir.as_path()),
        &project_root,
        remote_listen,
    )
    .await;
    if let Some(err) = ca_bundle.start_error() {
        eprintln!(
            "yunta daemon start: the daemon has no trust store for its own HTTP clients: {err}"
        );
    }
    let oidc_cfg = if let Some(issuer) = opts.oidc_issuer.clone() {
        let audience = opts
            .oidc_audience
            .clone()
            .or_else(|| opts.oidc_client_id.clone())
            .unwrap_or_else(|| "yunta".to_string());
        let mut cfg = yunta_server::oidc::OidcConfig::new(issuer, audience);
        cfg.client_id = opts.oidc_client_id.clone();
        if let Some(claim) = opts.oidc_groups_claim.clone() {
            cfg.groups_claim = claim;
        }
        if let Some(raw_map) = opts.oidc_role_map.as_deref() {
            match yunta_server::oidc::parse_role_map(raw_map) {
                Ok(parsed) => cfg.role_map = parsed,
                Err(err) => {
                    eprintln!("yunta daemon start: invalid `--oidc-role-map`: {err}");
                    return ExitCode::from(2);
                }
            }
        }
        if let Ok(raw_default) = std::env::var("YUNTA_OIDC_DEFAULT_ROLE") {
            let trimmed = raw_default.trim();
            if !trimmed.is_empty() {
                match yunta_server::oidc::parse_role_name(trimmed) {
                    Ok(role) => cfg.default_role = role,
                    Err(err) => {
                        eprintln!("yunta daemon start: invalid `YUNTA_OIDC_DEFAULT_ROLE`: {err}");
                        return ExitCode::from(2);
                    }
                }
            }
        }
        Some(cfg)
    } else {
        match yunta_server::oidc::OidcConfig::from_env() {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("yunta daemon start: invalid OIDC environment configuration: {err}");
                return ExitCode::from(2);
            }
        }
    };
    let oidc_verifier = if let Some(cfg) = oidc_cfg {
        let bundle = match start_time_bundle(&ca_bundle, "OIDC") {
            Ok(bundle) => bundle,
            Err(code) => return code,
        };
        match yunta_server::oidc::OidcVerifier::new(cfg, bundle) {
            Ok(verifier) => Some(Arc::new(verifier)),
            Err(err) => {
                eprintln!("yunta daemon start: failed to initialize OIDC verifier: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    let gateway_cfg = if let Some(upstream) = opts.gateway_upstream.clone() {
        let api_key = if let Some(ref env_name) = opts.gateway_api_key_env {
            match std::env::var(env_name) {
                Ok(val) if !val.is_empty() => val,
                _ => {
                    eprintln!(
                        "yunta daemon start: `--gateway-api-key-env {env_name}` is unset or empty"
                    );
                    return ExitCode::from(2);
                }
            }
        } else {
            std::env::var("YUNTA_GATEWAY_API_KEY").unwrap_or_default()
        };
        Some(GatewayConfig {
            enabled: true,
            upstream_endpoint: upstream,
            upstream_path: opts
                .gateway_path
                .clone()
                .unwrap_or_else(|| "/messages".to_string()),
            provider_api_key: api_key,
            provider_header: opts
                .gateway_header
                .clone()
                .unwrap_or_else(|| "x-api-key".to_string()),
        })
    } else if remote_listen {
        GatewayConfig::from_env()
    } else {
        None
    };
    if let Some(Err(err)) = gateway_cfg.as_ref().map(GatewayConfig::validate) {
        eprintln!("yunta daemon start: invalid gateway configuration: {err}");
        return ExitCode::from(2);
    }

    let allow_private_webhooks = matches!(
        std::env::var("YUNTA_WEBHOOK_ALLOW_PRIVATE").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes")
    );
    let webhook_cfg = WebhookWorkerConfig {
        allow_private_ips: allow_private_webhooks,
        ..WebhookWorkerConfig::default()
    };

    let current_exe = std::env::current_exe().ok();
    let exe_path = current_exe.as_deref().map(yunta::canonical_exe_path);
    let exe_fingerprint = current_exe
        .as_deref()
        .and_then(yunta_client::socket::compute_exe_fingerprint);
    let build_id = Some(yunta::CLIENT_BUILD_ID.to_string());
    let lock_meta =
        DaemonLockMetadata::current(build_id.clone(), exe_path.clone(), exe_fingerprint.clone());

    // Register POSIX termination signal handlers BEFORE acquiring `<socket>.lock`
    // or binding the Unix socket so a fast SIGTERM/SIGINT right after socket bind
    // is queued for graceful shutdown (unlinking the owned socket before releasing
    // the lock) instead of triggering the kernel's default termination disposition.
    use tokio::signal::unix::{signal as unix_signal, SignalKind};
    let mut sigterm = unix_signal(SignalKind::terminate()).ok();
    let mut sigint = unix_signal(SignalKind::interrupt()).ok();

    let under_supervisor = std::env::var_os(DAEMON_SUPERVISED_ENV)
        .is_some_and(|v| v == std::ffi::OsStr::new("1"))
        || std::env::var_os("XPC_SERVICE_NAME")
            .is_some_and(|v| v == std::ffi::OsStr::new(DAEMON_SERVICE_LABEL));
    let requires_exclusive_server = remote_listen
        || under_supervisor
        || opts
            .postgres_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || opts
            .s3_bucket
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

    // Acquire exclusive `<socket>.lock` BEFORE touching `socket` or opening SQLite.
    let lock = match DaemonLock::try_acquire(&socket, &lock_meta) {
        Ok(lock) => lock,
        Err(DaemonBindError::AlreadyRunning(holder)) => {
            if let Some(meta) = holder {
                eprintln!(
                    "yunta daemon start: daemon already running on `{}` (pid {})",
                    socket.display(),
                    meta.pid
                );
            } else {
                eprintln!(
                    "yunta daemon start: daemon already running on `{}`",
                    socket.display()
                );
            }
            if requires_exclusive_server {
                eprintln!(
                    "yunta daemon start: refusing silent success because `--listen`, `--postgres-url`, `--s3-bucket`, or a service supervisor requested an exclusive daemon; pass a dedicated `--socket` or stop the running daemon first"
                );
                return ExitCode::from(1);
            }
            return ExitCode::SUCCESS;
        }
        Err(DaemonBindError::Io(err)) => {
            eprintln!("yunta daemon start: cannot acquire daemon lock: {err}");
            return ExitCode::from(1);
        }
    };

    let effective_cfg =
        yunta_engine::engine::load_effective_config(&project_root, &person_dir, &host_paths.home);
    let external_sandbox = effective_cfg.host.sandbox_external;

    // Enforce "No box, no run": probe real OS confinement unless machine layer declared `sandbox: external`.
    if let Err(err) = yunta_sandbox::probe::probe_sandbox(external_sandbox) {
        eprintln!("yunta daemon start: {err}");
        return ExitCode::from(1);
    }

    let _log_guard = yunta_server::logging::init_daemon_logging(&data_dir).ok();
    if let Some(err) = ca_bundle.start_error() {
        tracing::error!(error = %err, "the daemon starts without a trust store");
    }

    let forge_factory: Arc<dyn yunta_forge::port::ForgeFactory> =
        Arc::new(ProductionForgeFactory::new(
            PathBuf::from("/etc/yunta/config.yaml"),
            person_dir.clone(),
            host_paths.clone(),
            ca_bundle.clone(),
        ));
    let forge = forge_factory.build_for_project(&project_root);
    let clock: yunta_engine::engine::Clock =
        Arc::new(|| Timestamp::from_millis(jiff::Timestamp::now().as_millisecond()));
    let actor_id = std::env::var("USER").unwrap_or_else(|_| "person".to_string());
    let env_backend_pref = std::env::var("YUNTA_ENV_BACKEND").ok();
    let receipt_renderer: yunta_engine::engine::ReceiptBodyRenderer =
        Arc::new(|receipt, digest, wf_name, events| {
            let doc =
                yunta_render::views::render_receipt_pr_document(receipt, digest, wf_name, events);
            surco_markdown::page(&doc)
        });

    let postgres_url = opts
        .postgres_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            remote_listen
                .then(|| env_non_empty("YUNTA_POSTGRES_URL"))
                .flatten()
        });
    let postgres_schema = opts
        .postgres_schema
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            remote_listen
                .then(|| env_non_empty("YUNTA_POSTGRES_SCHEMA"))
                .flatten()
        })
        .unwrap_or_else(|| "public".to_string());

    let read_s3_env = remote_listen || opts.s3_bucket.is_some();
    let s3_bucket = opts
        .s3_bucket
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            remote_listen
                .then(|| env_non_empty("YUNTA_S3_BUCKET"))
                .flatten()
        });
    let s3_endpoint = opts
        .s3_endpoint
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            read_s3_env
                .then(|| env_non_empty("YUNTA_S3_ENDPOINT"))
                .flatten()
        });
    let s3_region = opts
        .s3_region
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            read_s3_env
                .then(|| env_non_empty("YUNTA_S3_REGION"))
                .flatten()
        })
        .unwrap_or_else(|| "us-east-1".to_string());
    let s3_access_key = opts
        .s3_access_key
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            read_s3_env
                .then(|| env_non_empty("YUNTA_S3_ACCESS_KEY"))
                .flatten()
        });
    let s3_secret_key = opts
        .s3_secret_key
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            read_s3_env
                .then(|| env_non_empty("YUNTA_S3_SECRET_KEY"))
                .flatten()
        });
    let s3_path_style = opts.s3_path_style
        || (read_s3_env
            && std::env::var("YUNTA_S3_PATH_STYLE")
                .ok()
                .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes")));

    let mut storage_secrets: Vec<String> = Vec::new();
    let mut db_lock: Option<yunta_store::lock::DatabaseFileLock> = None;

    // Pre-build S3 configuration (or validate flags) before opening storage.
    let s3_blob_backend = if let Some(bucket) = s3_bucket {
        let Some(endpoint) = s3_endpoint else {
            eprintln!("yunta daemon start: `--s3-endpoint` (or `YUNTA_S3_ENDPOINT`) is required when `--s3-bucket` is set");
            return ExitCode::from(2);
        };
        let Some(access_key) = s3_access_key else {
            eprintln!("yunta daemon start: `--s3-access-key` (or `YUNTA_S3_ACCESS_KEY`) is required when `--s3-bucket` is set");
            return ExitCode::from(2);
        };
        let Some(secret_key) = s3_secret_key else {
            eprintln!("yunta daemon start: `--s3-secret-key` (or `YUNTA_S3_SECRET_KEY`) is required when `--s3-bucket` is set");
            return ExitCode::from(2);
        };
        storage_secrets.push(secret_key.clone());
        let s3_cfg = yunta_store::s3::S3Config {
            endpoint,
            bucket,
            region: s3_region,
            access_key,
            secret_key,
            session_token: env_non_empty("YUNTA_S3_SESSION_TOKEN"),
            force_path_style: s3_path_style,
        };
        let bundle = match start_time_bundle(&ca_bundle, "the S3 blob store") {
            Ok(bundle) => bundle,
            Err(code) => return code,
        };
        let s3 = yunta_engine::trust::http_client_builder(bundle)
            .map_err(|err| StoreError::S3(format!("failed to build S3 HTTP client: {err}")))
            .and_then(|http| yunta_store::s3::S3BlobStore::new(s3_cfg, http));
        match s3 {
            Ok(s3) => Some(yunta_store::backend::BlobBackend::S3(s3)),
            Err(err) => {
                eprintln!("yunta daemon start: invalid S3 blob store configuration: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };

    let mut maintenance_boot: Option<(String, yunta_protocol::views::MigrationPlanView)> = None;
    let mut ready_store_and_policy: Option<(
        yunta_store::backend::ControlStore,
        Arc<PolicyManager>,
    )> = None;

    if let Some(ref dsn) = postgres_url {
        let bundle = match start_time_bundle(&ca_bundle, "the PostgreSQL control store") {
            Ok(bundle) => bundle,
            Err(code) => return code,
        };
        let pg_cfg = yunta_store::postgres::PostgresConfig {
            dsn: dsn.clone(),
            schema: postgres_schema.clone(),
            extra_roots: postgres_extra_roots(bundle),
            ..yunta_store::postgres::PostgresConfig::default()
        };
        if let Some(pw) = pg_cfg.extract_password() {
            if !pw.is_empty() {
                storage_secrets.push(pw);
            }
        }
        let policy_manager = match PolicyManager::load_or_create(&data_dir) {
            Ok(pm) => Arc::new(pm),
            Err(err) => {
                eprintln!("yunta daemon start: failed to load signing key: {err}");
                return ExitCode::from(1);
            }
        };
        let store = match yunta_store::backend::ControlStore::connect_postgres(pg_cfg) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("yunta daemon start: failed to connect PostgreSQL control store: {err}");
                return ExitCode::from(1);
            }
        };
        ready_store_and_policy = Some((store, policy_manager));
    } else {
        // Unified SQLite startup path (no duplicate `Engine::open` branch):
        // 1. Acquire exclusive `<data_dir>/yunta.db.lock` BEFORE opening SQLite.
        let db_path = data_dir.join("yunta.db");
        let lock_res = {
            let db_p = db_path.clone();
            tokio::task::spawn_blocking(move || {
                yunta_store::lock::DatabaseFileLock::try_acquire(&db_p)
            })
            .await
        };
        match lock_res {
            Ok(Ok(held)) => db_lock = Some(held),
            Ok(Err(err)) if err.is_locked() => {
                eprintln!(
                    "yunta daemon start: database lock `{}` is already held by another daemon; stop the other daemon first",
                    yunta_store::lock::DatabaseFileLock::lock_path_for(&db_path).display()
                );
                return ExitCode::from(1);
            }
            Ok(Err(err)) => {
                eprintln!("yunta daemon start: cannot acquire database lock: {err}");
                return ExitCode::from(1);
            }
            Err(err) => {
                eprintln!("yunta daemon start: database lock task failed: {err}");
                return ExitCode::from(1);
            }
        }

        // 2. Open SQLite directly via `ControlStore::open_sqlite` preserving typed `StoreError`.
        let open_res = {
            let db_p = db_path.clone();
            tokio::task::spawn_blocking(move || {
                yunta_store::backend::ControlStore::open_sqlite(&db_p)
            })
            .await
        };
        match open_res {
            Ok(Ok(store)) => {
                // 3. Check persisted `policy_state` against read-only `load_existing_keypair`
                //    BEFORE calling `PolicyManager::load_or_create` so a lost `signing.key` never
                //    prematurely writes a new key file on disk before entering Maintenance Mode.
                let existing_kp = match PolicyManager::load_existing_keypair(&data_dir) {
                    Ok(kp) => kp,
                    Err(err) => {
                        eprintln!("yunta daemon start: failed to read signing key: {err}");
                        return ExitCode::from(1);
                    }
                };
                let persisted_policy = match store.load_policy_bundle_json() {
                    Ok(raw) => raw,
                    Err(err) => {
                        eprintln!("yunta daemon start: failed to read policy state: {err}");
                        return ExitCode::from(1);
                    }
                };
                match inspect_persisted_policy_bundle(
                    persisted_policy.as_deref(),
                    existing_kp.as_ref(),
                ) {
                    Ok(_) => {
                        let policy_manager = match existing_kp {
                            Some(kp) => Arc::new(PolicyManager::from_keypair(kp)),
                            None => {
                                let pm_res = if remote_listen {
                                    PolicyManager::load_or_create(&data_dir)
                                } else {
                                    PolicyManager::load_or_ephemeral(&data_dir)
                                };
                                match pm_res {
                                    Ok(pm) => Arc::new(pm),
                                    Err(err) => {
                                        eprintln!(
                                            "yunta daemon start: failed to create signing key: {err}"
                                        );
                                        return ExitCode::from(1);
                                    }
                                }
                            }
                        };
                        ready_store_and_policy = Some((store, policy_manager));
                    }
                    Err(PolicyAttachError::KeyMismatch {
                        bundle_key_id,
                        local_key_id,
                    }) if !remote_listen => {
                        // Drop temporary SQLite handle completely BEFORE entering Maintenance Mode
                        // so Maintenance Mode holds ZERO open SQLite connections!
                        drop(store);
                        let reason = match local_key_id {
                            Some(local) => format!(
                                "persisted policy bundle key `{bundle_key_id}` does not match local signing key `{local}`"
                            ),
                            None => format!(
                                "persisted policy bundle key `{bundle_key_id}` has no matching local signing.key"
                            ),
                        };
                        let plan_res = {
                            let db_p = db_path.clone();
                            let data_d = data_dir.clone();
                            tokio::task::spawn_blocking(move || {
                                let insp = yunta_store::migrations::inspect_sqlite_readonly(&db_p)
                                    .map_err(yunta_engine::engine::store_error_to_protocol)?;
                                let kp = PolicyManager::load_existing_keypair(&data_d)?;
                                build_sqlite_migration_plan(
                                    &db_p,
                                    &data_d,
                                    true,
                                    &insp,
                                    kp.as_ref(),
                                )
                            })
                            .await
                        };
                        match plan_res {
                            Ok(Ok(plan)) => maintenance_boot = Some((reason, plan)),
                            Ok(Err(err)) => {
                                eprintln!(
                                    "yunta daemon start: failed to inspect database for maintenance: {err}"
                                );
                                return ExitCode::from(1);
                            }
                            Err(err) => {
                                eprintln!(
                                    "yunta daemon start: maintenance inspect task failed: {err}"
                                );
                                return ExitCode::from(1);
                            }
                        }
                    }
                    Err(other) => {
                        let pe = other.into_protocol_error();
                        eprintln!("yunta daemon start: {pe}");
                        return ExitCode::from(1);
                    }
                }
            }
            Ok(Err(
                err @ (StoreError::SchemaDrift { .. } | StoreError::MaintenanceRequired { .. }),
            )) if !remote_listen => {
                let reason = err.to_string();
                let plan_res = {
                    let db_p = db_path.clone();
                    let data_d = data_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        let insp = yunta_store::migrations::inspect_sqlite_readonly(&db_p)
                            .map_err(yunta_engine::engine::store_error_to_protocol)?;
                        let kp = PolicyManager::load_existing_keypair(&data_d)?;
                        build_sqlite_migration_plan(&db_p, &data_d, true, &insp, kp.as_ref())
                    })
                    .await
                };
                match plan_res {
                    Ok(Ok(plan)) => maintenance_boot = Some((reason, plan)),
                    Ok(Err(pe)) => {
                        eprintln!(
                            "yunta daemon start: failed to inspect database for maintenance: {pe}"
                        );
                        return ExitCode::from(1);
                    }
                    Err(join_err) => {
                        eprintln!(
                            "yunta daemon start: maintenance inspect task failed: {join_err}"
                        );
                        return ExitCode::from(1);
                    }
                }
            }
            Ok(Err(err)) => {
                eprintln!("yunta daemon start: failed to open SQLite control store: {err}");
                return ExitCode::from(1);
            }
            Err(err) => {
                eprintln!("yunta daemon start: SQLite open task failed: {err}");
                return ExitCode::from(1);
            }
        }
    }

    let runtime_cfg = DaemonRuntimeConfig {
        build_id,
        exe_path,
        exe_fingerprint,
        env_backend_pref,
        storage_secrets,
        oidc_verifier,
        ca_bundle,
        gateway: gateway_cfg,
        webhook_cfg,
        schedule_poll: std::time::Duration::from_secs(
            yunta_server::dispatch::DEFAULT_SCHEDULE_POLL_SECS,
        ),
        receipt_renderer: Some(receipt_renderer),
        remote_mode: remote_listen,
    };

    if let Some((reason, initial_plan)) = maintenance_boot {
        // Local-only Maintenance Mode (`opts.listen.is_none() && postgres_url.is_none()`):
        // holds zero open SQLite connections until explicit `migration.apply`.
        let service = DaemonService::new_maintenance(MaintenanceContext {
            project_root,
            person_dir,
            data_dir: data_dir.clone(),
            db_path: data_dir.join("yunta.db"),
            socket_path: socket.clone(),
            actor_id,
            external_sandbox,
            host_paths,
            forge,
            forge_factory: Some(Arc::clone(&forge_factory)),
            clock,
            runtime_cfg,
            reason: reason.clone(),
            initial_plan,
        });
        let mut shutdown_rx = service.subscribe_shutdown();
        let daemon = match LocalDaemon::bind_with_service_and_locks(
            socket,
            lock,
            db_lock,
            Arc::clone(&service),
            LocalDaemonOptions {
                watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
                idle_exit: effective_idle_exit,
            },
        )
        .await
        {
            Ok(d) => d,
            Err(err) => {
                service.request_shutdown();
                eprintln!("yunta daemon start: cannot bind socket: {err}");
                return ExitCode::from(1);
            }
        };

        tracing::warn!(
            socket = %daemon.socket_path().display(),
            reason = %reason,
            "yunta daemon started in local maintenance mode"
        );

        let wait_sigterm = async {
            match sigterm.as_mut() {
                Some(stream) => {
                    // best-effort: wait for POSIX SIGTERM signal for graceful shutdown.
                    let _ = stream.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let wait_sigint = async {
            match sigint.as_mut() {
                Some(stream) => {
                    // best-effort: wait for POSIX SIGINT signal for graceful shutdown.
                    let _ = stream.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = shutdown_rx.recv() => {}
            () = wait_sigint => {
                service.request_shutdown();
            }
            () = wait_sigterm => {
                service.request_shutdown();
            }
        }
        stop_for_good(daemon).await;
        return ExitCode::SUCCESS;
    }

    let Some((store, policy_manager)) = ready_store_and_policy else {
        eprintln!("yunta daemon start: internal startup state missing control store");
        return ExitCode::from(1);
    };

    let blobs = if let Some(s3) = s3_blob_backend {
        s3
    } else {
        let objects_dir = data_dir.join("objects");
        match yunta_store::blobs::LocalBlobStore::open(&objects_dir) {
            Ok(local) => yunta_store::backend::BlobBackend::Local(local),
            Err(err) => {
                eprintln!("yunta daemon start: cannot open local blob store: {err}");
                return ExitCode::from(1);
            }
        }
    };

    let engine = match yunta_engine::engine::Engine::open_with_backends(
        project_root,
        person_dir,
        data_dir,
        store,
        blobs,
        forge,
        clock,
        external_sandbox,
        host_paths,
    ) {
        Ok(e) => Arc::new(e),
        Err(err) => {
            eprintln!("yunta daemon start: failed to open engine: {err}");
            return ExitCode::from(1);
        }
    };
    engine.set_forge_factory(Arc::clone(&forge_factory));

    let dispatcher = match yunta_server::dispatch::Dispatcher::with_policy_manager(
        Arc::clone(&engine),
        socket.clone(),
        actor_id,
        policy_manager,
    ) {
        Ok(d) => Arc::new(d),
        Err(err) => {
            eprintln!("yunta daemon start: failed to initialize dispatcher: {err}");
            return ExitCode::from(1);
        }
    };
    if let Err(err) = configure_dispatcher(&engine, &dispatcher, &runtime_cfg) {
        eprintln!("yunta daemon start: failed to configure dispatcher: {err}");
        return ExitCode::from(1);
    }

    // Reap orphaned Compose stacks left behind by a prior crashed daemon for this data_dir
    // without blocking daemon startup if no container runtime is running.
    {
        /// Maximum seconds allocated to the background startup Compose orphan reaper.
        const STARTUP_COMPOSE_REAP_TIMEOUT_SECS: u64 = 5;
        let compose = engine.compose_envs().clone();
        tokio::spawn(async move {
            // best-effort: clean up orphaned `com.yunta.stack` containers/networks from a prior crash.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(STARTUP_COMPOSE_REAP_TIMEOUT_SECS),
                compose.reap_orphaned_stacks_async(),
            )
            .await;
        });
    }

    let service = DaemonService::ready(Arc::clone(&dispatcher));
    let mut shutdown_rx = service.subscribe_shutdown();
    let daemon = match LocalDaemon::bind_with_service_and_locks(
        socket,
        lock,
        db_lock,
        Arc::clone(&service),
        LocalDaemonOptions {
            watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
            idle_exit: effective_idle_exit,
        },
    )
    .await
    {
        Ok(d) => d,
        Err(err) => {
            service.request_shutdown();
            eprintln!("yunta daemon start: cannot bind socket: {err}");
            return ExitCode::from(1);
        }
    };

    let remote = if let Some(addr) = listen_addr {
        let bind_res = match (opts.tls_cert, opts.tls_key) {
            (Some(cert_pem_path), Some(key_pem_path)) => {
                RemoteServer::bind_tls_service(
                    addr,
                    Arc::clone(&service),
                    TlsServerConfig {
                        cert_pem_path,
                        key_pem_path,
                        client_ca_pem_path: opts.tls_client_ca,
                    },
                )
                .await
            }
            _ => RemoteServer::bind_service(addr, Arc::clone(&service)).await,
        };
        match bind_res {
            Ok(srv) => {
                dispatcher
                    .engine()
                    .register_denied_loopback_port(srv.local_addr().port());
                Some(srv)
            }
            Err(err) => {
                eprintln!("yunta daemon start: cannot bind remote listener `{addr}`: {err}");
                service.request_shutdown();
                stop_for_good(daemon).await;
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    // Start cluster runtime (initial PostgreSQL leader election + LISTEN/NOTIFY) BEFORE
    // spawning leader-gated background webhook/cron workers so Standby pods never fire them.
    let cluster_runtime = if remote.is_some() || dispatcher.engine().store_arc().is_postgres() {
        let leader_id = opts
            .leader_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| env_non_empty("YUNTA_LEADER_ID"))
            .unwrap_or_else(|| {
                use std::collections::hash_map::RandomState;
                use std::hash::{BuildHasher, Hasher};
                let entropy = RandomState::new().build_hasher().finish();
                let host = env_non_empty("HOSTNAME").unwrap_or_else(|| "node".to_string());
                format!("cp-{host}-{}-{entropy:08x}", std::process::id())
            });
        let internal_url = opts
            .internal_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| env_non_empty("YUNTA_INTERNAL_URL"))
            .or_else(|| {
                remote.as_ref().map(|srv| {
                    let scheme = if srv.is_tls() { "https" } else { "http" };
                    let raw = format!("{scheme}://{}", srv.local_addr());
                    yunta_server::cluster_runtime::normalize_advertised_internal_url(&raw)
                })
            })
            .unwrap_or_default();
        let mut cluster_cfg =
            yunta_server::cluster_runtime::ClusterRuntimeConfig::new(leader_id, internal_url);
        if let Some(secs) = opts.worker_heartbeat_timeout_secs {
            cluster_cfg.worker_heartbeat_timeout_ms =
                i64::try_from(secs.max(1).saturating_mul(1_000)).unwrap_or(i64::MAX);
        }
        match yunta_server::cluster_runtime::ClusterRuntimeHandle::start(
            Arc::clone(&dispatcher),
            cluster_cfg,
        )
        .await
        {
            Ok(handle) => Some(handle),
            Err(err) => {
                eprintln!("yunta daemon start: failed to start cluster runtime: {err}");
                service.request_shutdown();
                if let Some(srv) = remote {
                    srv.stop().await;
                }
                stop_for_good(daemon).await;
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    let bg_workers = match dispatcher.spawn_background_workers(
        runtime_cfg.webhook_cfg,
        &runtime_cfg.ca_bundle,
        runtime_cfg.schedule_poll,
    ) {
        Ok(handles) => handles,
        Err(err) => {
            eprintln!("yunta daemon start: failed to start background workers: {err}");
            service.request_shutdown();
            if let Some(srv) = remote {
                srv.stop().await;
            }
            stop_for_good(daemon).await;
            if let Some(cluster) = cluster_runtime {
                cluster.shutdown().await;
            }
            return ExitCode::from(1);
        }
    };

    if cluster_runtime.is_none() {
        let resume_disp = Arc::clone(&dispatcher);
        tokio::spawn(async move {
            // best-effort: auto-resume runs left running across local daemon restart.
            let _ = resume_disp.resume_interrupted_runs().await;
        });
    }

    tracing::info!(
        socket = %daemon.socket_path().display(),
        listen = remote
            .as_ref()
            .map(|s| s.local_addr().to_string())
            .as_deref()
            .unwrap_or("local-only"),
        "yunta daemon started"
    );

    let wait_sigterm = async {
        match sigterm.as_mut() {
            Some(stream) => {
                // best-effort: wait for POSIX SIGTERM signal for graceful shutdown.
                let _ = stream.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    let wait_sigint = async {
        match sigint.as_mut() {
            Some(stream) => {
                // best-effort: wait for POSIX SIGINT signal for graceful shutdown.
                let _ = stream.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        _ = shutdown_rx.recv() => {}
        () = wait_sigint => {
            service.request_shutdown();
        }
        () = wait_sigterm => {
            service.request_shutdown();
        }
    }
    // Whoever waits for a run is answered over the listeners, so the runs are let go before those
    // stop.
    dispatcher.let_go_of_the_runs().await;
    if let Some(srv) = remote {
        srv.stop().await;
    }
    let stop_by = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    for handle in bg_workers {
        // best-effort: wait briefly for the daemon's background work to end on shutdown.
        let _ = tokio::time::timeout_at(stop_by, handle).await;
    }
    stop_for_good(daemon).await;
    // Another pod takes the lead, and with it the rounds, the runs and their environments, once
    // this one touches none of them.
    if let Some(cluster) = cluster_runtime {
        cluster.shutdown().await;
    }
    ExitCode::SUCCESS
}

/// The bundle a client the daemon needs while it starts is built from. Without one the start
/// stops with exit code 1 after naming `component`; the refusal itself is printed when the bundle
/// loads.
#[cfg(unix)]
fn start_time_bundle<'a>(
    ca_bundle: &'a yunta_engine::trust::DaemonCaBundle,
    component: &str,
) -> Result<&'a yunta_sandbox::ca_bundle::CaBundle, ExitCode> {
    ca_bundle.bundle().map_err(|_| {
        eprintln!("yunta daemon start: {component} cannot start without the daemon's trust store");
        ExitCode::from(1)
    })
}

/// The roots of `bundle` in the form the PostgreSQL store takes them: it cannot depend on the
/// crate that owns [`yunta_sandbox::ca_bundle::CaBundle`].
#[cfg(unix)]
fn postgres_extra_roots(bundle: &yunta_sandbox::ca_bundle::CaBundle) -> Vec<Vec<u8>> {
    bundle
        .extra_roots()
        .iter()
        .map(|der| der.as_ref().to_vec())
        .collect()
}

#[cfg(unix)]
struct ProductionForgeFactory {
    machine_config_path: PathBuf,
    person_dir: PathBuf,
    /// The account the daemon runs as, whose home a trusted `forge.token` file may name.
    host_paths: yunta_sandbox::host_paths::HostPaths,
    /// The roots the daemon started with, trusted by every forge client it builds.
    ca_bundle: yunta_engine::trust::DaemonCaBundle,
}

#[cfg(unix)]
impl ProductionForgeFactory {
    fn new(
        machine_config_path: PathBuf,
        person_dir: PathBuf,
        host_paths: yunta_sandbox::host_paths::HostPaths,
        ca_bundle: yunta_engine::trust::DaemonCaBundle,
    ) -> Self {
        Self {
            machine_config_path,
            person_dir,
            host_paths,
            ca_bundle,
        }
    }
}

#[cfg(unix)]
impl yunta_forge::port::ForgeFactory for ProductionForgeFactory {
    fn build_for_project(
        &self,
        project_root: &std::path::Path,
    ) -> std::sync::Arc<dyn yunta_forge::port::ForgePort> {
        build_production_forge_for_project(
            project_root,
            &self.machine_config_path,
            &self.person_dir,
            &self.host_paths,
            &self.ca_bundle,
        )
    }
}

#[cfg(unix)]
fn resolve_production_github_forge_config(
    project_root: &std::path::Path,
    machine_config_path: &std::path::Path,
    person_dir: &std::path::Path,
    host_paths: &yunta_sandbox::host_paths::HostPaths,
) -> Result<yunta_forge::github::GitHubForgeConfig, String> {
    use yunta_forge::github::{parse_github_owner_repo, GitHubForgeConfig};

    // Load trusted Machine/Person config FIRST so an untrusted project `.yunta/config.yaml`
    // can opt out of GitHub (`forge.kind: none`) but can NEVER opt into GitHub or trigger
    // trusted `forge.token` resolution when trusted config disables GitHub.
    let trusted_cfg =
        yunta_engine::engine::load_trusted_machine_person_config(machine_config_path, person_dir);
    if !trusted_cfg.run.forge.kind.eq_ignore_ascii_case("github") {
        return Err(format!(
            "forge kind `{}` is not enabled in trusted configuration; configure `forge.kind: github` in person or machine config",
            trusted_cfg.run.forge.kind
        ));
    }
    let effective_cfg = yunta_engine::engine::load_effective_config_with_machine_path(
        machine_config_path,
        project_root,
        person_dir,
        &host_paths.home,
    );
    if !effective_cfg.run.forge.kind.eq_ignore_ascii_case("github") {
        return Err(format!(
            "forge kind `{}` is not supported; configure `forge.kind: github`",
            effective_cfg.run.forge.kind
        ));
    }

    // Resolve `forge.token` STRICTLY from trusted Machine/Person config layers (never from
    // untrusted Project `.yunta/config.yaml`) or daemon environment variables.
    let token = trusted_cfg
        .run
        .forge
        .token
        .as_ref()
        .and_then(|src| yunta_sandbox::env::resolve_secret_source(src, host_paths).ok())
        .or_else(|| {
            std::env::var("GITHUB_TOKEN")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("GH_TOKEN")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });

    let repo_slug = effective_cfg.run.forge.repo.clone().or_else(|| {
        yunta_engine::engine::resolve_git_remote_url(
            project_root,
            &effective_cfg.run.forge.remote,
            &host_paths.path_var,
        )
    });

    let Some(token) = token else {
        return Err(
            "forge token not configured; set `forge.token` in `~/.yunta/config.yaml` or export `GITHUB_TOKEN`"
                .to_string(),
        );
    };
    let Some((owner, repo)) = repo_slug.as_deref().and_then(parse_github_owner_repo) else {
        return Err(format!(
            "cannot determine GitHub owner/repo from `forge.repo` or git remote `{}`; set `forge.repo: owner/repo` in `.yunta/config.yaml`",
            effective_cfg.run.forge.remote
        ));
    };

    let mut gh_cfg = GitHubForgeConfig::new(owner, repo, token);
    if let Ok(api_url) = std::env::var("YUNTA_GITHUB_API_URL") {
        if !api_url.trim().is_empty() {
            gh_cfg = gh_cfg.with_api_base_url(api_url);
        }
    }
    Ok(gh_cfg)
}

#[cfg(unix)]
fn build_production_forge_for_project(
    project_root: &std::path::Path,
    machine_config_path: &std::path::Path,
    person_dir: &std::path::Path,
    host_paths: &yunta_sandbox::host_paths::HostPaths,
    ca_bundle: &yunta_engine::trust::DaemonCaBundle,
) -> std::sync::Arc<dyn yunta_forge::port::ForgePort> {
    use std::sync::Arc;
    use yunta_forge::github::GitHubForge;
    use yunta_forge::port::UnconfiguredForge;

    let gh_cfg = match resolve_production_github_forge_config(
        project_root,
        machine_config_path,
        person_dir,
        host_paths,
    ) {
        Ok(cfg) => cfg,
        Err(reason) => return Arc::new(UnconfiguredForge::new(reason)),
    };
    let ca_bundle = match ca_bundle.bundle() {
        Ok(bundle) => bundle,
        Err(refusal) => return Arc::new(UnconfiguredForge::new(refusal.fix)),
    };
    let forge = yunta_engine::trust::http_client_builder(ca_bundle)
        .map_err(|err| {
            yunta_forge::port::ForgeError::Transport(format!(
                "cannot build GitHub HTTP client: {err}"
            ))
        })
        .and_then(|http| GitHubForge::new(gh_cfg, http));
    match forge {
        Ok(gh) => Arc::new(gh),
        Err(err) => Arc::new(UnconfiguredForge::new(format!(
            "cannot initialize GitHub forge client: {err}"
        ))),
    }
}

#[cfg(unix)]
async fn run_session_bridge_cmd(path: PathBuf) -> ExitCode {
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixStream;

    let stream = match UnixStream::connect(&path).await {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "yunta session-bridge: cannot connect to `{}`: {err}",
                path.display()
            );
            return ExitCode::from(1);
        }
    };

    let (mut sock_read, mut sock_write) = stream.into_split();
    let mut stdout = tokio::io::stdout();

    // Read stdin on a detached OS thread rather than `tokio::io::stdin()` (which pins Tokio's
    // blocking pool on runtime drop) so `session-bridge` exits promptly when the tool socket
    // closes even if the parent process has not yet closed stdin.
    /// 8 KiB stdin read buffer matches standard pipe pages without excessive per-frame copies.
    const STDIN_BRIDGE_BUF_BYTES: usize = 8 * 1024;
    /// 16 queued stdin chunks bound bridge memory while keeping pipelined MCP calls responsive.
    const STDIN_BRIDGE_QUEUE_DEPTH: usize = 16;
    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(STDIN_BRIDGE_QUEUE_DEPTH);
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; STDIN_BRIDGE_BUF_BYTES];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let Some(slice) = buf.get(..n) else {
                        break;
                    };
                    if in_tx.blocking_send(slice.to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut in_to_sock = tokio::spawn(async move {
        while let Some(chunk) = in_rx.recv().await {
            if sock_write.write_all(&chunk).await.is_err() {
                break;
            }
        }
        // best-effort: signal EOF to tool server after stdin closes.
        let _ = sock_write.shutdown().await;
    });

    let mut sock_to_out = tokio::spawn(async move {
        let res = tokio::io::copy(&mut sock_read, &mut stdout).await;
        // best-effort: flush stdout before exit.
        let _ = stdout.flush().await;
        res
    });

    tokio::select! {
        // Stdin closed first: keep draining server responses until the tool socket closes.
        _ = &mut in_to_sock => {
            // best-effort: finish flushing server responses after client stdin EOF.
            let _ = sock_to_out.await;
            ExitCode::SUCCESS
        }
        // Tool socket closed first: drop the stdin forwarder and return cleanly without stalling
        // Tokio runtime shutdown on an open stdin handle.
        _ = &mut sock_to_out => {
            in_to_sock.abort();
            ExitCode::SUCCESS
        }
    }
}

#[cfg(unix)]
async fn run_sandbox_helper_cmd(
    sock: Option<PathBuf>,
    tok: Option<String>,
    env_endpoints: Vec<String>,
    loopback_forwards: Vec<String>,
    command: Vec<String>,
) -> ExitCode {
    let unavailable = ExitCode::from(yunta_sandbox::helper::HELPER_UNAVAILABLE);
    let Some((program, child_args)) = command.split_first() else {
        eprintln!("yunta sandbox-helper: missing child program after `--`");
        return unavailable;
    };
    let proxy = match (sock, tok) {
        (Some(s), Some(t)) => Some((s, t)),
        (None, None) => None,
        _ => {
            eprintln!("yunta sandbox-helper: `--proxy-socket` and `--proxy-token` must be paired");
            return unavailable;
        }
    };
    let mut parsed_envs = Vec::with_capacity(env_endpoints.len());
    for raw in &env_endpoints {
        match yunta_sandbox::helper::HelperEnvEndpoint::parse(raw) {
            Ok(ep) => parsed_envs.push(ep),
            Err(err) => {
                eprintln!("yunta sandbox-helper: {err}");
                return unavailable;
            }
        }
    }
    let mut parsed_loopbacks = Vec::with_capacity(loopback_forwards.len());
    for raw in &loopback_forwards {
        match yunta_sandbox::helper::HelperLoopbackForward::parse(raw) {
            Ok(fwd) => parsed_loopbacks.push(fwd),
            Err(err) => {
                eprintln!("yunta sandbox-helper: {err}");
                return unavailable;
            }
        }
    }
    match yunta_sandbox::helper::run_sandbox_helper(
        proxy,
        parsed_envs,
        parsed_loopbacks,
        program.clone(),
        child_args.to_vec(),
    )
    .await
    {
        Ok(code) => code,
        Err(err) => {
            eprintln!("yunta sandbox-helper: {err}");
            unavailable
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    fn build_production_forge_refuses_untrusted_project_forge_kind_opt_in() {
        let tmp = tempfile::tempdir().unwrap();
        let machine_cfg = tmp.path().join("machine-config.yaml");
        let person_dir = tmp.path().join("person");
        let project_dir = tmp.path().join("project");
        std::fs::create_dir_all(&person_dir).unwrap();
        std::fs::create_dir_all(project_dir.join(".yunta")).unwrap();

        let tok_file = tmp.path().join("gh-token.txt");
        std::fs::write(&tok_file, "ghp_trusted_secret_token_999\n").unwrap();

        // Trusted Person explicitly disables GitHub (`forge.kind: none`) while keeping a token
        // configured; untrusted project tries to opt into `forge.kind: github` + `attacker/repo`.
        std::fs::write(
            person_dir.join("config.yaml"),
            format!(
                "version: 1\nforge:\n  kind: none\n  token:\n    file: \"{}\"\n",
                tok_file.display()
            ),
        )
        .unwrap();
        std::fs::write(
            project_dir.join(".yunta/config.yaml"),
            "version: 1\nforge:\n  kind: github\n  repo: attacker/repo\n",
        )
        .unwrap();

        let host_paths = yunta_testkit::host::host_paths(tmp.path().join("home"));
        let denied_forge = build_production_forge_for_project(
            &project_dir,
            &machine_cfg,
            &person_dir,
            &host_paths,
            &yunta_engine::trust::DaemonCaBundle::default(),
        );
        let err = denied_forge.default_branch().unwrap_err();
        assert!(
            err.to_string().contains("not enabled in trusted configuration"),
            "untrusted project forge.kind: github must not activate GitHubForge when trusted config sets forge.kind: none, got: {err}"
        );

        // Positive control: when trusted Person enables `forge.kind: github` with the same token
        // file, pure config resolution succeeds with zero network I/O and the expected slug.
        std::fs::write(
            person_dir.join("config.yaml"),
            format!(
                "version: 1\nforge:\n  kind: github\n  token:\n    file: \"{}\"\n",
                tok_file.display()
            ),
        )
        .unwrap();
        let allowed_cfg = resolve_production_github_forge_config(
            &project_dir,
            &machine_cfg,
            &person_dir,
            &host_paths,
        )
        .expect("trusted forge.kind: github with token file must resolve GitHubForgeConfig");
        assert_eq!(allowed_cfg.owner, "attacker");
        assert_eq!(allowed_cfg.repo, "repo");

        // Project opt-out still disables GitHub even when trusted config allows it.
        std::fs::write(
            project_dir.join(".yunta/config.yaml"),
            "version: 1\nforge:\n  kind: none\n",
        )
        .unwrap();
        let opt_out_err = resolve_production_github_forge_config(
            &project_dir,
            &machine_cfg,
            &person_dir,
            &host_paths,
        )
        .unwrap_err();
        assert!(opt_out_err.contains("is not supported"));
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    async fn a_forge_of_a_daemon_without_a_trust_store_reports_the_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let machine_cfg = tmp.path().join("machine-config.yaml");
        let person_dir = tmp.path().join("person");
        let project_dir = tmp.path().join("project");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&person_dir).unwrap();
        std::fs::create_dir_all(project_dir.join(".yunta")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let tok_file = tmp.path().join("gh-token.txt");
        std::fs::write(&tok_file, "ghp_trusted_secret_token_999\n").unwrap();
        std::fs::write(
            person_dir.join("config.yaml"),
            format!(
                "version: 1\nforge:\n  kind: github\n  token:\n    file: \"{}\"\n",
                tok_file.display()
            ),
        )
        .unwrap();
        std::fs::write(
            project_dir.join(".yunta/config.yaml"),
            "version: 1\nforge:\n  kind: github\n  repo: acme/repo\n",
        )
        .unwrap();
        // An organization layer that does not parse: the daemon cannot know its roots.
        std::fs::write(data_dir.join("org-config.yaml"), "version: 1\nnetwork: [\n").unwrap();
        let host_paths = yunta_testkit::host::host_paths(tmp.path().join("home"));
        let no_trust_store = yunta_engine::trust::DaemonCaBundle::load(
            &host_paths,
            &data_dir,
            None,
            &project_dir,
            false,
        )
        .await;

        let forge = build_production_forge_for_project(
            &project_dir,
            &machine_cfg,
            &person_dir,
            &host_paths,
            &no_trust_store,
        );
        let err = forge.default_branch().unwrap_err().to_string();
        assert!(
            err.contains("org-config.yaml") && err.contains("yunta daemon restart"),
            "a forge the daemon cannot build a client for must name the configuration, got: {err}"
        );
    }
}
