//! A short-lived child redeems a registration or limits an access token. It has
//! neither a listener nor a Yunta session. The single reply carries no provider errors.

use std::io::{self, BufRead as _, Read as _, Write as _};

use reqwest::{Client, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
pub use yunta_protocol::connectors::exchange::{Fields, Grant, Refusal, Reply, Request};
use yunta_protocol::error::ErrorCode;
pub use yunta_protocol::error::ProtocolError;
use zeroize::Zeroizing;

use super::{client, invalid as malformed, NotStarted, MAX_INPUT};

fn request() -> Result<Request, NotStarted> {
    let mut line = Zeroizing::new(String::new());
    io::stdin()
        .lock()
        .take(MAX_INPUT)
        .read_line(&mut line)
        .map_err(|_| malformed())?;
    if !line.ends_with('\n') {
        return Err(malformed());
    }
    serde_json::from_str(&line).map_err(|_| malformed())
}

pub(super) async fn serve(
    authorize: impl AsyncFnOnce(&Client, Request) -> Result<Reply, ProtocolError>,
) -> Result<(), NotStarted> {
    let input = request()?;
    let outcome = authorize(&client().await?, input)
        .await
        .unwrap_or_else(|error| {
            let reason = match error.rule.as_deref() {
                Some("connector_identity") => Refusal::Identity,
                Some("connector_permissions") => Refusal::Permissions,
                _ if error.code == ErrorCode::Unavailable => Refusal::Unavailable,
                _ => Refusal::Credentials,
            };
            Reply::Refused { reason }
        });
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &outcome).map_err(|_| malformed())?;
    writeln!(output).map_err(|_| malformed())
}

pub fn invalid(problem: &str) -> ProtocolError {
    ProtocolError::invalid("connector_authorization", problem)
}

pub fn mismatch() -> ProtocolError {
    ProtocolError::refused(
        "connector_identity",
        "The provider returned a different account or installation. Check the app registration.",
    )
}

pub fn refused() -> ProtocolError {
    ProtocolError::refused(
        "connector_authorization",
        "The provider refused authorization. Check the app credentials and permissions.",
    )
}

pub fn unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("connector_provider"),
        "The connector provider did not respond as expected. Try again later.",
    )
}

pub fn required<'a>(fields: &'a Fields, key: &str) -> Result<&'a str, ProtocolError> {
    fields
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty() && !value.contains(char::is_control))
        .ok_or_else(|| invalid("Complete the app credentials in Connectors."))
}

pub fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

pub fn expiration(now_ms: u64, seconds: u64, maximum: u64) -> Result<u64, ProtocolError> {
    if !(1..=maximum).contains(&seconds) {
        return Err(refused());
    }
    now_ms.checked_add(seconds * 1_000).ok_or_else(refused)
}

/// Requests use the provider origin or a local fixture selected by the operator.
pub fn api(variable: &str, default: &str) -> Result<String, ProtocolError> {
    super::provider_url(variable, default).map_err(|_| unavailable())
}

/// App metadata and token grants fit in a single small JSON response.
const MAX_REPLY: usize = 128 * 1024;

pub async fn reply<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, ProtocolError> {
    let mut response = request.send().await.map_err(|_| unavailable())?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(unavailable());
    }
    if !status.is_success() {
        return Err(refused());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if bytes.len().saturating_add(chunk.len()) > MAX_REPLY {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| refused())
}
