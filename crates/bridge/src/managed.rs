//! A bridge under the care of the host that serves Settings.
//!
//! The private pipe carries one line of credentials. A check only reads the tool's API and
//! returns the account and sources on stdout. A listener writes `ready` after it binds and
//! keeps stdin open for its lifetime. Even a host that dies without a signal leaves no listener.
//!
//! The host keeps a separate directory for each reader. A signed delivery proves that the
//! tool reaches this listener. A successful call to the tool's API cannot prove that.

use std::collections::BTreeMap;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use reqwest::header::HeaderMap;
use serde::de::{value, DeserializeOwned};
use tokio::sync::oneshot;
use url::{Host, Url};
use yunta_protocol::connectors::ConnectorDiscovery;

use crate::program::{self, BridgeOptions, NotStarted};
use crate::RunningBridge;

/// A line has only a handful of credentials, even with JSON escapes and long API tokens.
const MAX_INPUT: u64 = 64 * 1024;

/// A page of 100 detailed repositories fits in this much space. An unbounded reply does not.
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

/// Even a collection with 100,000 items fits in this many pages of 100. Stop on a broken cursor.
pub const MAX_PAGES: usize = 1_000;

/// A slow provider may take several seconds. One unanswered request must not stall a check.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Parser)]
struct Listener {
    #[arg(long)]
    listen: SocketAddr,
    #[arg(long)]
    reader: String,
    #[arg(env = "YUNTA_SERVER", long)]
    server: String,
    #[arg(env = "YUNTA_CONNECTOR_ACCOUNT", long)]
    account: String,
}

/// The settings that belong only to a running listener. The account is the one discovery found.
pub struct Installation {
    pub bridge: BridgeOptions,
    pub listen: SocketAddr,
    pub account: String,
}

fn invalid() -> NotStarted {
    NotStarted::option("invalid connector settings")
}

fn credentials<T: DeserializeOwned>() -> Result<(T, Option<String>), NotStarted> {
    let mut line = String::new();
    let mut input = io::stdin().lock().take(MAX_INPUT);
    input.read_line(&mut line).map_err(|_| invalid())?;
    if !line.ends_with('\n') {
        return Err(invalid());
    }
    let mut fields: BTreeMap<String, String> =
        serde_json::from_str(&line).map_err(|_| invalid())?;
    if fields
        .values()
        .any(|v| v.trim().is_empty() || v.contains(char::is_control))
    {
        return Err(invalid());
    }
    let token = fields.remove("YUNTA_TOKEN");
    let input = value::MapDeserializer::<_, value::Error>::new(fields.into_iter());
    Ok((T::deserialize(input).map_err(|_| invalid())?, token))
}

/// The host checks support before installation, then discovers sources or runs a listener.
/// Without a host request the ordinary command runs.
/// A managed command never prints a parsing error, a provider response or a server error.
pub async fn launch<O: Parser, C: DeserializeOwned>(
    start: impl AsyncFnOnce(O) -> Result<RunningBridge, NotStarted>,
    discover: impl AsyncFnOnce(C) -> Result<ConnectorDiscovery, NotStarted>,
    configure: impl FnOnce(C, Installation) -> Result<O, NotStarted>,
) -> ExitCode {
    let mode = match std::env::var("YUNTA_CONNECTOR_MODE") {
        Err(std::env::VarError::NotPresent) => return program::run(start(O::parse())).await,
        Ok(mode) => mode,
        Err(_) => return ExitCode::FAILURE,
    };
    let result = async {
        if mode == "support" {
            let program = O::command();
            return writeln!(
                io::stdout().lock(),
                "managed {} {}",
                program.get_name(),
                env!("CARGO_PKG_VERSION")
            )
            .map_err(|_| invalid());
        }
        let (settings, token) = credentials()?;
        match (mode.as_str(), token) {
            ("discover", None) => {
                let found = discover(settings).await?;
                if found.account.trim().is_empty() {
                    return Err(invalid());
                }
                let mut output = io::stdout().lock();
                serde_json::to_writer(&mut output, &found).map_err(|_| invalid())?;
                writeln!(output).map_err(|_| invalid())
            }
            ("run", Some(token)) => {
                let listener = Listener::try_parse().map_err(|_| invalid())?;
                if !listener.listen.ip().is_loopback()
                    || listener.reader.trim().is_empty()
                    || listener.reader.contains(['/', '\\'])
                    || listener.account.trim().is_empty()
                    || listener.server.trim().is_empty()
                    || data_dir().is_none()
                {
                    return Err(invalid());
                }
                let host = Installation {
                    bridge: BridgeOptions::managed(listener.server, token, listener.reader),
                    listen: listener.listen,
                    account: listener.account,
                };
                let options = configure(settings, host)?;
                let closed = pipe_closed()?;
                let starting = async {
                    let bridge = start(options).await?;
                    let mut output = io::stdout().lock();
                    output
                        .write_all(b"ready\n")
                        .and_then(|()| output.flush())
                        .map_err(|_| NotStarted::failure("cannot notify the connector host"))?;
                    Ok(bridge)
                };
                tokio::select! {
                    result = program::serve(starting) => result,
                    _ = closed => Ok(()),
                }
            }
            _ => Err(invalid()),
        }
    }
    .await;
    if result.is_err() {
        eprintln!("The connector could not complete the requested operation.");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

// Tokio waits for blocking tasks at shutdown, even when startup fails with the pipe still open.
fn pipe_closed() -> Result<oneshot::Receiver<()>, NotStarted> {
    let (send, recv) = oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            // best-effort: a broken pipe ends the listener just as EOF does.
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            // best-effort: the listener may already have stopped.
            let _ = send.send(());
        })
        .map_err(|_| NotStarted::failure("cannot watch the connector pipe"))?;
    Ok(recv)
}

/// A supervised listener lets the server choose work by rule even without workspaces.
#[must_use]
pub fn is_running() -> bool {
    std::env::var("YUNTA_CONNECTOR_MODE").as_deref() == Ok("run")
}

pub(crate) fn data_dir() -> Option<PathBuf> {
    if !is_running() {
        return None;
    }
    std::env::var_os("YUNTA_DATA_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// Records only that a request passed the tool's signature checks, without keeping its contents.
pub async fn signed_delivery() {
    let Some(dir) = data_dir() else { return };
    let marker = std::env::var("YUNTA_CONNECTOR_RECEIPT")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or_else(
            || "signed-delivery".to_string(),
            |n| format!("signed-delivery-{n}"),
        );
    if let Err(error) = tokio::fs::File::create_new(dir.join(marker)).await {
        if error.kind() != io::ErrorKind::AlreadyExists {
            tracing::warn!(%error, "could not record the signed delivery");
        }
    }
}

/// Only the operator can override an API address. Plain HTTP is confined to loopback.
pub fn api_url(variable: &str, default: &str) -> Result<String, NotStarted> {
    let base = match std::env::var(variable) {
        Err(std::env::VarError::NotPresent) => return Ok(default.to_owned()),
        Ok(base) => Url::parse(&base).map_err(|_| invalid())?,
        Err(_) => return Err(invalid()),
    };
    let local = match base.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !(base.scheme() == "https" || base.scheme() == "http" && local)
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(base.as_str().trim_end_matches('/').to_owned())
}

/// A read-only probe uses fixed endpoints even when the provider sends redirects or page URLs.
pub async fn client() -> Result<reqwest::Client, NotStarted> {
    program::http_client()
        .await?
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("yunta/", env!("CARGO_PKG_VERSION")))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| NotStarted::failure("cannot start the connector check"))
}

/// Rejects non-success statuses before reading the body, including redirects.
pub async fn page<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<(T, HeaderMap), NotStarted> {
    let failed = || NotStarted::failure("the provider did not return a valid page");
    let mut response = request.send().await.map_err(|_| failed())?;
    if !response.status().is_success() {
        return Err(failed());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
        if body.len() + chunk.len() > MAX_PAGE_BYTES {
            return Err(failed());
        }
        body.extend_from_slice(&chunk);
    }
    let result = serde_json::from_slice(&body).map_err(|_| failed())?;
    Ok((result, std::mem::take(response.headers_mut())))
}
