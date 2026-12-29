//! A run of an issue from its start to its end, as GitHub and its log tell it.

use serde_json::{json, Value};
use yunta_bridge_github::GitHubBridgeConfig;
use yunta_client::http::HttpClient;
use yunta_domain::event::{RunStatus, Surface};
use yunta_domain::id::RunId;
use yunta_forge::port::PullRequestState;
use yunta_protocol::methods::{
    DecisionResolveResult, EventsSincePage, IngestionSubmitResult, Role,
};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_testkit::agent_double::OpenHold;
use yunta_testkit::parity::{assert_canonical_event_logs_match, until, CanonicalizeOptions};

use crate::support::{comment, config, item, knows, labeled, token, within, App, GitHub, ALICE};

/// The event of a review of the pull request `number`, by alice.
fn reviewed(number: u64) -> Value {
    let here = json!({"repo": {"full_name": "acme/app"}});
    json!({
        "action": "submitted",
        "repository": {"full_name": "acme/app"},
        "sender": {"id": 10, "login": "alice", "type": "User"},
        "pull_request": {
            "number": number,
            "html_url": format!("https://github.com/acme/app/pull/{number}"),
            "head": here,
            "base": here,
        },
    })
}

/// The label of an issue starts its run, whose first question goes on the issue. The next one goes
/// on the pull request it opens, which the issue is told of, and its receipt at the end, once. A
/// review wakes the run, and GitHub is answered while the run still works. A bridge that hears all
/// of it again after a restart repeats nothing.
///
/// Reached by: `crates/bridge/src/events.rs`, `crates/bridge/src/deliveries.rs`, `crates/bridge/src/links.rs`, `crates/server/src/outbox.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_run_is_followed_on_its_issue_and_on_its_pull_request() {
    let app = App::start().await;
    knows(&app.forge, 77);
    let config = GitHubBridgeConfig {
        public_url: Some("https://review.example/?t=temporary".into()),
        deliveries: Some(app.file("deliveries.log")),
        ..config()
    };
    // Another reader, which has read nothing when the bridge stops, as one that stopped too soon.
    let late = "late";
    let connection = app.connection().await;
    let unread = async || {
        let next = json!({"reader": late, "limit": 100});
        let page: EventsSincePage = connection.call("events.since", &next).await.unwrap();
        page.events.len()
    };
    assert_eq!(unread().await, 0);

    let bridge = app.bridge(config.clone(), app.forge.clone()).await;
    let github = GitHub::new();
    let issue = json!({
        "number": 77, "title": "Add feature", "body": "Add feature",
        "author_association": "MEMBER", "labels": [{"name": "ai-ready"}],
    });
    let labeled = labeled(&issue, "ai-ready", ALICE);
    let (_, answer) = github.sends(&bridge, "issues", "label", &labeled).await;
    let run = answer["ingested"]["runs"][0]["run_id"].clone();
    let run: RunId = serde_json::from_value(run).unwrap();
    let told = |number: u64, words: &str| {
        let comments = app.forge.comments_for(number);
        comments.iter().filter(|said| said.contains(words)).count()
    };
    until("the plan on the issue", || {
        told(77, "### Yunta waits for an answer: `approve`") == 1
    })
    .await;

    let decide = comment("acme/app", &issue, 1, "/yunta decide approve", ALICE);
    let (status, answer) = github
        .sends(&bridge, "issue_comment", "decide", &decide)
        .await;
    assert_eq!(status, 200, "{answer}");
    until("the next question on the pull request", || {
        told(78, "### Yunta waits for an answer: `wait-pr`") == 1
    })
    .await;
    assert_eq!(told(78, "**Pull request:** [#78]"), 1);
    assert_eq!(told(77, "Yunta opened pull request #78 for run"), 1);

    app.forge.set_state(78, PullRequestState::Approved).unwrap();
    // GitHub gives a webhook ten seconds, so it is answered while the agent after the gate works.
    let hold = OpenHold::default();
    app.engine().set_provider_factory(hold.factory());
    let (status, answer) = github
        .sends(&bridge, "pull_request_review", "review", &reviewed(78))
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(app.read(&run).status, RunStatus::Running);
    hold.release.notify_one();
    let receipt = format!("https://review.example/runs/{run}?record=receipt");
    until("the receipt on the pull request", || {
        told(78, &receipt) == 1
    })
    .await;
    assert_eq!(app.read(&run).status, RunStatus::Finished);
    assert_eq!(told(77, "temporary") + told(78, "temporary"), 0);
    bridge.stop().await;

    let all_told = || (app.forge.comments_for(77), app.forge.comments_for(78));
    let before = all_told();
    assert!(unread().await > 0);
    let again = GitHubBridgeConfig {
        reader: late.into(),
        ..config
    };
    let again = app.bridge(again, app.forge.clone()).await;
    let hears_all = async { while unread().await > 0 {} };
    within("the late reader hearing all of it", hears_all).await;
    again.stop().await;
    assert_eq!(all_told(), before);
}

/// A run that people drive from GitHub leaves the log of the same run driven from a terminal, event
/// by event. Only the surface differs, and that a bridge brought what they said.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/bridge/src/apply.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn github_bridge_full_lifecycle_matches_cli_canonical_event_log_byte_for_byte() {
    let (on_terminal, on_github) = (App::start().await, App::start().await);
    // One issue starts both runs, so their logs differ only in the surface that drives them.
    let start = async |app: &App, surface: Surface| {
        let alice = token(&app.daemon, "alice", Role::Admin);
        let address = app.remote.local_addr().to_string();
        let alice = HttpClient::connect(&address, &alice, "alice", "0.1.0", surface).await;
        let alice = alice.unwrap();
        let issue = json!({"envelope": item(99)});
        let started: IngestionSubmitResult = alice.call("ingestion.submit", &issue).await.unwrap();
        let run = started.runs[0].run_id.clone();
        until("the run waiting at its gate", || {
            app.read(&run)
                .decisions
                .iter()
                .any(|decision| decision.open)
        })
        .await;
        (alice, run)
    };
    let waits_for_its_pull_request = async |app: &App, run: &RunId| {
        until("the run waiting for its pull request", || {
            let run = app.read(run);
            run.pull_request.is_some() && run.status == RunStatus::Waiting
        })
        .await;
        app.forge.set_state(1, PullRequestState::Approved).unwrap();
    };

    let (alice, first) = start(&on_terminal, Surface::Cli).await;
    let decision = on_terminal.read(&first).decisions[0].id.clone();
    let of_decision = |more: Value| {
        let mut params = json!({"run_id": first, "decision_id": decision});
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        params
    };
    let note = json!({"part": {"kind": "plan"}, "text": "Tighter scope."});
    let _: DecisionView = alice
        .call("decision.note", &of_decision(note))
        .await
        .unwrap();
    let approve = of_decision(json!({"option": "approve"}));
    let _: DecisionResolveResult = alice.call("decision.resolve", &approve).await.unwrap();
    waits_for_its_pull_request(&on_terminal, &first).await;
    let sync = json!({"run_id": first});
    let _: RunView = alice.call("run.sync", &sync).await.unwrap();

    let (_, second) = start(&on_github, Surface::Bridge).await;
    let decision = on_github.read(&second).decisions[0].id.clone();
    let bridge = on_github.bridge(config(), on_github.forge.clone()).await;
    let github = GitHub::new();
    let issue = json!({"number": 99, "title": "Add feature"});
    for (id, command) in (1..).zip([
        format!("/yunta note --decision {decision} plan Tighter scope."),
        format!("/yunta decide --decision {decision} approve"),
    ]) {
        let event = comment("acme/app", &issue, id, &command, ALICE);
        let (status, answer) = github
            .sends(&bridge, "issue_comment", &id.to_string(), &event)
            .await;
        assert_eq!(status, 200, "{command}: {answer}");
    }
    waits_for_its_pull_request(&on_github, &second).await;
    let (status, answer) = github
        .sends(&bridge, "pull_request_review", "review", &reviewed(1))
        .await;
    assert_eq!(status, 200, "{answer}");

    for (app, run) in [(&on_terminal, &first), (&on_github, &second)] {
        until("the approved run finishing", || {
            app.read(run).status == RunStatus::Finished
        })
        .await;
    }
    assert_canonical_event_logs_match(
        "cli",
        &on_terminal.log(&first),
        Surface::Cli,
        "github_bridge",
        &on_github.log(&second),
        Surface::Bridge,
        CanonicalizeOptions {
            normalize_timestamps: false,
            normalize_relayed_by: true,
        },
    );
    bridge.stop().await;
}
