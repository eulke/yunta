//! A bridge under the care of the host that serves Settings.
//!
//! The private pipe carries one line of credentials. A check only reads the tool's API and
//! returns the account and sources on stdout. A listener writes `ready` after it binds and
//! keeps stdin open for its lifetime. Even a host that dies without a signal leaves no listener.
//!
//! The host keeps a separate directory for each reader. A signed delivery proves that the
//! tool reaches this listener. A successful call to the tool's API cannot prove that.

pub mod exchange;

use std::collections::BTreeMap;
use std::io::{self, BufRead as _, Write as _};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::oneshot;
use url::{Host, Url};
use yunta_protocol::connectors::manifest::ListenerPurpose;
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
    pub purpose: ListenerPurpose,
}

fn invalid() -> NotStarted {
    NotStarted::option("invalid connector settings")
}

fn credentials<T: DeserializeOwned>(
    input: impl io::BufRead,
) -> Result<(T, Option<String>), NotStarted> {
    let mut line = zeroize::Zeroizing::new(String::new());
    let mut input = input.take(MAX_INPUT);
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
    // A bare string deserializer cannot represent a present optional field.
    let input = Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key, value.into()))
            .collect(),
    );
    Ok((serde_json::from_value(input).map_err(|_| invalid())?, token))
}

/// The host checks support before installation, then discovers sources or runs a listener.
/// Without a host request the ordinary command runs.
/// A managed command never prints a parsing error, a provider response or a server error.
pub async fn launch<O: Parser, C: DeserializeOwned>(
    start: impl AsyncFnOnce(O) -> Result<RunningBridge, NotStarted>,
    discover: impl AsyncFnOnce(C) -> Result<ConnectorDiscovery, NotStarted>,
    configure: impl FnOnce(C, Installation) -> Result<O, NotStarted>,
    authorize: impl AsyncFnOnce(
        &reqwest::Client,
        exchange::Request,
    ) -> Result<exchange::Reply, exchange::ProtocolError>,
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
        if mode == "exchange" {
            return exchange::serve(authorize).await;
        }
        let (settings, token) = credentials(io::stdin().lock())?;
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
                    purpose: match std::env::var(ListenerPurpose::VARIABLE) {
                        Ok(value) => ListenerPurpose::parse(&value).ok_or_else(invalid)?,
                        Err(std::env::VarError::NotPresent) => ListenerPurpose::Work,
                        Err(_) => return Err(invalid()),
                    },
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
    checked_url(&base)
}

fn checked_url(base: &Url) -> Result<String, NotStarted> {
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

/// An app grant stays on its provider's origin. Only a local fixture can replace it.
pub fn provider_url(variable: &str, default: &str) -> Result<String, NotStarted> {
    match std::env::var(variable) {
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        Ok(address) => provider_origin(&address, default),
        Err(_) => Err(invalid()),
    }
}

pub fn provider_origin(address: &str, default: &str) -> Result<String, NotStarted> {
    let base = checked_url(&Url::parse(address).map_err(|_| invalid())?)?;
    if base == default || base.starts_with("http://") {
        Ok(base)
    } else {
        Err(invalid())
    }
}

/// A read-only probe uses fixed endpoints even when the provider sends redirects or page URLs.
pub async fn client() -> Result<reqwest::Client, NotStarted> {
    program::http_client()
        .await?
        .no_proxy()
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

#[cfg(test)]
mod tests {
    use super::credentials;
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Settings {
        token: String,
        installation: Option<String>,
    }

    /// The relay token stays separate in both modes. A malformed credential never appears
    /// in an error, including when the receiving program rejects a field.
    #[test]
    fn a_pipe_can_carry_a_manual_or_provider_bound_account() {
        for (line, id) in [
            (r#"{"token":"sensitive","YUNTA_TOKEN":"relay"}"#, None),
            (
                r#"{"token":"sensitive","installation":"app","YUNTA_TOKEN":"relay"}"#,
                Some("app"),
            ),
        ] {
            let result = credentials::<Settings>(format!("{line}\n").as_bytes());
            assert!(
                result.is_ok_and(|(settings, relay)| settings.token == "sensitive"
                    && settings.installation.as_deref() == id
                    && relay.as_deref() == Some("relay"))
            );
        }
        for line in [
            r#"{"token":"sensitive","other":"value"}"#,
            r#"{"token":"sensitive","installation":null}"#,
            r#"{"token":"sensitive","installation":"\r"}"#,
        ] {
            let result = credentials::<Settings>(format!("{line}\n").as_bytes());
            assert!(result.is_err_and(|err| !err.to_string().contains("sensitive")));
        }
    }
}
