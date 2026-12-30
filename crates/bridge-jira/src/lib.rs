//! The bridge between Jira and Yunta, a program of its own: `yunta-bridge-jira`.
//!
//! An issue with the trigger label or in the trigger status asks for runs, and so does `/yunta run`
//! in a comment. Every other `/yunta` command goes to a run of the issue it is written on. What a run
//! asks and how it ends is told there in comments, and the issue moves through the transitions
//! somebody chose. All that Yunta knows of it is a reference, a few facts and the accounts of people:
//! what an issue, a transition or a comment is belongs here.
//!
//! On a server with workspaces the runs belong to teams, and people of no team read the issue. So
//! there an issue asks for work and nothing else: no command goes to a run, and the server tells a
//! bridge nothing of what the runs do.
//!
//! One program serves one site. Those of several sites can share the token of one bridge, because the
//! site is in the name of each issue: each program leaves the issues of the others alone.
//!
//! - `issue`: an issue, from its key and from its reference.
//! - `auth`: whether an event is by Jira.
//! - `webhook`: what Jira sends, and what becomes of each event. `event` is what one says.
//! - `command`: the `/yunta` command of a comment, and what its writer is answered.
//! - `update`: what happens in the runs, told on their issue.
//! - `done`: when an issue that can have several runs is done.
//! - `comment`: the text of the comments, which `adf` writes as Jira takes it.
//! - `api`: the calls to Jira.

mod adf;
mod api;
mod auth;
mod command;
mod comment;
mod done;
mod event;
mod issue;
mod update;
mod webhook;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use tokio::sync::watch;
use yunta_bridge::deliveries::Deliveries;
use yunta_bridge::domain::bridges::{BridgeDescription, BridgeField};
use yunta_bridge::domain::id::FactName;
use yunta_bridge::protocol::error::ProtocolError;
use yunta_bridge::{Bridge, DefaultPlace, RunningBridge};

use done::Requests;

pub use api::{JiraApiClient, JiraApiConfig};
pub use auth::{compute_jira_qsh, sign_jira_jwt, sign_jira_webhook, JiraJwtClaims};

/// The key of the project an issue is in, `PAY`.
const PROJECT: FactName = FactName::from_static("project");

/// The site of an issue, as `--site-id` names it.
const SITE: FactName = FactName::from_static("site");

/// What an issue is, as Jira calls it: `Bug`.
const TYPE: FactName = FactName::from_static("type");

/// Gives the time in Unix milliseconds. The age of a signed event is counted by it.
pub type JiraClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The ids of the transitions an issue goes through, each `None` when nobody chose one. They belong
/// to the workflow of a project in Jira, so none can be guessed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JiraTransitions {
    /// When a run opens a pull request.
    pub in_review: Option<String>,
    /// When the work of the issue is over.
    pub done: Option<String>,
    /// When a run waits for a person.
    pub needs_human: Option<String>,
}

/// How the bridge is set up.
#[derive(Debug, Clone)]
pub struct JiraBridgeConfig {
    /// The only projects whose signed issues and replies this managed listener handles.
    pub projects: Option<BTreeSet<String>>,
    /// Where Jira sends its events.
    pub listen: SocketAddr,
    /// What Jira signs its events and its tokens with.
    pub webhook_secret: String,
    /// The name of the site, which is in the reference of each of its issues.
    pub site_id: String,
    /// The account that writes the comments, whose own events are left out.
    pub bot_account_id: String,
    /// Who the token of an event has to be from, or `None` for anybody that has the secret.
    pub expected_jwt_iss: Option<String>,
    /// Who the token of an event has to be for.
    pub expected_jwt_aud: Option<String>,
    /// The label that brings an issue to Yunta. Without a label or status, server rules choose
    /// for a managed connector or a server with workspaces. Otherwise only commands ask for work.
    pub trigger_label: String,
    /// The status that brings an issue to Yunta.
    pub trigger_status: Option<String>,
    /// The groups whose people are of the organization, or none for everybody with an Atlassian
    /// account.
    pub allowed_org_groups: Vec<String>,
    pub transitions: JiraTransitions,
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
struct Jira {
    bridge: Bridge,
    /// What writes on the issues. Without it the bridge only hears from Jira.
    api: Option<JiraApiClient>,
    deliveries: Deliveries,
    /// The requests for work that wait for an answer.
    requests: Requests,
    now_ms: JiraClock,
    /// Says `true` when the bridge is stopping.
    stopping: watch::Receiver<bool>,
    config: JiraBridgeConfig,
}

/// How the bridge presents itself: the facts of its items, and what a person's account is.
#[must_use]
pub fn description() -> BridgeDescription {
    let field = |title: &str, example: &str, hint: Option<&str>| BridgeField {
        title: title.into(),
        example: example.into(),
        hint: hint.map(Into::into),
    };
    let of_site = "What the bridge of the site has in --site-id";
    let of_profile = "The end of the address of the person's profile";
    BridgeDescription {
        facts: [
            (PROJECT, field("Project key", "PAY", None)),
            (SITE, field("Site", "acme", Some(of_site))),
            (TYPE, field("Type", "Bug", None)),
        ]
        .into(),
        account: Some(field(
            "Jira account ID",
            "5b10ac8d82e05b22cc7d4ef5",
            Some(of_profile),
        )),
        ..BridgeDescription::new("Jira", env!("CARGO_PKG_VERSION"))
    }
}

/// Puts `bridge` at work as `config` says: it takes the events of Jira, and writes on its issues
/// through `api`.
pub async fn start(
    config: JiraBridgeConfig,
    bridge: Bridge,
    api: Option<JiraApiClient>,
) -> Result<RunningBridge, ProtocolError> {
    let now_ms = || {
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
        i64::try_from(now).unwrap_or(i64::MAX)
    };
    start_with_clock(config, bridge, api, Arc::new(now_ms)).await
}

/// [`start`] with the time `now_ms` gives.
pub async fn start_with_clock(
    config: JiraBridgeConfig,
    bridge: Bridge,
    api: Option<JiraApiClient>,
    now_ms: JiraClock,
) -> Result<RunningBridge, ProtocolError> {
    let mut running = RunningBridge::new(&bridge);
    let jira = Arc::new(Jira {
        bridge,
        api,
        deliveries: Deliveries::open(config.deliveries.clone()).await,
        requests: Requests::default(),
        now_ms,
        stopping: running.stopping(),
        config,
    });
    let JiraBridgeConfig {
        listen,
        ref reader,
        poll_interval,
        ..
    } = jira.config;
    let of_runs = Arc::clone(&jira);
    let on_event = move |event| Arc::clone(&of_runs).tell(event);
    running
        .follow(reader.clone(), poll_interval, on_event)
        .await?;
    running
        .listen(listen, webhook::routes(Arc::clone(&jira)))
        .await?;
    Ok(running)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bridge of the site `acme` that `ai-ready` brings issues to.
    pub(crate) fn config() -> JiraBridgeConfig {
        JiraBridgeConfig {
            projects: None,
            listen: ([127, 0, 0, 1], 0).into(),
            webhook_secret: "secret".into(),
            site_id: "acme".into(),
            bot_account_id: "yunta-bot".into(),
            expected_jwt_iss: None,
            expected_jwt_aud: None,
            trigger_label: "ai-ready".into(),
            trigger_status: None,
            allowed_org_groups: Vec::new(),
            transitions: JiraTransitions::default(),
            place: DefaultPlace::default(),
            public_url: None,
            reader: "jira".into(),
            poll_interval: Duration::from_millis(25),
            deliveries: None,
        }
    }
}
