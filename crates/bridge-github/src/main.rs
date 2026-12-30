//! The program `yunta-bridge-github`.

mod authorization;
mod discover;
mod forge;

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use clap::builder::NonEmptyStringValueParser;
use clap::Parser;
use yunta_bridge::program::{self, said, BridgeOptions, NotStarted};
use yunta_bridge::RunningBridge;
use yunta_bridge_github::{description, AppRepository, GitHubBridgeConfig, Repository};
use yunta_connector_github::github::{parse_github_owner_repo, GitHubForge, GitHubForgeConfig};
use yunta_forge::port::{ForgePort, UnconfiguredForge};

/// Connects GitHub with Yunta. Issues and `/yunta` commands in comments start runs, and comments tell
/// what becomes of them.
#[derive(Debug, Parser)]
#[command(name = "yunta-bridge-github", version)]
struct Options {
    #[arg(skip)]
    binding: Option<discover::Binding>,
    #[command(flatten)]
    bridge: BridgeOptions,
    /// Address where GitHub sends its webhooks.
    #[arg(long, default_value = "127.0.0.1:8781", value_name = "ADDR")]
    listen: SocketAddr,
    /// Secret that GitHub signs its webhooks with.
    #[arg(long, env = "YUNTA_GITHUB_WEBHOOK_SECRET", hide_env_values = true, value_name = "SECRET", value_parser = NonEmptyStringValueParser::new())]
    webhook_secret: String,
    /// Repository the bridge is for, as `owner/repo`. Without it the bridge takes the webhooks of any
    /// repository and writes no comments.
    #[arg(long, env = "YUNTA_GITHUB_REPO", value_name = "OWNER/REPO")]
    repo: Option<String>,
    /// Token of the GitHub API, for the comments.
    #[arg(
        long,
        env = "GITHUB_TOKEN",
        hide_env_values = true,
        value_name = "TOKEN"
    )]
    github_token: Option<String>,
    /// Address of the GitHub API, for a GitHub Enterprise Server.
    #[arg(long, env = "GITHUB_API_URL", value_name = "URL")]
    github_api_url: Option<String>,
    /// Login or account id that writes the comments. The bridge leaves out what it does.
    #[arg(long, default_value = "yunta-bot", value_name = "ACCOUNT")]
    bot_account: String,
    /// Label that brings an issue to Yunta. Give an empty one on a server with workspaces, whose
    /// rules choose among all the issues.
    #[arg(long, default_value = "ai-ready", value_name = "LABEL")]
    trigger_label: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    use discover::Credentials;
    if std::env::var("YUNTA_CONNECTOR_MODE").as_deref() == Ok("forge") {
        return forge::serve().await;
    }
    yunta_bridge::managed::launch(
        start,
        Credentials::discover,
        Credentials::configure,
        authorization::exchange,
    )
    .await
}

async fn start(options: Options) -> Result<RunningBridge, NotStarted> {
    let (repository, forge) = forge_of(&options).await?;
    let installation = if let Some(binding) = options.binding {
        let (Some(base), Some(repo)) = (&options.github_api_url, &repository) else {
            return Err(NotStarted::option("incomplete GitHub App installation"));
        };
        let lookup = match &options.github_token {
            Some(token) => Some(Arc::new(
                yunta_bridge::managed::client()
                    .await?
                    .get(format!("{base}/repos/{repo}"))
                    .bearer_auth(token),
            )),
            None => None,
        };
        Some(AppRepository {
            installation_id: binding.installation,
            repository_id: binding.repository,
            purpose: binding.purpose,
            lookup,
        })
    } else {
        None
    };
    let Options {
        bridge: common,
        listen,
        webhook_secret,
        bot_account,
        trigger_label,
        ..
    } = options;
    let bridge = common.connect(&description()).await?;
    let config = GitHubBridgeConfig {
        installation,
        listen,
        webhook_secret,
        bot_account,
        trigger_label,
        repository,
        public_url: common.public_url(),
        reader: common.reader(&bridge),
        poll_interval: common.poll_interval(),
        deliveries: Some(common.file(&bridge, "deliveries.log")),
        place: common.place,
    };
    Ok(yunta_bridge_github::start(config, bridge, forge).await?)
}

/// The repository that `options` name, and what writes the comments there.
async fn forge_of(
    options: &Options,
) -> Result<(Option<Repository>, Arc<dyn ForgePort>), NotStarted> {
    let Some(repo) = said(options.repo.clone()) else {
        let hint = "configure `--repo <owner/repo>` and `--github-token` to post GitHub comments";
        return Ok((None, Arc::new(UnconfiguredForge::new(hint))));
    };
    let named = parse_github_owner_repo(&repo);
    let Some((owner, name)) = named else {
        let why = format!("`--repo {repo}` is not a repository, such as `acme/shop`");
        return Err(NotStarted::option(why));
    };
    let repository = Repository::parse(&format!("{owner}/{name}"));
    if options
        .binding
        .as_ref()
        .is_some_and(|binding| !binding.purpose.accepts_work())
    {
        return Ok((
            repository,
            Arc::new(UnconfiguredForge::new(
                "This listener only forwards pull request changes.",
            )),
        ));
    }
    let token = said(options.github_token.clone())
        .ok_or_else(|| NotStarted::option("`--repo` needs `--github-token` or `GITHUB_TOKEN`"))?;
    let mut config = GitHubForgeConfig::new(owner, name, token);
    if let Some(address) = said(options.github_api_url.clone()) {
        config = config.with_api_base_url(address);
    }
    let http = program::http_client().await?;
    let forge = GitHubForge::new(config, http)
        .map_err(|why| NotStarted::failure(format!("cannot reach the GitHub API: {why}")))?;
    Ok((repository, Arc::new(forge)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn options(more: &[&str]) -> Result<Options, clap::Error> {
        let always = [
            "yunta-bridge-github",
            "--server=http://127.0.0.1:1",
            "--token=t",
        ];
        Options::try_parse_from(always.iter().chain(more))
    }

    #[test]
    fn it_starts_with_what_the_manual_says() {
        let shown = yunta_testkit::manual::bridge_commands("github").unwrap();
        assert!(!shown.is_empty());
        for command in shown {
            // The manual keeps secrets in the environment.
            let words = command.words.iter().map(String::as_str);
            let words: Vec<_> = ["--webhook-secret=s"].into_iter().chain(words).collect();
            let read = options(&words);
            assert!(read.is_ok(), "{}: {read:?}", command.place);
        }
    }

    /// An empty secret would take an event that anybody signs, so the program does not start.
    #[test]
    fn a_secret_that_says_nothing_is_none() {
        assert!(options(&["--webhook-secret", ""]).is_err());
        assert!(options(&["--webhook-secret", "s"]).is_ok());
    }

    /// Without its repository the bridge cannot write, and with it it needs a way to.
    #[tokio::test]
    async fn a_repository_comes_with_a_token() {
        let forge = async |more: &[&str]| {
            let always = ["--webhook-secret=s"];
            let options: Vec<_> = always.iter().chain(more).copied().collect();
            forge_of(&self::options(&options).unwrap()).await
        };
        for refused in [
            &["--repo=acme"][..],
            &["--repo=acme/shop", "--github-token="],
        ] {
            assert!(forge(refused).await.is_err(), "{refused:?}");
        }
        for (repo, expected) in [("--repo=", None), ("--repo=Acme/Shop", Some("acme/shop"))] {
            let (repository, _) = forge(&[repo, "--github-token=t"]).await.unwrap();
            assert_eq!(repository.as_ref().map(Repository::as_str), expected);
        }
    }
}
