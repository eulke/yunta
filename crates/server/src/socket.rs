//! Local Unix domain socket JSON-RPC 2.0 daemon (`0600` socket permissions)
//! with bidirectional push notifications for subscribed topics (`runs`,
//! `run:<id>`, `run:<id>/voice`, `decisions`, and platform topics).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use yunta_domain::event::Surface;
use yunta_domain::id::RunId;
use yunta_protocol::methods::{InitializeParams, SubscribeParams};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcNotification, RpcResponse};
use yunta_protocol::views::RunChange;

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
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::UnixListener;
        use tokio::sync::broadcast;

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
                            let mut notif_rx = disp_conn.subscribe_notifications();
                            let mut subscribed: HashSet<String> = HashSet::new();
                            let mut surface = Surface::Cli;

                            loop {
                                tokio::select! {
                                    biased;
                                    maybe_line = lines.next_line() => {
                                        let Ok(Some(line)) = maybe_line else { break; };
                                        let trimmed = line.trim();
                                        if trimmed.is_empty() {
                                            continue;
                                        }
                                        let mut post_subscribe: Option<SubscribeParams> = None;
                                        let resp = match parse_frame(trimmed.as_bytes()) {
                                            Ok(RpcFrame::Request(req)) => {
                                                let pending_init = (req.method == "initialize")
                                                    .then(|| {
                                                        serde_json::from_value::<InitializeParams>(
                                                            req.params.clone(),
                                                        )
                                                        .ok()
                                                    })
                                                    .flatten();
                                                let pending_sub = (req.method == "subscribe")
                                                    .then(|| {
                                                        serde_json::from_value::<SubscribeParams>(
                                                            req.params.clone(),
                                                        )
                                                        .ok()
                                                    })
                                                    .flatten();
                                                let pending_unsub = (req.method == "unsubscribe")
                                                    .then(|| {
                                                        serde_json::from_value::<SubscribeParams>(
                                                            req.params.clone(),
                                                        )
                                                        .ok()
                                                    })
                                                    .flatten();
                                                let call_surface = pending_init
                                                    .as_ref()
                                                    .map_or(surface, |init| init.surface);
                                                let resp = disp_conn.handle(req, call_surface).await;
                                                if resp.error.is_none() {
                                                    if let Some(init) = pending_init {
                                                        surface = init.surface;
                                                    }
                                                    if let Some(sub) = pending_sub {
                                                        subscribed.insert(sub.topic.clone());
                                                        post_subscribe = Some(sub);
                                                    }
                                                    if let Some(unsub) = pending_unsub {
                                                        subscribed.remove(&unsub.topic);
                                                    }
                                                }
                                                resp
                                            }
                                            Ok(_) => continue,
                                            Err(err) => RpcResponse::err(
                                                yunta_protocol::rpc::RpcId::Number(0),
                                                err,
                                            ),
                                        };
                                        if write_json_line(&mut write_half, &resp).await.is_err() {
                                            break;
                                        }
                                        if let Some(sub) = post_subscribe {
                                            let initial_frames = build_initial_subscription_frames(&disp_conn, &sub);
                                            for notif in initial_frames {
                                                if write_json_line(&mut write_half, &notif).await.is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    pushed = notif_rx.recv() => {
                                        match pushed {
                                            Ok(notif) => {
                                                if notification_matches(&subscribed, &notif)
                                                    && write_json_line(&mut write_half, &notif).await.is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                            Err(broadcast::error::RecvError::Closed) => break,
                                        }
                                    }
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
async fn write_json_line<W, T>(writer: &mut W, value: &T) -> Result<(), std::io::Error>
where
    W: tokio::io::AsyncWrite + Unpin,
    T: serde::Serialize,
{
    use tokio::io::AsyncWriteExt;
    let mut out = serde_json::to_string(value).unwrap_or_default();
    out.push('\n');
    writer.write_all(out.as_bytes()).await?;
    writer.flush().await
}

#[cfg(unix)]
fn build_initial_subscription_frames(
    dispatcher: &Dispatcher,
    sub: &SubscribeParams,
) -> Vec<RpcNotification> {
    let mut frames = Vec::new();
    if let Some(raw_id) = sub
        .topic
        .strip_prefix("run:")
        .and_then(|rest| rest.strip_suffix("/voice"))
    {
        if let Ok(run_id) = RunId::parse(raw_id) {
            for msg in dispatcher.voice().snapshot(&run_id) {
                frames.push(RpcNotification::new(
                    sub.topic.clone(),
                    serde_json::to_value(msg).unwrap_or_default(),
                ));
            }
        }
    } else if let Some(raw_id) = sub.topic.strip_prefix("run:") {
        if !raw_id.contains('/') {
            if let Ok(run_id) = RunId::parse(raw_id) {
                if let Ok(run) = dispatcher.engine().get_run(&run_id) {
                    if sub.since_revision.is_none_or(|since| run.revision > since) {
                        let change = RunChange {
                            run_id: run.id.clone(),
                            revision: run.revision,
                            snapshot: run,
                        };
                        frames.push(RpcNotification::new(
                            "subscription.event",
                            json!({
                                "topic": sub.topic,
                                "change": change,
                            }),
                        ));
                    }
                }
            }
        }
    }
    frames
}

#[cfg(unix)]
fn notification_matches(subscribed: &HashSet<String>, notif: &RpcNotification) -> bool {
    if subscribed.is_empty() {
        return false;
    }
    if notif.method == "subscription.event" {
        let Some(topic) = notif
            .params
            .get("topic")
            .and_then(serde_json::Value::as_str)
        else {
            return false;
        };
        if subscribed.contains(topic) {
            return true;
        }
        // `runs` receives state changes for every run topic (`run:<id>`, excluding `/voice`).
        if topic.starts_with("run:") && !topic.ends_with("/voice") && subscribed.contains("runs") {
            return true;
        }
        return false;
    }
    subscribed.contains(&notif.method)
}

#[cfg(unix)]
fn socket_mode_0600() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(0o600)
}
