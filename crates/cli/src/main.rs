//! Yunta command-line binary and internal helper subcommands.
//!
//! Hidden subcommands invoked inside confined sessions:
//! - `yunta session-bridge --socket <path>`: bridges stdio MCP JSON-RPC frames over the per-session Unix domain socket.
//! - `yunta sandbox-helper --proxy-socket <path> --proxy-token <tok> -- <cmd> [args...]`: bridges the Linux `--unshare-net` loopback proxy port to the host Unix socket before spawning `<cmd>`.

use std::path::PathBuf;
use std::process::ExitCode;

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
        Some("--help" | "-h" | "help") | None => {
            println!("yunta {}", env!("CARGO_PKG_VERSION"));
            println!("Usage: yunta [--version]");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("yunta: unknown command `{other}`");
            ExitCode::from(2)
        }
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
