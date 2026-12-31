//! A managed connection belongs to one Jira Cloud site. Only the site hostname enters the
//! issue references and project facts. No URL from a project page receives credentials.

use std::collections::BTreeSet;

use serde::Deserialize;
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
    email: Option<String>,
    #[serde(rename = "JIRA_CLOUD_ID")]
    cloud_id: Option<String>,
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
    fn parse(address: &str, cloud_id: Option<&str>) -> Result<Self, NotStarted> {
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
        let default = if cloud_id.is_some() {
            "https://api.atlassian.com"
        } else {
            &address
        };
        let mut api = managed::provider_url("YUNTA_JIRA_API_URL", default)?;
        if let Some(id) = cloud_id {
            if id.len() != 36
                || !id.bytes().enumerate().all(|(i, b)| match i {
                    8 | 13 | 18 | 23 => b == b'-',
                    _ => b.is_ascii_hexdigit(),
                })
            {
                return Err(invalid());
            }
            api.push_str(&format!("/ex/jira/{id}"));
        }
        Ok(Self {
            hostname: host.into(),
            api,
        })
    }
}

fn valid_project(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Credentials {
    fn site(&self) -> Result<Site, NotStarted> {
        if self.email.is_some() == self.cloud_id.is_some() {
            return Err(NotStarted::option("invalid Jira credentials"));
        }
        Site::parse(&self.site, self.cloud_id.as_deref())
    }

    pub(super) fn configure(self, host: Installation) -> Result<Options, NotStarted> {
        let site = self.site()?;
        let invalid = || NotStarted::option("invalid linked Jira projects");
        let projects = match std::env::var("YUNTA_JIRA_PROJECTS") {
            Err(std::env::VarError::NotPresent) if self.cloud_id.is_none() => None,
            Ok(keys) => {
                let keys: BTreeSet<String> = serde_json::from_str(&keys).map_err(|_| invalid())?;
                if keys.is_empty() || !keys.iter().all(|key| valid_project(key)) {
                    return Err(invalid());
                }
                Some(keys)
            }
            _ => return Err(invalid()),
        };
        Ok(Options {
            projects,
            bridge: host.bridge,
            listen: host.listen,
            webhook_secret: Some(self.secret),
            jira_url: Some(site.api),
            jira_email: self.email,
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
        let site = self.site()?;
        let client = managed::client().await?;
        let get = |path: &str| {
            let request = client.get(format!("{}/rest/api/3/{path}", site.api));
            match self.email.as_ref() {
                Some(email) => request.basic_auth(email, Some(&self.token)),
                None => request.bearer_auth(&self.token),
            }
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
                if !valid_project(&key) {
                    return Err(NotStarted::failure("invalid Jira project key"));
                }
                sources.push(ConnectorSource {
                    repository_host: None,
                    repository_case_insensitive: false,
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
