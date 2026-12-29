//! Managed GitHub connections use the token owner's login and one listener per repository.
//! GitHub supplies pagination links, but only the page number changes in our requests.

use reqwest::header::{ACCEPT, LINK};
use serde::Deserialize;
use yunta_bridge::managed::{self, Installation};
use yunta_bridge::program::NotStarted;
use yunta_bridge::protocol::connectors::{ConnectorDiscovery, ConnectorSource};
use yunta_bridge_github::Repository;
use yunta_forge::github::DEFAULT_GITHUB_API_URL;

use super::Options;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    #[serde(rename = "GITHUB_TOKEN")]
    token: String,
    #[serde(rename = "YUNTA_GITHUB_WEBHOOK_SECRET")]
    secret: String,
}

#[derive(Deserialize)]
struct Account {
    login: String,
}

#[derive(Deserialize)]
struct Repo {
    full_name: String,
}

fn api() -> Result<String, NotStarted> {
    managed::api_url("GITHUB_API_URL", DEFAULT_GITHUB_API_URL)
}

fn repository(full_name: &str) -> Result<String, NotStarted> {
    let valid = |part: &str| {
        !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    };
    Repository::parse(full_name)
        .filter(|_| full_name.split('/').all(valid))
        .map(|repo| repo.to_string())
        .ok_or_else(|| NotStarted::option("invalid GitHub repository"))
}

impl Credentials {
    pub(super) fn configure(self, host: Installation) -> Result<Options, NotStarted> {
        let source = std::env::var("YUNTA_CONNECTOR_SOURCE")
            .map_err(|_| NotStarted::option("missing GitHub repository"))?;
        Ok(Options {
            bridge: host.bridge,
            listen: host.listen,
            webhook_secret: self.secret,
            github_token: Some(self.token),
            github_api_url: Some(api()?),
            repo: Some(repository(&source)?),
            bot_account: host.account,
            trigger_label: String::new(),
        })
    }

    pub(super) async fn discover(self) -> Result<ConnectorDiscovery, NotStarted> {
        let base = api()?;
        let client = managed::client().await?;
        let get = |path: &str| {
            client
                .get(format!("{base}/{path}"))
                .header(ACCEPT, "application/vnd.github+json")
                .bearer_auth(&self.token)
        };
        let (user, _) = managed::page::<Account>(get("user")).await?;
        let mut sources = Vec::new();
        for number in 1..=managed::MAX_PAGES {
            let request = get(&format!("user/repos?per_page=100&page={number}"));
            let (repos, headers) = managed::page::<Vec<Repo>>(request).await?;
            for repo in repos {
                let id = repository(&repo.full_name)?;
                sources.push(ConnectorSource {
                    title: repo.full_name,
                    facts: [("repository".into(), id.clone())].into(),
                    id,
                });
            }
            let next = headers
                .get_all(LINK)
                .iter()
                .filter_map(|h| h.to_str().ok())
                .any(|h| h.contains(r#"rel="next""#));
            if !next {
                return Ok(ConnectorDiscovery {
                    account: user.login.to_ascii_lowercase(),
                    account_label: None,
                    sources,
                });
            }
        }
        Err(NotStarted::failure("too many pages of repositories"))
    }
}
