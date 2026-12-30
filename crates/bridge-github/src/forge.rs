//! One forge operation on the private pipe. The host names the repository and supplies its
//! short-lived token. Only the managed provider configuration selects the API origin.

use std::io::{self, BufRead, Write as _};
use std::num::NonZeroU64;
use std::process::ExitCode;

use serde::Deserialize;
use yunta_bridge::managed::{self, exchange};
use yunta_bridge::program;
use yunta_bridge::protocol::error::ErrorCode;
use yunta_connector_github::github::{GitHubForge, GitHubForgeConfig, DEFAULT_GITHUB_API_URL};
use yunta_forge::port::ForgePort;
use yunta_forge::program::{Reply, Request};
use zeroize::Zeroizing;

use crate::{authorization, discover};

/// Four MiB fits a pull request body and its receipt while bounding an unterminated line.
const MAX_INPUT: u64 = 4 * 1024 * 1024;

fn read(input: impl BufRead) -> Option<Request> {
    let mut line = Zeroizing::new(Vec::new());
    input.take(MAX_INPUT).read_until(b'\n', &mut line).ok()?;
    if !line.ends_with(b"\n") {
        return None;
    }
    serde_json::from_slice(&line).ok()
}

async fn connect(request: &mut Request) -> Result<GitHubForge, Reply> {
    #[derive(Deserialize)]
    struct Current {
        id: NonZeroU64,
        full_name: Option<String>,
    }

    if !exchange::valid_token(&request.token) {
        return Err(Reply::AuthRefused);
    }
    let id = authorization::numeric_id(&request.source).map_err(|_| Reply::AuthRefused)?;
    let repository =
        discover::repository(&request.repository, None).map_err(|_| Reply::AuthRefused)?;
    let (owner, name) = repository.split_once('/').ok_or(Reply::AuthRefused)?;
    let base = managed::provider_url("GITHUB_API_URL", DEFAULT_GITHUB_API_URL)
        .map_err(|_| Reply::Transport)?;
    let lookup = managed::client()
        .await
        .map_err(|_| Reply::Transport)?
        .get(format!("{base}/repos/{repository}"))
        .bearer_auth(&request.token);
    let current: Current = exchange::reply(lookup)
        .await
        .map_err(|error| match error.code {
            ErrorCode::Unavailable => Reply::Transport,
            _ => Reply::AuthRefused,
        })?;
    if current.id != id
        || current
            .full_name
            .is_some_and(|name| !name.eq_ignore_ascii_case(&repository))
    {
        return Err(Reply::AuthRefused);
    }
    let http = program::http_client()
        .await
        .map_err(|_| Reply::Transport)?
        .no_proxy();
    let config = GitHubForgeConfig::new(owner, name, std::mem::take(&mut request.token))
        .with_api_base_url(base);
    GitHubForge::new(config, http).map_err(Reply::from)
}

async fn answer(mut request: Request) -> Reply {
    let port = match connect(&mut request).await {
        Ok(port) => port,
        Err(refusal) => return refusal,
    };
    tokio::task::spawn_blocking(move || {
        let reply = request.execute(&port);
        port.shutdown_blocking();
        reply
    })
    .await
    .unwrap_or(Reply::Transport)
}

pub(super) async fn serve() -> ExitCode {
    let input = read(io::stdin().lock());
    let reply = match input {
        Some(request) => answer(request).await,
        None => Reply::Transport,
    };
    let mut output = io::stdout().lock();
    if serde_json::to_writer(&mut output, &reply).is_ok() && writeln!(output).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    /// An incomplete or oversized request never reaches the forge.
    #[test]
    fn only_one_complete_bounded_line_reaches_the_forge() {
        let message = r#"{"source":"123","repository":"acme/shop","token":"value","operation":{"action":"default_branch"}}"#;
        assert!(read(message.as_bytes()).is_none());
        let complete = format!("{message}\n");
        assert!(read(complete.as_bytes()).is_some());
        let oversized = io::repeat(b' ').take(MAX_INPUT).chain(complete.as_bytes());
        assert!(read(io::BufReader::new(oversized)).is_none());
    }
}
