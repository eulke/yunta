//! Yunta command-line binary, local daemon launcher, control MCP server, and
//! internal confined session helpers (`session-bridge`, `sandbox-helper`).

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use yunta::commands::{daemon_install_manifest, run_cli_with_transport, strip_global_flags};
use yunta::{default_data_dir, default_person_dir, default_socket_path};

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V" | "version") => {
            println!("yunta {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("session-bridge") => run_session_bridge_cmd(args.get(1..).unwrap_or(&[])).await,
        Some("sandbox-helper") => run_sandbox_helper_cmd(args.get(1..).unwrap_or(&[])).await,
        Some("daemon") if args.get(1).map(String::as_str) == Some("start") => {
            run_daemon_start(args.get(2..).unwrap_or(&[])).await
        }
        Some("daemon") if args.get(1).map(String::as_str) == Some("install") => {
            run_daemon_install(args.get(2..).unwrap_or(&[]))
        }
        Some("mcp") => run_mcp_stdio(args.get(1..).unwrap_or(&[])).await,
        Some("tui") => run_tui_cmd(args.get(1..).unwrap_or(&[])).await,
        None if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() => {
            run_tui_cmd(&[]).await
        }
        _ => run_client_command(&args).await,
    }
}

async fn run_client_command(args: &[String]) -> ExitCode {
    let (flags, _rest) = strip_global_flags(args);
    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    {
        let transport =
            yunta::SocketRpcTransport::new(socket, yunta_domain::event::Surface::Cli, true);
        let out = run_cli_with_transport(args, &transport).await;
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
        drop(socket);
        eprintln!("yunta: specify `--server <url>` to connect from Windows");
        ExitCode::from(1)
    }
}

async fn run_mcp_stdio(args: &[String]) -> ExitCode {
    let (flags, _) = strip_global_flags(args);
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
        eprintln!("yunta mcp: specify `--server <url>` to connect from Windows");
        ExitCode::from(1)
    }
}

async fn run_tui_cmd(args: &[String]) -> ExitCode {
    let (flags, _) = strip_global_flags(args);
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
        eprintln!("yunta tui: specify `--server <url>` to connect from Windows");
        ExitCode::from(1)
    }
}

fn run_daemon_install(args: &[String]) -> ExitCode {
    let (flags, _) = strip_global_flags(args);
    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);
    let bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yunta"));
    print!("{}", daemon_install_manifest(&bin, &socket));
    ExitCode::SUCCESS
}

async fn run_daemon_start(args: &[String]) -> ExitCode {
    let (flags, _) = strip_global_flags(args);
    let socket = flags
        .socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    {
        use std::sync::Arc;
        use yunta_domain::id::Timestamp;

        let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let person_dir = default_person_dir();
        let data_dir = default_data_dir();
        let forge = Arc::new(yunta_forge::port::InMemoryForge::new());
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
            true,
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
        let daemon = match yunta_server::socket::LocalDaemon::bind(socket, dispatcher).await {
            Ok(d) => d,
            Err(err) => {
                eprintln!("yunta daemon start: cannot bind socket: {err}");
                return ExitCode::from(1);
            }
        };
        tokio::select! {
            _ = shutdown_rx.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        daemon.stop().await;
        ExitCode::SUCCESS
    }

    #[cfg(not(unix))]
    {
        drop(socket);
        eprintln!("yunta daemon start is only supported on Unix hosts");
        ExitCode::from(1)
    }
}

async fn run_session_bridge_cmd(args: &[String]) -> ExitCode {
    let mut socket_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        if args.get(i).map(String::as_str) == Some("--socket") {
            if let Some(val) = args.get(i + 1) {
                socket_path = Some(PathBuf::from(val));
                i += 2;
                continue;
            }
        }
        i += 1;
    }

    let Some(path) = socket_path else {
        eprintln!("yunta session-bridge: missing required `--socket <path>`");
        return ExitCode::from(2);
    };

    #[cfg(unix)]
    {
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

    #[cfg(not(unix))]
    {
        drop(path);
        eprintln!("yunta session-bridge requires Unix domain sockets");
        ExitCode::from(1)
    }
}

async fn run_sandbox_helper_cmd(args: &[String]) -> ExitCode {
    let mut proxy_socket: Option<PathBuf> = None;
    let mut proxy_token: Option<String> = None;
    let mut cmd_start: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args.get(i).map(String::as_str) {
            Some("--proxy-socket") => {
                if let Some(val) = args.get(i + 1) {
                    proxy_socket = Some(PathBuf::from(val));
                    i += 2;
                    continue;
                }
            }
            Some("--proxy-token") => {
                if let Some(val) = args.get(i + 1) {
                    proxy_token = Some(val.clone());
                    i += 2;
                    continue;
                }
            }
            Some("--") => {
                cmd_start = Some(i + 1);
                break;
            }
            _ => {}
        }
        i += 1;
    }

    let (Some(sock), Some(tok), Some(start)) = (proxy_socket, proxy_token, cmd_start) else {
        eprintln!(
            "yunta sandbox-helper: usage: yunta sandbox-helper --proxy-socket <path> --proxy-token <tok> -- <cmd> [args...]"
        );
        return ExitCode::from(2);
    };

    let Some(program) = args.get(start).cloned() else {
        eprintln!("yunta sandbox-helper: missing child program after `--`");
        return ExitCode::from(2);
    };
    let child_args = args.get(start + 1..).unwrap_or(&[]).to_vec();

    #[cfg(unix)]
    {
        match yunta_sandbox::helper::run_sandbox_helper(sock, tok, program, child_args).await {
            Ok(code) => code,
            Err(err) => {
                eprintln!("yunta sandbox-helper: {err}");
                ExitCode::from(1)
            }
        }
    }

    #[cfg(not(unix))]
    {
        drop((sock, tok, program, child_args));
        eprintln!("yunta sandbox-helper is only supported on Unix hosts");
        ExitCode::from(1)
    }
}
