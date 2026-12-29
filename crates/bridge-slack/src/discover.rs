//! The bot token identifies one Slack workspace. Request signatures use a separate secret.
//! A cursor can follow an empty page when Slack filters out archived channels.

use std::collections::BTreeSet;

use serde::Deserialize;
use url::Url;
use yunta_bridge::managed::{self, Installation};
use yunta_bridge::program::NotStarted;
use yunta_bridge::protocol::connectors::{ConnectorDiscovery, ConnectorSource};
use yunta_bridge_slack::{Place, DEFAULT_SLACK_API_URL};

use super::Options;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    #[serde(rename = "YUNTA_SLACK_BOT_TOKEN")]
    token: String,
    #[serde(rename = "YUNTA_SLACK_SIGNING_SECRET")]
    secret: String,
}

#[derive(Deserialize)]
struct Auth {
    ok: bool,
    team_id: String,
    team: Option<String>,
    user_id: String,
    user: Option<String>,
    bot_id: String,
}

impl Auth {
    fn account_label(&self) -> Option<String> {
        let visible = |name: &&str| !name.is_empty() && !name.contains('@');
        let team = self.team.as_deref().map(str::trim).filter(visible)?;
        Some(match self.user.as_deref().map(str::trim).filter(visible) {
            Some(user) => format!("{team} ({user})"),
            None => team.to_owned(),
        })
    }
}

#[derive(Deserialize)]
struct Page {
    ok: bool,
    channels: Vec<Channel>,
    response_metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Channel {
    id: String,
    name: String,
    #[serde(default)]
    is_archived: bool,
}

fn api() -> Result<String, NotStarted> {
    managed::api_url("YUNTA_SLACK_API_URL", DEFAULT_SLACK_API_URL)
}

impl Credentials {
    pub(super) fn configure(self, host: Installation) -> Result<Options, NotStarted> {
        Ok(Options {
            bridge: host.bridge,
            listen: host.listen,
            signing_secret: self.secret,
            bot_token: Some(self.token),
            slack_api_url: Some(api()?),
            bot_user: host.account,
            channel: None,
            allowed_users: Vec::new(),
        })
    }

    pub(super) async fn discover(self) -> Result<ConnectorDiscovery, NotStarted> {
        let base = api()?;
        let client = managed::client().await?;
        let auth = client
            .post(format!("{base}/auth.test"))
            .bearer_auth(&self.token);
        let (bot, _) = managed::page::<Auth>(auth).await?;
        if !bot.ok || bot.bot_id.trim().is_empty() || bot.team_id.trim().is_empty() {
            return Err(NotStarted::option("use a Slack bot token"));
        }
        let list = Url::parse(&format!("{base}/conversations.list?types=public_channel,private_channel&exclude_archived=true&limit=200"))
            .map_err(|_| NotStarted::option("invalid Slack API URL"))?;
        let mut url = list.clone();
        let mut cursors = BTreeSet::new();
        let mut sources = Vec::new();
        for _ in 0..managed::MAX_PAGES {
            let request = client.get(url).bearer_auth(&self.token);
            let (page, _) = managed::page::<Page>(request).await?;
            if !page.ok {
                return Err(NotStarted::failure("Slack refused the list of channels"));
            }
            for channel in page.channels.into_iter().filter(|ch| !ch.is_archived) {
                let place = Place::of_channel(&format!("{}/{}", bot.team_id, channel.id))
                    .ok_or_else(|| NotStarted::failure("invalid Slack channel"))?;
                let id = place.to_string();
                sources.push(ConnectorSource {
                    title: format!("#{}", channel.name),
                    facts: [("channel".into(), id.clone())].into(),
                    id,
                });
            }
            let next = page.response_metadata.and_then(|meta| meta.next_cursor);
            let Some(cursor) = next.filter(|value| !value.is_empty()) else {
                return Ok(ConnectorDiscovery {
                    account_label: bot.account_label(),
                    account: bot.user_id,
                    sources,
                });
            };
            url = list.clone();
            url.query_pairs_mut().append_pair("cursor", &cursor);
            if !cursors.insert(cursor) {
                return Err(NotStarted::failure("Slack repeated a page cursor"));
            }
        }
        Err(NotStarted::failure("too many pages of channels"))
    }
}
