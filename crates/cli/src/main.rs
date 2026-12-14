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
use yunta::commands::{daemon_install_manifest, DAEMON_SERVICE_LABEL};
use yunta::help::parse_cli;
#[cfg(unix)]
use yunta::{default_data_dir, default_person_dir};
use yunta::{default_socket_path, HttpRpcTransport};

#[tokio::main]
async fn main() -> ExitCode {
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
            command,
        }) => {
            return run_sandbox_helper_cmd(
                proxy_socket.clone(),
                proxy_token.clone(),
                env_endpoints.clone(),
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
            return run_daemon_install(&flags, *apply, *uninstall);
        }
        #[cfg(unix)]
        Some(Command::Restore { source }) => {
            return run_restore_cmd(&flags, source.clone());
        }
        #[cfg(unix)]
        Some(Command::Bridge { target }) => {
            return run_bridge_cmd(&flags, target).await;
        }
        Some(Command::Mcp) => return run_mcp_stdio(&flags).await,
        Some(Command::Tui) => return run_tui_target(&flags, AutoOpenTarget::Runs, stream).await,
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
        .or_else(|| std::env::var("YUNTA_SERVER").ok().filter(|s| !s.is_empty()))?;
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
        .or_else(|| std::env::var("YUNTA_SERVER").ok().filter(|s| !s.is_empty()))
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
        let out = execute_parsed(cli, &transport, stream).await;
        emit_cli_output(&out)
    }

    #[cfg(not(unix))]
    {
        drop((socket, cli, stream));
        eprintln!(
            "yunta: specify `--server <host:port>` (or `YUNTA_SERVER`) and `--token <tok>` (or `YUNTA_TOKEN`) to connect from Windows"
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
            "yunta mcp: specify `--server <host:port>` (or `YUNTA_SERVER`) to connect from Windows"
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
        AutoOpenTarget::None | AutoOpenTarget::Runs => Ok(yunta_tui::InitialView::Runs),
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
            "yunta tui: specify `--server <host:port>` (or `YUNTA_SERVER`) to connect from Windows"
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

#[cfg(unix)]
async fn run_bridge_cmd(flags: &GlobalFlags, target: &yunta::cli::BridgeTarget) -> ExitCode {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use yunta_client::http::HttpClient;
    use yunta_domain::event::Surface;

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

            let forge: Arc<dyn yunta_forge::port::ForgePort> = match (repo_val, gh_token) {
                (Some(repo_spec), Some(tok)) => {
                    let Some((owner, name)) =
                        yunta_forge::github::parse_github_owner_repo(&repo_spec)
                    else {
                        eprintln!(
                            "yunta bridge github: invalid `--repo` `{repo_spec}` (expected `owner/repo`)"
                        );
                        return ExitCode::from(2);
                    };
                    let mut cfg = yunta_forge::github::GitHubForgeConfig::new(owner, name, tok);
                    if let Some(base) = api_url {
                        cfg = cfg.with_api_base_url(base);
                    }
                    match yunta_forge::github::GitHubForge::new(cfg) {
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
                replay_store_path: Some(default_data_dir().join("github-bridge-deliveries.log")),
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
                match yunta_bridge_jira::JiraApiClient::new(yunta_bridge_jira::JiraApiConfig {
                    base_url,
                    email,
                    api_token,
                }) {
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
                match yunta_bridge_slack::SlackApiClient::new(&api_base, tok) {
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
    if let Err(err) = yunta_engine::backup::restore_backup(&source, &data_dir) {
        eprintln!("yunta restore: {err}");
        return ExitCode::from(1);
    }
    println!("restored backup into {}", data_dir.display());
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn run_daemon_install(flags: &GlobalFlags, apply: bool, uninstall: bool) -> ExitCode {
    use std::str::FromStr;

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    let bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yunta"));

    let manifest = match daemon_install_manifest(&bin, &socket) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("yunta daemon install: {err}");
            return ExitCode::from(2);
        }
    };
    if !apply && !uninstall {
        print!("{manifest}");
        return ExitCode::SUCCESS;
    }

    let mut manager = match service_manager::native_service_manager() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("yunta daemon install: no native service manager available: {err}");
            return ExitCode::from(1);
        }
    };
    if let Err(err) = manager.set_level(service_manager::ServiceLevel::User) {
        eprintln!("yunta daemon install: user-level service management unavailable: {err}");
        return ExitCode::from(1);
    }
    let label = match service_manager::ServiceLabel::from_str(DAEMON_SERVICE_LABEL) {
        Ok(label) => label,
        Err(err) => {
            eprintln!("yunta daemon install: invalid service label: {err}");
            return ExitCode::from(1);
        }
    };

    if uninstall {
        if let Err(err) = manager.uninstall(service_manager::ServiceUninstallCtx { label }) {
            eprintln!("yunta daemon install: failed to uninstall service: {err}");
            return ExitCode::from(1);
        }
        println!("uninstalled user service `{DAEMON_SERVICE_LABEL}`");
        return ExitCode::SUCCESS;
    }

    let ctx = service_manager::ServiceInstallCtx {
        label,
        program: bin,
        args: vec![
            OsString::from("daemon"),
            OsString::from("start"),
            OsString::from("--socket"),
            socket.into_os_string(),
        ],
        contents: Some(manifest),
        username: None,
        working_directory: None,
        environment: None,
        autostart: true,
        restart_policy: service_manager::RestartPolicy::OnFailure {
            delay_secs: None,
            max_retries: None,
            reset_after_secs: None,
        },
    };
    if let Err(err) = manager.install(ctx) {
        eprintln!("yunta daemon install: failed to register user service: {err}");
        return ExitCode::from(1);
    }
    println!("installed user service `{DAEMON_SERVICE_LABEL}`");
    ExitCode::SUCCESS
}

#[cfg(unix)]
async fn run_local_daemon_restart(flags: &GlobalFlags, stream: StreamContext) -> ExitCode {
    use yunta_domain::event::{RunStatus, Surface};
    use yunta_protocol::methods::{Method, RunResumeParams};
    use yunta_protocol::views::{DaemonStatusView, Page, RunView};

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    let mut runs_to_resume = Vec::new();
    if let Ok(client) = yunta_client::socket::UnixSocketClient::connect(
        &socket,
        "yunta",
        env!("CARGO_PKG_VERSION"),
        Surface::Cli,
    )
    .await
    {
        if let Ok(raw) = client
            .call_raw(Method::RunList.name(), serde_json::json!({}))
            .await
        {
            if let Ok(page) = serde_json::from_value::<Page<RunView>>(raw) {
                for run in page.items {
                    if run.status == RunStatus::Running
                        && client
                            .call_raw(
                                Method::RunStop.name(),
                                serde_json::json!({ "run_id": run.id }),
                            )
                            .await
                            .is_ok()
                    {
                        runs_to_resume.push(run.id);
                    }
                }
            }
        }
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
        .with_quiet_notices(flags.json)
        .with_skip_upgrade_check(true);

    // Respawn the current binary and verify it answers before resuming parked runs.
    let mut status_val = match <yunta::SocketRpcTransport as yunta::commands::CliTransport>::invoke(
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

    if !runs_to_resume.is_empty() {
        for run_id in runs_to_resume {
            let params = serde_json::to_value(RunResumeParams {
                run_id: run_id.clone(),
                runner_override: None,
                grant_tokens: None,
                delegated_actor: None,
            })
            .unwrap_or_else(|_| serde_json::json!({}));
            if let Err(err) = <yunta::SocketRpcTransport as yunta::commands::CliTransport>::invoke(
                &transport,
                Method::RunResume,
                params,
            )
            .await
            {
                if !flags.json {
                    eprintln!("yunta daemon restart: failed to resume run `{run_id}`: {err}");
                }
            }
        }
        if let Ok(fresh) = <yunta::SocketRpcTransport as yunta::commands::CliTransport>::invoke(
            &transport,
            Method::DaemonStatus,
            serde_json::json!({}),
        )
        .await
        {
            status_val = fresh;
        }
    }

    if flags.json {
        let pretty = serde_json::to_string_pretty(&status_val).unwrap_or_default();
        println!("{pretty}");
        return ExitCode::SUCCESS;
    }

    if let Ok(status) = serde_json::from_value::<DaemonStatusView>(status_val) {
        let doc = yunta_render::views::render_daemon_status(&status);
        let rendered = yunta::commands::draw_doc(&doc, flags, false, stream);
        print!("{rendered}");
    }
    ExitCode::SUCCESS
}

#[cfg(unix)]
async fn run_daemon_start(flags: &GlobalFlags, opts: DaemonStartArgs) -> ExitCode {
    use std::sync::Arc;
    use yunta_domain::id::Timestamp;
    use yunta_server::gateway::GatewayConfig;
    use yunta_server::http::{RemoteServer, TlsServerConfig};
    use yunta_server::policy::PolicyManager;
    use yunta_server::socket::{
        DaemonBindError, DaemonLock, DaemonLockMetadata, LocalDaemon, LocalDaemonOptions,
        DEFAULT_WATCHDOG_INTERVAL,
    };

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
            return ExitCode::SUCCESS;
        }
        Err(DaemonBindError::Io(err)) => {
            eprintln!("yunta daemon start: cannot acquire daemon lock: {err}");
            return ExitCode::from(1);
        }
    };

    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let person_dir = default_person_dir();
    let data_dir = default_data_dir();
    let effective_cfg = yunta_engine::engine::load_effective_config(&project_root, &person_dir);
    let external_sandbox = effective_cfg.sandbox_external;

    // Enforce "No box, no run": probe real OS confinement unless machine layer declared `sandbox: external`.
    if let Err(err) = yunta_sandbox::probe::probe_sandbox(external_sandbox) {
        eprintln!("yunta daemon start: {err}");
        return ExitCode::from(1);
    }

    let _log_guard = yunta_server::logging::init_daemon_logging(&data_dir).ok();
    let policy_manager = match PolicyManager::load_or_create(&data_dir) {
        Ok(pm) => Arc::new(pm),
        Err(err) => {
            eprintln!("yunta daemon start: failed to load signing key: {err}");
            return ExitCode::from(1);
        }
    };

    let forge = build_production_forge(&project_root, &effective_cfg);
    let clock: yunta_engine::engine::Clock =
        Arc::new(|| Timestamp::from_millis(jiff::Timestamp::now().as_millisecond()));

    let remote_listen = opts.listen.is_some();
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
    let engine = if postgres_url.is_some() || s3_bucket.is_some() {
        let store = if let Some(ref dsn) = postgres_url {
            let pg_cfg = yunta_store::postgres::PostgresConfig {
                dsn: dsn.clone(),
                schema: postgres_schema.clone(),
                ..yunta_store::postgres::PostgresConfig::default()
            };
            if let Some(pw) = pg_cfg.extract_password() {
                if !pw.is_empty() {
                    storage_secrets.push(pw);
                }
            }
            match yunta_store::backend::ControlStore::connect_postgres(pg_cfg) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!(
                        "yunta daemon start: failed to connect PostgreSQL control store: {err}"
                    );
                    return ExitCode::from(1);
                }
            }
        } else {
            if let Err(err) = tokio::fs::create_dir_all(&data_dir).await {
                eprintln!("yunta daemon start: cannot create data directory: {err}");
                return ExitCode::from(1);
            }
            match yunta_store::backend::ControlStore::open_sqlite(data_dir.join("yunta.db")) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("yunta daemon start: failed to open SQLite control store: {err}");
                    return ExitCode::from(1);
                }
            }
        };

        let blobs = if let Some(bucket) = s3_bucket {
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
            match yunta_store::s3::S3BlobStore::new(s3_cfg) {
                Ok(s3) => yunta_store::backend::BlobBackend::S3(s3),
                Err(err) => {
                    eprintln!("yunta daemon start: invalid S3 blob store configuration: {err}");
                    return ExitCode::from(2);
                }
            }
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

        match yunta_engine::engine::Engine::open_with_backends(
            project_root,
            person_dir,
            data_dir,
            store,
            blobs,
            forge,
            clock,
            external_sandbox,
        ) {
            Ok(e) => Arc::new(e),
            Err(err) => {
                eprintln!("yunta daemon start: failed to open engine: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        match yunta_engine::engine::Engine::open(
            project_root,
            person_dir,
            data_dir,
            forge,
            clock,
            external_sandbox,
        ) {
            Ok(e) => Arc::new(e),
            Err(err) => {
                eprintln!("yunta daemon start: failed to open engine: {err}");
                return ExitCode::from(1);
            }
        }
    };
    engine.set_receipt_renderer(Arc::new(|receipt, digest, wf_name, events| {
        let doc = yunta_render::views::render_receipt_pr_document(receipt, digest, wf_name, events);
        surco_markdown::page(&doc)
    }));
    let env_backend_pref = std::env::var("YUNTA_ENV_BACKEND").ok();
    if env_backend_pref.as_deref() != Some("inmemory") {
        if let Some(endpoint) = yunta_sandbox::compose::ComposeBackend::detect_bollard_endpoint() {
            // best-effort: activate Docker/Podman socket backend when detected on host.
            let _ = engine.set_compose_backend(yunta_sandbox::compose::ComposeBackend::Bollard {
                endpoint: Some(endpoint),
            });
        }
    }
    let actor_id = std::env::var("USER").unwrap_or_else(|_| "person".to_string());
    let dispatcher = match yunta_server::dispatch::Dispatcher::with_policy_manager(
        engine,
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
    for secret in storage_secrets {
        dispatcher.register_secret(secret);
    }
    dispatcher.set_build_info(build_id, exe_path, exe_fingerprint);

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
        let ca_path = std::env::var("YUNTA_OIDC_CA_CERT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("YUNTA_CA_CERT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        if let Some(path) = ca_path {
            match tokio::fs::read(path.trim()).await {
                Ok(bytes) => cfg.ca_cert_pem = Some(bytes),
                Err(err) => {
                    eprintln!(
                        "yunta daemon start: cannot read OIDC CA certificate `{}`: {err}",
                        path.trim()
                    );
                    return ExitCode::from(1);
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
    if let Some(cfg) = oidc_cfg {
        match yunta_server::oidc::OidcVerifier::new(cfg) {
            Ok(verifier) => dispatcher.set_oidc_verifier(Arc::new(verifier)),
            Err(err) => {
                eprintln!("yunta daemon start: failed to initialize OIDC verifier: {err}");
                return ExitCode::from(1);
            }
        }
    }

    let gateway_cfg = if let Some(upstream) = opts.gateway_upstream {
        let api_key = if let Some(env_name) = opts.gateway_api_key_env {
            match std::env::var(&env_name) {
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
            upstream_path: opts.gateway_path.unwrap_or_else(|| "/messages".to_string()),
            provider_api_key: api_key,
            provider_header: opts
                .gateway_header
                .unwrap_or_else(|| "x-api-key".to_string()),
        })
    } else if opts.listen.is_some() {
        GatewayConfig::from_env()
    } else {
        None
    };
    if let Some(cfg) = gateway_cfg {
        if let Err(err) = cfg.validate() {
            eprintln!("yunta daemon start: invalid gateway configuration: {err}");
            return ExitCode::from(2);
        }
        if !cfg.provider_api_key.is_empty() {
            dispatcher.register_secret(cfg.provider_api_key.clone());
        }
        let gateway_ca = match std::env::var("YUNTA_GATEWAY_CA_CERT") {
            Ok(path) if !path.trim().is_empty() => match tokio::fs::read(path.trim()).await {
                Ok(bytes) => Some(bytes),
                Err(err) => {
                    eprintln!(
                        "yunta daemon start: cannot read YUNTA_GATEWAY_CA_CERT `{}`: {err}",
                        path.trim()
                    );
                    return ExitCode::from(1);
                }
            },
            _ => None,
        };
        if let Err(err) = dispatcher
            .gateway()
            .configure_with_ca_pem(cfg, gateway_ca.as_deref())
        {
            eprintln!("yunta daemon start: failed to configure model gateway: {err}");
            return ExitCode::from(1);
        }
    }

    let webhook_ca = match std::env::var("YUNTA_WEBHOOK_CA_CERT") {
        Ok(path) if !path.trim().is_empty() => match tokio::fs::read(path.trim()).await {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                eprintln!(
                    "yunta daemon start: cannot read YUNTA_WEBHOOK_CA_CERT `{}`: {err}",
                    path.trim()
                );
                return ExitCode::from(1);
            }
        },
        _ => None,
    };
    let allow_private_webhooks = matches!(
        std::env::var("YUNTA_WEBHOOK_ALLOW_PRIVATE").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes")
    );
    let webhook_cfg = yunta_server::outbox::WebhookWorkerConfig {
        ca_pem: webhook_ca,
        allow_private_ips: allow_private_webhooks,
        ..yunta_server::outbox::WebhookWorkerConfig::default()
    };

    let mut shutdown_rx = dispatcher.subscribe_shutdown();
    let daemon = match LocalDaemon::bind_with_lock(
        socket,
        lock,
        dispatcher.clone(),
        LocalDaemonOptions {
            watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
            idle_exit: effective_idle_exit,
        },
    )
    .await
    {
        Ok(d) => d,
        Err(err) => {
            dispatcher.request_shutdown();
            eprintln!("yunta daemon start: cannot bind socket: {err}");
            return ExitCode::from(1);
        }
    };
    let remote = if let Some(addr_str) = opts.listen {
        match addr_str.parse::<std::net::SocketAddr>() {
            Ok(addr) => {
                let bind_res = match (opts.tls_cert, opts.tls_key) {
                    (Some(cert_pem_path), Some(key_pem_path)) => {
                        RemoteServer::bind_tls(
                            addr,
                            dispatcher.clone(),
                            TlsServerConfig {
                                cert_pem_path,
                                key_pem_path,
                                client_ca_pem_path: opts.tls_client_ca,
                            },
                        )
                        .await
                    }
                    _ => RemoteServer::bind(addr, dispatcher.clone()).await,
                };
                match bind_res {
                    Ok(srv) => Some(srv),
                    Err(err) => {
                        eprintln!(
                            "yunta daemon start: cannot bind remote listener `{addr}`: {err}"
                        );
                        dispatcher.request_shutdown();
                        daemon.stop().await;
                        return ExitCode::from(1);
                    }
                }
            }
            Err(err) => {
                eprintln!("yunta daemon start: invalid `--listen` address `{addr_str}`: {err}");
                dispatcher.request_shutdown();
                daemon.stop().await;
                return ExitCode::from(2);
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
                    format!("{scheme}://{}", srv.local_addr())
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
                dispatcher.request_shutdown();
                if let Some(srv) = remote {
                    srv.stop().await;
                }
                daemon.stop().await;
                return ExitCode::from(1);
            }
        }
    } else {
        None
    };

    let bg_workers = match dispatcher.spawn_background_workers(
        webhook_cfg,
        std::time::Duration::from_secs(yunta_server::dispatch::DEFAULT_SCHEDULE_POLL_SECS),
    ) {
        Ok(handles) => handles,
        Err(err) => {
            eprintln!("yunta daemon start: failed to start background workers: {err}");
            dispatcher.request_shutdown();
            if let Some(cluster) = cluster_runtime {
                cluster.shutdown().await;
            }
            if let Some(srv) = remote {
                srv.stop().await;
            }
            daemon.stop().await;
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
            dispatcher.request_shutdown();
        }
        () = wait_sigterm => {
            dispatcher.request_shutdown();
        }
    }
    if let Some(srv) = remote {
        srv.stop().await;
    }
    if let Some(cluster) = cluster_runtime {
        cluster.shutdown().await;
    }
    for handle in bg_workers {
        // best-effort: wait briefly for background webhook and cron workers to exit on shutdown.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
    }
    daemon.stop().await;
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn build_production_forge(
    project_root: &std::path::Path,
    cfg: &yunta_domain::config::Config,
) -> std::sync::Arc<dyn yunta_forge::port::ForgePort> {
    use std::sync::Arc;
    use yunta_forge::github::{parse_github_owner_repo, GitHubForge, GitHubForgeConfig};
    use yunta_forge::port::UnconfiguredForge;

    if !cfg.forge.kind.eq_ignore_ascii_case("github") {
        return Arc::new(UnconfiguredForge::new(format!(
            "forge kind `{}` is not supported; configure `forge.kind: github`",
            cfg.forge.kind
        )));
    }

    let token = cfg
        .forge
        .token
        .as_ref()
        .and_then(|src| yunta_sandbox::env::resolve_secret_source(src).ok())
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

    let repo_slug =
        cfg.forge.repo.clone().or_else(|| {
            yunta_engine::engine::resolve_git_remote_url(project_root, &cfg.forge.remote)
        });

    let Some(token) = token else {
        return Arc::new(UnconfiguredForge::new(
            "forge token not configured; set `forge.token` in `.yunta/config.yaml` or export `GITHUB_TOKEN`",
        ));
    };
    let Some((owner, repo)) = repo_slug.as_deref().and_then(parse_github_owner_repo) else {
        return Arc::new(UnconfiguredForge::new(format!(
            "cannot determine GitHub owner/repo from `forge.repo` or git remote `{}`; set `forge.repo: owner/repo` in `.yunta/config.yaml`",
            cfg.forge.remote
        )));
    };

    let mut gh_cfg = GitHubForgeConfig::new(owner, repo, token);
    if let Ok(api_url) = std::env::var("YUNTA_GITHUB_API_URL") {
        if !api_url.trim().is_empty() {
            gh_cfg = gh_cfg.with_api_base_url(api_url);
        }
    }
    match GitHubForge::new(gh_cfg) {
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
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let in_to_sock = tokio::spawn(async move {
        let res = tokio::io::copy(&mut stdin, &mut sock_write).await;
        // best-effort: signal EOF to tool server after stdin closes.
        let _ = sock_write.shutdown().await;
        res
    });

    let sock_to_out = tokio::spawn(async move {
        let res = tokio::io::copy(&mut sock_read, &mut stdout).await;
        // best-effort: flush stdout before exit.
        let _ = stdout.flush().await;
        res
    });

    // best-effort: wait for both stdio bridge halves to complete.
    let _ = tokio::join!(in_to_sock, sock_to_out);
    ExitCode::SUCCESS
}

#[cfg(unix)]
async fn run_sandbox_helper_cmd(
    sock: Option<PathBuf>,
    tok: Option<String>,
    env_endpoints: Vec<String>,
    command: Vec<String>,
) -> ExitCode {
    let Some((program, child_args)) = command.split_first() else {
        eprintln!("yunta sandbox-helper: missing child program after `--`");
        return ExitCode::from(2);
    };
    let proxy = match (sock, tok) {
        (Some(s), Some(t)) => Some((s, t)),
        (None, None) => None,
        _ => {
            eprintln!("yunta sandbox-helper: `--proxy-socket` and `--proxy-token` must be paired");
            return ExitCode::from(2);
        }
    };
    let mut parsed_envs = Vec::with_capacity(env_endpoints.len());
    for raw in &env_endpoints {
        match yunta_sandbox::helper::HelperEnvEndpoint::parse(raw) {
            Ok(ep) => parsed_envs.push(ep),
            Err(err) => {
                eprintln!("yunta sandbox-helper: {err}");
                return ExitCode::from(2);
            }
        }
    }
    match yunta_sandbox::helper::run_sandbox_helper(
        proxy,
        parsed_envs,
        program.clone(),
        child_args.to_vec(),
    )
    .await
    {
        Ok(code) => code,
        Err(err) => {
            eprintln!("yunta sandbox-helper: {err}");
            ExitCode::from(1)
        }
    }
}
