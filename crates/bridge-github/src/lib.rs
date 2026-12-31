//! The bridge between GitHub and Yunta, a program of its own: `yunta-bridge-github`.
//!
//! An issue with the trigger label asks for runs, and so does `/yunta run` in a comment. Every other
//! `/yunta` command goes to a run of the issue or the pull request it is written on. What a run asks
//! and how it ends is told there in comments. All that Yunta knows of it is a reference, a few facts
//! and the accounts of people: what an issue, a pull request or a comment is belongs here.
//!
//! On a server with workspaces the runs belong to teams, and people of no team read the issue. So
//! there an issue asks for work and nothing else: no command goes to a run, and the server tells a
//! bridge nothing of what the runs do.
//!
//! - `ticket`: an issue or a pull request, from its reference and from its web address.
//! - `webhook`: what GitHub sends, and what becomes of each event.
//! - `command`: the `/yunta` command of a comment, and what its writer is answered.
//! - `update`: what happens in the runs, and where each thing is told.
//! - `comment`: the text of the comments.

mod command;
mod comment;
mod ticket;
mod update;
mod webhook;

use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use yunta_bridge::deliveries::Deliveries;
use yunta_bridge::domain::bridges::{BridgeDescription, BridgeField};
use yunta_bridge::domain::id::FactName;
use yunta_bridge::protocol::connectors::manifest::ListenerPurpose;
use yunta_bridge::protocol::error::{ErrorCode, ProtocolError};
use yunta_bridge::protocol::views::RunView;
use yunta_bridge::{Bridge, DefaultPlace, RunningBridge};
use yunta_forge::port::{ForgeError, ForgePort};

pub use ticket::Repository;

/// The repository an item is in, `acme/shop`.
const REPOSITORY: FactName = FactName::from_static("repository");

/// What an item is: `Issue` or `PullRequest`.
const TYPE: FactName = FactName::from_static("type");

/// The GitHub App installation and the immutable repository ID that this listener serves.
#[derive(Debug, Clone)]
pub struct AppRepository {
    pub installation_id: NonZeroU64,
    pub repository_id: NonZeroU64,
    pub purpose: ListenerPurpose,
    /// Only a listener with incoming work has credentials for comments.
    pub lookup: Option<Arc<reqwest::RequestBuilder>>,
}

impl AppRepository {
    async fn verify(&self) -> Result<(), ProtocolError> {
        #[derive(serde::Deserialize)]
        struct Current {
            id: NonZeroU64,
        }
        let unavailable = || {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("github_repository"),
                "GitHub could not confirm the repository.",
            )
        };
        let request = self
            .lookup
            .as_ref()
            .and_then(|lookup| lookup.try_clone())
            .ok_or_else(unavailable)?;
        let (current, _) = yunta_bridge::managed::page::<Current>(request)
            .await
            .map_err(|_| unavailable())?;
        if current.id != self.repository_id {
            return Err(ProtocolError::new(
                ErrorCode::Forbidden,
                Some("github_repository_mismatch"),
                "The GitHub repository no longer matches this connection.",
            ));
        }
        Ok(())
    }
}

/// How the bridge is set up.
#[derive(Debug, Clone)]
pub struct GitHubBridgeConfig {
    /// Present only for a managed app grant.
    pub installation: Option<AppRepository>,
    /// Where GitHub sends its events.
    pub listen: SocketAddr,
    /// What GitHub signs its events with. An empty one takes none.
    pub webhook_secret: String,
    /// The login or the account id that writes the comments, whose own events are left out.
    pub bot_account: String,
    /// The label that brings an issue to Yunta. An empty label leaves the choice to server rules
    /// for a managed connector or a server with workspaces. Otherwise only commands ask for work.
    pub trigger_label: String,
    /// The only repository the bridge is for, or `None` for all those that send it their events.
    pub repository: Option<Repository>,
    pub place: DefaultPlace,
    /// Where people open Yunta, for the links in the comments.
    pub public_url: Option<String>,
    /// The name of this program among the readers of events.
    pub reader: String,
    pub poll_interval: Duration,
    /// Where the names of what was handled are kept, for the next start.
    pub deliveries: Option<PathBuf>,
}

/// The bridge at work.
struct GitHub {
    bridge: Bridge,
    /// What writes the comments. Its repository is the one of the bridge.
    forge: Arc<dyn ForgePort>,
    deliveries: Deliveries,
    config: GitHubBridgeConfig,
}

/// How the bridge presents itself: the facts of its items, and what a person's account is.
#[must_use]
pub fn description() -> BridgeDescription {
    let field = |title: &str, example: &str, hint: Option<&str>| BridgeField {
        title: title.into(),
        example: example.into(),
        hint: hint.map(Into::into),
    };
    let one_of_two = "Issue or PullRequest";
    BridgeDescription {
        facts: [
            (REPOSITORY, field("Repository", "acme/shop", None)),
            (TYPE, field("Type", "Issue", Some(one_of_two))),
        ]
        .into(),
        account: Some(field("GitHub login", "octocat", Some("In lowercase"))),
        ..BridgeDescription::new("GitHub", env!("CARGO_PKG_VERSION"))
    }
}

/// Puts `bridge` at work as `config` says: it takes the events of GitHub, and writes its comments
/// through `forge`.
pub async fn start(
    config: GitHubBridgeConfig,
    bridge: Bridge,
    forge: Arc<dyn ForgePort>,
) -> Result<RunningBridge, ProtocolError> {
    let mut running = RunningBridge::new(&bridge);
    let github = Arc::new(GitHub {
        bridge,
        forge,
        deliveries: Deliveries::open(config.deliveries.clone()).await,
        config,
    });
    let GitHubBridgeConfig {
        listen,
        ref reader,
        poll_interval,
        ..
    } = github.config;
    if github.purpose().accepts_work() {
        let of_runs = Arc::clone(&github);
        let on_event = move |event| {
            let github = Arc::clone(&of_runs);
            async move { github.tell(event).await }
        };
        running
            .follow(reader.clone(), poll_interval, on_event)
            .await?;
    }
    running
        .listen(listen, webhook::routes(Arc::clone(&github)))
        .await?;
    Ok(running)
}

impl GitHub {
    fn purpose(&self) -> ListenerPurpose {
        self.config
            .installation
            .as_ref()
            .map_or(ListenerPurpose::Work, |app| app.purpose)
    }

    /// The same pull request URL can appear on runs from different connections. A managed
    /// listener also needs a reference that names this connection and its repository.
    fn handles(&self, run: &RunView) -> bool {
        self.config.installation.is_none()
            || self
                .bridge
                .things_of(run)
                .filter_map(ticket::Ticket::parse)
                .any(|ticket| Some(ticket.repository()) == self.config.repository.as_ref())
    }

    /// Writes `text` as a comment on the issue or the pull request `number`, unless the comment that
    /// has this `name` is there already.
    async fn comment_once(
        &self,
        name: &str,
        number: u64,
        text: String,
    ) -> Result<(), ProtocolError> {
        let name = format!("comment/{name}");
        let forge = Arc::clone(&self.forge);
        let written = async move {
            if let Some(installation) = &self.config.installation {
                installation.verify().await?;
            }
            let written =
                tokio::task::spawn_blocking(move || forge.post_comment(number, &text)).await;
            let written = written.map_err(|lost| {
                tracing::warn!(%lost, number, "GitHub comment task failed");
                ProtocolError::internal("Could not complete the GitHub comment request.")
            })?;
            written.map_err(not_written)
        };
        self.deliveries.once(&name, written).await
    }
}

/// Why GitHub did not take a comment, as the bridge judges whether to try it again.
fn not_written(why: ForgeError) -> ProtocolError {
    let refused = |code, rule, why| ProtocolError::new(code, Some(rule), why);
    match why {
        ForgeError::NotFound { number } => {
            ProtocolError::not_found("github_issue_or_pr", &number.to_string())
        }
        // GitHub errors can echo the request. Keep the retry decision and discard the body.
        ForgeError::AuthRefused(_) => refused(
            ErrorCode::Forbidden,
            "forge_auth_refused",
            "GitHub refused to post the comment.",
        ),
        ForgeError::Conflict(_) => refused(
            ErrorCode::Conflict,
            "forge_conflict",
            "GitHub rejected the comment.",
        ),
        ForgeError::Transport(_) => refused(
            ErrorCode::Unavailable,
            "forge_transport",
            "The GitHub comment request failed.",
        ),
    }
}
