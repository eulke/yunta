//! The program `yunta-bridge-jira`.

mod authorization;
mod discover;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::process::ExitCode;

use clap::builder::NonEmptyStringValueParser;
use clap::Parser;
use yunta_bridge::program::{self, said, BridgeOptions, NotStarted};
use yunta_bridge::protocol::error::ErrorCode;
use yunta_bridge::RunningBridge;
use yunta_bridge_jira::{
    description, JiraApiClient, JiraApiConfig, JiraBridgeConfig, JiraTransitions,
};

/// Connects Jira with Yunta. Issues and `/yunta` commands in comments start runs, and comments and
/// transitions tell what becomes of them.
#[derive(Debug, Parser)]
#[command(name = "yunta-bridge-jira", version)]
struct Options {
    #[arg(skip)]
    projects: Option<BTreeSet<String>>,
    #[command(flatten)]
    bridge: BridgeOptions,
    /// Address where Jira sends its webhooks.
    #[arg(long, default_value = "127.0.0.1:8782", value_name = "ADDR")]
    listen: SocketAddr,
    /// Secret that Jira signs its webhooks and its tokens with. It is required.
    #[arg(
        long,
        env = "YUNTA_JIRA_WEBHOOK_SECRET",
        hide_env_values = true,
        value_name = "SECRET"
    )]
    webhook_secret: Option<String>,
    /// Address of the Jira site, for the comments and the transitions. Without it the bridge writes
    /// nothing in Jira.
    #[arg(
        long,
        env = "YUNTA_JIRA_URL",
        hide_env_values = true,
        value_name = "URL"
    )]
    jira_url: Option<String>,
    /// Email of the account that writes in Jira. Without it the token is sent as a bearer token.
    #[arg(
        long,
        env = "YUNTA_JIRA_EMAIL",
        hide_env_values = true,
        value_name = "EMAIL"
    )]
    jira_email: Option<String>,
    /// API token of that account.
    #[arg(
        long,
        env = "YUNTA_JIRA_API_TOKEN",
        hide_env_values = true,
        value_name = "TOKEN"
    )]
    jira_api_token: Option<String>,
    /// Name of the site, which tells its issues from those of another. The bridges of two sites need
    /// two.
    #[arg(long, default_value = "jira", value_name = "SITE", value_parser = NonEmptyStringValueParser::new())]
    site_id: String,
    /// Issuer that the token of an Atlassian Connect app has to be from.
    #[arg(long, value_name = "ISSUER")]
    jwt_issuer: Option<String>,
    /// Audience that the token of an Atlassian Connect app has to be for.
    #[arg(long, value_name = "AUDIENCE")]
    jwt_audience: Option<String>,
    /// Account that writes the comments. The bridge leaves out what it does.
    #[arg(long, default_value = "yunta-bot", value_name = "ACCOUNT")]
    bot_account: String,
    /// Label that brings an issue to Yunta. Give an empty one on a server with workspaces, whose
    /// rules choose among all the issues.
    #[arg(long, default_value = "ai-ready", value_name = "LABEL")]
    trigger_label: String,
    /// Status that brings an issue to Yunta.
    #[arg(long, value_name = "STATUS")]
    trigger_status: Option<String>,
    /// Group whose people are of the organization. Give it once for each group. Without it everybody
    /// with an Atlassian account is.
    #[arg(long, value_name = "GROUP")]
    allowed_org_group: Vec<String>,
    /// Transition of an issue when a run opens a pull request.
    #[arg(long, value_name = "ID")]
    transition_in_review: Option<String>,
    /// Transition of an issue when its work is over.
    #[arg(long, value_name = "ID")]
    transition_done: Option<String>,
    /// Transition of an issue when a run waits for a person.
    #[arg(long, value_name = "ID")]
    transition_needs_human: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    use discover::Credentials;
    yunta_bridge::managed::launch(
        start,
        Credentials::discover,
        Credentials::configure,
        authorization::exchange,
    )
    .await
}

async fn start(options: Options) -> Result<RunningBridge, NotStarted> {
    let webhook_secret = secret_of(&options)?;
    let api = api_of(&options).await?;
    let Options { bridge: common, .. } = options;
    let bridge = common.connect(&description()).await?;
    let config = JiraBridgeConfig {
        projects: options.projects,
        listen: options.listen,
        webhook_secret,
        site_id: options.site_id,
        bot_account_id: options.bot_account,
        expected_jwt_iss: said(options.jwt_issuer),
        expected_jwt_aud: said(options.jwt_audience),
        trigger_label: options.trigger_label,
        trigger_status: said(options.trigger_status),
        allowed_org_groups: options.allowed_org_group,
        transitions: JiraTransitions {
            in_review: said(options.transition_in_review),
            done: said(options.transition_done),
            needs_human: said(options.transition_needs_human),
        },
        public_url: common.public_url(),
        reader: common.reader(&bridge),
        poll_interval: common.poll_interval(),
        deliveries: Some(common.file(&bridge, "deliveries.log")),
        place: common.place,
    };
    Ok(yunta_bridge_jira::start(config, bridge, api).await?)
}

/// The secret of the webhooks. An empty one would take an event that anybody signs.
fn secret_of(options: &Options) -> Result<String, NotStarted> {
    said(options.webhook_secret.clone()).ok_or_else(|| {
        let why = "Jira has to sign its webhooks. Give the secret in \
                   `YUNTA_JIRA_WEBHOOK_SECRET` or `--webhook-secret`.";
        NotStarted::option(why)
    })
}

/// What writes on the issues, when `options` say where they are.
async fn api_of(options: &Options) -> Result<Option<JiraApiClient>, NotStarted> {
    let Some(base_url) = said(options.jira_url.clone()) else {
        return Ok(None);
    };
    let config = JiraApiConfig {
        base_url,
        email: said(options.jira_email.clone()),
        api_token: said(options.jira_api_token.clone()).unwrap_or_default(),
    };
    let http = program::http_client().await?;
    let api = JiraApiClient::new(config, http);
    api.map(Some).map_err(|why| match why.code {
        ErrorCode::Invalid => NotStarted::option(format!(
            "`--jira-url` is not the address of a site, such as `https://acme.atlassian.net`: {}",
            why.problem
        )),
        _ => why.into(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn options(more: &[&str]) -> Result<Options, clap::Error> {
        let always = [
            "yunta-bridge-jira",
            "--server=http://127.0.0.1:1",
            "--token=t",
        ];
        Options::try_parse_from(always.iter().chain(more))
    }

    #[test]
    fn it_starts_with_what_the_manual_says() {
        let shown = yunta_testkit::manual::bridge_commands("jira").unwrap();
        assert!(!shown.is_empty());
        for command in shown {
            // The manual keeps secrets in the environment.
            let words = command.words.iter().map(String::as_str);
            let words: Vec<_> = ["--webhook-secret=s"].into_iter().chain(words).collect();
            let read = options(&words);
            assert!(read.is_ok(), "{}: {read:?}", command.place);
            assert!(secret_of(&read.unwrap()).is_ok(), "{}", command.place);
        }
    }

    /// Whoever starts it reads in one line what is missing, instead of a list of all the options.
    #[test]
    fn a_secret_that_says_nothing_is_none() {
        let secret = |more: &[&str]| secret_of(&options(more).unwrap());
        assert_eq!(secret(&["--webhook-secret=s"]).unwrap(), "s");
        for empty in ["--webhook-secret=", "--webhook-secret= "] {
            let why = secret(&[empty]).unwrap_err().to_string();
            for name in ["--webhook-secret", "YUNTA_JIRA_WEBHOOK_SECRET"] {
                assert!(why.contains(name), "{why}");
            }
            assert_eq!(why.lines().count(), 1, "{why}");
        }
    }

    #[tokio::test]
    async fn it_writes_in_jira_only_with_an_address_that_is_one() {
        let api = async |more: &[&str]| api_of(&options(more).unwrap()).await;
        for (address, writes) in [
            ("--jira-url=", false),
            ("--jira-url=https://acme.test", true),
        ] {
            assert_eq!(
                api(&[address]).await.unwrap().is_some(),
                writes,
                "{address}"
            );
        }
        for address in ["--jira-url=acme", "--jira-url=file:///acme"] {
            let Err(why) = api(&[address]).await else {
                panic!("{address} is no address of a site");
            };
            let why = why.to_string();
            assert!(why.starts_with("`--jira-url` is not"), "{why}");
            assert_eq!(why.lines().count(), 1, "{why}");
        }
    }

    /// Two sites with one name would take each other's issues, and an empty name reads as none.
    #[test]
    fn a_site_has_a_name() {
        assert!(options(&["--site-id="]).is_err());
        assert_eq!(options(&[]).unwrap().site_id, "jira");
    }
}
