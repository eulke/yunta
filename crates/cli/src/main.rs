//! Yunta command-line binary, local/remote daemon launcher, control MCP server,
//! interactive TUI host, and internal confined session helpers.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(unix)]
use yunta::cli::DaemonAction;
use yunta::cli::{Cli, Command};
#[cfg(unix)]
use yunta::commands::daemon_install_manifest;
use yunta::commands::{
    completions_script, execute_parsed, prescan_color_when, GlobalFlags, StreamContext,
};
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
            let rendered = err.render().ansi().to_string();
            let code = u8::try_from(err.exit_code()).unwrap_or(2);
            if err.use_stderr() {
                eprint!("{rendered}");
            } else {
                print!("{rendered}");
            }
            return ExitCode::from(code);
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
            command,
        }) => {
            return run_sandbox_helper_cmd(
                proxy_socket.clone(),
                proxy_token.clone(),
                command.clone(),
            )
            .await;
        }
        #[cfg(unix)]
        Some(Command::Daemon {
            action: DaemonAction::Start { listen },
        }) => {
            return run_daemon_start(&flags, listen.clone()).await;
        }
        #[cfg(unix)]
        Some(Command::Daemon {
            action: DaemonAction::Install,
        }) => {
            return run_daemon_install(&flags);
        }
        #[cfg(unix)]
        Some(Command::Restore { source }) => {
            return run_restore_cmd(&flags, source.clone());
        }
        #[cfg(unix)]
        Some(Command::Bridge { target }) => {
            return run_bridge_cmd(target);
        }
        Some(Command::Mcp) => return run_mcp_stdio(&flags).await,
        Some(Command::Tui) => return run_tui_cmd(&flags).await,
        Some(Command::Completions { shell }) => {
            return match completions_script(*shell) {
                Ok(script) => {
                    print!("{script}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("{err}");
                    ExitCode::from(2)
                }
            };
        }
        None if !cli.json && std::io::stdout().is_terminal() && std::io::stdin().is_terminal() => {
            return run_tui_cmd(&flags).await;
        }
        _ => {}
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
        .or_else(|| std::env::var("YUNTA_TOKEN").ok())
        .unwrap_or_default();
    Some((server, token))
}

async fn run_client_command(cli: Cli, stream: StreamContext) -> ExitCode {
    let flags = cli.global_flags();

    if let Some((endpoint, token)) = resolve_remote_target(&flags) {
        let transport = HttpRpcTransport::new(endpoint, token, yunta_domain::event::Surface::Cli);
        let out = execute_parsed(cli, &transport, stream).await;
        if !out.stdout.is_empty() {
            print!("{}", out.stdout);
        }
        if !out.stderr.is_empty() {
            eprint!("{}", out.stderr);
        }
        return ExitCode::from(out.exit_code);
    }

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    {
        let transport =
            yunta::SocketRpcTransport::new(socket, yunta_domain::event::Surface::Cli, true);
        let out = execute_parsed(cli, &transport, stream).await;
        if !out.stdout.is_empty() {
            print!("{}", out.stdout);
        }
        if !out.stderr.is_empty() {
            eprint!("{}", out.stderr);
        }
        ExitCode::from(out.exit_code)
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
            yunta::SocketRpcTransport::new(socket, yunta_domain::event::Surface::Mcp, true);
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

async fn run_tui_cmd(flags: &GlobalFlags) -> ExitCode {
    if let Some((endpoint, token)) = resolve_remote_target(flags) {
        let transport = std::sync::Arc::new(HttpRpcTransport::new(
            endpoint,
            token,
            yunta_domain::event::Surface::Tui,
        ));
        let handle = tokio::runtime::Handle::current();
        let color = flags.color;
        let res =
            tokio::task::spawn_blocking(move || yunta_tui::run_tui(transport, handle, color)).await;
        return match res {
            Ok(Ok(_)) => ExitCode::SUCCESS,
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
        let transport = std::sync::Arc::new(yunta::SocketRpcTransport::new(
            socket,
            yunta_domain::event::Surface::Tui,
            true,
        ));
        let handle = tokio::runtime::Handle::current();
        let color = flags.color;
        let res =
            tokio::task::spawn_blocking(move || yunta_tui::run_tui(transport, handle, color)).await;
        match res {
            Ok(Ok(_)) => ExitCode::SUCCESS,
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
        drop((socket, flags));
        eprintln!(
            "yunta tui: specify `--server <host:port>` (or `YUNTA_SERVER`) to connect from Windows"
        );
        ExitCode::from(1)
    }
}

#[cfg(unix)]
fn run_bridge_cmd(target: &yunta::cli::BridgeTarget) -> ExitCode {
    let name = match target {
        yunta::cli::BridgeTarget::Github { .. } => "github",
        yunta::cli::BridgeTarget::Jira { .. } => "jira",
        yunta::cli::BridgeTarget::Slack { .. } => "slack",
    };
    eprintln!(
        "yunta bridge {name}: configure `--server <url>`, `--token <service-token>`, and webhook secrets to start the {name} bridge daemon"
    );
    ExitCode::from(2)
}

#[cfg(unix)]
fn run_restore_cmd(flags: &GlobalFlags, source: PathBuf) -> ExitCode {
    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    if socket.exists() {
        eprintln!(
            "yunta restore: refused while daemon socket `{}` is active; stop the daemon first",
            socket.display()
        );
        return ExitCode::from(1);
    }
    let src_db = source.join("yunta.db");
    if !src_db.is_file() {
        eprintln!(
            "yunta restore: backup directory `{}` does not contain `yunta.db`",
            source.display()
        );
        return ExitCode::from(1);
    }
    let data_dir = default_data_dir();
    if let Err(err) = std::fs::create_dir_all(&data_dir) {
        eprintln!("yunta restore: cannot create data directory: {err}");
        return ExitCode::from(1);
    }
    if let Err(err) = std::fs::copy(&src_db, data_dir.join("yunta.db")) {
        eprintln!("yunta restore: cannot restore database: {err}");
        return ExitCode::from(1);
    }
    let src_objects = source.join("objects");
    if src_objects.is_dir() {
        if let Err(err) = copy_dir_sync(&src_objects, &data_dir.join("objects")) {
            eprintln!("yunta restore: cannot restore objects: {err}");
            return ExitCode::from(1);
        }
    }
    println!("restored backup into {}", data_dir.display());
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn copy_dir_sync(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_sync(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn run_daemon_install(flags: &GlobalFlags) -> ExitCode {
    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    let bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yunta"));
    print!("{}", daemon_install_manifest(&bin, &socket));
    ExitCode::SUCCESS
}

#[cfg(unix)]
async fn run_daemon_start(flags: &GlobalFlags, listen_addr: Option<String>) -> ExitCode {
    use std::sync::Arc;
    use yunta_domain::id::Timestamp;

    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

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

    let forge = build_production_forge(&project_root, &effective_cfg);
    let clock: yunta_engine::engine::Clock = Arc::new(|| {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0);
        Timestamp::from_millis(ms)
    });
    let engine = match yunta_engine::engine::Engine::open(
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
    };
    let actor_id = std::env::var("USER").unwrap_or_else(|_| "person".to_string());
    let dispatcher = Arc::new(yunta_server::dispatch::Dispatcher::new(
        engine,
        socket.clone(),
        actor_id,
    ));
    let mut shutdown_rx = dispatcher.subscribe_shutdown();
    let daemon = match yunta_server::socket::LocalDaemon::bind(socket, dispatcher.clone()).await {
        Ok(d) => d,
        Err(err) => {
            eprintln!("yunta daemon start: cannot bind socket: {err}");
            return ExitCode::from(1);
        }
    };
    let remote = if let Some(addr_str) = listen_addr {
        match addr_str.parse::<std::net::SocketAddr>() {
            Ok(addr) => match yunta_server::http::RemoteServer::bind(addr, dispatcher).await {
                Ok(srv) => Some(srv),
                Err(err) => {
                    eprintln!("yunta daemon start: cannot bind HTTP listener `{addr}`: {err}");
                    daemon.stop().await;
                    return ExitCode::from(1);
                }
            },
            Err(err) => {
                eprintln!("yunta daemon start: invalid `--listen` address `{addr_str}`: {err}");
                daemon.stop().await;
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    tokio::select! {
        _ = shutdown_rx.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    if let Some(srv) = remote {
        srv.stop().await;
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
async fn run_sandbox_helper_cmd(sock: PathBuf, tok: String, command: Vec<String>) -> ExitCode {
    let Some((program, child_args)) = command.split_first() else {
        eprintln!("yunta sandbox-helper: missing child program after `--`");
        return ExitCode::from(2);
    };
    match yunta_sandbox::helper::run_sandbox_helper(sock, tok, program.clone(), child_args.to_vec())
        .await
    {
        Ok(code) => code,
        Err(err) => {
            eprintln!("yunta sandbox-helper: {err}");
            ExitCode::from(1)
        }
    }
}
