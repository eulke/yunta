//! Local Unix domain socket JSON-RPC 2.0 daemon (`0600` socket permissions).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use yunta_domain::event::Surface;
use yunta_protocol::methods::InitializeParams;
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};

use crate::dispatch::Dispatcher;

/// Running local Unix-socket daemon handle.
pub struct LocalDaemon {
    socket_path: PathBuf,
    dispatcher: Arc<Dispatcher>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl LocalDaemon {
    /// Binds the local daemon Unix domain socket with mode `0600` and starts serving requests.
    #[cfg(unix)]
    pub async fn bind(
        socket_path: PathBuf,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, std::io::Error> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if tokio::fs::try_exists(&socket_path).await.unwrap_or(false) {
            tokio::fs::remove_file(&socket_path).await?;
        }
        let listener = UnixListener::bind(&socket_path)?;
        tokio::fs::set_permissions(&socket_path, socket_mode_0600()).await?;

        let disp = Arc::clone(&dispatcher);
        let mut shutdown_rx = disp.subscribe_shutdown();
        let sock_clone = socket_path.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let disp_conn = Arc::clone(&disp);
                        tokio::spawn(async move {
                            let (read_half, mut write_half) = stream.into_split();
                            let mut lines = BufReader::new(read_half).lines();
                            let mut surface = Surface::Cli;
                            while let Ok(Some(line)) = lines.next_line().await {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let resp = match parse_frame(trimmed.as_bytes()) {
                                    Ok(RpcFrame::Request(req)) => {
                                        if req.method == "initialize" {
                                            if let Ok(init) = serde_json::from_value::<InitializeParams>(req.params.clone()) {
                                                surface = init.surface;
                                            }
                                        }
                                        disp_conn.handle(req, surface).await
                                    }
                                    Ok(_) => continue,
                                    Err(err) => RpcResponse::err(
                                        yunta_protocol::rpc::RpcId::Number(0),
                                        err,
                                    ),
                                };
                                let mut out = serde_json::to_string(&resp).unwrap_or_default();
                                out.push('\n');
                                if write_half.write_all(out.as_bytes()).await.is_err() {
                                    break;
                                }
                                if write_half.flush().await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
            // best-effort: clean up socket file when daemon exits.
            let _ = tokio::fs::remove_file(&sock_clone).await;
        });

        Ok(Self {
            socket_path,
            dispatcher,
            task: Some(task),
        })
    }

    /// Returns the bound Unix socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns the underlying method [`Dispatcher`].
    pub fn dispatcher(&self) -> &Arc<Dispatcher> {
        &self.dispatcher
    }

    /// Stops the daemon accept loop and removes its Unix socket file.
    pub async fn stop(mut self) {
        if let Some(h) = self.task.take() {
            h.abort();
        }
        // best-effort: remove Unix socket file on stop.
        let _ = tokio::fs::remove_file(&self.socket_path).await;
    }
}

impl Drop for LocalDaemon {
    fn drop(&mut self) {
        if let Some(h) = self.task.take() {
            h.abort();
        }
        // best-effort: clean up socket file on drop.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
fn socket_mode_0600() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(0o600)
}
