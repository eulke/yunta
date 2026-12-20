//! Host-side Unix-socket-to-loopback TCP bridge for Linux `--unshare-net` gateway pinning.
//!
//! Inside Linux `bwrap --unshare-net`, the sandbox network namespace has an isolated `lo`
//! interface that cannot reach a host loopback gateway (`127.0.0.1:<port>` or `[::1]:<port>`).
//! [`LoopbackBridge`] listens on a private `0600` Unix domain socket on the host and forwards
//! accepted connections exclusively to the validated host loopback target addresses, while
//! `yunta sandbox-helper` binds the matching fixed port inside the namespace.

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::{TcpStream, UnixListener};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;
use yunta_domain::network_address::is_any_loopback_ip;

use crate::confinement::SandboxError;

/// Maximum Unix domain socket path bytes safely portable across macOS (`104`) and Linux (`108`).
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 96;

/// Default cap on concurrent forwarded TCP connections per loopback bridge.
pub const DEFAULT_LOOPBACK_BRIDGE_MAX_CONNECTIONS: usize = 64;

/// Overall connect budget (seconds) when dialing dual-stack host loopback target addresses.
const LOOPBACK_DIAL_TIMEOUT_SECS: u64 = 5;

/// Minimum per-attempt dial budget (milliseconds) when multiple loopback targets exist.
const MIN_DIAL_ATTEMPT_MS: u64 = 50;

/// Running host-side Unix-to-loopback TCP bridge shut down on [`Self::close`] or [`Drop`].
pub struct LoopbackBridge {
    port: u16,
    socket_path: PathBuf,
    _fallback_dir: Option<tempfile::TempDir>,
    shutdown: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for LoopbackBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopbackBridge")
            .field("port", &self.port)
            .field("socket_path", &self.socket_path)
            .finish()
    }
}

impl LoopbackBridge {
    /// Binds a private `0600` Unix domain socket forwarding to `targets` on host loopback.
    ///
    /// Rejects `port == 0`, empty `targets`, any non-loopback target address, and any port
    /// present in `denied_loopback_ports`. Falls back to a private `0700` temporary directory
    /// when `session_dir/gw-<port>.sock` reaches `MAX_UNIX_SOCKET_PATH_BYTES`.
    pub fn bind(
        session_dir: &Path,
        port: u16,
        targets: Vec<SocketAddr>,
        denied_loopback_ports: &[u16],
        max_connections: Option<usize>,
    ) -> Result<Self, SandboxError> {
        if port == 0 {
            return Err(SandboxError::Proxy(
                "loopback bridge port must be in 1..=65535".to_string(),
            ));
        }
        if denied_loopback_ports.contains(&port) {
            return Err(SandboxError::Proxy(format!(
                "loopback bridge port {port} is denied by confinement policy"
            )));
        }
        if targets.is_empty() {
            return Err(SandboxError::Proxy(
                "loopback bridge requires at least one target address".to_string(),
            ));
        }
        for target in &targets {
            if !is_any_loopback_ip(target.ip()) {
                return Err(SandboxError::Proxy(format!(
                    "loopback bridge target `{target}` is not a loopback address"
                )));
            }
            if target.port() == 0 || denied_loopback_ports.contains(&target.port()) {
                return Err(SandboxError::Proxy(format!(
                    "loopback bridge target port {} is denied by confinement policy",
                    target.port()
                )));
            }
        }

        let (socket_path, fallback_dir) = allocate_socket_path(session_dir, port)?;
        if socket_path.exists() {
            // best-effort: remove any leftover socket from an aborted prior attempt at the same path.
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            SandboxError::Proxy(format!(
                "cannot bind loopback bridge socket `{}`: {e}",
                socket_path.display()
            ))
        })?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).map_err(
            |e| {
                // best-effort: unlink the socket if tightening permissions failed.
                let _ = std::fs::remove_file(&socket_path);
                SandboxError::Proxy(format!(
                    "cannot chmod loopback bridge socket `{}`: {e}",
                    socket_path.display()
                ))
            },
        )?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let conn_limit = Arc::new(Semaphore::new(
            max_connections
                .unwrap_or(DEFAULT_LOOPBACK_BRIDGE_MAX_CONNECTIONS)
                .max(1),
        ));
        let targets = Arc::new(targets);

        let accept_task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    res = listener.accept() => res,
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                };
                let Ok((mut unix, _)) = accepted else {
                    break;
                };
                let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                    continue;
                };
                let targets_c = Arc::clone(&targets);
                let mut conn_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let dial = connect_first_reachable(
                        &targets_c,
                        Duration::from_secs(LOOPBACK_DIAL_TIMEOUT_SECS),
                    );
                    let tcp_res = tokio::select! {
                        res = dial => res,
                        _ = wait_for_shutdown(&mut conn_shutdown) => return,
                    };
                    if let Ok(mut tcp) = tcp_res {
                        tokio::select! {
                            // best-effort: bidirectional stream closes on EOF or reset.
                            _ = tokio::io::copy_bidirectional(&mut unix, &mut tcp) => {}
                            _ = wait_for_shutdown(&mut conn_shutdown) => {}
                        }
                    }
                });
            }
        });

        Ok(Self {
            port,
            socket_path,
            _fallback_dir: fallback_dir,
            shutdown: shutdown_tx,
            accept_task: Some(accept_task),
        })
    }

    /// Loopback port forwarded by this bridge.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Host path to the private `0600` Unix domain socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Gracefully stops the accept loop and active copy tasks and removes the socket file.
    pub async fn close(mut self) {
        // best-effort: receivers may already be dropped if the accept loop exited.
        let _ = self.shutdown.send(true);
        if let Some(task) = self.accept_task.take() {
            // best-effort: task join on shutdown.
            let _ = task.await;
        }
        if self._fallback_dir.is_none() {
            // best-effort: unlink session-dir socket file on close.
            let _ = tokio::fs::remove_file(&self.socket_path).await;
        }
    }
}

impl Drop for LoopbackBridge {
    fn drop(&mut self) {
        // best-effort: signal all active copy tasks to exit.
        let _ = self.shutdown.send(true);
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        if self._fallback_dir.is_none() {
            // best-effort: unlink session-dir socket file on drop.
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

fn allocate_socket_path(
    session_dir: &Path,
    port: u16,
) -> Result<(PathBuf, Option<tempfile::TempDir>), SandboxError> {
    let filename = format!("gw-{port}.sock");
    let direct = session_dir.join(&filename);
    if direct.as_os_str().as_encoded_bytes().len() < MAX_UNIX_SOCKET_PATH_BYTES {
        return Ok((direct, None));
    }
    let dir = tempfile::Builder::new()
        .prefix("ygw-")
        .tempdir()
        .map_err(SandboxError::Io)?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(SandboxError::Io)?;
    let candidate = dir.path().join(&filename);
    if candidate.as_os_str().as_encoded_bytes().len() < MAX_UNIX_SOCKET_PATH_BYTES {
        return Ok((candidate, Some(dir)));
    }
    drop(dir);
    let tmp_dir = tempfile::Builder::new()
        .prefix("ygw-")
        .tempdir_in("/tmp")
        .map_err(SandboxError::Io)?;
    std::fs::set_permissions(tmp_dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(SandboxError::Io)?;
    let fallback = tmp_dir.path().join(&filename);
    if fallback.as_os_str().as_encoded_bytes().len() >= MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(SandboxError::Proxy(format!(
            "cannot allocate loopback bridge socket path shorter than {MAX_UNIX_SOCKET_PATH_BYTES} bytes"
        )));
    }
    Ok((fallback, Some(tmp_dir)))
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn connect_first_reachable(
    addrs: &[SocketAddr],
    connect_timeout: Duration,
) -> Result<TcpStream, std::io::Error> {
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no loopback target addresses",
        ));
    }
    let overall_deadline = Instant::now() + connect_timeout;
    let mut last_err =
        std::io::Error::new(std::io::ErrorKind::TimedOut, "loopback connect timed out");
    let count = u32::try_from(addrs.len()).unwrap_or(1).max(1);
    for (idx, addr) in addrs.iter().enumerate() {
        let remaining = overall_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let attempts_left = count.saturating_sub(u32::try_from(idx).unwrap_or(0)).max(1);
        let per_attempt = remaining
            .checked_div(attempts_left)
            .unwrap_or(remaining)
            .max(Duration::from_millis(MIN_DIAL_ATTEMPT_MS))
            .min(remaining);
        match tokio::time::timeout(per_attempt, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last_err = err,
            Err(_) => {
                last_err =
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "loopback connect timed out");
            }
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UnixStream};

    #[tokio::test]
    async fn loopback_bridge_forwards_roundtrip_and_cleans_up_socket() {
        let tcp_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp_srv.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut conn, _) = tcp_srv.accept().await.unwrap();
            let mut buf = [0u8; 4];
            conn.read_exact(&mut buf).await.unwrap();
            conn.write_all(&buf).await.unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let bridge = LoopbackBridge::bind(
            tmp.path(),
            port,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
            &[],
            None,
        )
        .unwrap();
        let sock = bridge.socket_path().to_path_buf();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut client = UnixStream::connect(&sock).await.unwrap();
        client.write_all(b"PING").await.unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"PING");
        drop(client);
        echo.await.unwrap();

        bridge.close().await;
        assert!(!sock.exists());
    }

    #[tokio::test]
    async fn loopback_bridge_rejects_denied_ports_and_non_loopback_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let err_zero = LoopbackBridge::bind(
            tmp.path(),
            0,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)],
            &[],
            None,
        )
        .unwrap_err();
        assert!(err_zero.to_string().contains("1..=65535"));

        let err_denied = LoopbackBridge::bind(
            tmp.path(),
            8080,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)],
            &[8080],
            None,
        )
        .unwrap_err();
        assert!(err_denied.to_string().contains("denied"));

        let err_non_lo = LoopbackBridge::bind(
            tmp.path(),
            8080,
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
                8080,
            )],
            &[],
            None,
        )
        .unwrap_err();
        assert!(err_non_lo.to_string().contains("not a loopback"));
    }

    #[tokio::test]
    async fn loopback_bridge_falls_back_to_short_private_dir_and_dual_stack_dials() {
        let tcp_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp_srv.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            let (mut conn, _) = tcp_srv.accept().await.unwrap();
            let mut buf = [0u8; 2];
            conn.read_exact(&mut buf).await.unwrap();
            conn.write_all(b"OK").await.unwrap();
        });

        // Create a deeply nested session directory exceeding MAX_UNIX_SOCKET_PATH_BYTES.
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp
            .path()
            .join("a".repeat(40))
            .join("b".repeat(40))
            .join("c".repeat(40));
        std::fs::create_dir_all(&deep).unwrap();

        // Put an unreachable IPv6 loopback port first and the listening IPv4 target second.
        let unused_srv = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = unused_srv.local_addr().unwrap().port();
        drop(unused_srv);

        let bridge = LoopbackBridge::bind(
            &deep,
            port,
            vec![
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), dead_port),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            ],
            &[],
            Some(4),
        )
        .unwrap();
        let sock = bridge.socket_path().to_path_buf();
        assert!(sock.as_os_str().as_encoded_bytes().len() < MAX_UNIX_SOCKET_PATH_BYTES);
        let dir_mode = std::fs::metadata(sock.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let mut client = UnixStream::connect(&sock).await.unwrap();
        client.write_all(b"HI").await.unwrap();
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"OK");
        drop(client);
        echo.await.unwrap();
        bridge.close().await;
    }
}
