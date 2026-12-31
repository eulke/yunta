//! App grants discover the installation's repositories and bind each reader to the numeric
//! repository ID. A manual connection uses the token owner's repositories and login.
//! GitHub supplies pagination links, but only the page number changes in our requests.

use std::num::NonZeroU64;

use reqwest::header::{ACCEPT, LINK};
use serde::Deserialize;
use yunta_bridge::managed::{self, Installation};
use yunta_bridge::program::NotStarted;
use yunta_bridge::protocol::connectors::manifest::ListenerPurpose;
use yunta_bridge::protocol::connectors::{ConnectorDiscovery, ConnectorSource};
use yunta_bridge_github::Repository;
use yunta_connector_github::github::DEFAULT_GITHUB_API_URL;

use super::Options;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    #[serde(rename = "GITHUB_TOKEN")]
    token: Option<String>,
    #[serde(rename = "YUNTA_GITHUB_WEBHOOK_SECRET")]
    secret: String,
    #[serde(rename = "GITHUB_INSTALLATION_ID")]
    installation: Option<String>,
    #[serde(rename = "GITHUB_INSTALLATION_ACCOUNT")]
    owner: Option<String>,
    #[serde(rename = "GITHUB_BOT_LOGIN")]
    bot: Option<String>,
}

#[derive(Deserialize)]
struct Account {
    login: String,
}

#[derive(Deserialize)]
struct Repo {
    id: Option<NonZeroU64>,
    full_name: String,
}

#[derive(Deserialize)]
struct Repositories {
    repositories: Vec<Repo>,
}

fn invalid() -> NotStarted {
    NotStarted::option("invalid GitHub installation or repository")
}

pub(super) fn repository(full_name: &str, owner: Option<&str>) -> Result<String, NotStarted> {
    let valid = |part: &str| {
        !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    };
    let (account, _) = full_name.split_once('/').ok_or_else(invalid)?;
    Repository::parse(full_name)
        .filter(|_| full_name.split('/').all(valid))
        .filter(|_| owner.is_none_or(|owner| owner.eq_ignore_ascii_case(account)))
        .map(|repo| repo.to_string())
        .ok_or_else(invalid)
}

#[derive(Debug)]
pub(super) struct Binding {
    pub installation: NonZeroU64,
    pub repository: NonZeroU64,
    pub purpose: ListenerPurpose,
}

impl Credentials {
    fn api(&self) -> Result<String, NotStarted> {
        match (&self.installation, &self.owner, &self.bot) {
            (None, None, None) => managed::api_url("GITHUB_API_URL", DEFAULT_GITHUB_API_URL),
            (Some(id), Some(_), Some(_)) if id.parse::<NonZeroU64>().is_ok() => {
                managed::provider_url("GITHUB_API_URL", DEFAULT_GITHUB_API_URL)
            }
            _ => Err(invalid()),
        }
    }

    pub(super) fn configure(self, host: Installation) -> Result<Options, NotStarted> {
        let base = self.api()?;
        if self.token.is_some() != host.purpose.accepts_work()
            || host.purpose.sends_notices() && self.installation.is_none()
        {
            return Err(invalid());
        }
        let source = std::env::var("YUNTA_CONNECTOR_SOURCE").map_err(|_| invalid())?;
        let (repo, binding) = if let Some(installation) = self.installation {
            if self.bot.as_ref() != Some(&host.account) {
                return Err(invalid());
            }
            let name = std::env::var("YUNTA_GITHUB_REPOSITORY").map_err(|_| invalid())?;
            let binding = Binding {
                installation: installation.parse().map_err(|_| invalid())?,
                repository: source.parse().map_err(|_| invalid())?,
                purpose: host.purpose,
            };
            (repository(&name, self.owner.as_deref())?, Some(binding))
        } else {
            (repository(&source, None)?, None)
        };
        Ok(Options {
            binding,
            bridge: host.bridge,
            listen: host.listen,
            webhook_secret: self.secret,
            github_token: self.token,
            github_api_url: Some(base),
            repo: Some(repo),
            bot_account: host.account,
            trigger_label: String::new(),
        })
    }

    pub(super) async fn discover(self) -> Result<ConnectorDiscovery, NotStarted> {
        let base = self.api()?;
        let token = self.token.ok_or_else(invalid)?;
        let client = managed::client().await?;
        let get = |path: &str| {
            client
                .get(format!("{base}/{path}"))
                .header(ACCEPT, "application/vnd.github+json")
                .bearer_auth(&token)
        };
        let (account, account_label) = match (self.bot, self.owner.as_ref()) {
            (Some(bot), Some(owner)) => (bot.clone(), Some(format!("{owner} ({bot})"))),
            _ => {
                let (user, _) = managed::page::<Account>(get("user")).await?;
                (user.login.to_ascii_lowercase(), None)
            }
        };
        let mut sources = Vec::new();
        for number in 1..=managed::MAX_PAGES {
            let page = |path: &str| get(&format!("{path}?per_page=100&page={number}"));
            let (repos, headers) = if self.installation.is_some() {
                let (result, headers) =
                    managed::page::<Repositories>(page("installation/repositories")).await?;
                (result.repositories, headers)
            } else {
                managed::page::<Vec<Repo>>(page("user/repos")).await?
            };
            for repo in repos {
                let name = repository(&repo.full_name, self.owner.as_deref())?;
                let id = if self.installation.is_some() {
                    repo.id.ok_or_else(invalid)?.to_string()
                } else {
                    name.clone()
                };
                sources.push(ConnectorSource {
                    title: repo.full_name,
                    repository_host: self.installation.as_ref().map(|_| "github.com".into()),
                    repository_case_insensitive: self.installation.is_some(),
                    facts: [("repository".into(), name)].into(),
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
                    account,
                    account_label,
                    sources,
                });
            }
        }
        Err(NotStarted::failure("too many pages of repositories"))
    }
}
