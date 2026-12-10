//! Internal `yunta sandbox-helper` implementation for Linux `--unshare-net` boxes.
//!
//! Runs inside the isolated network namespace, binds a local `127.0.0.1:0` TCP
//! forwarder pointing to the host egress proxy Unix socket before spawning the
//! confined child process so the child can never race the proxy listener.

use std::path::PathBuf;
use std::process::ExitCode;

/// Runs the loopback-to-Unix-socket proxy bridge and launches `child_cmd`.
#[cfg(unix)]
pub async fn run_sandbox_helper(
    proxy_socket: PathBuf,
    proxy_token: String,
    child_program: String,
    child_args: Vec<String>,
) -> Result<ExitCode, String> {
    use tokio::net::{TcpListener, UnixStream};
    use tokio::process::Command;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("sandbox-helper cannot bind loopback port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("sandbox-helper cannot read local addr: {e}"))?
        .port();

    let sock = proxy_socket.clone();
    let forwarder = tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                break;
            };
            let sock_c = sock.clone();
            tokio::spawn(async move {
                if let Ok(mut unix) = UnixStream::connect(&sock_c).await {
                    // best-effort: connection closes cleanly on EOF.
                    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut unix).await;
                }
            });
        }
    });

    let proxy_url = format!("http://yunta:{proxy_token}@127.0.0.1:{port}");
    let mut cmd = Command::new(&child_program);
    cmd.args(&child_args);
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env(var, &proxy_url);
    }
    cmd.env_remove("NO_PROXY").env_remove("no_proxy");

    let status = cmd
        .status()
        .await
        .map_err(|e| format!("sandbox-helper cannot spawn `{child_program}`: {e}"))?;
    forwarder.abort();

    let code = status.code().unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}
