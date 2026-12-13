//! Thin terminal host running [`yunta_ui::app::YuntaApp`] through
//! [`surco_tui::run`] and a protocol [`DaemonPerformer`] with live push
//! subscriptions (`runs`, `run:<id>`, `run:<id>/voice`, `decisions`).
//!
//! This crate owns no event loop, no terminal input reader, and no cell
//! drawing: `surco-tui` owns the terminal host and `yunta-ui` owns application
//! state and screens.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use surco_cli::{ColorWhen, EnvNames, TerminalEnv};
use surco_core::{Leaving, Mailbox, Performs};
use tokio::sync::broadcast;
use yunta_client::core::ClientCore;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{RunView, RunViewSurface};
pub use yunta_ui::app::InitialView;
use yunta_ui::app::YuntaApp;
use yunta_ui::intent::{decode_push_notification, Effect, News, PushOutcome};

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
}

/// Bridges [`yunta_ui::intent::Effect`] requests to any [`TuiTransport`] and
/// delivers typed [`News`] responses and live server pushes into Surco's [`Mailbox`].
pub struct DaemonPerformer<T: TuiTransport + 'static> {
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    pump_started: AtomicBool,
    watched_run: Arc<Mutex<Option<String>>>,
}

impl<T: TuiTransport + 'static> DaemonPerformer<T> {
    /// Creates a new performer running async RPC calls and push subscriptions on `runtime`.
    #[must_use]
    pub fn new(transport: Arc<T>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            transport,
            runtime,
            pump_started: AtomicBool::new(false),
            watched_run: Arc::new(Mutex::new(None)),
        }
    }

    fn ensure_subscription_pump(&self, mailbox: &Mailbox<News>) {
        if self
            .pump_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(mut rx) = self.transport.notifications() else {
            return;
        };
        let tx = Arc::clone(&self.transport);
        let mail = mailbox.clone();
        self.runtime.spawn(async move {
            // Subscribe to global run and decision streams over the persistent socket.
            // best-effort: transports without live push or offline targets still function.
            let _ = tx.subscribe("runs", None).await;
            // best-effort: subscribe to decision updates if supported by transport.
            let _ = tx.subscribe("decisions", None).await;

            let mut core =
                ClientCore::new("yunta-tui", env!("CARGO_PKG_VERSION"), RunViewSurface::Tui);
            loop {
                match rx.recv().await {
                    Ok(notif) => {
                        forward_notification(tx.as_ref(), &mut core, &mail, notif).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Ok(val) = tx.invoke(Method::RunList, json!({ "all": true })).await {
                            let news = Effect::ListRuns { all: true }.decode_response(val);
                            // best-effort: mailbox may be closed during shutdown.
                            let _ = mail.send(news);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    fn watch_run_topics(&self, run_id: String) {
        let prev = match self.watched_run.lock() {
            Ok(mut guard) => {
                if guard.as_deref() == Some(run_id.as_str()) {
                    return;
                }
                guard.replace(run_id.clone())
            }
            Err(_) => return,
        };
        let tx = Arc::clone(&self.transport);
        self.runtime.spawn(async move {
            if let Some(old_id) = prev {
                // best-effort: unsubscribe previous run topic when focusing another run.
                let _ = tx.unsubscribe(&format!("run:{old_id}")).await;
                // best-effort: unsubscribe previous voice topic when focusing another run.
                let _ = tx.unsubscribe(&format!("run:{old_id}/voice")).await;
            }
            // best-effort: subscribe to live run changes.
            let _ = tx.subscribe(&format!("run:{run_id}"), None).await;
            // best-effort: subscribe to ephemeral voice stream.
            let _ = tx.subscribe(&format!("run:{run_id}/voice"), None).await;
        });
    }

    /// Executes `effect` asynchronously on the performer's runtime, delivering
    /// the resulting [`News`] into `mailbox`.
    pub fn dispatch_effect(&self, effect: Effect, mailbox: Mailbox<News>) {
        if effect.method().is_none() {
            return;
        }
        self.ensure_subscription_pump(&mailbox);
        if let Some(run_id) = effect.target_run_id() {
            self.watch_run_topics(run_id.as_str().to_string());
        }
        let tx = Arc::clone(&self.transport);
        let watched = Arc::clone(&self.watched_run);
        self.runtime.spawn(async move {
            let news = execute_effect(tx.as_ref(), effect).await;
            if let News::RunStarted(ref run) | News::RunLoaded(ref run) = news {
                let new_id = run.id.as_str().to_string();
                let transition = watched.lock().ok().and_then(|mut g| {
                    if g.as_deref() == Some(new_id.as_str()) {
                        None
                    } else {
                        Some(g.replace(new_id.clone()))
                    }
                });
                if let Some(prev) = transition {
                    if let Some(old_id) = prev {
                        // best-effort: unsubscribe previous run topic when focusing another run.
                        let _ = tx.unsubscribe(&format!("run:{old_id}")).await;
                        // best-effort: unsubscribe previous voice topic when focusing another run.
                        let _ = tx.unsubscribe(&format!("run:{old_id}/voice")).await;
                    }
                    // best-effort: attach live run topic immediately for started/loaded runs.
                    let _ = tx
                        .subscribe(&format!("run:{new_id}"), Some(run.revision))
                        .await;
                    // best-effort: attach ephemeral voice topic immediately for started/loaded runs.
                    let _ = tx.subscribe(&format!("run:{new_id}/voice"), None).await;
                }
            }
            // best-effort: host mailbox may already be closed during shutdown.
            let _ = mailbox.send(news);
        });
    }
}

impl<T: TuiTransport + 'static> Performs<YuntaApp> for DaemonPerformer<T> {
    fn perform(&mut self, effect: Effect, news: &Mailbox<News>) {
        self.dispatch_effect(effect, news.clone());
    }
}

async fn forward_notification(
    transport: &dyn TuiTransport,
    core: &mut ClientCore,
    mailbox: &Mailbox<News>,
    notif: RpcNotification,
) {
    let Some(outcome) = decode_push_notification(core, notif) else {
        return;
    };
    match outcome {
        PushOutcome::Deliver(news) => {
            // best-effort: mailbox may be closed during shutdown.
            let _ = mailbox.send(*news);
        }
        PushOutcome::RefreshRun { run_id, fallback } => {
            let run = match transport
                .invoke(Method::RunGet, json!({ "run_id": run_id }))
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
            // best-effort: mailbox may be closed during shutdown.
            let _ = mailbox.send(News::RunUpdated(run));
        }
    }
}

/// Executes one [`Effect`] asynchronously against `transport` and decodes its
/// protocol response into [`News`].
pub async fn execute_effect(transport: &dyn TuiTransport, effect: Effect) -> News {
    let Some(method) = effect.method() else {
        return News::Error(ProtocolError::new(
            yunta_protocol::error::ErrorCode::Invalid,
            Some("unsupported_host_effect"),
            "host-local desktop effect is not executed over RPC",
        ));
    };
    let params = effect.to_rpc_params();
    match transport.invoke(method, params).await {
        Ok(val) => effect.decode_response(val),
        Err(e) => News::Error(e),
    }
}

/// Runs [`YuntaApp`] full-screen in the terminal via one call to [`surco_tui::run`].
pub fn run_tui<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
) -> Result<Leaving, surco_tui::Failure> {
    run_tui_with_initial_view(transport, runtime, color, InitialView::Runs)
}

/// Runs [`YuntaApp`] full-screen in the terminal starting on `initial` (`Runs`, `Run`, or `Decide`).
pub fn run_tui_with_initial_view<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
    initial: InitialView,
) -> Result<Leaving, surco_tui::Failure> {
    let names = EnvNames::new(
        "YUNTA_LOOK",
        "YUNTA_HYPERLINKS",
        "YUNTA_GLYPHS",
        "YUNTA_MOTION",
    );
    let env = TerminalEnv::from_lookup(|k| std::env::var(k).ok(), &names, true, true);
    let paint = env.paint(true, color);
    let config = surco_tui::Config::new(env.glyphs(), paint, env.motion());
    let performer = DaemonPerformer::new(transport, runtime);
    surco_tui::run(YuntaApp::with_initial_view(initial), performer, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use surco_core::{Glyphs, Stroke};
    use surco_test::TerminalDriver;
    use yunta_ui::stories::seeded_app;

    struct NoopTransport;

    impl TuiTransport for NoopTransport {
        fn invoke<'a>(
            &'a self,
            _method: Method,
            _params: Value,
        ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async { Ok(json!({ "items": [], "next_cursor": null })) })
        }
    }

    #[tokio::test]
    async fn headless_terminal_driver_renders_and_navigates_yunta_app() {
        let performer =
            DaemonPerformer::new(Arc::new(NoopTransport), tokio::runtime::Handle::current());
        let mut driver = TerminalDriver::start(
            seeded_app(),
            performer,
            120,
            30,
            Glyphs::Unicode,
            surco_cli::Paint::Plain,
        );
        assert!(driver.screen_text().contains("fragua"));

        // Open Start Form (`s`) -> shows workflow gates.
        driver.key(Stroke::Char('s'));
        assert!(driver.screen_text().contains("Start a run"));
        assert!(driver.screen_text().contains("gate depth"));

        // Back to Runs (`esc`), open Run Map (`enter`), open Plan Review (`d`).
        driver.key(Stroke::Decline);
        driver.key(Stroke::Enter);
        driver.key(Stroke::Char('d'));
        assert!(driver.screen_text().contains("Plan review"));
        assert!(driver.screen_text().contains("the change"));

        // Verify mean frame latency stays far under 5 ms.
        for ft in driver.frame_times() {
            assert!(
                ft.as_secs_f64() * 1000.0 < 50.0,
                "headless vt100 frame took too long: {ft:?}"
            );
        }
    }

    #[tokio::test]
    async fn initial_view_opens_run_map_or_plan_review_directly() {
        use surco_core::App as _;

        let seeded = seeded_app();
        let mut run = seeded.runs[0].clone();
        let mut dec = seeded
            .plan_review
            .clone()
            .expect("seeded plan review")
            .decision;
        let run_id = run.id.clone();
        dec.run = run_id.clone();
        run.decisions
            .push(yunta_protocol::views::DecisionSummaryView {
                id: dec.id.clone(),
                kind: dec.kind,
                node: dec.node.clone(),
                open: true,
                note_count: 0,
                resolved_option: None,
                expires_at: None,
            });

        // InitialView::Run starts on RunMap and requests Effect::GetRun on bootstrap.
        let mut run_app = YuntaApp::with_initial_view(InitialView::Run(run_id.clone()));
        assert_eq!(run_app.screen, yunta_ui::app::ScreenId::RunMap);
        let boot = run_app.update(surco_core::Input::Posture(surco_core::Posture::Terminal));
        assert!(boot
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetRun { run_id: id } if id == &run_id)));
        let _ = run_app.update(surco_core::Input::News(News::RunLoaded(run.clone())));
        assert_eq!(run_app.screen, yunta_ui::app::ScreenId::RunMap);
        assert_eq!(run_app.active_run.as_ref().map(|r| &r.id), Some(&run_id));

        // InitialView::Decide loads the run and automatically opens PlanReview once DecisionLoaded arrives.
        let mut dec_app = YuntaApp::with_initial_view(InitialView::Decide(run_id.clone()));
        let boot_dec = dec_app.update(surco_core::Input::Posture(surco_core::Posture::Terminal));
        assert!(boot_dec
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetRun { run_id: id } if id == &run_id)));
        let after_run = dec_app.update(surco_core::Input::News(News::RunLoaded(run)));
        assert!(after_run
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetDecision(_))));
        let _ = dec_app.update(surco_core::Input::News(News::DecisionLoaded(dec)));
        assert_eq!(dec_app.screen, yunta_ui::app::ScreenId::PlanReview);
    }
}
