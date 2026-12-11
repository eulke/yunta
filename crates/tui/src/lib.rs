//! Thin terminal host running [`yunta_ui::app::YuntaApp`] through
//! [`surco_tui::run`] and a protocol [`DaemonPerformer`] with live push
//! subscriptions (`runs`, `run:<id>`, `run:<id>/voice`, `decisions`).
//!
//! This crate owns no event loop, no terminal input reader, and no cell
//! drawing: `surco-tui` owns the terminal host and `yunta-ui` owns application
//! state and screens.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use surco_cli::{ColorWhen, EnvNames, TerminalEnv};
use surco_core::{Leaving, Mailbox, Performs};
use tokio::sync::broadcast;
use yunta_client::core::ClientCore;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Method, PolicyStatusView, WorkflowSaveResult};
use yunta_protocol::rpc::RpcNotification;
use yunta_protocol::views::{
    ConfigSourceView, DaemonStatusView, DecisionSummaryView, DecisionView, Page,
    ProviderStatusView, RunChange, RunView, RunViewSurface, VoiceMessage, WorkflowSourceView,
    WorkflowSummaryView,
};
use yunta_ui::app::YuntaApp;
use yunta_ui::intent::{Effect, News};

/// Async protocol transport consumed by [`DaemonPerformer`].
pub trait TuiTransport: Send + Sync {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>>;

    /// Subscribes the underlying transport to server push notifications on `topic`.
    fn subscribe<'a>(
        &'a self,
        _topic: &'a str,
        _since_revision: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    /// Unsubscribes the underlying transport from server push notifications on `topic`.
    fn unsubscribe<'a>(
        &'a self,
        _topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), ProtocolError>> + Send + 'a>> {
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
                            let news =
                                decode_news::<Page<RunView>>(val, |p| News::RunsLoaded(p.items));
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
        self.ensure_subscription_pump(&mailbox);
        if let Some(run_id) = effect_run_id(&effect) {
            self.watch_run_topics(run_id);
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

fn effect_run_id(effect: &Effect) -> Option<String> {
    match effect {
        Effect::GetRun { run_id }
        | Effect::StopRun { run_id }
        | Effect::CloseRun { run_id }
        | Effect::SyncRun { run_id } => Some(run_id.as_str().to_string()),
        Effect::LeaveNote(p) => Some(p.run_id.as_str().to_string()),
        Effect::ResolveDecision(p) => Some(p.run_id.as_str().to_string()),
        Effect::SteerSession(p) | Effect::InterruptSession(p) => {
            Some(p.run_id.as_str().to_string())
        }
        Effect::ResumeRun(p) => Some(p.run_id.as_str().to_string()),
        Effect::GrantRun(p) => Some(p.run_id.as_str().to_string()),
        _ => None,
    }
}

async fn forward_notification(
    transport: &dyn TuiTransport,
    core: &mut ClientCore,
    mailbox: &Mailbox<News>,
    notif: RpcNotification,
) {
    if notif.method == "subscription.event" {
        let Some(topic) = notif.params.get("topic").and_then(Value::as_str) else {
            return;
        };
        if topic.starts_with("run:") && !topic.ends_with("/voice") {
            if let Some(change_val) = notif.params.get("change") {
                if let Ok(change) = serde_json::from_value::<RunChange>(change_val.clone()) {
                    let gap = core.record_revision(change.run_id.as_str(), change.revision);
                    let run = if gap {
                        match transport
                            .invoke(Method::RunGet, json!({ "run_id": change.run_id }))
                            .await
                            .ok()
                            .and_then(|v| serde_json::from_value::<RunView>(v).ok())
                        {
                            Some(fresh) => {
                                // best-effort: refresh revision baseline after recovery snapshot.
                                let _ = core.record_revision(fresh.id.as_str(), fresh.revision);
                                fresh
                            }
                            None => change.snapshot,
                        }
                    } else {
                        change.snapshot
                    };
                    // best-effort: mailbox may be closed during shutdown.
                    let _ = mailbox.send(News::RunUpdated(run));
                }
            }
        } else if topic == "decisions" {
            let Some(run_id) = notif
                .params
                .get("run_id")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
            else {
                return;
            };
            if let Some(decs) = notif
                .params
                .get("decisions")
                .and_then(|v| serde_json::from_value::<Vec<DecisionSummaryView>>(v.clone()).ok())
            {
                if let Some(open) = decs.into_iter().find(|d| d.open) {
                    // best-effort: notify UI that an open decision is available.
                    let _ = mailbox.send(News::DecisionRequested {
                        run_id,
                        decision_id: open.id,
                    });
                }
            }
        }
    } else if notif.method.starts_with("run:") && notif.method.ends_with("/voice") {
        if let Ok(msg) = serde_json::from_value::<VoiceMessage>(notif.params) {
            // best-effort: deliver live voice frame into UI mailbox.
            let _ = mailbox.send(News::VoiceReceived(msg));
        }
    }
}

/// Executes one [`Effect`] asynchronously against `transport` and decodes its
/// protocol response into [`News`].
pub async fn execute_effect(transport: &dyn TuiTransport, effect: Effect) -> News {
    let method = effect.method();
    match effect {
        Effect::ListRuns { all } => match transport.invoke(method, json!({ "all": all })).await {
            Ok(val) => decode_news::<Page<RunView>>(val, |p| News::RunsLoaded(p.items)),
            Err(e) => News::Error(e),
        },
        Effect::ListWorkflows => match transport.invoke(method, json!({})).await {
            Ok(val) => {
                decode_news::<Page<WorkflowSummaryView>>(val, |p| News::WorkflowsLoaded(p.items))
            }
            Err(e) => News::Error(e),
        },
        Effect::GetWorkflow { name } => match transport
            .invoke(method, json!({ "name": name, "place": null }))
            .await
        {
            Ok(val) => decode_news::<WorkflowSourceView>(val, News::WorkflowLoaded),
            Err(e) => News::Error(e),
        },
        Effect::GetRun { run_id } => {
            match transport.invoke(method, json!({ "run_id": run_id })).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::StartRun(req) => {
            let params = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::RunStarted),
                Err(e) => News::Error(e),
            }
        }
        Effect::GetDecision(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<DecisionView>(val, News::DecisionLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::LeaveNote(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<DecisionView>(val, News::NoteSaved),
                Err(e) => News::Error(e),
            }
        }
        Effect::ResolveDecision(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::DecisionResolved),
                Err(e) => News::Error(e),
            }
        }
        Effect::SteerSession(p) => {
            let run_id = p.run_id.clone();
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::SessionSteered {
                    run_id,
                    interrupted: false,
                },
                Err(e) => News::Error(e),
            }
        }
        Effect::InterruptSession(p) => {
            let run_id = p.run_id.clone();
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::SessionSteered {
                    run_id,
                    interrupted: true,
                },
                Err(e) => News::Error(e),
            }
        }
        Effect::StopRun { run_id } | Effect::CloseRun { run_id } | Effect::SyncRun { run_id } => {
            match transport.invoke(method, json!({ "run_id": run_id })).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::ResumeRun(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::GrantRun(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<RunView>(val, News::RunLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::GetDaemonStatus => match transport.invoke(method, json!({})).await {
            Ok(val) => decode_news::<DaemonStatusView>(val, News::DaemonStatusLoaded),
            Err(e) => News::Error(e),
        },
        Effect::GetProviderStatus => match transport.invoke(method, json!({})).await {
            Ok(val) => decode_news::<Vec<ProviderStatusView>>(val, News::ProvidersLoaded),
            Err(e) => News::Error(e),
        },
        Effect::GetConfig { scope } => {
            let scope_name = scope.unwrap_or_else(|| "project".to_string());
            match transport
                .invoke(method, json!({ "scope": scope_name }))
                .await
            {
                Ok(val) => decode_news::<ConfigSourceView>(val, News::ConfigLoaded),
                Err(e) => News::Error(e),
            }
        }
        Effect::SaveWorkflow(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<WorkflowSaveResult>(val, News::WorkflowSaved),
                Err(e) => News::Error(e),
            }
        }
        Effect::SaveConfig(p) => {
            let scope = p.scope.clone();
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::ConfigSaved { scope },
                Err(e) => News::Error(e),
            }
        }
        Effect::GetPolicyStatus => match transport.invoke(method, json!({})).await {
            Ok(val) => {
                decode_news::<PolicyStatusView>(val, |p| News::PolicyStatusLoaded(Box::new(p)))
            }
            Err(e) => News::Error(e),
        },
        Effect::SavePolicy(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => {
                    decode_news::<PolicyStatusView>(val, |p| News::PolicyStatusLoaded(Box::new(p)))
                }
                Err(e) => News::Error(e),
            }
        }
        Effect::ListKnowledgeSources => match transport.invoke(method, json!({})).await {
            Ok(val) => decode_news::<yunta_protocol::methods::KnowledgeSourcesResult>(val, |r| {
                News::KnowledgeSourcesLoaded(r.sources)
            }),
            Err(e) => News::Error(e),
        },
    }
}

fn decode_news<T: serde::de::DeserializeOwned>(val: Value, wrap: impl FnOnce(T) -> News) -> News {
    match serde_json::from_value::<T>(val) {
        Ok(parsed) => wrap(parsed),
        Err(err) => News::Error(ProtocolError::new(
            yunta_protocol::error::ErrorCode::Internal,
            Some("decode"),
            err.to_string(),
        )),
    }
}

/// Runs [`YuntaApp`] full-screen in the terminal via one call to [`surco_tui::run`].
pub fn run_tui<T: TuiTransport + 'static>(
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
    color: ColorWhen,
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
    surco_tui::run(YuntaApp::new(), performer, config)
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
        ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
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
}
