//! Live native Ratatui terminal host and daemon subscription performer.
//!
//! Connects [`TuiApp`] to any [`TuiTransport`] (local Unix socket or remote WSS),
//! streams live `SubscriptionEvent` push notifications (`runs`, `decisions`,
//! `merge_queue`, `initiatives`, `run:<id>`, `run:<id>/voice`) with monotonic
//! revision tracking via [`ClientCore`], propagates explicit disconnect and lag
//! events, serializes dynamic run-topic switches, and drives [`SurcoTtyBackend`]
//! over [`surco_tty::RawTerminal`] with pauseable [`surco_tty::Reader`] support
//! for clean `Ctrl+Z` suspend/resume.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use ratatui::Terminal;
use serde_json::{json, Value};
use surco_cli::ColorWhen;
use surco_tty::{KeyCode, RawOptions, RawTerminal, Reader, TtyEvent};
use tokio::sync::{broadcast, mpsc};
use yunta_client::core::ClientCore;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{RunView, RunViewSurface};

use crate::backend::SurcoTtyBackend;
use crate::editor::run_external_editor;
use crate::intent::{decode_push_notification, Effect, News, PushOutcome};
use crate::state::{InitialView, TuiApp, TuiExit};
use crate::theme::TuiTheme;
use crate::views::render_frame;

/// Coalescing throttle window in milliseconds for non-keyboard daemon push redraws (`~16 fps` max burst).
const PUSH_REDRAW_COALESCE_MS: u64 = 60;

/// Minimum interval in milliseconds between consecutive `Enter` keystrokes before treating
/// the second press as an OS auto-repeat burst on an armed confirmation (`250..500 ms` initial
/// OS repeat delay + `33..80 ms` repeat cadence).
const ENTER_REPEAT_GUARD_MS: u64 = 600;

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
            Self::Io(err) => write!(f, "terminal error: {err}"),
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
    watch_tx: mpsc::UnboundedSender<WatchRequest>,
}

impl<T: TuiTransport + 'static> DaemonPerformer<T> {
    /// Creates a new performer executing async RPC calls and serialized subscriptions on `runtime`.
    #[must_use]
    pub fn new(transport: Arc<T>, runtime: tokio::runtime::Handle) -> Self {
        let watched_run = Arc::new(Mutex::new(None));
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
            watch_tx,
        }
    }

    /// Starts the background subscription pump once for `news_tx`.
    pub fn ensure_subscription_pump(&self, news_tx: &mpsc::UnboundedSender<News>) {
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
        let mail = news_tx.clone();
        self.runtime.spawn(async move {
            subscribe_global_topics(tx.as_ref()).await;
            let mut core =
                ClientCore::new("yunta-tui", env!("CARGO_PKG_VERSION"), RunViewSurface::Tui);

            if let Some(mut rx) = events_rx {
                loop {
                    match rx.recv().await {
                        Ok(TransportEvent::Notification(notif)) => {
                            forward_notification(tx.as_ref(), &mut core, &mail, notif).await;
                        }
                        Ok(TransportEvent::Lagged(_)) => {
                            resync_after_lag(tx.as_ref(), &watched, &mail).await;
                        }
                        Ok(TransportEvent::Disconnected(reason)) => {
                            // best-effort: surface offline state cleanly if receiver is still live.
                            let _ = mail.send(News::ConnectionChanged {
                                connected: false,
                                resyncing: false,
                                detail: Some(reason),
                            });
                        }
                        Ok(TransportEvent::Reconnected) => {
                            subscribe_global_topics(tx.as_ref()).await;
                            resync_after_lag(tx.as_ref(), &watched, &mail).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            resync_after_lag(tx.as_ref(), &watched, &mail).await;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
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
                            forward_notification(tx.as_ref(), &mut core, &mail, notif).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            resync_after_lag(tx.as_ref(), &watched, &mail).await;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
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
        let tx = Arc::clone(&self.transport);
        let watch_tx = self.watch_tx.clone();
        let mail = news_tx.clone();
        self.runtime.spawn(async move {
            let news = execute_effect(tx.as_ref(), effect).await;
            if let News::RunStarted(ref run) | News::RunLoaded(ref run) = news {
                // best-effort: route newly started/loaded run through serialized topic actor.
                let _ = watch_tx.send(WatchRequest {
                    run_id: run.id.as_str().to_string(),
                    since_revision: Some(run.revision),
                });
            }
            // best-effort: receiver may already be closed during shutdown.
            let _ = mail.send(news);
        });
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

async fn resync_after_lag(
    tx: &dyn TuiTransport,
    watched_run: &Arc<Mutex<Option<String>>>,
    mail: &mpsc::UnboundedSender<News>,
) {
    // best-effort: notify UI that a resync snapshot is in progress.
    let _ = mail.send(News::ConnectionChanged {
        connected: true,
        resyncing: true,
        detail: Some("Event stream lagged; resyncing snapshots.".to_string()),
    });
    match tx.invoke(Method::RunList, json!({ "all": true })).await {
        Ok(val) => {
            let news = Effect::ListRuns { all: true }.decode_response(val);
            // best-effort: receiver may close during shutdown.
            let _ = mail.send(news);
        }
        Err(err) => {
            // Clear resyncing and surface offline/error status rather than sticking forever.
            // best-effort: receiver may close during shutdown.
            let _ = mail.send(News::ConnectionChanged {
                connected: false,
                resyncing: false,
                detail: Some(err.fix.clone()),
            });
            // best-effort: receiver may close during shutdown.
            let _ = mail.send(News::Error(err));
            return;
        }
    }
    if let Ok(val) = tx.invoke(Method::MergeQueueStatus, json!({})).await {
        let news = Effect::GetMergeQueueStatus.decode_response(val);
        // best-effort: receiver may close during shutdown.
        let _ = mail.send(news);
    }
    let watched = watched_run.lock().ok().and_then(|g| g.clone());
    if let Some(run_id_str) = watched {
        if let Ok(val) = tx
            .invoke(Method::RunGet, json!({ "run_id": run_id_str }))
            .await
        {
            if let Ok(run) = serde_json::from_value::<RunView>(val) {
                let open_dec_id = run.decisions.iter().find(|d| d.open).map(|d| d.id.clone());
                let rid = run.id.clone();
                // best-effort: refresh active_run after lag recovery.
                let _ = mail.send(News::RunUpdated(run));
                if let Some(dec_id) = open_dec_id {
                    let dec_news = execute_effect(
                        tx,
                        Effect::GetDecision {
                            run_id: rid,
                            decision_id: dec_id,
                        },
                    )
                    .await;
                    // best-effort: refresh open plan_review BEFORE clearing resyncing guard.
                    let _ = mail.send(dec_news);
                }
            }
        }
    }
    // Clear `resyncing` ONLY AFTER run list, merge queue, watched run, and open decision
    // snapshots have all been enqueued on the ordered FIFO channel.
    // best-effort: receiver may close during shutdown.
    let _ = mail.send(News::ConnectionChanged {
        connected: true,
        resyncing: false,
        detail: None,
    });
}

async fn forward_notification(
    transport: &dyn TuiTransport,
    core: &mut ClientCore,
    news_tx: &mpsc::UnboundedSender<News>,
    notif: RpcNotification,
) {
    let Some(outcome) = decode_push_notification(core, notif) else {
        return;
    };
    match outcome {
        PushOutcome::Deliver(news) => {
            // best-effort: receiver may close during shutdown.
            let _ = news_tx.send(*news);
        }
        PushOutcome::RefreshRun { run_id, fallback } => {
            let run = match transport
                .invoke(Method::RunGet, json!({ "run_id": run_id.as_str() }))
                .await
                .ok()
                .and_then(|v| serde_json::from_value::<RunView>(v).ok())
            {
                Some(fresh) => {
                    // best-effort: refresh revision baseline after recovery snapshot.
                    let _ = core.record_revision(fresh.id.as_str(), fresh.revision);
                    fresh
                }
                None => *fallback,
            };
            // best-effort: receiver may close during shutdown.
            let _ = news_tx.send(News::RunUpdated(run));
        }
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

/// Maximum snapshot-consistency retries when reading a decision alongside its run revision.
const MAX_DECISION_SNAPSHOT_ATTEMPTS: usize = 2;

/// Executes one [`Effect`] asynchronously against `transport` and decodes its
/// protocol response into [`News`].
pub async fn execute_effect(transport: &dyn TuiTransport, effect: Effect) -> News {
    // Snapshot-bound revision fetches guarantee out-of-order replies can never be stamped
    // with a newer run revision than the payload they actually contain.
    match &effect {
        Effect::GetDecision {
            run_id,
            decision_id,
        } => {
            let params = effect.to_rpc_params();
            let mut last_dec: Option<(yunta_protocol::views::DecisionView, Option<u64>)> = None;
            for _ in 0..MAX_DECISION_SNAPSHOT_ATTEMPTS {
                let rev_before = fetch_run_revision(transport, run_id).await;
                let val = match transport.invoke(Method::DecisionGet, params.clone()).await {
                    Ok(v) => v,
                    Err(err) => return News::Error(err),
                };
                let dec: yunta_protocol::views::DecisionView = match serde_json::from_value(val) {
                    Ok(d) => d,
                    Err(err) => {
                        return News::Error(ProtocolError::new(
                            ErrorCode::Internal,
                            Some("decode_response"),
                            format!("failed to decode decision `{decision_id}`: {err}"),
                        ));
                    }
                };
                let rev_after = fetch_run_revision(transport, run_id).await;
                if rev_before.is_some() && rev_before == rev_after {
                    return News::DecisionLoaded {
                        decision: dec,
                        revision: rev_before,
                    };
                }
                // Fail-closed lower bound: never stamp with rev_after when revision moved mid-read.
                last_dec = Some((dec, rev_before));
            }
            if let Some((decision, revision)) = last_dec {
                return News::DecisionLoaded { decision, revision };
            }
        }
        Effect::AddNote {
            run_id,
            submission_id,
            ..
        } => {
            let rev_before = fetch_run_revision(transport, run_id).await;
            let params = effect.to_rpc_params();
            let val = match transport.invoke(Method::DecisionNote, params).await {
                Ok(v) => v,
                Err(err) => return News::Error(err),
            };
            let dec: yunta_protocol::views::DecisionView = match serde_json::from_value(val) {
                Ok(d) => d,
                Err(err) => {
                    return News::Error(ProtocolError::new(
                        ErrorCode::Internal,
                        Some("decode_response"),
                        format!("failed to decode saved note decision: {err}"),
                    ));
                }
            };
            let rev_after = fetch_run_revision(transport, run_id).await;
            // Only advance the stamped review revision directly when exactly one event
            // (our own note) landed; otherwise keep fail-closed `rev_before` (or `None`
            // if the pre-note read failed) so TUI refreshes rather than stamping an
            // unchecked post-note revision.
            let revision = match (rev_before, rev_after) {
                (Some(before), Some(after)) if after == before.saturating_add(1) => Some(after),
                (Some(before), _) => Some(before),
                (None, _) => None,
            };
            return News::NoteSaved {
                decision: dec,
                revision,
                submission_id: *submission_id,
            };
        }
        Effect::GetWorkflowGraph {
            run_id: Some(rid), ..
        } => {
            let rev_before = fetch_run_revision(transport, rid).await;
            let params = effect.to_rpc_params();
            return match transport.invoke(Method::WorkflowGraph, params).await {
                Ok(val) => match serde_json::from_value(val) {
                    Ok(graph) => News::WorkflowGraphLoaded {
                        run_id: Some(rid.clone()),
                        graph,
                        revision: rev_before,
                    },
                    Err(err) => News::Error(ProtocolError::new(
                        ErrorCode::Internal,
                        Some("decode_response"),
                        format!("failed to decode workflow graph: {err}"),
                    )),
                },
                Err(err) => News::Error(err),
            };
        }
        _ => {}
    }

    let method = effect.method();
    let params = effect.to_rpc_params();
    match transport.invoke(method, params).await {
        Ok(val) => effect.decode_response(val),
        Err(err) => match (&effect, err.code) {
            (Effect::GetMetricsSummary, ErrorCode::Forbidden | ErrorCode::Refused) => {
                News::MetricsPolicyDisabled(err.fix)
            }
            (Effect::SaveWorkflow { name, .. }, ErrorCode::Conflict) => {
                News::WorkflowSaveConflict {
                    name: name.clone(),
                    message: err.fix,
                }
            }
            (Effect::SaveConfig { scope, .. }, ErrorCode::Conflict) => News::ConfigSaveConflict {
                scope: *scope,
                message: err.fix,
            },
            (Effect::CheckWorkflow { name, .. } | Effect::SaveWorkflow { name, .. }, _) => {
                News::EditorSaveFailed {
                    label: format!("{name}.yaml"),
                    error: err,
                }
            }
            (Effect::CheckConfig { scope, .. } | Effect::SaveConfig { scope, .. }, _) => {
                News::EditorSaveFailed {
                    label: format!("{}.config.yaml", scope.as_str()),
                    error: err,
                }
            }
            _ => News::Error(err),
        },
    }
}

/// Runs [`TuiApp`] full-screen in the terminal starting on `InitialView::Runs`.
pub fn run_tui<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
) -> Result<TuiExit, TuiError> {
    run_tui_with_initial_view(transport, runtime, color, InitialView::Runs)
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
    let mut terminal = Terminal::new(backend)?;
    let size = terminal.size()?;

    let mut app = TuiApp::with_initial_view(initial);
    app.on_resize(size.width, size.height);

    let performer = DaemonPerformer::new(transport, runtime.clone());
    let (news_tx, news_rx) = mpsc::unbounded_channel::<News>();
    performer.ensure_subscription_pump(&news_tx);
    let boot = app.bootstrap();
    performer.dispatch_all(boot, &news_tx);

    terminal.draw(|frame| render_frame(frame, &mut app, &theme))?;

    let exit = runtime.block_on(event_loop(
        &mut terminal,
        &reader,
        &mut app,
        &theme,
        &performer,
        &news_tx,
        tty_rx,
        news_rx,
    ))?;

    reader.shutdown();
    drop(terminal);
    drop(raw);
    Ok(exit)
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
    let mut last_enter_at: Option<Instant> = None;
    let coalesce = Duration::from_millis(PUSH_REDRAW_COALESCE_MS);
    let repeat_guard = Duration::from_millis(ENTER_REPEAT_GUARD_MS);

    loop {
        if let Some(deadline) = pending_redraw_deadline {
            tokio::select! {
                biased;
                maybe_tty = tty_rx.recv() => {
                    let Some(ev) = maybe_tty else {
                        return Ok(TuiExit::Normal);
                    };
                    if let Some(exit) = handle_tty_event(
                        ev, terminal, reader, app, performer, news_tx, &mut last_enter_at, repeat_guard
                    )? {
                        return Ok(exit);
                    }
                    pending_redraw_deadline = None;
                    terminal.draw(|frame| render_frame(frame, app, theme))?;
                }
                () = tokio::time::sleep_until(deadline) => {
                    pending_redraw_deadline = None;
                    terminal.draw(|frame| render_frame(frame, app, theme))?;
                }
                maybe_news = news_rx.recv() => {
                    if let Some(news) = maybe_news {
                        let follow_up = app.apply_news(news);
                        performer.dispatch_all(follow_up, news_tx);
                        if run_pending_editor(terminal, reader, app, performer, news_tx)? {
                            pending_redraw_deadline = None;
                            terminal.draw(|frame| render_frame(frame, app, theme))?;
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                maybe_tty = tty_rx.recv() => {
                    let Some(ev) = maybe_tty else {
                        return Ok(TuiExit::Normal);
                    };
                    if let Some(exit) = handle_tty_event(
                        ev, terminal, reader, app, performer, news_tx, &mut last_enter_at, repeat_guard
                    )? {
                        return Ok(exit);
                    }
                    terminal.draw(|frame| render_frame(frame, app, theme))?;
                }
                maybe_news = news_rx.recv() => {
                    if let Some(news) = maybe_news {
                        let follow_up = app.apply_news(news);
                        performer.dispatch_all(follow_up, news_tx);
                        if run_pending_editor(terminal, reader, app, performer, news_tx)? {
                            terminal.draw(|frame| render_frame(frame, app, theme))?;
                        } else {
                            pending_redraw_deadline = Some(tokio::time::Instant::now() + coalesce);
                        }
                    }
                }
            }
        }
    }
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
            if outcome.suspend {
                suspend_and_recover(terminal, reader, app)?;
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
            app.on_focus(true);
            Ok(None)
        }
        TtyEvent::FocusLost => {
            app.on_focus(false);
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
    let outcome = terminal
        .backend_mut()
        .sink_mut()
        .with_released_terminal(Some(reader), || run_external_editor(&req))?;
    if let Ok(sz) = terminal.size() {
        app.on_resize(sz.width, sz.height);
    }
    terminal.clear()?;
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
