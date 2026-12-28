//! Internal `yunta sandbox-helper` implementation for Linux `--unshare-net` boxes.
//!
//! Runs inside the isolated network namespace, binds local `127.0.0.1:0` TCP
//! forwarders pointing to the host egress proxy Unix socket and any declared
//! ephemeral environment service Unix sockets (`--env-endpoint <SERVICE>=<SOCK>`)
//! before spawning the confined child process so the child can never race any
//! listener and never requires host network access.

use std::path::PathBuf;
use std::process::ExitCode;

/// Reserve the conventional wrapper failure status when no child exit code exists.
pub const HELPER_UNAVAILABLE: u8 = 125;

/// The variable with the token of the proxy, which is no argument because any account of the
/// machine reads those. The program that the helper starts has the token in the variables of the
/// proxy instead.
pub const PROXY_TOKEN: &str = "YUNTA_PROXY_TOKEN";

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

/// One fixed loopback TCP port forwarder specification passed to `sandbox-helper`
/// (`--loopback-forward <PORT>=<SOCKET_PATH>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperLoopbackForward {
    pub port: u16,
    pub socket_path: PathBuf,
}

impl HelperLoopbackForward {
    /// Parses a `<PORT>=<SOCKET_PATH>` CLI argument into a [`HelperLoopbackForward`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        let Some((port_str, path)) = raw.split_once('=') else {
            return Err(format!(
                "invalid `--loopback-forward` `{raw}`; expected `<PORT>=<SOCKET_PATH>`"
            ));
        };
        let port: u16 = port_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid `--loopback-forward` port `{port_str}`"))?;
        let path = path.trim();
        if port == 0 || path.is_empty() {
            return Err(format!(
                "invalid `--loopback-forward` `{raw}`; port must be 1..=65535 and socket path must be non-empty"
            ));
        }
        Ok(Self {
            port,
            socket_path: PathBuf::from(path),
        })
    }
}

/// Runs the loopback-to-Unix-socket proxy, pinned loopback gateway, and ephemeral-environment
/// bridges inside `--unshare-net` and launches `child_program`.
#[cfg(unix)]
pub async fn run_sandbox_helper(
    proxy: Option<(PathBuf, String)>,
    env_endpoints: Vec<HelperEnvEndpoint>,
    loopback_forwards: Vec<HelperLoopbackForward>,
    child_program: String,
    child_args: Vec<String>,
) -> Result<ExitCode, String> {
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

    let (term_tx, term_rx) = tokio::sync::mpsc::channel::<()>(4);
    let (int_tx, int_rx) = tokio::sync::mpsc::channel::<()>(4);
    let term_fwd = sigterm.take().map(|mut s| {
        tokio::spawn(async move {
            while s.recv().await.is_some() {
                if term_tx.send(()).await.is_err() {
                    break;
                }
            }
        })
    });
    let int_fwd = sigint.take().map(|mut s| {
        tokio::spawn(async move {
            while s.recv().await.is_some() {
                if int_tx.send(()).await.is_err() {
                    break;
                }
            }
        })
    });
    let res = run_sandbox_helper_with_signals(
        proxy,
        env_endpoints,
        loopback_forwards,
        child_program,
        child_args,
        term_rx,
        int_rx,
    )
    .await;
    if let Some(h) = term_fwd {
        h.abort();
    }
    if let Some(h) = int_fwd {
        h.abort();
    }
    res
}

#[cfg(unix)]
async fn run_sandbox_helper_with_signals(
    proxy: Option<(PathBuf, String)>,
    env_endpoints: Vec<HelperEnvEndpoint>,
    loopback_forwards: Vec<HelperLoopbackForward>,
    child_program: String,
    child_args: Vec<String>,
    mut on_sigterm: tokio::sync::mpsc::Receiver<()>,
    mut on_sigint: tokio::sync::mpsc::Receiver<()>,
) -> Result<ExitCode, String> {
    use tokio::net::{TcpListener, UnixStream};
    use tokio::process::Command;

    let mut forwarders = Vec::new();
    let mut cmd = Command::new(&child_program);
    cmd.args(&child_args).env_remove(PROXY_TOKEN);

    // Bind fixed `--loopback-forward` ports FIRST before any ephemeral `127.0.0.1:0` proxy or
    // environment listener so the kernel cannot assign a fixed gateway port to an ephemeral bind.
    for fwd in loopback_forwards {
        let listener_v4 = TcpListener::bind(("127.0.0.1", fwd.port))
            .await
            .map_err(|e| {
                format!(
                    "sandbox-helper cannot bind pinned loopback port 127.0.0.1:{}: {e}",
                    fwd.port
                )
            })?;
        let sock_v4 = fwd.socket_path.clone();
        forwarders.push(tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener_v4.accept().await else {
                    break;
                };
                let sock_c = sock_v4.clone();
                tokio::spawn(async move {
                    if let Ok(mut unix) = UnixStream::connect(&sock_c).await {
                        // best-effort: connection closes cleanly on EOF.
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut unix).await;
                    }
                });
            }
        }));
        if let Ok(listener_v6) = TcpListener::bind(("::1", fwd.port)).await {
            let sock_v6 = fwd.socket_path.clone();
            forwarders.push(tokio::spawn(async move {
                loop {
                    let Ok((mut tcp, _)) = listener_v6.accept().await else {
                        break;
                    };
                    let sock_c = sock_v6.clone();
                    tokio::spawn(async move {
                        if let Ok(mut unix) = UnixStream::connect(&sock_c).await {
                            // best-effort: connection closes cleanly on EOF.
                            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut unix).await;
                        }
                    });
                }
            }));
        }
    }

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

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("sandbox-helper cannot spawn `{child_program}`: {e}"))?;
    let child_pid = child.id().and_then(|p| i32::try_from(p).ok());

    let mut term_open = true;
    let mut int_open = true;
    let status = loop {
        tokio::select! {
            res = child.wait() => {
                break res.map_err(|e| format!("sandbox-helper failed waiting on `{child_program}`: {e}"))?;
            }
            sig = on_sigterm.recv(), if term_open => {
                if sig.is_none() {
                    term_open = false;
                } else if let Some(pid) = child_pid {
                    // best-effort: forward SIGTERM so the confined child can flush and exit cleanly.
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                }
            }
            sig = on_sigint.recv(), if int_open => {
                if sig.is_none() {
                    int_open = false;
                } else if let Some(pid) = child_pid {
                    // best-effort: forward SIGINT to confined child while still listening for SIGTERM.
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid),
                        nix::sys::signal::Signal::SIGINT,
                    );
                }
            }
        }
    };
    for forwarder in forwarders {
        forwarder.abort();
    }

    let code = status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .ok_or_else(|| "sandbox-helper child terminated without an exit code".to_string())?;
    Ok(ExitCode::from(code))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    /// Takes the lock the two loopback-port tests share, so the ephemeral bind of
    /// one cannot claim the fixed port the other probed before
    /// `run_sandbox_helper` binds it. The lock lasts until the returned file drops.
    ///
    /// A kernel lock on this test binary's own file. Not a lock in memory, which
    /// holds nothing between two processes. These tests run as threads of one
    /// process under `cargo test` and in a process each under nextest, and the
    /// kernel's lock holds in both.
    fn acquire_loopback_port_lock() -> std::io::Result<std::fs::File> {
        let held = std::fs::File::open(std::env::current_exe()?)?;
        held.lock()?;
        Ok(held)
    }

    /// Probes a free `127.0.0.1` TCP port inside a short-lived child process so
    /// the probe socket never lives in the test runner's descriptor table, where
    /// a concurrent sibling subprocess spawn can transiently inherit it across
    /// `fork`/`posix_spawn` before `exec` closes `FD_CLOEXEC` descriptors.
    async fn reserve_free_loopback_port() -> Result<u16, String> {
        let output = tokio::process::Command::new("python3")
            .args([
                "-c",
                concat!(
                    "import socket\n",
                    "with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:\n",
                    "    s.bind(('127.0.0.1', 0))\n",
                    "    print(s.getsockname()[1])\n",
                ),
            ])
            .output()
            .await
            .map_err(|e| format!("failed to spawn loopback port probe: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "loopback port probe failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|e| format!("loopback port probe stdout is not UTF-8: {e}"))?;
        stdout
            .trim()
            .parse()
            .map_err(|e| format!("invalid probed loopback port `{stdout}`: {e}"))
    }

    #[tokio::test]
    async fn env_endpoint_bridge_exposes_loopback_port_and_forwards_to_unix_socket() {
        let _port_guard = acquire_loopback_port_lock().unwrap();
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
            Vec::new(),
            "/bin/sh".to_string(),
            vec!["-c".to_string(), script.to_string()],
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_forward_binds_fixed_port_and_bridges_to_unix_socket() {
        let _port_guard = acquire_loopback_port_lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let sock_path = tmp.path().join("gw.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            conn.read_exact(&mut buf).await.unwrap();
            conn.write_all(b"PONG").await.unwrap();
        });
        let port = reserve_free_loopback_port().await.unwrap();

        let script = format!(
            "python3 -c 'import socket; s=socket.create_connection((\"127.0.0.1\", {port})); s.sendall(b\"PING\"); assert s.recv(4)==b\"PONG\"'"
        );
        let code = run_sandbox_helper(
            None,
            Vec::new(),
            vec![HelperLoopbackForward {
                port,
                socket_path: sock_path,
            }],
            "/bin/sh".to_string(),
            vec!["-c".to_string(), script],
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_child_has_no_failure_evidence() {
        let outcome = run_sandbox_helper(
            None,
            Vec::new(),
            Vec::new(),
            "/bin/sh".into(),
            vec!["-c".into(), "kill -TERM $$".into()],
        )
        .await;
        assert!(outcome.unwrap_err().contains("without an exit code"));
    }

    #[tokio::test]
    async fn sandbox_helper_forwards_sigterm_to_child() {
        let tmp = TempDir::new().unwrap();
        let ready_sock = tmp.path().join("ready.sock");
        let term_marker = tmp.path().join("got-term.txt");
        let ready_listener = UnixListener::bind(&ready_sock).unwrap();

        let (term_tx, term_rx) = tokio::sync::mpsc::channel::<()>(2);
        let (_int_tx, int_rx) = tokio::sync::mpsc::channel::<()>(2);
        let trigger = tokio::spawn(async move {
            let (_stream, _) = ready_listener.accept().await.unwrap();
            let _ = term_tx.send(()).await;
        });

        // Set the default disposition first because macOS discards an ignored signal even while
        // it is blocked. Then block SIGTERM and SIGALRM before announcing readiness so an early
        // SIGTERM stays pending for `sigwait` instead of racing `pause`, and SIGALRM bounds the
        // wait on both Linux and macOS if forwarding fails.
        let py_code = format!(
            concat!(
                "import signal, socket, sys\n",
                "sigs = (signal.SIGTERM, signal.SIGALRM)\n",
                "signal.signal(signal.SIGTERM, signal.SIG_DFL)\n",
                "signal.signal(signal.SIGALRM, signal.SIG_DFL)\n",
                "signal.pthread_sigmask(signal.SIG_BLOCK, sigs)\n",
                "signal.alarm(10)\n",
                "with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:\n",
                "    s.connect({sock:?})\n",
                "if signal.sigwait(sigs) != signal.SIGTERM:\n",
                "    sys.exit(124)\n",
                "signal.alarm(0)\n",
                "with open({marker:?}, \"w\") as f:\n",
                "    f.write(\"TERM\")\n",
                "sys.exit(42)\n",
            ),
            marker = term_marker.to_string_lossy(),
            sock = ready_sock.to_string_lossy(),
        );
        let code = run_sandbox_helper_with_signals(
            None,
            Vec::new(),
            Vec::new(),
            "python3".to_string(),
            vec!["-c".to_string(), py_code],
            term_rx,
            int_rx,
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::from(42));
        trigger.await.unwrap();
        assert_eq!(std::fs::read_to_string(&term_marker).unwrap(), "TERM");
    }
}
