//! The start and the end of a bridge's program.
//!
//! Every bridge says in the same way which server it is for and how it is called there:
//! [`BridgeOptions`] goes into the options of its own program with `#[command(flatten)]`. The same
//! names are read from the environment, which is how `yunta bridge` starts one.
//!
//! [`run`] keeps the bridge at work until the system asks it to end. It writes what happens to the
//! standard error, for whoever runs it to keep: `YUNTA_LOG` says how much, as `debug` or `warn`.
//! [`crate::managed`] uses the same listener with a private pipe for credentials and shutdown.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::builder::NonEmptyStringValueParser;
use tracing_subscriber::EnvFilter;
use yunta_client::home::default_data_dir;
use yunta_client::http::{http_client_builder, ClientCaBundle};
use yunta_domain::bridges::BridgeDescription;
use yunta_protocol::error::ProtocolError;

use crate::connection::Bridge;
use crate::running::RunningBridge;
use crate::work::DefaultPlace;

/// The shortest time between two questions for what happened: less keeps a server busy and shows
/// nobody anything sooner.
const SHORTEST_POLL_MS: u64 = 50;

/// Two seconds keeps the event stream current without polling an idle server continuously.
const DEFAULT_POLL_MS: u64 = 2_000;

/// The options every bridge has beside its own.
#[derive(Debug, Clone, clap::Args)]
pub struct BridgeOptions {
    /// Address of the Yunta server.
    #[arg(long, env = "YUNTA_SERVER", value_name = "URL", value_parser = NonEmptyStringValueParser::new())]
    server: String,
    /// Token of this bridge, with the role `bridge_relay`. Its name is the name of the bridge.
    #[arg(long, env = "YUNTA_TOKEN", hide_env_values = true, value_name = "TOKEN", value_parser = NonEmptyStringValueParser::new())]
    token: String,
    /// Name the server keeps the place of this program in the events under. Two programs of one
    /// bridge need two.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    reader: Option<String>,
    #[command(flatten)]
    pub place: DefaultPlace,
    /// Address where people open Yunta, for the links to a run and to a decision.
    #[arg(long, env = "YUNTA_PUBLIC_URL", value_name = "URL")]
    public_url: Option<String>,
    /// Milliseconds between two questions to the server for what happened.
    #[arg(long, default_value_t = DEFAULT_POLL_MS, value_name = "MS")]
    poll_interval_ms: u64,
}

impl BridgeOptions {
    pub(crate) fn managed(server: String, token: String, reader: String) -> Self {
        Self {
            server,
            token,
            reader: Some(reader),
            place: DefaultPlace::default(),
            public_url: std::env::var("YUNTA_PUBLIC_URL").ok(),
            poll_interval_ms: DEFAULT_POLL_MS,
        }
    }

    /// Connects to the server and presents the bridge there.
    pub async fn connect(&self, description: &BridgeDescription) -> Result<Bridge, NotStarted> {
        let Self { server, token, .. } = self;
        let connected = Bridge::connect(server, token, description).await;
        connected.map_err(|why| {
            let text = yunta_render::views::present_error(&why).inline_text();
            NotStarted::failure(format!("cannot connect to `{server}`: {text}"))
        })
    }

    /// The name of this program among the readers of events.
    #[must_use]
    pub fn reader(&self, bridge: &Bridge) -> String {
        let given = self.reader.clone();
        given.unwrap_or_else(|| format!("bridge-{}", bridge.name()))
    }

    /// The file `name` where this program keeps what it needs after it starts again. Two programs
    /// of one computer, such as those of two repositories, would write over each other in a file
    /// they shared.
    #[must_use]
    pub fn file(&self, bridge: &Bridge, name: &str) -> PathBuf {
        let dir = crate::managed::data_dir().unwrap_or_else(default_data_dir);
        dir.join(format!("{}-{name}", self.reader(bridge)))
    }

    /// Where people open Yunta, when somebody said.
    #[must_use]
    pub fn public_url(&self) -> Option<String> {
        said(self.public_url.clone())
    }

    /// The time between two questions for what happened.
    #[must_use]
    pub fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_interval_ms.max(SHORTEST_POLL_MS))
    }
}

/// `option` when it says something. A variable of the environment that is there and empty is how
/// many a system leaves an option out.
#[must_use]
pub fn said(option: Option<String>) -> Option<String> {
    option.filter(|said| !said.trim().is_empty())
}

/// The start of the client that calls the API of the tool. It trusts what the connection with Yunta
/// does: the certificates of the system and the ones in `YUNTA_CA_CERT`.
pub async fn http_client() -> Result<reqwest::ClientBuilder, NotStarted> {
    let refused = |why: &dyn fmt::Display| NotStarted::option(format!("`YUNTA_CA_CERT`: {why}"));
    let trusted = ClientCaBundle::from_env().await;
    let trusted = trusted.map_err(|why| refused(&why))?;
    http_client_builder(&trusted).map_err(|why| refused(&why))
}

/// Why the program of a bridge ends before the bridge is at work.
#[derive(Debug)]
pub struct NotStarted {
    exit: u8,
    why: String,
}

impl NotStarted {
    /// Something that was said, in an option or in the environment, makes no sense.
    pub fn option(why: impl fmt::Display) -> Self {
        Self {
            exit: 2,
            why: why.to_string(),
        }
    }

    /// Something failed, and the same options can work another time.
    pub fn failure(why: impl fmt::Display) -> Self {
        Self {
            exit: 1,
            why: why.to_string(),
        }
    }
}

impl fmt::Display for NotStarted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)
    }
}

impl Error for NotStarted {}

impl From<ProtocolError> for NotStarted {
    fn from(error: ProtocolError) -> Self {
        Self::failure(yunta_render::views::present_error(&error).inline_text())
    }
}

/// Starts a bridge with `starting` and keeps it at work until the system asks it to end. Gives the
/// exit code of its program: 2 for an option that makes no sense, 1 for what fails.
pub async fn run(starting: impl Future<Output = Result<RunningBridge, NotStarted>>) -> ExitCode {
    log_to_standard_error();
    match serve(starting).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(NotStarted { exit, why }) => {
            tracing::error!("{why}");
            ExitCode::from(exit)
        }
    }
}

pub(crate) async fn serve(
    starting: impl Future<Output = Result<RunningBridge, NotStarted>>,
) -> Result<(), NotStarted> {
    let mut asked_to_end = std::pin::pin!(asked_to_end());
    let bridge = tokio::select! {
        started = starting => started?,
        () = &mut asked_to_end => return Ok(()),
    };
    tracing::info!("the bridge is at work");
    asked_to_end.await;
    bridge.stop().await;
    Ok(())
}

fn log_to_standard_error() {
    let filter = EnvFilter::try_from_env("YUNTA_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    // best-effort: a program that has a log of its own keeps it.
    let _ = log.try_init();
}

/// Waits for Ctrl-C, or for the signal a service gets when it is stopped.
async fn asked_to_end() {
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminated = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminated) => {
                terminated.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();
    tokio::select! {
        () = interrupted => {}
        () = terminated => {}
    }
}
