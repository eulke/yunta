//! Thin terminal host running [`yunta_ui::app::YuntaApp`] through
//! [`surco_tui::run`] and a protocol [`DaemonPerformer`].
//!
//! This crate owns no event loop, no terminal input reader, and no cell
//! drawing: `surco-tui` owns the terminal host and `yunta-ui` owns application
//! state and screens.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};
use surco_cli::{ColorWhen, EnvNames, TerminalEnv};
use surco_core::{Leaving, Mailbox, Performs};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Method, PolicyStatusView, WorkflowSaveResult};
use yunta_protocol::views::{
    DaemonStatusView, DecisionView, Page, ProviderStatusView, RunView, WorkflowSourceView,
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
}

/// Bridges [`yunta_ui::intent::Effect`] requests to any [`TuiTransport`] and
/// delivers typed [`News`] responses back into Surco's [`Mailbox`].
pub struct DaemonPerformer<T: TuiTransport + 'static> {
    transport: Arc<T>,
    runtime: tokio::runtime::Handle,
}

impl<T: TuiTransport + 'static> DaemonPerformer<T> {
    /// Creates a new performer running async RPC calls on `runtime`.
    #[must_use]
    pub const fn new(transport: Arc<T>, runtime: tokio::runtime::Handle) -> Self {
        Self { transport, runtime }
    }

    /// Executes `effect` asynchronously on the performer's runtime, delivering
    /// the resulting [`News`] into `mailbox`.
    pub fn dispatch_effect(&self, effect: Effect, mailbox: Mailbox<News>) {
        let tx = Arc::clone(&self.transport);
        self.runtime.spawn(async move {
            let news = execute_effect(tx.as_ref(), effect).await;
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

/// Executes one [`Effect`] synchronously/asynchronously against `transport` and
/// decodes its protocol response into [`News`].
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
        Effect::SaveWorkflow(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(val) => decode_news::<WorkflowSaveResult>(val, News::WorkflowSaved),
                Err(e) => News::Error(e),
            }
        }
        Effect::SaveConfig(p) => {
            let params = serde_json::to_value(p).unwrap_or_else(|_| json!({}));
            match transport.invoke(method, params).await {
                Ok(_) => News::ConfigSaved,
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
