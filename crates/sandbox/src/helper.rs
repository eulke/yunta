//! Internal `yunta sandbox-helper` implementation for Linux `--unshare-net` boxes.
//!
//! Runs inside the isolated network namespace, binds local `127.0.0.1:0` TCP
//! forwarders pointing to the host egress proxy Unix socket and any declared
//! ephemeral environment service Unix sockets (`--env-endpoint <SERVICE>=<SOCK>`)
//! before spawning the confined child process so the child can never race any
//! listener and never requires host network access.

use std::path::PathBuf;
use std::process::ExitCode;

/// One ephemeral environment Unix-socket forwarder specification passed to `sandbox-helper`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperEnvEndpoint {
    pub service: String,
    pub socket_path: PathBuf,
}

impl HelperEnvEndpoint {
    /// Parses a `<SERVICE>=<SOCKET_PATH>` CLI argument into a [`HelperEnvEndpoint`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        let Some((service, path)) = raw.split_once('=') else {
            return Err(format!(
                "invalid `--env-endpoint` `{raw}`; expected `<SERVICE>=<SOCKET_PATH>`"
            ));
        };
        let service = service.trim();
        let path = path.trim();
        if service.is_empty() || path.is_empty() {
            return Err(format!(
                "invalid `--env-endpoint` `{raw}`; service name and socket path must be non-empty"
            ));
        }
        Ok(Self {
            service: service.to_string(),
            socket_path: PathBuf::from(path),
        })
    }
}

/// Runs the loopback-to-Unix-socket proxy and ephemeral-environment bridges inside
/// `--unshare-net` and launches `child_program`.
#[cfg(unix)]
pub async fn run_sandbox_helper(
    proxy: Option<(PathBuf, String)>,
    env_endpoints: Vec<HelperEnvEndpoint>,
    child_program: String,
    child_args: Vec<String>,
) -> Result<ExitCode, String> {
    use tokio::net::{TcpListener, UnixStream};
    use tokio::process::Command;

    let mut forwarders = Vec::new();
    let mut cmd = Command::new(&child_program);
    cmd.args(&child_args);

    if let Some((proxy_socket, proxy_token)) = proxy {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("sandbox-helper cannot bind proxy loopback port: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("sandbox-helper cannot read proxy local addr: {e}"))?
            .port();
        let sock = proxy_socket.clone();
        forwarders.push(tokio::spawn(async move {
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
        }));

        let proxy_url = format!("http://yunta:{proxy_token}@127.0.0.1:{port}");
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
    }

    for ep in env_endpoints {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            format!(
                "sandbox-helper cannot bind env loopback port for `{}`: {e}",
                ep.service
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| {
                format!(
                    "sandbox-helper cannot read env local addr for `{}`: {e}",
                    ep.service
                )
            })?
            .port();
        let sock = ep.socket_path.clone();
        forwarders.push(tokio::spawn(async move {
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
        }));

        let key: String = ep
            .service
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        cmd.env(format!("YUNTA_ENV_{key}_HOST"), "127.0.0.1");
        cmd.env(format!("YUNTA_ENV_{key}_PORT"), port.to_string());
        cmd.env(
            format!("YUNTA_ENV_{key}_SOCK"),
            ep.socket_path.to_string_lossy().as_ref(),
        );
    }

    let status = cmd
        .status()
        .await
        .map_err(|e| format!("sandbox-helper cannot spawn `{child_program}`: {e}"))?;
    for forwarder in forwarders {
        forwarder.abort();
    }

    let code = status.code().unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn env_endpoint_bridge_exposes_loopback_port_and_forwards_to_unix_socket() {
        let tmp = TempDir::new().unwrap();
        let sock_path = tmp.path().join("db.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2];
            conn.read_exact(&mut buf).await.unwrap();
            conn.write_all(b"OK").await.unwrap();
        });

        let script = r#"python3 -c '
import os, socket
s = socket.create_connection((os.environ["YUNTA_ENV_POSTGRES_HOST"], int(os.environ["YUNTA_ENV_POSTGRES_PORT"])))
s.sendall(b"HI")
assert s.recv(2) == b"OK"
'"#;
        let code = run_sandbox_helper(
            None,
            vec![HelperEnvEndpoint {
                service: "postgres".to_string(),
                socket_path: sock_path,
            }],
            "/bin/sh".to_string(),
            vec!["-c".to_string(), script.to_string()],
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        srv.await.unwrap();
    }
}
