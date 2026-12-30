//! The program `yunta-bridge-slack`.

mod authorization;
mod discover;

use std::net::SocketAddr;
use std::process::ExitCode;

use clap::builder::NonEmptyStringValueParser;
use clap::Parser;
use yunta_bridge::program::{self, said, BridgeOptions, NotStarted};
use yunta_bridge::protocol::error::ErrorCode;
use yunta_bridge::RunningBridge;
use yunta_bridge_slack::{
    description, Place, SlackApiClient, SlackBridgeConfig, SlackWorkspace, DEFAULT_SLACK_API_URL,
};

/// Connects Slack with Yunta. `/yunta` commands and mentions ask for work, and people answer what a
/// run asks in its thread.
#[derive(Debug, Parser)]
#[command(name = "yunta-bridge-slack", version)]
struct Options {
    #[arg(skip)]
    workspace: Option<SlackWorkspace>,
    #[command(flatten)]
    bridge: BridgeOptions,
    /// Address where Slack sends its events, commands and interactions.
    #[arg(long, default_value = "127.0.0.1:8783", value_name = "ADDR")]
    listen: SocketAddr,
    /// Secret that Slack signs its requests with.
    #[arg(long, env = "YUNTA_SLACK_SIGNING_SECRET", hide_env_values = true, value_name = "SECRET", value_parser = NonEmptyStringValueParser::new())]
    signing_secret: String,
    /// Bot token (`xoxb-...`) of the Slack app. Without it the bridge writes no messages.
    #[arg(
        long,
        env = "YUNTA_SLACK_BOT_TOKEN",
        hide_env_values = true,
        value_name = "TOKEN"
    )]
    bot_token: Option<String>,
    /// Channel that hears of the runs nobody asked for in Slack, with the workspace it is in:
    /// `T012/C345`.
    #[arg(long, env = "YUNTA_SLACK_CHANNEL", value_name = "CHANNEL")]
    channel: Option<String>,
    /// Address of the Slack Web API, `https://slack.com/api` unless another is given.
    #[arg(long, env = "YUNTA_SLACK_API_URL", value_name = "URL")]
    slack_api_url: Option<String>,
    /// Id of the user the bridge writes as. The bridge leaves out what it does.
    #[arg(long, default_value = "yunta-bot", value_name = "USER")]
    bot_user: String,
    /// Id of a Slack user who may use the bridge, and whose requests it vouches for. Repeat it for
    /// each. Without it everybody may, and nobody is vouched for.
    #[arg(long = "allowed-user", value_name = "USER")]
    allowed_users: Vec<String>,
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
    let api = api_of(&options).await?;
    let default_channel = default_channel(&options)?;
    let Options {
        bridge: common,
        listen,
        signing_secret,
        bot_user,
        allowed_users,
        ..
    } = options;
    let bridge = common.connect(&description()).await?;
    let config = SlackBridgeConfig {
        workspace: options.workspace,
        listen,
        signing_secret,
        bot_user,
        default_channel,
        allowed_users: allowed_users.into_iter().collect(),
        public_url: common.public_url(),
        reader: common.reader(&bridge),
        poll_interval: common.poll_interval(),
        deliveries: Some(common.file(&bridge, "deliveries.log")),
        place: common.place,
    };
    Ok(yunta_bridge_slack::start(config, bridge, api).await?)
}

/// The channel that `--channel` names.
fn default_channel(options: &Options) -> Result<Option<Place>, NotStarted> {
    let Some(written) = said(options.channel.clone()) else {
        return Ok(None);
    };
    let channel = Place::of_channel(&written).ok_or_else(|| {
        NotStarted::option(format!(
            "`--channel`: `{written}` needs the workspace and the channel, as `T012/C345`"
        ))
    })?;
    Ok(Some(channel))
}

/// What writes in Slack, when `options` have a token for it.
async fn api_of(options: &Options) -> Result<Option<SlackApiClient>, NotStarted> {
    let address = said(options.slack_api_url.clone());
    let address = address.as_deref().unwrap_or(DEFAULT_SLACK_API_URL);
    let Some(token) = said(options.bot_token.clone()) else {
        return Ok(None);
    };
    let http = program::http_client().await?;
    let api = SlackApiClient::new(address, token, http).map_err(|why| match why.code {
        ErrorCode::Invalid => NotStarted::option(format!("`--slack-api-url`: {}", why.problem)),
        _ => NotStarted::failure(yunta_bridge::render::views::present_error(&why).inline_text()),
    })?;
    Ok(Some(api))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn options(more: &[&str]) -> Result<Options, clap::Error> {
        let always = [
            "yunta-bridge-slack",
            "--server=http://127.0.0.1:1",
            "--token=t",
        ];
        Options::try_parse_from(always.iter().chain(more))
    }

    #[test]
    fn it_starts_with_what_the_manual_says() {
        let shown = yunta_testkit::manual::bridge_commands("slack").unwrap();
        assert!(!shown.is_empty());
        for command in shown {
            // The manual keeps secrets in the environment.
            let words = command.words.iter().map(String::as_str);
            let words: Vec<_> = ["--signing-secret=s"].into_iter().chain(words).collect();
            let read = options(&words);
            assert!(read.is_ok(), "{}: {read:?}", command.place);
        }
    }

    /// An empty secret would take a request that anybody signs, so the program does not start.
    #[test]
    fn a_secret_that_says_nothing_is_none() {
        assert!(options(&["--signing-secret", ""]).is_err());
        assert!(options(&["--signing-secret", "s"]).is_ok());
    }

    /// Each `--allowed-user` is one more person, and nobody is let in by leaving a place out: the
    /// project and the workflow stay unsaid, for the rules of the server to say.
    #[test]
    fn an_option_that_is_left_out_says_nothing() {
        let given = options(&[
            "--signing-secret=s",
            "--allowed-user=U1",
            "--allowed-user",
            "U2",
        ]);
        let given = given.unwrap();
        assert_eq!(given.allowed_users, ["U1", "U2"]);
        assert_eq!(given.bridge.place, yunta_bridge::DefaultPlace::default());
        assert_eq!(given.listen.port(), 8783);
        assert_eq!(given.bot_user, "yunta-bot");
    }

    /// A reply in the channel finds its run by the workspace too, so one that is left out is said
    /// before anything is told there.
    #[test]
    fn a_channel_comes_with_its_workspace() {
        let channel = |written: &str| {
            let options = options(&["--signing-secret=s", "--channel", written]).unwrap();
            default_channel(&options)
        };
        assert_eq!(channel("").unwrap(), None);
        let known = channel("T012/C345").unwrap();
        assert_eq!(known.unwrap().to_string(), "T012/C345");
        for wrong in ["C345", "T012/", "/C345", "T012/C345/1718.0042"] {
            let refused = channel(wrong).unwrap_err().to_string();
            assert!(refused.starts_with("`--channel`: "), "{refused}");
        }
    }

    /// The address is wrong before the server is asked for anything, and one that is empty is the
    /// one of Slack.
    #[tokio::test]
    async fn an_address_of_slack_makes_sense_or_the_program_says_so() {
        let api = async |more: &[&str]| {
            let always = ["--signing-secret=s"];
            let options: Vec<_> = always.iter().chain(more).copied().collect();
            api_of(&self::options(&options).unwrap()).await
        };
        for silent in [&[][..], &["--bot-token="]] {
            assert!(api(silent).await.unwrap().is_none(), "{silent:?}");
        }
        for taken in ["", "http://127.0.0.1:9/api"] {
            let taken = api(&["--bot-token=x", "--slack-api-url", taken]).await;
            assert!(taken.unwrap().is_some());
        }
        for wrong in ["slack.com/api", "ftp://slack.com/api"] {
            let refused = api(&["--bot-token=x", "--slack-api-url", wrong]).await;
            let refused = refused.err().unwrap().to_string();
            assert!(refused.starts_with("`--slack-api-url`: "), "{refused}");
        }
    }
}
