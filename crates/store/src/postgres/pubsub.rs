//! Real PostgreSQL `LISTEN` / `NOTIFY` pub/sub fan-out across stateless API pods
//! for live `RunChange`, ephemeral voice frames, and worker control signals.

use std::future::poll_fn;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_postgres::AsyncMessage;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::postgres::{build_pg_config, build_rustls_connector, with_causes, PostgresConfig};
use crate::traits::StoreError;

/// PostgreSQL `NOTIFY` channel carrying committed run-event notifications across API pods.
pub const PG_CHANNEL_RUN_EVENTS: &str = "yunta_run_events";

/// PostgreSQL `NOTIFY` channel carrying ephemeral worker/session voice frames across API pods.
pub const PG_CHANNEL_VOICE: &str = "yunta_voice";

/// PostgreSQL `NOTIFY` channel carrying worker steer/interrupt/preempt control signals.
pub const PG_CHANNEL_WORKER_CONTROL: &str = "yunta_worker_control";

/// PostgreSQL `NOTIFY` channel fanning out cluster-wide policy, adoption, merge-queue,
/// initiative, and run-deletion invalidations across Control Plane replicas.
pub const PG_CHANNEL_CONTROL_SYNC: &str = "yunta_control_sync";

/// Synthetic internal channel emitted when the PostgreSQL `LISTEN` connection recovers after a drop.
pub const PG_CHANNEL_RECONNECTED: &str = "yunta_pubsub_reconnected";

/// Broadcast channel buffer capacity for incoming PostgreSQL notifications.
const PUBSUB_BROADCAST_CAPACITY: usize = 512;

/// Initial reconnect delay in milliseconds when the `LISTEN` connection drops.
const RECONNECT_MIN_MS: u64 = 100;

/// Maximum reconnect delay in milliseconds for the `LISTEN` loop.
const RECONNECT_MAX_MS: u64 = 5_000;

/// Maximum safe `pg_notify` payload byte length (below PostgreSQL's 8,000-byte limit).
pub const MAX_PG_NOTIFY_BYTES: usize = 7_500;

/// Single asynchronous notification received over PostgreSQL `LISTEN`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgNotification {
    pub channel: String,
    pub payload: String,
}

/// Live PostgreSQL `LISTEN` subscriber fanning notifications out to local receivers.
pub struct PgPubSub {
    tx: broadcast::Sender<PgNotification>,
    voice_tx: broadcast::Sender<PgNotification>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl PgPubSub {
    /// Connects a dedicated PostgreSQL listener subscribed to `channels` and spawns
    /// a background reconnect loop until `cancel` or drop.
    pub async fn start(
        config: PostgresConfig,
        channels: Vec<String>,
        cancel: CancellationToken,
    ) -> Result<Self, StoreError> {
        // Perform the initial connect + LISTEN synchronously so callers know the
        // subscription is live before emitting events in tests or startup.
        let pg_cfg = build_pg_config(&config)?;
        let tls = build_rustls_connector(&config)?;
        let (client, mut connection) = pg_cfg.connect(tls).await.map_err(|e| {
            StoreError::Postgres(format!(
                "postgres LISTEN connect failed: {}",
                with_causes(&e)
            ))
        })?;

        let (tx, _rx) = broadcast::channel(PUBSUB_BROADCAST_CAPACITY);
        let (voice_tx, _) = broadcast::channel(PUBSUB_BROADCAST_CAPACITY);
        let listen_sql = build_listen_sql(&channels)?;

        // Spawn a one-shot task driving `connection` until `LISTEN` completes, then hand
        // `connection` straight into the notification loop.
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let tx_loop = tx.clone();
        let voice_loop = voice_tx.clone();
        let forward = move |n: tokio_postgres::Notification| {
            let target = if n.channel() == PG_CHANNEL_VOICE {
                &voice_loop
            } else {
                &tx_loop
            };
            // best-effort: subscribers recover independently from lag on their own channel.
            let _ = target.send(PgNotification {
                channel: n.channel().to_string(),
                payload: n.payload().to_string(),
            });
        };
        let tx_loop = tx.clone();
        let cancel_loop = cancel.clone();
        let channels_loop = channels;
        let config_loop = config;

        let task = tokio::spawn(async move {
            let listen_fut = async {
                let res = client.batch_execute(&listen_sql).await;
                (client, res)
            };
            tokio::pin!(listen_fut);
            let mut client_opt = None;
            let mut listen_res: Option<Result<(), tokio_postgres::Error>> = None;

            while listen_res.is_none() {
                tokio::select! {
                    (c, res) = &mut listen_fut => {
                        client_opt = Some(c);
                        listen_res = Some(res);
                    }
                    msg = poll_fn(|cx| connection.poll_message(cx)) => {
                        match msg {
                            Some(Ok(AsyncMessage::Notification(n))) => {
                                forward(n);
                            }
                            Some(Ok(_)) => {}
                            Some(Err(err)) => {
                                // best-effort: report startup error to caller.
                                let _ = ready_tx.send(Err(StoreError::Postgres(err.to_string())));
                                return;
                            }
                            None => {
                                // best-effort: report early EOF to caller.
                                let _ = ready_tx.send(Err(StoreError::Postgres(
                                    "postgres LISTEN connection closed before ready".to_string(),
                                )));
                                return;
                            }
                        }
                    }
                }
            }

            if let Some(Err(err)) = listen_res {
                // best-effort: report LISTEN failure to caller.
                let _ = ready_tx.send(Err(StoreError::Postgres(format!(
                    "postgres LISTEN failed: {err}"
                ))));
                return;
            }
            // best-effort: notify caller that LISTEN is active.
            let _ = ready_tx.send(Ok(()));

            let mut current_client = client_opt;
            let mut current_conn = Some(connection);
            let mut backoff = ExponentialBuilder::default()
                .with_min_delay(Duration::from_millis(RECONNECT_MIN_MS))
                .with_max_delay(Duration::from_millis(RECONNECT_MAX_MS))
                .without_max_times()
                .with_jitter()
                .build();

            loop {
                if cancel_loop.is_cancelled() {
                    break;
                }
                if let Some(mut conn) = current_conn.take() {
                    loop {
                        tokio::select! {
                            () = cancel_loop.cancelled() => {
                                return;
                            }
                            msg = poll_fn(|cx| conn.poll_message(cx)) => {
                                match msg {
                                    Some(Ok(AsyncMessage::Notification(n))) => {
                                        backoff = ExponentialBuilder::default()
                                            .with_min_delay(Duration::from_millis(RECONNECT_MIN_MS))
                                            .with_max_delay(Duration::from_millis(RECONNECT_MAX_MS))
                                            .without_max_times()
                                            .with_jitter()
                                            .build();
                                        forward(n);
                                    }
                                    Some(Ok(_)) => {}
                                    Some(Err(err)) => {
                                        warn!(error = %err, "postgres LISTEN connection error; reconnecting");
                                        break;
                                    }
                                    None => {
                                        debug!("postgres LISTEN connection closed; reconnecting");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    drop(current_client.take());
                }

                let delay = backoff
                    .next()
                    .unwrap_or_else(|| Duration::from_millis(RECONNECT_MAX_MS));
                tokio::select! {
                    () = cancel_loop.cancelled() => return,
                    () = tokio::time::sleep(delay) => {}
                }

                let Ok(cfg) = build_pg_config(&config_loop) else {
                    continue;
                };
                let Ok(tls) = build_rustls_connector(&config_loop) else {
                    continue;
                };
                match cfg.connect(tls).await {
                    Ok((c, mut conn)) => {
                        if let Ok(sql) = build_listen_sql(&channels_loop) {
                            let re_ok = {
                                let re_listen = c.batch_execute(&sql);
                                tokio::pin!(re_listen);
                                loop {
                                    tokio::select! {
                                        () = cancel_loop.cancelled() => return,
                                        res = &mut re_listen => break res.is_ok(),
                                        msg = poll_fn(|cx| conn.poll_message(cx)) => {
                                            match msg {
                                                Some(Ok(AsyncMessage::Notification(n))) => forward(n),
                                                Some(Ok(_)) => {}
                                                None | Some(Err(_)) => break false,
                                            }
                                        }
                                    }
                                }
                            };
                            if re_ok {
                                backoff = ExponentialBuilder::default()
                                    .with_min_delay(Duration::from_millis(RECONNECT_MIN_MS))
                                    .with_max_delay(Duration::from_millis(RECONNECT_MAX_MS))
                                    .without_max_times()
                                    .with_jitter()
                                    .build();
                                // best-effort: notify listeners to reload durable caches and emit ResyncRequired.
                                let _ = tx_loop.send(PgNotification {
                                    channel: PG_CHANNEL_RECONNECTED.to_string(),
                                    payload: String::new(),
                                });
                                current_client = Some(c);
                                current_conn = Some(conn);
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "postgres LISTEN reconnect failed");
                    }
                }
            }
        });

        ready_rx.await.map_err(|_| {
            StoreError::Postgres("postgres LISTEN startup task aborted".to_string())
        })??;

        Ok(Self {
            tx,
            voice_tx,
            cancel,
            task,
        })
    }

    /// Subscribes to state and control notifications, excluding ephemeral voice frames.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<PgNotification> {
        self.tx.subscribe()
    }

    /// Subscribes to voice traffic without consuming state or control buffer capacity.
    #[must_use]
    pub fn subscribe_voice(&self) -> broadcast::Receiver<PgNotification> {
        self.voice_tx.subscribe()
    }

    /// Cancels the background `LISTEN` loop cleanly.
    pub fn shutdown(&self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

impl Drop for PgPubSub {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

fn build_listen_sql(channels: &[String]) -> Result<String, StoreError> {
    if channels.is_empty() {
        return Err(StoreError::Postgres(
            "LISTEN requires at least one channel name".to_string(),
        ));
    }
    let mut sql = String::new();
    for ch in channels {
        crate::postgres::migrations::validate_pg_schema(ch)?;
        sql.push_str("LISTEN ");
        sql.push_str(ch);
        sql.push_str("; ");
    }
    Ok(sql)
}
