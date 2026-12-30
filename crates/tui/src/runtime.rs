//! Live native Ratatui terminal host and daemon subscription performer.
//!
//! Connects [`TuiApp`] to any [`TuiTransport`] (local Unix socket or remote WSS),
//! streams live `SubscriptionEvent` push notifications (`runs`, `decisions`,
//! `merge_queue`, `initiatives`, `run:<id>`, `run:<id>/voice`) with monotonic
//! revision tracking via [`ClientCore`], propagates explicit disconnect and lag
//! events, serializes dynamic run-topic switches, and drives [`SurcoTtyBackend`]
//! over [`surco_tty::RawTerminal`] with pauseable [`surco_tty::Reader`] support
//! for clean `Ctrl+Z` suspend/resume.

use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use ratatui::Terminal;
use serde_json::{json, Value};
use surco_cli::ColorWhen;
use surco_tty::{KeyCode, RawOptions, RawTerminal, Reader, TtyEvent};
use tokio::sync::{broadcast, mpsc};
use yunta_client::core::ClientCore;
use yunta_domain::id::Timestamp;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{DaemonStatusView, RunView, RunViewSurface};

use crate::backend::SurcoTtyBackend;
use crate::editor::{edit_text, open_file, run_external_editor};
use crate::intent::{decode_push_notification, Effect, News, PushOutcome};
use crate::questions::Questions;
use crate::state::{Foreground, InitialView, TuiApp, TuiExit};
use crate::theme::TuiTheme;
use crate::views::render_frame;

/// Coalescing throttle window in milliseconds for non-keyboard daemon push redraws (`~16 fps` max burst).
const PUSH_REDRAW_COALESCE_MS: u64 = 60;

/// Minimum interval in milliseconds between consecutive `Enter` keystrokes before treating
/// the second press as an OS auto-repeat burst on an armed confirmation (`250..500 ms` initial
/// OS repeat delay + `33..80 ms` repeat cadence).
const ENTER_REPEAT_GUARD_MS: u64 = 600;

/// Background polling interval in milliseconds while the daemon reports Maintenance Mode
/// so recovery triggered from another client clears the TUI automatically.
const MAINTENANCE_POLL_INTERVAL_MS: u64 = 5_000;

/// How long the terminal waits between two looks for a daemon that went away: soon enough to be
/// back when a person returns to it after starting one. A look costs one failed connect.
const LOOKS_EVERY: Duration = Duration::from_secs(1);

/// Why the terminal still says it is behind, after a read of the resync failed.
const RESYNC_INCOMPLETE: &str =
    "Some of what changed could not be read. Press r in a list to read it again.";

/// Connection lifecycle and push notification events delivered by a [`TuiTransport`].
#[derive(Debug, Clone)]
pub enum TransportEvent {
    /// Live JSON-RPC `subscription.event` notification from the daemon.
    Notification(RpcNotification),
    /// Inner transport notification buffer dropped `skipped` messages; resync required.
    Lagged(u64),
    /// Underlying socket or WebSocket stream closed.
    Disconnected(String),
    /// Underlying socket or WebSocket stream re-established.
    Reconnected,
}

/// Terminal host errors returned when starting or running the native TUI.
#[derive(Debug)]
pub enum TuiError {
    /// Underlying terminal I/O or raw-mode error.
    Io(io::Error),
}

impl std::fmt::Display for TuiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(
                f,
                "terminal error ({})",
                crate::editor::describe_io_error(err)
            ),
        }
    }
}

impl std::error::Error for TuiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
        }
    }
}

impl From<io::Error> for TuiError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Async protocol transport consumed by [`DaemonPerformer`].
pub trait TuiTransport: Send + Sync {
    /// Only a local host can offer a fresh example repository for preview.
    fn practice_root(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Creates the previewed repository and starts its provider-free workflow.
    fn start_practice(
        &self,
        _root: std::path::PathBuf,
    ) -> BoxFuture<'_, Result<RunView, ProtocolError>> {
        Box::pin(async {
            Err(ProtocolError::internal(
                "Practice requires a local project.",
            ))
        })
    }

    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, ProtocolError>>;

    /// Subscribes the underlying transport to server push notifications on `topic`.
    fn subscribe<'a>(
        &'a self,
        _topic: &'a str,
        _since_revision: Option<u64>,
    ) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async { Ok(()) })
    }

    /// Unsubscribes the underlying transport from server push notifications on `topic`.
    fn unsubscribe<'a>(&'a self, _topic: &'a str) -> BoxFuture<'a, Result<(), ProtocolError>> {
        Box::pin(async { Ok(()) })
    }

    /// Returns a live notification broadcast receiver when the transport supports push events.
    fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
        None
    }

    /// Returns a structured lifecycle + notification stream when supported by the transport.
    fn transport_events(&self) -> Option<broadcast::Receiver<TransportEvent>> {
        None
    }

    /// Reaches the daemon again if it is there, which [`TransportEvent::Reconnected`] then tells.
    /// Starts none: a person who stopped theirs has it stopped.
    fn reconnect(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Returns the authenticated RBAC role negotiated during `initialize`, when known.
    fn connected_role(&self) -> Option<yunta_protocol::methods::Role> {
        None
    }

    /// Returns a human-readable connection target label (`None` defaults to `"local"`).
    fn target_label(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone)]
struct WatchRequest {
    run_id: String,
    since_revision: Option<u64>,
}

/// Bridges [`Effect`] values to any [`TuiTransport`] and pumps live daemon push
/// notifications into a tokio [`mpsc::UnboundedSender<News>`].
pub struct DaemonPerformer<T: TuiTransport + 'static> {
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    pump_started: AtomicBool,
    watched_run: Arc<Mutex<Option<String>>>,
    /// The wait for the next answer of the side chat. A new one takes its place.
    chat_wait: Mutex<Option<tokio::task::AbortHandle>>,
    questions: Questions,
    watch_tx: mpsc::UnboundedSender<WatchRequest>,
    resync_needed: Arc<AtomicBool>,
    disconnect_epoch: Arc<AtomicU64>,
    resync_lock: Arc<tokio::sync::Mutex<()>>,
    last_emitted_role: Arc<Mutex<Option<Role>>>,
}

impl<T: TuiTransport + 'static> DaemonPerformer<T> {
    /// Creates a new performer executing async RPC calls and serialized subscriptions on `runtime`.
    #[must_use]
    pub fn new(transport: Arc<T>, runtime: tokio::runtime::Handle) -> Self {
        let watched_run = Arc::new(Mutex::new(None));
        let resync_needed = Arc::new(AtomicBool::new(false));
        let disconnect_epoch = Arc::new(AtomicU64::new(0));
        let resync_lock = Arc::new(tokio::sync::Mutex::new(()));
        let last_emitted_role = Arc::new(Mutex::new(None));
        let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<WatchRequest>();

        // Single serialized actor prevents rapid Run A -> B -> A switches from racing
        // unsubscribe against subscribe.
        let tx = Arc::clone(&transport);
        let watched_clone = Arc::clone(&watched_run);
        runtime.spawn(async move {
            let mut active: Option<String> = None;
            while let Some(req) = watch_rx.recv().await {
                if active.as_deref() == Some(req.run_id.as_str()) {
                    continue;
                }
                if let Some(old_id) = active.take() {
                    // best-effort: unsubscribe previous run topic when focusing another run.
                    let _ = tx.unsubscribe(&format!("run:{old_id}")).await;
                    // best-effort: unsubscribe previous voice topic when focusing another run.
                    let _ = tx.unsubscribe(&format!("run:{old_id}/voice")).await;
                }
                // best-effort: attach live run topic for newly focused run.
                let _ = tx
                    .subscribe(&format!("run:{}", req.run_id), req.since_revision)
                    .await;
                // best-effort: attach ephemeral voice topic for newly focused run.
                let _ = tx
                    .subscribe(&format!("run:{}/voice", req.run_id), None)
                    .await;
                if let Ok(mut guard) = watched_clone.lock() {
                    *guard = Some(req.run_id.clone());
                }
                active = Some(req.run_id);
            }
        });

        Self {
            transport,
            runtime,
            pump_started: AtomicBool::new(false),
            watched_run,
            chat_wait: Mutex::new(None),
            questions: Questions::default(),
            watch_tx,
            resync_needed,
            disconnect_epoch,
            resync_lock,
            last_emitted_role,
        }
    }

    /// Starts the background subscription pump once for `news_tx`.
    pub fn ensure_subscription_pump(&self, news_tx: &mpsc::UnboundedSender<News>) {
        emit_connected_role_if_changed(self.transport.as_ref(), &self.last_emitted_role, news_tx);
        if self
            .pump_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let events_rx = self.transport.transport_events();
        let notif_rx = if events_rx.is_none() {
            self.transport.notifications()
        } else {
            None
        };
        if events_rx.is_none() && notif_rx.is_none() {
            return;
        }

        let tx = Arc::clone(&self.transport);
        let watched = Arc::clone(&self.watched_run);
        let resync_needed = Arc::clone(&self.resync_needed);
        let disconnect_epoch = Arc::clone(&self.disconnect_epoch);
        let resync_lock = Arc::clone(&self.resync_lock);
        let last_role = Arc::clone(&self.last_emitted_role);
        let questions = self.questions.clone();
        let mail = news_tx.clone();
        self.runtime.spawn(async move {
            subscribe_global_topics(tx.as_ref()).await;
            emit_connected_role_if_changed(tx.as_ref(), &last_role, &mail);
            let mut core =
                ClientCore::new("yunta-tui", env!("CARGO_PKG_VERSION"), RunViewSurface::Tui);

            if let Some(mut rx) = events_rx {
                let mut away = false;
                loop {
                    let heard = tokio::select! {
                        heard = rx.recv() => heard,
                        () = tokio::time::sleep(LOOKS_EVERY), if away => {
                            tx.reconnect().await;
                            continue;
                        }
                    };
                    match heard {
                        Ok(TransportEvent::Notification(notif)) => {
                            if forward_notification(
                                tx.as_ref(),
                                &mut core,
                                &questions,
                                &mail,
                                notif,
                            )
                            .await
                            {
                                resync_after_lag_inner(
                                    tx.as_ref(),
                                    &watched,
                                    &resync_needed,
                                    &disconnect_epoch,
                                    &resync_lock,
                                    &last_role,
                                    true,
                                    false,
                                    &questions,
                                    &mail,
                                )
                                .await;
                            }
                        }
                        Ok(TransportEvent::Lagged(_)) => {
                            resync_after_lag_inner(
                                tx.as_ref(),
                                &watched,
                                &resync_needed,
                                &disconnect_epoch,
                                &resync_lock,
                                &last_role,
                                true,
                                false,
                                &questions,
                                &mail,
                            )
                            .await;
                        }
                        Ok(TransportEvent::Disconnected(reason)) => {
                            away = true;
                            disconnect_epoch.fetch_add(1, Ordering::AcqRel);
                            resync_needed.store(true, Ordering::Release);
                            // best-effort: surface offline state cleanly if receiver is still live.
                            let _ = mail.send(News::ConnectionChanged {
                                connected: false,
                                resyncing: false,
                                detail: Some(reason),
                            });
                        }
                        Ok(TransportEvent::Reconnected) => {
                            away = false;
                            subscribe_global_topics(tx.as_ref()).await;
                            emit_connected_role_if_changed(tx.as_ref(), &last_role, &mail);
                            resubscribe_watched_run(tx.as_ref(), &watched).await;
                            resync_after_lag_inner(
                                tx.as_ref(),
                                &watched,
                                &resync_needed,
                                &disconnect_epoch,
                                &resync_lock,
                                &last_role,
                                true,
                                false,
                                &questions,
                                &mail,
                            )
                            .await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            resync_after_lag_inner(
                                tx.as_ref(),
                                &watched,
                                &resync_needed,
                                &disconnect_epoch,
                                &resync_lock,
                                &last_role,
                                true,
                                false,
                                &questions,
                                &mail,
                            )
                            .await;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            disconnect_epoch.fetch_add(1, Ordering::AcqRel);
                            resync_needed.store(true, Ordering::Release);
                            // best-effort: surface offline state cleanly if receiver is still live.
                            let _ = mail.send(News::ConnectionChanged {
                                connected: false,
                                resyncing: false,
                                detail: Some("Live daemon stream closed.".to_string()),
                            });
                            break;
                        }
                    }
                }
            } else if let Some(mut rx) = notif_rx {
                loop {
                    match rx.recv().await {
                        Ok(notif) => {
                            if forward_notification(
                                tx.as_ref(),
                                &mut core,
                                &questions,
                                &mail,
                                notif,
                            )
                            .await
                            {
                                resync_after_lag_inner(
                                    tx.as_ref(),
                                    &watched,
                                    &resync_needed,
                                    &disconnect_epoch,
                                    &resync_lock,
                                    &last_role,
                                    true,
                                    false,
                                    &questions,
                                    &mail,
                                )
                                .await;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            resync_after_lag_inner(
                                tx.as_ref(),
                                &watched,
                                &resync_needed,
                                &disconnect_epoch,
                                &resync_lock,
                                &last_role,
                                true,
                                false,
                                &questions,
                                &mail,
                            )
                            .await;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            disconnect_epoch.fetch_add(1, Ordering::AcqRel);
                            resync_needed.store(true, Ordering::Release);
                            // best-effort: surface offline state cleanly if receiver is still live.
                            let _ = mail.send(News::ConnectionChanged {
                                connected: false,
                                resyncing: false,
                                detail: Some("Live daemon stream closed.".to_string()),
                            });
                            break;
                        }
                    }
                }
            }
        });
    }

    fn watch_run_topics(&self, run_id: String, since_revision: Option<u64>) {
        // best-effort: actor channel stays open while performer lives.
        let _ = self.watch_tx.send(WatchRequest {
            run_id,
            since_revision,
        });
    }

    /// Executes `effect` asynchronously on the performer's runtime, delivering
    /// the resulting [`News`] into `news_tx`.
    pub fn dispatch_effect(&self, effect: Effect, news_tx: &mpsc::UnboundedSender<News>) {
        self.ensure_subscription_pump(news_tx);
        if let Some(run_id) = effect.target_run_id() {
            self.watch_run_topics(run_id.as_str().to_string(), None);
        }
        if matches!(
            effect,
            Effect::ListRuns { all: true } | Effect::GetDaemonStatus
        ) && self.resync_needed.load(Ordering::Acquire)
        {
            let tx = Arc::clone(&self.transport);
            let watched = Arc::clone(&self.watched_run);
            let resync_needed = Arc::clone(&self.resync_needed);
            let disconnect_epoch = Arc::clone(&self.disconnect_epoch);
            let resync_lock = Arc::clone(&self.resync_lock);
            let last_role = Arc::clone(&self.last_emitted_role);
            let questions = self.questions.clone();
            let mail = news_tx.clone();
            self.runtime.spawn(async move {
                resync_after_lag_inner(
                    tx.as_ref(),
                    &watched,
                    &resync_needed,
                    &disconnect_epoch,
                    &resync_lock,
                    &last_role,
                    false,
                    true,
                    &questions,
                    &mail,
                )
                .await;
            });
            return;
        }
        let waits = matches!(&effect, Effect::Run { call, .. } if call.waits());
        let tx = Arc::clone(&self.transport);
        let last_role = Arc::clone(&self.last_emitted_role);
        let question = self.questions.asks();
        let mail = news_tx.clone();
        let task = self.runtime.spawn(async move {
            let news = execute_effect(tx.as_ref(), effect).await;
            emit_connected_role_if_changed(tx.as_ref(), &last_role, &mail);
            question.answered(&mail, news);
        });
        if waits {
            if let Ok(mut held) = self.chat_wait.lock() {
                if let Some(before) = held.replace(task.abort_handle()) {
                    before.abort();
                }
            }
        }
    }

    /// Dispatches a batch of effects in order.
    pub fn dispatch_all(&self, effects: Vec<Effect>, news_tx: &mpsc::UnboundedSender<News>) {
        for effect in effects {
            self.dispatch_effect(effect, news_tx);
        }
    }
}

async fn subscribe_global_topics(tx: &dyn TuiTransport) {
    // best-effort: transports without live push or offline targets still function.
    let _ = tx.subscribe("runs", None).await;
    // best-effort: subscribe to decision updates if supported by transport.
    let _ = tx.subscribe("decisions", None).await;
    // best-effort: subscribe to merge queue updates if supported by transport.
    let _ = tx.subscribe("merge_queue", None).await;
    // best-effort: subscribe to initiative updates if supported by transport.
    let _ = tx.subscribe("initiatives", None).await;
}

async fn resubscribe_watched_run(tx: &dyn TuiTransport, watched_run: &Arc<Mutex<Option<String>>>) {
    let watched = watched_run.lock().ok().and_then(|g| g.clone());
    if let Some(run_id) = watched {
        // best-effort: re-attach per-run live topic after reconnect.
        let _ = tx.subscribe(&format!("run:{run_id}"), None).await;
        // best-effort: re-attach per-run voice stream after reconnect.
        let _ = tx.subscribe(&format!("run:{run_id}/voice"), None).await;
    }
}

fn emit_connected_role_if_changed(
    tx: &dyn TuiTransport,
    last_role: &Arc<Mutex<Option<Role>>>,
    mail: &mpsc::UnboundedSender<News>,
) {
    let current = tx.connected_role();
    if let Ok(mut guard) = last_role.lock() {
        if *guard != current {
            *guard = current;
            // best-effort: deliver negotiated RBAC role to UI state machine.
            let _ = mail.send(News::ConnectedRole(current));
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn resync_after_lag(
    tx: &dyn TuiTransport,
    watched_run: &Arc<Mutex<Option<String>>>,
    resync_needed: &Arc<AtomicBool>,
    disconnect_epoch: &Arc<AtomicU64>,
    resync_lock: &Arc<tokio::sync::Mutex<()>>,
    last_role: &Arc<Mutex<Option<Role>>>,
    emit_connected_progress: bool,
    mail: &mpsc::UnboundedSender<News>,
) {
    resync_after_lag_inner(
        tx,
        watched_run,
        resync_needed,
        disconnect_epoch,
        resync_lock,
        last_role,
        emit_connected_progress,
        false,
        &Questions::default(),
        mail,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn resync_after_lag_inner(
    tx: &dyn TuiTransport,
    watched_run: &Arc<Mutex<Option<String>>>,
    resync_needed: &Arc<AtomicBool>,
    disconnect_epoch: &Arc<AtomicU64>,
    resync_lock: &Arc<tokio::sync::Mutex<()>>,
    last_role: &Arc<Mutex<Option<Role>>>,
    emit_connected_progress: bool,
    only_if_needed: bool,
    questions: &Questions,
    mail: &mpsc::UnboundedSender<News>,
) {
    let _serial_guard = resync_lock.lock().await;
    if only_if_needed && !resync_needed.load(Ordering::Acquire) {
        return;
    }
    let start_epoch = disconnect_epoch.load(Ordering::Acquire);
    resync_needed.store(true, Ordering::Release);
    if emit_connected_progress {
        if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
            return;
        }
        // best-effort: notify UI that a resync snapshot is in progress.
        let _ = mail.send(News::ConnectionChanged {
            connected: true,
            resyncing: true,
            detail: Some("Event stream lagged; resyncing snapshots.".to_string()),
        });
    }

    // Re-attach global and watched-run topics so lag recovery or initially failed
    // subscriptions are restored before fetching fresh snapshots.
    subscribe_global_topics(tx).await;
    resubscribe_watched_run(tx, watched_run).await;

    // Check live `daemon.status` first so Maintenance Mode stays cleanly Connected
    // and refreshes only `migration.plan` instead of hammering blocked run queries.
    if let Ok(val) = tx.invoke(Method::DaemonStatus, json!({})).await {
        if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
            resync_needed.store(true, Ordering::Release);
            return;
        }
        emit_connected_role_if_changed(tx, last_role, mail);
        if let Ok(status) = serde_json::from_value::<DaemonStatusView>(val) {
            let in_maintenance = status.maintenance_reason.is_some();
            // best-effort: refresh live daemon status and maintenance_reason.
            let _ = mail.send(News::DaemonStatus(status));
            if in_maintenance {
                let plan_news = execute_effect(tx, Effect::LoadMigrationPlan).await;
                if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                    resync_needed.store(true, Ordering::Release);
                    return;
                }
                let plan_ok = matches!(plan_news, News::MigrationPlanLoaded(_));
                // best-effort: deliver refreshed migration plan while in Maintenance Mode.
                let _ = mail.send(plan_news);
                if plan_ok {
                    resync_needed.store(false, Ordering::Release);
                    // best-effort: stay connected and clear resyncing guard during Maintenance Mode.
                    let _ = mail.send(News::ConnectionChanged {
                        connected: true,
                        resyncing: false,
                        detail: None,
                    });
                } else {
                    resync_needed.store(true, Ordering::Release);
                    // best-effort: keep resyncing active when migration plan refresh failed.
                    let _ = mail.send(News::ConnectionChanged {
                        connected: true,
                        resyncing: true,
                        detail: Some(RESYNC_INCOMPLETE.to_string()),
                    });
                }
                return;
            }
        }
    }

    let question = questions.asks();
    match tx.invoke(Method::RunList, json!({ "all": true })).await {
        Ok(val) => {
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            emit_connected_role_if_changed(tx, last_role, mail);
            let news = Effect::ListRuns { all: true }.decode_response(val);
            let unreadable = matches!(news, News::Error(_));
            question.answered(mail, news);
            if unreadable {
                resync_needed.store(true, Ordering::Release);
                return;
            }
        }
        Err(err)
            if err.code == ErrorCode::Unavailable
                && err.rule.as_deref() == Some("migration_required") =>
        {
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            emit_connected_role_if_changed(tx, last_role, mail);
            let status_news = execute_effect(tx, Effect::GetDaemonStatus).await;
            let plan_news = execute_effect(tx, Effect::LoadMigrationPlan).await;
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            let plan_ok = matches!(plan_news, News::MigrationPlanLoaded(_));
            // best-effort: deliver maintenance status and plan cleanly without dropping connection.
            let _ = mail.send(status_news);
            // best-effort: deliver maintenance plan cleanly without dropping connection.
            let _ = mail.send(plan_news);
            if plan_ok {
                resync_needed.store(false, Ordering::Release);
                // best-effort: stay connected in Maintenance Mode.
                let _ = mail.send(News::ConnectionChanged {
                    connected: true,
                    resyncing: false,
                    detail: None,
                });
            } else {
                resync_needed.store(true, Ordering::Release);
                // best-effort: keep resyncing active when migration plan refresh failed.
                let _ = mail.send(News::ConnectionChanged {
                    connected: true,
                    resyncing: true,
                    detail: Some(RESYNC_INCOMPLETE.to_string()),
                });
            }
            return;
        }
        Err(err) => {
            resync_needed.store(true, Ordering::Release);
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                return;
            }
            // Clear resyncing and surface offline/error status rather than sticking forever,
            // while keeping `resync_needed` true so pressing `r` once back online retries resync.
            // best-effort: receiver may close during shutdown.
            let _ = mail.send(News::ConnectionChanged {
                connected: false,
                resyncing: false,
                detail: Some(yunta_render::views::present_error(&err).problem),
            });
            // best-effort: receiver may close during shutdown.
            let _ = mail.send(News::Error(err));
            return;
        }
    }

    let mut all_ok = true;
    let question = questions.asks();
    match tx.invoke(Method::MergeQueueStatus, json!({})).await {
        Ok(val) => {
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            let news = Effect::GetMergeQueueStatus.decode_response(val);
            if matches!(news, News::Error(_)) {
                all_ok = false;
            }
            question.answered(mail, news);
        }
        Err(err) => {
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            all_ok = false;
            // best-effort: surface merge queue refresh failure while keeping resyncing active.
            let _ = mail.send(News::Error(err));
        }
    }

    let question = questions.asks();
    match tx.invoke(Method::InitiativeList, json!({})).await {
        Ok(val) => {
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            let news = Effect::ListInitiatives.decode_response(val);
            if matches!(news, News::Error(_)) {
                all_ok = false;
            }
            question.answered(mail, news);
        }
        Err(err) => {
            if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                resync_needed.store(true, Ordering::Release);
                return;
            }
            if !matches!(err.code, ErrorCode::Forbidden | ErrorCode::NotFound) {
                all_ok = false;
                // best-effort: surface initiative refresh failure while keeping resyncing active.
                let _ = mail.send(News::Error(err));
            }
        }
    }

    let watched = watched_run.lock().ok().and_then(|g| g.clone());
    if let Some(run_id_str) = watched {
        let question = questions.asks();
        match tx
            .invoke(Method::RunGet, json!({ "run_id": run_id_str }))
            .await
        {
            Ok(val) => {
                if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                    resync_needed.store(true, Ordering::Release);
                    return;
                }
                match serde_json::from_value::<RunView>(val) {
                    Ok(run) => question.answered(mail, News::RunUpdated(run)),
                    Err(_err) => {
                        all_ok = false;
                        // best-effort: report decode failure and keep resyncing active.
                        let _ = mail.send(News::Error(
                            ProtocolError::new(
                                ErrorCode::Internal,
                                Some("decode_response"),
                                "Could not read the watched run while resyncing.",
                            )
                            .with_fix("Press r to refresh."),
                        ));
                    }
                }
            }
            Err(err) => {
                if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
                    resync_needed.store(true, Ordering::Release);
                    return;
                }
                // Missing/deleted run does not stall resync; transport or server errors do.
                if err.code != ErrorCode::NotFound {
                    all_ok = false;
                    // best-effort: report watched run refresh failure and keep resyncing active.
                    let _ = mail.send(News::Error(err));
                }
            }
        }
    }

    if disconnect_epoch.load(Ordering::Acquire) != start_epoch {
        resync_needed.store(true, Ordering::Release);
        return;
    }

    // Clear `resyncing` ONLY AFTER run list, merge queue, and watched run refresh calls have ALL
    // succeeded and been enqueued on the ordered FIFO channel. The window of a run reads its
    // thread, its decisions and its talk again when it hears so.
    if all_ok {
        resync_needed.store(false, Ordering::Release);
        // best-effort: receiver may close during shutdown.
        let _ = mail.send(News::ConnectionChanged {
            connected: true,
            resyncing: false,
            detail: None,
        });
    } else {
        resync_needed.store(true, Ordering::Release);
        // best-effort: keep resyncing active so confirmation stays blocked until refresh succeeds.
        let _ = mail.send(News::ConnectionChanged {
            connected: true,
            resyncing: true,
            detail: Some(RESYNC_INCOMPLETE.to_string()),
        });
    }
}

/// Forwards one push notification; returns `true` when the server signaled `ResyncRequired`
/// and the caller should run full `resync_after_lag`.
async fn forward_notification(
    transport: &dyn TuiTransport,
    core: &mut ClientCore,
    questions: &Questions,
    news_tx: &mpsc::UnboundedSender<News>,
    notif: RpcNotification,
) -> bool {
    let Some(outcome) = decode_push_notification(core, notif) else {
        return false;
    };
    match outcome {
        PushOutcome::Deliver(news) => {
            questions.tells(news_tx, *news);
            false
        }
        PushOutcome::RefreshRun { run_id, fallback } => {
            let read = transport.invoke(Method::RunGet, json!({ "run_id": run_id.as_str() }));
            let read = read.await;
            // It was deleted since, which the daemon tells by itself.
            if (read.as_ref()).is_err_and(|error| error.code == ErrorCode::NotFound) {
                return false;
            }
            let read = read.ok();
            let run = match read.and_then(|v| serde_json::from_value::<RunView>(v).ok()) {
                Some(fresh) => {
                    // best-effort: refresh revision baseline after recovery snapshot.
                    let _ = core.record_revision(fresh.id.as_str(), fresh.revision);
                    fresh
                }
                None => *fallback,
            };
            questions.tells(news_tx, News::RunUpdated(run));
            false
        }
        PushOutcome::ResyncAll => true,
    }
}

async fn fetch_run_revision(
    transport: &dyn TuiTransport,
    run_id: &yunta_domain::id::RunId,
) -> Option<u64> {
    transport
        .invoke(Method::RunGet, json!({ "run_id": run_id.as_str() }))
        .await
        .ok()
        .and_then(|v| serde_json::from_value::<RunView>(v).ok())
        .map(|r| r.revision)
}

/// Maximum snapshot-consistency retries when reading a workflow's map alongside its run revision.
const MAX_SNAPSHOT_ATTEMPTS: usize = 2;

/// Executes one [`Effect`] asynchronously against `transport` and decodes its
/// protocol response into [`News`].
pub async fn execute_effect(transport: &dyn TuiTransport, effect: Effect) -> News {
    // Snapshot-bound revision fetches guarantee out-of-order replies can never be stamped
    // with a newer run revision than the payload they actually contain.
    if let Effect::GetWorkflowGraph { run_id: rid, .. } = &effect {
        let params = effect.to_rpc_params();
        let mut last_graph: Option<(yunta_protocol::views::WorkflowGraphView, Option<u64>)> = None;
        for _ in 0..MAX_SNAPSHOT_ATTEMPTS {
            let rev_before = fetch_run_revision(transport, rid).await;
            let val = match transport
                .invoke(Method::WorkflowGraph, params.clone())
                .await
            {
                Ok(v) => v,
                Err(err) => return News::Error(err),
            };
            let graph: yunta_protocol::views::WorkflowGraphView = match serde_json::from_value(val)
            {
                Ok(g) => g,
                Err(_err) => {
                    return News::Error(
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("decode_response"),
                            "Could not read the workflow graph from the daemon.",
                        )
                        .with_fix("Press r to reload."),
                    );
                }
            };
            let rev_after = fetch_run_revision(transport, rid).await;
            if rev_before.is_some() && rev_before == rev_after {
                return News::WorkflowGraphLoaded {
                    run_id: rid.clone(),
                    graph,
                    revision: rev_before,
                };
            }
            // Fail closed when revision moved mid-read: never stamp an unbracketed
            // revision into `run_graph_revisions`.
            last_graph = Some((graph, None));
        }
        if let Some((graph, revision)) = last_graph {
            return News::WorkflowGraphLoaded {
                run_id: rid.clone(),
                graph,
                revision,
            };
        }
    }

    let method = effect.method();
    let params = effect.to_rpc_params();
    match transport.invoke(method, params).await {
        Ok(val) => effect.decode_response(val),
        Err(err) => match (&effect, err.code) {
            (Effect::Settings(call), _) => News::Settings {
                call: call.clone(),
                answer: Err(err),
            },
            (
                Effect::PreviewSettings {
                    scope, generation, ..
                },
                _,
            ) => News::SettingsPreviewed {
                scope: *scope,
                generation: *generation,
                result: Err(err),
            },
            (
                Effect::RunPreflight {
                    screen, question, ..
                },
                _,
            ) => News::PreflightFailed {
                screen: screen.clone(),
                question: *question,
                error: err,
            },
            (Effect::StartRun { screen, .. }, _) => News::StartRunFailed {
                screen: screen.clone(),
                error: err,
            },
            (Effect::Run { run_id, call }, _) => News::RunAnswered {
                run_id: run_id.clone(),
                call: call.clone(),
                answer: Err(err),
            },
            (Effect::ReadWorkflowUsage { screen, params }, _) => News::WorkflowUsageRead {
                screen: screen.clone(),
                workflow: params.workflow.clone(),
                answer: Err(err),
            },
            (Effect::PreviewProjectInit { project }, _) => News::ProjectInitFailed {
                project: project.clone(),
                dry_run: true,
                error: err,
            },
            (Effect::InitProject { project }, _) => News::ProjectInitFailed {
                project: project.clone(),
                dry_run: false,
                error: err,
            },
            (Effect::LoadMigrationPlan | Effect::ApplyMigrations { .. }, _) => {
                News::MigrationFailed(err)
            }
            (Effect::GetProviderModels { refresh }, _) => News::ProviderModelsFailed {
                refresh: *refresh,
                error: err,
            },
            (Effect::GetProviderQuotas { refresh }, _) => News::ProviderQuotasRead {
                refresh: *refresh,
                answer: Err(err),
            },
            (Effect::GetProviderPrices { refresh }, _) => News::ProviderPricesRead {
                refresh: *refresh,
                answer: Err(err),
            },
            (Effect::ProbeProvider { provider, .. }, _) => News::ProviderProbeFailed {
                provider: provider.clone(),
                error: err,
            },
            (Effect::GetMetricsSummary, ErrorCode::Forbidden | ErrorCode::Refused) => {
                News::MetricsPolicyDisabled(yunta_render::views::present_error(&err).inline_text())
            }
            (Effect::SaveWorkflow { name, .. }, ErrorCode::Conflict) => {
                News::WorkflowSaveConflict {
                    name: name.clone(),
                    message: yunta_render::views::present_error(&err).problem,
                }
            }
            (Effect::SaveConfig { scope, .. }, ErrorCode::Conflict) => News::ConfigSaveConflict {
                scope: *scope,
                message: yunta_render::views::present_error(&err).problem,
            },
            (Effect::CheckWorkflow { name, .. } | Effect::SaveWorkflow { name, .. }, _) => {
                News::EditorSaveFailed {
                    label: format!("{name}.yaml"),
                    scope: None,
                    error: err,
                }
            }
            (Effect::PreviewGrant { run_id, .. }, _) => News::GrantPreviewed {
                run_id: run_id.clone(),
                answer: Err(err),
            },
            (
                Effect::StopRun { run_id }
                | Effect::ResumeRun { run_id }
                | Effect::GrantRun { run_id, .. }
                | Effect::CloseRun { run_id }
                | Effect::SyncRun { run_id }
                | Effect::DeleteRun { run_id, .. },
                _,
            ) => News::RunRefused {
                run_id: run_id.clone(),
                error: err,
            },
            (Effect::ListPacks { global: true }, ErrorCode::Forbidden)
                if err.rule.as_deref() == Some("remote_person_pack_forbidden") =>
            {
                News::PacksLoaded {
                    global: true,
                    packs: Vec::new(),
                }
            }
            (Effect::CheckConfig { scope, .. } | Effect::SaveConfig { scope, .. }, _) => {
                News::EditorSaveFailed {
                    label: format!("{}.config.yaml", scope.as_str()),
                    scope: Some(*scope),
                    error: err,
                }
            }
            _ => News::Error(err),
        },
    }
}

/// Runs [`TuiApp`] full-screen in the terminal starting on `InitialView::Inbox`.
pub fn run_tui<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
) -> Result<TuiExit, TuiError> {
    run_tui_with_initial_view(transport, runtime, color, InitialView::Inbox)
}

/// Runs [`TuiApp`] full-screen in the terminal starting on `initial` (`Runs`, `Run`, or `Decide`).
pub fn run_tui_with_initial_view<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
    initial: InitialView,
) -> Result<TuiExit, TuiError> {
    run_tui_with_options(transport, runtime, color, None, initial)
}

/// Runs [`TuiApp`] full-screen with an optional explicit glyph-set override (`--glyphs`).
pub fn run_tui_with_options<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
    glyph_override: Option<surco_term::GlyphSet>,
    initial: InitialView,
) -> Result<TuiExit, TuiError> {
    let mut theme = TuiTheme::detect(color);
    if let Some(g) = glyph_override {
        theme.glyphs = g;
    }
    let options = RawOptions::default()
        .alt_screen(true)
        .bracketed_paste(true)
        .focus_events(true);
    let mut raw = RawTerminal::enter(options)?;
    // best-effort: window title update is cosmetic if unsupported by host terminal.
    let _ = raw.set_title(Some("yunta"));

    let (tty_tx, tty_rx) = mpsc::unbounded_channel::<TtyEvent>();
    let reader = Reader::spawn_into(move |ev| {
        // best-effort: event loop may have exited while reader is shutting down.
        let _ = tty_tx.send(ev);
    })?;

    let backend = SurcoTtyBackend::new(&mut raw, theme.depth);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(err) => {
            reader.shutdown();
            return Err(TuiError::Io(err));
        }
    };
    let size = match terminal.size() {
        Ok(size) => size,
        Err(err) => {
            reader.shutdown();
            drop(terminal);
            drop(raw);
            return Err(TuiError::Io(err));
        }
    };

    let mut app = TuiApp::with_initial_view(initial);
    app.now = clock();
    app.practice = transport.practice_root();
    if let Some(label) = transport.target_label() {
        let trimmed = label.trim();
        if !trimmed.is_empty() {
            app.target_label = trimmed.to_string();
        }
    }
    app.on_resize(size.width, size.height);

    let performer = DaemonPerformer::new(transport, runtime.clone());
    let (news_tx, news_rx) = mpsc::unbounded_channel::<News>();
    performer.ensure_subscription_pump(&news_tx);
    let boot = app.bootstrap();
    performer.dispatch_all(boot, &news_tx);

    let result = match terminal.draw(|frame| render_frame(frame, &mut app, &theme)) {
        Ok(_) => runtime.block_on(event_loop(
            &mut terminal,
            &reader,
            &mut app,
            &theme,
            &performer,
            &news_tx,
            tty_rx,
            news_rx,
        )),
        Err(err) => Err(TuiError::Io(err)),
    };

    reader.shutdown();
    drop(terminal);
    drop(raw);
    result
}

#[allow(clippy::too_many_arguments)]
async fn event_loop<T: TuiTransport + 'static>(
    terminal: &mut Terminal<SurcoTtyBackend<&mut RawTerminal>>,
    reader: &Reader,
    app: &mut TuiApp,
    theme: &TuiTheme,
    performer: &DaemonPerformer<T>,
    news_tx: &mpsc::UnboundedSender<News>,
    mut tty_rx: mpsc::UnboundedReceiver<TtyEvent>,
    mut news_rx: mpsc::UnboundedReceiver<News>,
) -> Result<TuiExit, TuiError> {
    // True throttle deadline: stays fixed across back-to-back daemon pushes so
    // sustained live voice/run traffic still repaints at least every 60 ms.
    let mut pending_redraw_deadline: Option<tokio::time::Instant> = None;
    let mut maintenance_poll_deadline: Option<tokio::time::Instant> = None;
    let mut tick_deadline: Option<tokio::time::Instant> = None;
    let mut last_enter_at: Option<Instant> = None;
    let coalesce = Duration::from_millis(PUSH_REDRAW_COALESCE_MS);
    let maint_poll = Duration::from_millis(MAINTENANCE_POLL_INTERVAL_MS);
    let repeat_guard = Duration::from_millis(ENTER_REPEAT_GUARD_MS);

    loop {
        if app.is_in_maintenance() && app.connection.connected {
            maintenance_poll_deadline
                .get_or_insert_with(|| tokio::time::Instant::now() + maint_poll);
        } else {
            maintenance_poll_deadline = None;
        }
        // A deadline already set stays: a run that keeps talking does not put the clock off.
        let ticks_at = (app.next_tick()).map(|left| tokio::time::Instant::now() + left);
        tick_deadline = ticks_at.map(|at| tick_deadline.map_or(at, |held| held.min(at)));
        let deadlines = [
            pending_redraw_deadline,
            maintenance_poll_deadline,
            tick_deadline,
        ];
        let next = deadlines.into_iter().flatten().min();
        // The arm below runs only when there is a deadline, so this fallback is never waited for.
        let wakes_at = next.unwrap_or_else(tokio::time::Instant::now);

        tokio::select! {
            biased;
            maybe_tty = tty_rx.recv() => {
                let Some(ev) = maybe_tty else {
                    return Ok(TuiExit::Normal);
                };
                app.now = clock();
                if let Some(exit) = handle_tty_event(
                    ev, terminal, reader, app, performer, news_tx, &mut last_enter_at, repeat_guard
                )? {
                    return Ok(exit);
                }
                pending_redraw_deadline = None;
                terminal.draw(|frame| render_frame(frame, app, theme))?;
            }
            () = tokio::time::sleep_until(wakes_at), if next.is_some() => {
                let now = tokio::time::Instant::now();
                let ticks = tick_deadline.is_some_and(|at| at <= now);
                if ticks {
                    tick_deadline = None;
                    app.now = clock();
                    let effects = app.tick();
                    performer.dispatch_all(effects, news_tx);
                }
                if ticks || pending_redraw_deadline.is_some_and(|d| d <= now) {
                    pending_redraw_deadline = None;
                    terminal.draw(|frame| render_frame(frame, app, theme))?;
                }
                if maintenance_poll_deadline.is_some_and(|d| d <= now) {
                    maintenance_poll_deadline = Some(now + maint_poll);
                    performer.dispatch_all(
                        vec![Effect::GetDaemonStatus, Effect::LoadMigrationPlan],
                        news_tx,
                    );
                }
            }
            maybe_news = news_rx.recv() => {
                if let Some(news) = maybe_news {
                    app.now = clock();
                    let follow_up = app.apply_news(news);
                    performer.dispatch_all(follow_up, news_tx);
                    if run_pending_editor(terminal, reader, app, performer, news_tx)? {
                        pending_redraw_deadline = None;
                        terminal.draw(|frame| render_frame(frame, app, theme))?;
                    } else {
                        pending_redraw_deadline
                            .get_or_insert_with(|| tokio::time::Instant::now() + coalesce);
                    }
                }
            }
        }
    }
}

/// The time of this machine, which is the daemon's when it runs here.
fn clock() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    let ms = since.map_or(0, |since| since.as_millis());
    Timestamp::from_millis(i64::try_from(ms).unwrap_or(i64::MAX))
}

#[allow(clippy::too_many_arguments)]
fn handle_tty_event<T: TuiTransport + 'static>(
    ev: TtyEvent,
    terminal: &mut Terminal<SurcoTtyBackend<&mut RawTerminal>>,
    reader: &Reader,
    app: &mut TuiApp,
    performer: &DaemonPerformer<T>,
    news_tx: &mpsc::UnboundedSender<News>,
    last_enter_at: &mut Option<Instant>,
    repeat_guard: Duration,
) -> Result<Option<TuiExit>, TuiError> {
    match ev {
        TtyEvent::Key(key) => {
            let now = Instant::now();
            let is_repeat = if key.code == KeyCode::Enter {
                let rep = last_enter_at.is_some_and(|prev| now.duration_since(prev) < repeat_guard);
                *last_enter_at = Some(now);
                rep
            } else {
                *last_enter_at = None;
                false
            };
            let outcome = app.handle_key(key, is_repeat);
            performer.dispatch_all(outcome.effects, news_tx);
            if let Some(foreground) = outcome.foreground {
                run_in_the_foreground(foreground, terminal, reader, app, performer, news_tx)?;
                return Ok(None);
            }
            let ran_editor = run_pending_editor(terminal, reader, app, performer, news_tx)?;
            if ran_editor {
                return Ok(None);
            }
            Ok(outcome.exit)
        }
        TtyEvent::Paste(raw) => {
            let outcome = app.handle_paste(&raw);
            performer.dispatch_all(outcome.effects, news_tx);
            Ok(outcome.exit)
        }
        TtyEvent::Mouse(mouse) => {
            let outcome = app.handle_mouse(mouse);
            performer.dispatch_all(outcome.effects, news_tx);
            Ok(outcome.exit)
        }
        TtyEvent::Resize(cols, rows) => {
            app.on_resize(cols, rows);
            Ok(None)
        }
        TtyEvent::FocusGained => {
            let effects = app.on_focus(true);
            performer.dispatch_all(effects, news_tx);
            Ok(None)
        }
        TtyEvent::FocusLost => {
            let effects = app.on_focus(false);
            performer.dispatch_all(effects, news_tx);
            Ok(None)
        }
        TtyEvent::Suspend => {
            app.on_suspend();
            suspend_and_recover(terminal, reader, app)?;
            Ok(None)
        }
        TtyEvent::Closed => Ok(Some(TuiExit::Normal)),
    }
}

/// Does what only the program in the terminal can: hand the terminal over, and reach the disk and
/// the clipboard.
fn run_in_the_foreground<T: TuiTransport + 'static>(
    foreground: Foreground,
    terminal: &mut Terminal<SurcoTtyBackend<&mut RawTerminal>>,
    reader: &Reader,
    app: &mut TuiApp,
    performer: &DaemonPerformer<T>,
    news_tx: &mpsc::UnboundedSender<News>,
) -> Result<(), TuiError> {
    match foreground {
        Foreground::Suspend => suspend_and_recover(terminal, reader, app)?,
        Foreground::StartPractice => {
            if let Some(root) = app.practice.take() {
                let transport = Arc::clone(&performer.transport);
                let tx = news_tx.clone();
                performer.runtime.spawn(async move {
                    let result = transport.start_practice(root.clone()).await;
                    // best-effort: the user may leave while the local example starts.
                    let _ = tx.send(News::PracticeCompleted {
                        root,
                        result,
                        next_root: transport.practice_root(),
                    });
                });
            }
        }
        Foreground::EditText(text) => {
            let edited = with_the_terminal_released(terminal, reader, app, || edit_text(&text))?;
            let effects = app.text_of_the_run_edited(edited);
            performer.dispatch_all(effects, news_tx);
        }
        Foreground::OpenFile { path, line } => {
            let open = || open_file(&path, line);
            if let Err(error) = with_the_terminal_released(terminal, reader, app, open)? {
                app.tell_the_shown_run(error);
            }
        }
        Foreground::Copy(words) => {
            terminal.backend_mut().sink_mut().copy_clipboard(&words)?;
        }
        Foreground::Save { name, contents } => {
            app.tell_the_shown_run(save_here(&name, &contents));
        }
    }
    Ok(())
}

/// Runs `program` with the terminal as it was before this one took it, and paints everything
/// again after it.
fn with_the_terminal_released<R>(
    terminal: &mut Terminal<SurcoTtyBackend<&mut RawTerminal>>,
    reader: &Reader,
    app: &mut TuiApp,
    program: impl FnOnce() -> R,
) -> Result<R, TuiError> {
    let sink = terminal.backend_mut().sink_mut();
    let result = sink.with_released_terminal(Some(reader), program)?;
    if let Ok(sz) = terminal.size() {
        app.on_resize(sz.width, sz.height);
    }
    terminal.clear()?;
    Ok(result)
}

/// Writes a new file in the folder the terminal was opened in, and says where it is or why it is
/// not there. A file with this name is somebody's, and stays.
fn save_here(name: &str, contents: &str) -> String {
    let written = File::create_new(name).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        file.write_all(b"\n")
    });
    match written {
        Ok(()) => format!("Saved in {name}."),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            format!("{name} is already in this folder. Move it, then save again.")
        }
        Err(error) => format!(
            "Could not save {name} in this folder: {}. Check folder permissions and disk space.",
            crate::editor::describe_io_error(&error)
        ),
    }
}

fn run_pending_editor<T: TuiTransport + 'static>(
    terminal: &mut Terminal<SurcoTtyBackend<&mut RawTerminal>>,
    reader: &Reader,
    app: &mut TuiApp,
    performer: &DaemonPerformer<T>,
    news_tx: &mpsc::UnboundedSender<News>,
) -> Result<bool, TuiError> {
    let Some(req) = app.take_pending_editor_request() else {
        return Ok(false);
    };
    let edit = || run_external_editor(&req);
    let outcome = with_the_terminal_released(terminal, reader, app, edit)?;
    let follow_up = app.apply_editor_outcome(outcome);
    performer.dispatch_all(follow_up, news_tx);
    Ok(true)
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn suspend_and_recover(
    terminal: &mut Terminal<SurcoTtyBackend<&mut RawTerminal>>,
    reader: &Reader,
    app: &mut TuiApp,
) -> Result<(), TuiError> {
    #[cfg(unix)]
    let res = terminal
        .backend_mut()
        .sink_mut()
        .with_released_terminal(Some(reader), || {
            // Use `raise(SIGTSTP)` (thread-directed `pthread_kill`/`tgkill`) rather than
            // process-directed `kill(getpid(), SIGTSTP)` so a multi-threaded Linux process
            // cannot return from the syscall and race into `reenter()` before `SIGTSTP`
            // stops all threads.
            nix::sys::signal::raise(nix::sys::signal::Signal::SIGTSTP).map_err(io::Error::from)
        })
        .and_then(|inner| inner);
    #[cfg(not(unix))]
    let res: io::Result<()> = Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "shell suspend is only supported on Unix terminals",
    ));

    match res {
        Ok(()) => {
            if let Ok(sz) = terminal.size() {
                app.on_resize(sz.width, sz.height);
            }
            terminal.clear()?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            app.notice = Some("Shell suspend unavailable on this terminal.".to_string());
            Ok(())
        }
        Err(err) => Err(TuiError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use yunta_domain::id::{Digest, RunId};
    use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueItemState, MergeQueueMode};
    use yunta_protocol::methods::MergeQueueStatusView;
    use yunta_protocol::views::{PullRequestView, RunChange, SubscriptionEvent, WorkflowGraphView};

    struct ScriptedTransport {
        mq_calls: AtomicUsize,
        fail_first_mq: bool,
        run_rev_calls: AtomicUsize,
        mutate_rev_on_second_read: bool,
        run_id: RunId,
    }

    impl TuiTransport for ScriptedTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async move {
                match method {
                    Method::RunList => Ok(json!({ "items": [], "next": null })),
                    Method::MergeQueueStatus => {
                        let n = self.mq_calls.fetch_add(1, Ordering::SeqCst);
                        if self.fail_first_mq && n == 0 {
                            Err(ProtocolError::new(
                                ErrorCode::Internal,
                                Some("merge_queue"),
                                "transient merge queue failure",
                            ))
                        } else {
                            let view = MergeQueueStatusView {
                                mode: MergeQueueMode::default(),
                                paused: false,
                                items: Vec::new(),
                            };
                            Ok(serde_json::to_value(view).expect("serialize merge queue view"))
                        }
                    }
                    Method::RunGet => {
                        let n = self.run_rev_calls.fetch_add(1, Ordering::SeqCst);
                        let rev = if self.mutate_rev_on_second_read && n % 2 == 1 {
                            2
                        } else {
                            1
                        };
                        let mut run = crate::state::seeded_app().runs[0].clone();
                        run.id = self.run_id.clone();
                        run.revision = rev;
                        Ok(serde_json::to_value(run).expect("serialize run view"))
                    }
                    Method::WorkflowGraph => {
                        let graph = WorkflowGraphView {
                            workflow: "gated".to_string(),
                            nodes: Vec::new(),
                            edges: Vec::new(),
                        };
                        Ok(serde_json::to_value(graph).expect("serialize graph view"))
                    }
                    _ => Err(ProtocolError::new(
                        ErrorCode::NotFound,
                        None,
                        "unexpected test method",
                    )),
                }
            })
        }
    }

    #[tokio::test]
    async fn resync_after_lag_keeps_resyncing_until_all_snapshots_succeed() {
        let tx = ScriptedTransport {
            mq_calls: AtomicUsize::new(0),
            fail_first_mq: true,
            run_rev_calls: AtomicUsize::new(0),
            mutate_rev_on_second_read: false,
            run_id: RunId::from_parts(1_700_000_000_000, 1),
        };
        let watched = Arc::new(Mutex::new(None));
        let resync_needed = Arc::new(AtomicBool::new(false));
        let disconnect_epoch = Arc::new(AtomicU64::new(0));
        let resync_lock = Arc::new(tokio::sync::Mutex::new(()));
        let last_role = Arc::new(Mutex::new(None));
        let (mail_tx, mut mail_rx) = mpsc::unbounded_channel();

        // First resync fails MergeQueueStatus -> resyncing MUST remain true.
        resync_after_lag(
            &tx,
            &watched,
            &resync_needed,
            &disconnect_epoch,
            &resync_lock,
            &last_role,
            true,
            &mail_tx,
        )
        .await;
        assert!(
            resync_needed.load(Ordering::Acquire),
            "resync_needed must stay true when MergeQueueStatus fails"
        );
        let mut last_conn = None;
        while let Ok(news) = mail_rx.try_recv() {
            if let News::ConnectionChanged {
                connected,
                resyncing,
                ..
            } = news
            {
                last_conn = Some((connected, resyncing));
            }
        }
        assert_eq!(last_conn, Some((true, true)));

        // Second resync succeeds on all calls -> resyncing clears to false.
        resync_after_lag(
            &tx,
            &watched,
            &resync_needed,
            &disconnect_epoch,
            &resync_lock,
            &last_role,
            false,
            &mail_tx,
        )
        .await;
        assert!(
            !resync_needed.load(Ordering::Acquire),
            "resync_needed must clear once all resync calls succeed"
        );
        while let Ok(news) = mail_rx.try_recv() {
            if let News::ConnectionChanged {
                connected,
                resyncing,
                ..
            } = news
            {
                last_conn = Some((connected, resyncing));
            }
        }
        assert_eq!(last_conn, Some((true, false)));
    }

    /// A daemon that went away and is there again at the third look for it.
    struct AwayTransport {
        daemon: ScriptedTransport,
        events: broadcast::Sender<TransportEvent>,
        looks: AtomicUsize,
    }

    impl TuiTransport for AwayTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
            self.daemon.invoke(method, params)
        }

        fn transport_events(&self) -> Option<broadcast::Receiver<TransportEvent>> {
            Some(self.events.subscribe())
        }

        fn reconnect(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {
                if self.looks.fetch_add(1, Ordering::SeqCst) == 2 {
                    self.events.send(TransportEvent::Reconnected).unwrap();
                }
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_terminal_looks_for_a_daemon_that_went_away_until_it_is_back() {
        let transport = Arc::new(AwayTransport {
            daemon: ScriptedTransport {
                mq_calls: AtomicUsize::new(0),
                fail_first_mq: false,
                run_rev_calls: AtomicUsize::new(0),
                mutate_rev_on_second_read: false,
                run_id: RunId::example(),
            },
            events: broadcast::channel(4).0,
            looks: AtomicUsize::new(0),
        });
        let performer =
            DaemonPerformer::new(Arc::clone(&transport), tokio::runtime::Handle::current());
        let (mail, mut news) = mpsc::unbounded_channel();
        performer.ensure_subscription_pump(&mail);
        let gone = TransportEvent::Disconnected("Local daemon socket closed.".to_string());
        transport.events.send(gone).unwrap();

        let mut stands = Vec::new();
        while stands.last() != Some(&(true, false)) {
            let told = tokio::time::timeout(LOOKS_EVERY * 10, news.recv()).await;
            if let News::ConnectionChanged {
                connected,
                resyncing,
                ..
            } = told.expect("the terminal is back").unwrap()
            {
                stands.push((connected, resyncing));
            }
        }
        assert_eq!(stands, [(false, false), (true, true), (true, false)]);

        tokio::time::advance(LOOKS_EVERY * 10).await;
        tokio::task::yield_now().await;
        let looks = transport.looks.load(Ordering::SeqCst);
        assert_eq!(looks, 3, "nobody looks for a daemon that is there");
    }

    #[tokio::test]
    async fn get_workflow_graph_brackets_run_revision_and_fails_closed_when_drifting() {
        let rid = RunId::from_parts(1_700_000_000_000, 2);
        let stable_tx = ScriptedTransport {
            mq_calls: AtomicUsize::new(0),
            fail_first_mq: false,
            run_rev_calls: AtomicUsize::new(0),
            mutate_rev_on_second_read: false,
            run_id: rid.clone(),
        };
        let stable_news = execute_effect(
            &stable_tx,
            Effect::GetWorkflowGraph {
                workflow: "gated".into(),
                run_id: rid.clone(),
            },
        )
        .await;
        assert!(matches!(
            stable_news,
            News::WorkflowGraphLoaded {
                revision: Some(1),
                ..
            }
        ));

        let drifting_tx = ScriptedTransport {
            mq_calls: AtomicUsize::new(0),
            fail_first_mq: false,
            run_rev_calls: AtomicUsize::new(0),
            mutate_rev_on_second_read: true,
            run_id: rid.clone(),
        };
        let drifting_news = execute_effect(
            &drifting_tx,
            Effect::GetWorkflowGraph {
                workflow: "gated".into(),
                run_id: rid,
            },
        )
        .await;
        assert!(matches!(
            drifting_news,
            News::WorkflowGraphLoaded { revision: None, .. }
        ));
    }

    /// A daemon that answers each question when the test says.
    struct SlowToAnswer {
        told: broadcast::Sender<RpcNotification>,
        answers: tokio::sync::Mutex<mpsc::UnboundedReceiver<Result<Value, ProtocolError>>>,
    }

    impl TuiTransport for SlowToAnswer {
        fn invoke<'a>(
            &'a self,
            _method: Method,
            _params: Value,
        ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async move { self.answers.lock().await.recv().await.unwrap() })
        }

        fn notifications(&self) -> Option<broadcast::Receiver<RpcNotification>> {
            Some(self.told.subscribe())
        }
    }

    /// What the daemon tells once `run` changed.
    fn changed(run: &RunView) -> SubscriptionEvent {
        SubscriptionEvent::RunChanged {
            topic: "runs".into(),
            change: Box::new(RunChange {
                run_id: run.id.clone(),
                revision: run.revision,
                snapshot: run.clone(),
            }),
        }
    }

    /// The terminal with the runs of [`crate::state::seeded_app`], and the daemon in the hands
    /// of the test.
    struct Follows {
        app: TuiApp,
        performer: DaemonPerformer<SlowToAnswer>,
        told: broadcast::Sender<RpcNotification>,
        answers: mpsc::UnboundedSender<Result<Value, ProtocolError>>,
        mail: mpsc::UnboundedSender<News>,
        heard: mpsc::UnboundedReceiver<News>,
    }

    impl Follows {
        fn new() -> Self {
            let (told, _) = broadcast::channel(8);
            let (answers, held) = mpsc::unbounded_channel();
            let daemon = SlowToAnswer {
                told: told.clone(),
                answers: tokio::sync::Mutex::new(held),
            };
            let here = tokio::runtime::Handle::current();
            let performer = DaemonPerformer::new(Arc::new(daemon), here);
            let (mail, heard) = mpsc::unbounded_channel();
            performer.ensure_subscription_pump(&mail);
            Self {
                app: crate::state::seeded_app(),
                performer,
                told,
                answers,
                mail,
                heard,
            }
        }

        /// The daemon tells `event`, and the app hears it.
        async fn hears(&mut self, event: SubscriptionEvent) {
            self.told.send(event.into_notification()).unwrap();
            self.takes_the_next().await;
        }

        async fn hears_of(&mut self, run: &RunView) {
            self.hears(changed(run)).await;
        }

        async fn takes_the_next(&mut self) {
            let next = tokio::time::timeout(Duration::from_secs(10), self.heard.recv());
            let news = next.await.expect("the app hears nothing").unwrap();
            self.app.apply_news(news);
        }

        /// Asks for `effect`, which the daemon answers when the test says so.
        fn asks(&self, effect: Effect) {
            self.performer.dispatch_effect(effect, &self.mail);
        }

        /// The answer to what was asked reaches the app.
        async fn is_answered(&mut self, answer: Value) {
            self.answers.send(Ok(answer)).unwrap();
            self.takes_the_next().await;
        }

        fn shown(&self, run: &RunId) -> Option<&RunView> {
            self.app.runs.iter().find(|shown| shown.id == *run)
        }
    }

    /// What the forge says of the pull request of a run.
    fn pull_request(state: &str) -> PullRequestView {
        PullRequestView {
            number: 7,
            url: "https://github.com/acme/build/pull/7".into(),
            head_branch: "yunta/retry-backoff".into(),
            base_branch: "main".into(),
            state: state.into(),
            merge_commit: None,
            stale: false,
        }
    }

    /// The daemon answers a question while it tells of what changes, so a list can be read
    /// before a run starts, or before another is deleted, and arrive after the terminal heard so.
    ///
    /// Reached by: `crates/tui/src/questions.rs`
    #[tokio::test]
    async fn a_list_that_comes_late_takes_back_nothing_told_meanwhile() {
        let mut terminal = Follows::new();
        let listed = terminal.app.runs.clone();
        let mut starts = listed[0].clone();
        starts.id = RunId::from_parts(1_800_000_000_000, 9);
        let mut moves = listed[1].clone();
        moves.revision += 1;
        terminal.asks(Effect::ListRuns { all: true });

        terminal.hears_of(&starts).await;
        terminal.hears_of(&moves).await;
        let deleted = SubscriptionEvent::RunDeleted {
            topic: "runs".into(),
            run_id: listed[2].id.clone(),
            project_id: None,
        };
        terminal.hears(deleted).await;
        terminal.is_answered(json!({ "items": listed })).await;

        let shows = |run: &RunView| (run.id.clone(), run.revision);
        let mut shown: Vec<_> = terminal.app.runs.iter().map(shows).collect();
        shown.sort();
        assert_eq!(shown, [&listed[0], &moves, &starts].map(shows));
    }

    /// The forge goes on answering about the pull request of a run that is over, so the daemon
    /// tells of it again at the revision the terminal has.
    ///
    /// Reached by: `crates/tui/src/intent.rs`
    #[tokio::test]
    async fn a_pull_request_merged_once_its_run_is_over_shows_as_merged() {
        let mut terminal = Follows::new();
        let mut run = terminal.app.runs[0].clone();
        run.revision += 1;
        for state in ["open", "merged"] {
            run.pull_request = Some(pull_request(state));
            terminal.hears_of(&run).await;
            let shown = terminal.shown(&run.id);
            assert_eq!(shown.unwrap().pull_request, run.pull_request);
        }
    }

    /// The daemon can read a run before its pull request merged and answer after it told so, or
    /// tell of it before and answer after. The run has one revision all along.
    ///
    /// Reached by: `crates/tui/src/questions.rs`, `crates/protocol/src/views.rs`
    #[tokio::test]
    async fn a_merged_pull_request_stays_merged_whichever_comes_last() {
        for (told, answered) in [("merged", "open"), ("open", "merged")] {
            let mut terminal = Follows::new();
            let mut run = terminal.app.runs[0].clone();
            run.revision += 1;
            terminal.asks(Effect::SyncRun {
                run_id: run.id.clone(),
            });
            run.pull_request = Some(pull_request(told));
            terminal.hears_of(&run).await;
            run.pull_request = Some(pull_request(answered));
            terminal.is_answered(json!(run)).await;
            let shown = terminal.shown(&run.id).unwrap();
            assert!(shown.pull_request.as_ref().unwrap().is_merged(), "{told}");
        }
    }

    /// The daemon tells of the merge queue one project at a time.
    ///
    /// Reached by: `crates/tui/src/intent.rs`, `crates/tui/src/questions.rs`,
    /// `crates/tui/src/state.rs`, `crates/protocol/src/methods.rs`
    #[tokio::test]
    async fn a_queue_that_changes_in_one_project_keeps_what_the_others_have() {
        let item = |project: &str, pr_number: u64, updated_at_ms| MergeQueueItem {
            item_id: format!("mq-{project}-pr{pr_number}"),
            project_id: project.into(),
            pr_number,
            run_id: RunId::example().to_string(),
            branch_name: "yunta/retry-backoff".into(),
            target_branch: "main".into(),
            pr_head_sha: "a".repeat(40),
            parent_receipt: Digest::example(),
            rejudgment_receipt: None,
            state: MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms,
        };
        let queue = |items| MergeQueueStatusView::new(MergeQueueMode::default(), items);
        let every = queue(vec![
            item("api", 1, 1),
            item("web", 2, 2),
            item("api", 3, 3),
        ]);
        let mut moved = item("api", 1, 4);
        moved.state = MergeQueueItemState::Paused;
        let changed = SubscriptionEvent::MergeQueueChanged {
            topic: "merge_queue".into(),
            project_id: Some("api".into()),
            status: queue(vec![moved]),
        };
        let shown = |terminal: &Follows| -> Vec<_> {
            let queue = terminal.app.merge_queue.as_ref().unwrap();
            let says = |item: &MergeQueueItem| (item.pr_number, item.state.as_str());
            queue.items.iter().map(says).collect()
        };
        let mut terminal = Follows::new();
        terminal.asks(Effect::GetMergeQueueStatus);
        terminal.is_answered(json!(every)).await;
        assert_eq!(
            shown(&terminal),
            [(1, "queued"), (2, "queued"), (3, "queued")]
        );

        // The cursor is on the item that moves, and an older answer is on its way.
        terminal.asks(Effect::GetMergeQueueStatus);
        terminal.hears(changed).await;
        assert_eq!(shown(&terminal), [(2, "queued"), (1, "paused")]);
        assert_eq!(terminal.app.selected_queue_item, 1);
        terminal.is_answered(json!(every)).await;
        assert_eq!(shown(&terminal), [(2, "queued"), (1, "paused")]);
    }

    /// The terminal reads a run again when it missed a change of it. One deleted meanwhile stays
    /// off the list, though the terminal holds the view that told it so.
    #[tokio::test]
    async fn a_run_deleted_before_it_is_read_again_does_not_come_back() {
        let mut terminal = Follows::new();
        let mut run = terminal.app.runs[0].clone();
        run.revision += 1;
        terminal.hears_of(&run).await;
        let deleted = SubscriptionEvent::RunDeleted {
            topic: "runs".into(),
            run_id: run.id.clone(),
            project_id: None,
        };
        run.revision += 5;
        let missed = changed(&run).into_notification();
        terminal.told.send(missed).unwrap();
        let refused = ProtocolError::not_found("run", run.id.as_str());
        terminal.answers.send(Err(refused)).unwrap();
        terminal.hears(deleted).await;
        assert_eq!(terminal.shown(&run.id), None);
    }

    #[tokio::test]
    async fn resync_after_lag_aborts_without_overwriting_offline_state_on_mid_flight_disconnect() {
        struct MidFlightDisconnectTransport {
            epoch: Arc<AtomicU64>,
            bump_on: Method,
        }

        impl TuiTransport for MidFlightDisconnectTransport {
            fn invoke<'a>(
                &'a self,
                method: Method,
                _params: Value,
            ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
                Box::pin(async move {
                    if method == self.bump_on {
                        self.epoch.fetch_add(1, Ordering::AcqRel);
                    }
                    match method {
                        Method::RunList => Ok(json!({ "items": [], "next": null })),
                        Method::MergeQueueStatus => {
                            let st = MergeQueueStatusView {
                                mode: MergeQueueMode::default(),
                                paused: false,
                                items: Vec::new(),
                            };
                            Ok(serde_json::to_value(st).expect("mq"))
                        }
                        _ => Err(ProtocolError::new(ErrorCode::NotFound, None, "unexpected")),
                    }
                })
            }
        }

        // Case 1: Disconnect arrives during `RunList` -> neither `RunsLoaded` nor `connected: true`
        // may be emitted, and `resync_needed` stays true.
        let epoch = Arc::new(AtomicU64::new(0));
        let tx = MidFlightDisconnectTransport {
            epoch: Arc::clone(&epoch),
            bump_on: Method::RunList,
        };
        let watched = Arc::new(Mutex::new(None));
        let resync_needed = Arc::new(AtomicBool::new(true));
        let resync_lock = Arc::new(tokio::sync::Mutex::new(()));
        let last_role = Arc::new(Mutex::new(None));
        let (mail_tx, mut mail_rx) = mpsc::unbounded_channel();
        resync_after_lag(
            &tx,
            &watched,
            &resync_needed,
            &epoch,
            &resync_lock,
            &last_role,
            false,
            &mail_tx,
        )
        .await;
        assert!(
            resync_needed.load(Ordering::Acquire),
            "disconnect during RunList must keep resync_needed true"
        );
        assert!(
            mail_rx.try_recv().is_err(),
            "disconnect during RunList must emit no RunsLoaded or connected:true news"
        );

        // Case 2: Disconnect arrives during `MergeQueueStatus` -> final `connected: true`
        // must NOT overwrite the offline state, and `resync_needed` stays true.
        let tx_mq = MidFlightDisconnectTransport {
            epoch: Arc::clone(&epoch),
            bump_on: Method::MergeQueueStatus,
        };
        resync_after_lag(
            &tx_mq,
            &watched,
            &resync_needed,
            &epoch,
            &resync_lock,
            &last_role,
            false,
            &mail_tx,
        )
        .await;
        assert!(
            resync_needed.load(Ordering::Acquire),
            "disconnect during MergeQueueStatus must keep resync_needed true"
        );
        while let Ok(news) = mail_rx.try_recv() {
            assert!(
                !matches!(
                    news,
                    News::ConnectionChanged {
                        connected: true,
                        ..
                    }
                ),
                "disconnect mid-resync must never emit connected: true: {news:?}"
            );
        }
    }

    #[tokio::test]
    async fn performer_emits_connected_role_and_resync_handles_maintenance_mode_cleanly() {
        use yunta_protocol::views::{DaemonStatusView, MigrationPlanView};

        struct MaintenanceTransport {
            role: Mutex<Option<Role>>,
            in_maintenance: AtomicBool,
            run_list_calls: AtomicUsize,
        }

        impl TuiTransport for MaintenanceTransport {
            fn invoke<'a>(
                &'a self,
                method: Method,
                _params: Value,
            ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
                Box::pin(async move {
                    // Simulate lazy `initialize` populating role on the first RPC call.
                    if let Ok(mut g) = self.role.lock() {
                        if g.is_none() {
                            *g = Some(Role::Runner);
                        }
                    }
                    let maint = self.in_maintenance.load(Ordering::Acquire);
                    match method {
                        Method::DaemonStatus => {
                            let status = DaemonStatusView {
                                version: "0.0.8".into(),
                                uptime_secs: 5,
                                sandbox_backend: "seatbelt".into(),
                                live_runs: 0,
                                waiting_runs: 0,
                                socket_path: "/tmp/test.sock".into(),
                                build_id: None,
                                exe_path: None,
                                exe_fingerprint: None,
                                instance_id: None,
                                active_clients: 1,
                                failed_deliveries: 0,
                                maintenance_reason: maint.then(|| "schema drift".to_string()),
                                warnings: Vec::new(),
                                trust: Default::default(),
                                notices: Vec::new(),
                            };
                            Ok(serde_json::to_value(status).expect("status"))
                        }
                        Method::MigrationPlan => {
                            let plan = MigrationPlanView {
                                ready: !maint,
                                maintenance_mode: maint,
                                schema_version: 7,
                                supported_schema_version: 7,
                                projection_version: 1,
                                supported_projection_version: 1,
                                items: Vec::new(),
                            };
                            Ok(serde_json::to_value(plan).expect("plan"))
                        }
                        Method::RunList => {
                            self.run_list_calls.fetch_add(1, Ordering::SeqCst);
                            if maint {
                                Err(ProtocolError::new(
                                    ErrorCode::Unavailable,
                                    Some("migration_required"),
                                    "maintenance mode active",
                                ))
                            } else {
                                Ok(json!({ "items": [], "next": null }))
                            }
                        }
                        Method::MergeQueueStatus => {
                            let st = MergeQueueStatusView {
                                mode: MergeQueueMode::default(),
                                paused: false,
                                items: Vec::new(),
                            };
                            Ok(serde_json::to_value(st).expect("mq"))
                        }
                        _ => Err(ProtocolError::new(ErrorCode::NotFound, None, "unexpected")),
                    }
                })
            }

            fn connected_role(&self) -> Option<Role> {
                self.role.lock().ok().and_then(|g| *g)
            }
        }

        let tx = Arc::new(MaintenanceTransport {
            role: Mutex::new(None),
            in_maintenance: AtomicBool::new(true),
            run_list_calls: AtomicUsize::new(0),
        });
        let performer = DaemonPerformer::new(Arc::clone(&tx), tokio::runtime::Handle::current());
        let (mail_tx, mut mail_rx) = mpsc::unbounded_channel();

        // Dispatching GetDaemonStatus emits ConnectedRole(Some(Role::Runner)) BEFORE DaemonStatus.
        performer.dispatch_effect(Effect::GetDaemonStatus, &mail_tx);
        let first = mail_rx.recv().await.expect("first news");
        let second = mail_rx.recv().await.expect("second news");
        assert!(matches!(first, News::ConnectedRole(Some(Role::Runner))));
        assert!(matches!(
            second,
            News::DaemonStatus(ref s) if s.maintenance_reason.as_deref() == Some("schema drift")
        ));

        // Resync in Maintenance Mode stays connected=true, refreshes MigrationPlan, and skips RunList!
        let watched = Arc::new(Mutex::new(None));
        let resync_needed = Arc::new(AtomicBool::new(true));
        let epoch = Arc::new(AtomicU64::new(0));
        let resync_lock = Arc::new(tokio::sync::Mutex::new(()));
        let last_role = Arc::new(Mutex::new(Some(Role::Runner)));
        resync_after_lag(
            tx.as_ref(),
            &watched,
            &resync_needed,
            &epoch,
            &resync_lock,
            &last_role,
            true,
            &mail_tx,
        )
        .await;
        assert_eq!(
            tx.run_list_calls.load(Ordering::SeqCst),
            0,
            "resync in Maintenance Mode must not flood RunList"
        );
        assert!(!resync_needed.load(Ordering::Acquire));
        let mut saw_plan = false;
        let mut last_conn = None;
        while let Ok(news) = mail_rx.try_recv() {
            match news {
                News::MigrationPlanLoaded(p) if p.maintenance_mode => saw_plan = true,
                News::ConnectionChanged {
                    connected,
                    resyncing,
                    ..
                } => last_conn = Some((connected, resyncing)),
                _ => {}
            }
        }
        assert!(saw_plan);
        assert_eq!(last_conn, Some((true, false)));

        // Once Maintenance Mode clears externally, resync resumes normal RunList + MergeQueueStatus.
        tx.in_maintenance.store(false, Ordering::Release);
        resync_after_lag(
            tx.as_ref(),
            &watched,
            &resync_needed,
            &epoch,
            &resync_lock,
            &last_role,
            false,
            &mail_tx,
        )
        .await;
        assert_eq!(tx.run_list_calls.load(Ordering::SeqCst), 1);

        // Regression: pressing `r` on Migrations / Maintenance Mode dispatches `Effect::GetDaemonStatus`
        // (never `ListRuns`). When `resync_needed` is true, `dispatch_effect(GetDaemonStatus)` MUST
        // trigger resync recovery and clear `resync_needed` + restore `connected: true, resyncing: false`.
        tx.in_maintenance.store(true, Ordering::Release);
        performer.resync_needed.store(true, Ordering::Release);
        while mail_rx.try_recv().is_ok() {}
        performer.dispatch_effect(Effect::GetDaemonStatus, &mail_tx);
        let mut recovered_conn = None;
        let mut recovered_plan = false;
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_millis(500), mail_rx.recv()).await {
                Ok(Some(News::MigrationPlanLoaded(p))) if p.maintenance_mode => {
                    recovered_plan = true;
                }
                Ok(Some(News::ConnectionChanged {
                    connected,
                    resyncing,
                    ..
                })) => {
                    recovered_conn = Some((connected, resyncing));
                    if connected && !resyncing {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert!(recovered_plan);
        assert_eq!(recovered_conn, Some((true, false)));
        assert!(!performer.resync_needed.load(Ordering::Acquire));

        // Regression: fallback branch when `DaemonStatus` races (returns Ready/Err) and `RunList`
        // returns `Unavailable(migration_required)` must stay connected=true and refresh plan.
        struct RacedMaintenanceTransport;
        impl TuiTransport for RacedMaintenanceTransport {
            fn invoke<'a>(
                &'a self,
                method: Method,
                _params: Value,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Value, ProtocolError>> + Send + 'a>,
            > {
                Box::pin(async move {
                    match method {
                        Method::DaemonStatus => Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("migration_required"),
                            "raced status",
                        )),
                        Method::RunList => Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("migration_required"),
                            "maintenance mode active",
                        )),
                        Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                            ready: false,
                            maintenance_mode: true,
                            schema_version: 7,
                            supported_schema_version: 8,
                            projection_version: 1,
                            supported_projection_version: 1,
                            items: Vec::new(),
                        })
                        .expect("plan")),
                        _ => Err(ProtocolError::new(ErrorCode::NotFound, None, "unexpected")),
                    }
                })
            }
        }
        let raced_tx = RacedMaintenanceTransport;
        let raced_resync_needed = Arc::new(AtomicBool::new(true));
        while mail_rx.try_recv().is_ok() {}
        resync_after_lag(
            &raced_tx,
            &watched,
            &raced_resync_needed,
            &epoch,
            &resync_lock,
            &last_role,
            false,
            &mail_tx,
        )
        .await;
        assert!(!raced_resync_needed.load(Ordering::Acquire));
        let mut raced_plan = false;
        let mut raced_conn = None;
        while let Ok(news) = mail_rx.try_recv() {
            match news {
                News::MigrationPlanLoaded(p) if p.maintenance_mode => raced_plan = true,
                News::ConnectionChanged {
                    connected,
                    resyncing,
                    ..
                } => raced_conn = Some((connected, resyncing)),
                _ => {}
            }
        }
        assert!(raced_plan);
        assert_eq!(raced_conn, Some((true, false)));

        // Regression: failed `migration.plan` during Maintenance Mode resync keeps
        // `resync_needed = true` and `resyncing = true` until `MigrationPlanLoaded` succeeds.
        struct FailingPlanMaintenanceTransport;
        impl TuiTransport for FailingPlanMaintenanceTransport {
            fn invoke<'a>(
                &'a self,
                method: Method,
                _params: Value,
            ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
                Box::pin(async move {
                    match method {
                        Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                            version: "0.0.8".into(),
                            uptime_secs: 5,
                            sandbox_backend: "seatbelt".into(),
                            live_runs: 0,
                            waiting_runs: 0,
                            socket_path: "/tmp/test.sock".into(),
                            build_id: None,
                            exe_path: None,
                            exe_fingerprint: None,
                            instance_id: None,
                            active_clients: 1,
                            failed_deliveries: 0,
                            maintenance_reason: Some("schema drift".into()),
                            warnings: Vec::new(),
                            trust: Default::default(),
                            notices: Vec::new(),
                        })
                        .expect("status")),
                        Method::MigrationPlan => Err(ProtocolError::new(
                            ErrorCode::Internal,
                            Some("plan_failed"),
                            "transient plan read error",
                        )),
                        _ => Err(ProtocolError::new(ErrorCode::NotFound, None, "unexpected")),
                    }
                })
            }
        }
        let fail_tx = FailingPlanMaintenanceTransport;
        let fail_resync_needed = Arc::new(AtomicBool::new(true));
        while mail_rx.try_recv().is_ok() {}
        resync_after_lag(
            &fail_tx,
            &watched,
            &fail_resync_needed,
            &epoch,
            &resync_lock,
            &last_role,
            true,
            &mail_tx,
        )
        .await;
        assert!(
            fail_resync_needed.load(Ordering::Acquire),
            "resync_needed must remain true when MigrationPlan fails in Maintenance Mode"
        );
        let mut fail_conn = None;
        let mut saw_mig_fail = false;
        while let Ok(news) = mail_rx.try_recv() {
            match news {
                News::MigrationFailed(_) => saw_mig_fail = true,
                News::ConnectionChanged {
                    connected,
                    resyncing,
                    ..
                } => fail_conn = Some((connected, resyncing)),
                _ => {}
            }
        }
        assert!(saw_mig_fail);
        assert_eq!(fail_conn, Some((true, true)));
    }
}
