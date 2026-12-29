//! A managed connection belongs to one Jira Cloud site. Only the site hostname enters the
//! issue references and project facts. No URL from a project page receives credentials.

use serde::Deserialize;
use url::{Host, Url};
use yunta_bridge::managed::{self, Installation};
use yunta_bridge::program::NotStarted;
use yunta_bridge::protocol::connectors::{ConnectorDiscovery, ConnectorSource};

use super::Options;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    #[serde(rename = "YUNTA_JIRA_URL")]
    site: String,
    #[serde(rename = "YUNTA_JIRA_EMAIL")]
    email: String,
    #[serde(rename = "YUNTA_JIRA_API_TOKEN")]
    token: String,
    #[serde(rename = "YUNTA_JIRA_WEBHOOK_SECRET")]
    secret: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
    account_id: String,
    display_name: Option<String>,
    active: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    values: Vec<Project>,
    is_last: bool,
    start_at: Option<usize>,
}

#[derive(Deserialize)]
struct Project {
    key: String,
    name: String,
}

struct Site {
    hostname: String,
    api: String,
}

impl Site {
    fn parse(address: &str) -> Result<Self, NotStarted> {
        let invalid = || NotStarted::option("use a Jira Cloud site address");
        let address = address
            .strip_suffix('/')
            .unwrap_or(address)
            .to_ascii_lowercase();
        let host = address.strip_prefix("https://").ok_or_else(invalid)?;
        let tenant = host.strip_suffix(".atlassian.net").ok_or_else(invalid)?;
        // Require one DNS label as written. URL normalization could hide a path or user info.
        if tenant.is_empty()
            || tenant.len() > 63
            || tenant.starts_with('-')
            || tenant.ends_with('-')
            || !tenant
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid());
        }
        let api = managed::api_url("YUNTA_JIRA_API_URL", &address)?;
        if api != address {
            let local = match Url::parse(&api).map_err(|_| invalid())?.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if !local {
                return Err(invalid());
            }
        }
        Ok(Self {
            hostname: host.into(),
            api,
        })
    }
}

impl Credentials {
    pub(super) fn configure(self, host: Installation) -> Result<Options, NotStarted> {
        let site = Site::parse(&self.site)?;
        Ok(Options {
            bridge: host.bridge,
            listen: host.listen,
            webhook_secret: Some(self.secret),
            jira_url: Some(site.api),
            jira_email: Some(self.email),
            jira_api_token: Some(self.token),
            site_id: site.hostname,
            jwt_issuer: None,
            jwt_audience: None,
            bot_account: host.account,
            trigger_label: String::new(),
            trigger_status: None,
            allowed_org_group: Vec::new(),
            transition_in_review: None,
            transition_done: None,
            transition_needs_human: None,
        })
    }

    pub(super) async fn discover(self) -> Result<ConnectorDiscovery, NotStarted> {
        let site = Site::parse(&self.site)?;
        let client = managed::client().await?;
        let get = |path: &str| {
            client
                .get(format!("{}/rest/api/3/{path}", site.api))
                .basic_auth(&self.email, Some(&self.token))
        };
        let (user, _) = managed::page::<User>(get("myself")).await?;
        if user.active == Some(false) {
            return Err(NotStarted::option("the Jira account is inactive"));
        }
        let mut sources = Vec::new();
        for _ in 0..managed::MAX_PAGES {
            let offset = sources.len();
            let request = get(&format!("project/search?startAt={offset}&maxResults=100"));
            let (page, _) = managed::page::<Page>(request).await?;
            if page.start_at.is_some_and(|at| at != offset)
                || (page.values.is_empty() && !page.is_last)
            {
                return Err(NotStarted::failure("incomplete page of Jira projects"));
            }
            for Project { key, name } in page.values {
                if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(NotStarted::failure("invalid Jira project key"));
                }
                sources.push(ConnectorSource {
                    id: format!("{}/{key}", site.hostname),
                    title: format!("{name} ({key})"),
                    facts: [
                        ("site".into(), site.hostname.clone()),
                        ("project".into(), key),
                    ]
                    .into(),
                });
            }
            if page.is_last {
                let name = user.display_name.as_deref().map(str::trim);
                let label = match name.filter(|name| !name.is_empty() && !name.contains('@')) {
                    Some(name) => format!("{} ({name})", site.hostname),
                    None => site.hostname,
                };
                return Ok(ConnectorDiscovery {
                    account: user.account_id,
                    account_label: Some(label),
                    sources,
                });
            }
        }
        Err(NotStarted::failure("too many pages of Jira projects"))
    }
}
