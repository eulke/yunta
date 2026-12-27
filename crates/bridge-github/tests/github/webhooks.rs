//! What GitHub sends that is no command: what counts, what it starts, and what it wakes.

use serde_json::{json, Value};
use yunta_bridge_github::{GitHubBridgeConfig, Repository};
use yunta_domain::event::{EventBody, RunStatus};
use yunta_domain::id::RunId;
use yunta_domain::policy::OrgPolicy;
use yunta_testkit::parity::until;

use crate::support::{comment, config, follow, knows, labeled, App, GitHub, Who, ALICE};

/// Somebody who is nobody to the repository.
const OUTSIDER: Who = (77, "outsider", "NONE");

/// The issue `number` with the trigger label, written by somebody from outside.
fn issue_from_outside(number: u64) -> Value {
    json!({
        "number": number, "title": "Fix bug", "body": "Repro steps",
        "author_association": "NONE", "labels": [{"name": "ai-ready"}],
    })
}

/// Anybody can reach the address of a webhook, so an event counts only when it is signed with the
/// secret of the bridge. A bridge without a secret takes none, not even one signed with nothing.
///
/// Reached by: `crates/bridge/src/webhook.rs`
#[tokio::test]
async fn only_what_is_signed_with_the_secret_counts() {
    let app = App::start().await;
    let bridge = app.bridge(config(), app.forge.clone()).await;
    let without_a_secret = GitHubBridgeConfig {
        webhook_secret: String::new(),
        reader: "without-a-secret".into(),
        ..config()
    };
    let without_a_secret = app.bridge(without_a_secret, app.forge.clone()).await;
    for (github, bridge, status) in [
        (GitHub::new(), &bridge, 200),
        (GitHub::signing_with("another"), &bridge, 401),
        (GitHub::signing_with(""), &bridge, 401),
        (GitHub::signing_with(""), &without_a_secret, 401),
    ] {
        let (answered, answer) = github.sends(bridge, "ping", "1", &json!({})).await;
        assert_eq!(answered, status, "{answer}");
    }
}

/// Words from outside work only once somebody lets them in: also when it is a member who asks for
/// the run, because the words of the issue are not theirs. The question goes on the issue with a
/// link anybody can keep, which holds nothing to sign in with. Yunta says who may answer it, and the
/// log says who did and through which bridge.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/bridge/src/links.rs`
#[tokio::test]
async fn an_issue_from_outside_waits_until_somebody_lets_it_in() {
    let app = App::start().await;
    follow(
        &app.daemon,
        OrgPolicy {
            trusted_identity_mapping: true,
            no_self_approval: true,
            ..OrgPolicy::default()
        },
    );
    knows(&app.forge, 42);
    let yunta = format!("http://{}", app.remote.local_addr());
    let linked = GitHubBridgeConfig {
        public_url: Some(yunta.clone()),
        ..config()
    };
    let bridge = app.bridge(linked, app.forge.clone()).await;
    let github = GitHub::new();
    let labeled = labeled(&issue_from_outside(42), "ai-ready", OUTSIDER);
    let (_, answer) = github.sends(&bridge, "issues", "1", &labeled).await;
    let started = &answer["ingested"]["runs"][0];
    assert_eq!(started["gated_untrusted"], json!(true), "{answer}");
    let run: RunId = serde_json::from_value(started["run_id"].clone()).unwrap();

    let told = || app.forge.comments_for(42);
    until("the question on the issue", || !told().is_empty()).await;
    let question = told().remove(0);
    for said in [
        "Yunta verification:",
        "/yunta note",
        "<!-- yunta:bridge-github -->",
    ] {
        assert!(question.contains(said), "{said}: {question}");
    }
    let page = format!("{yunta}/runs/{run}/decisions/");
    let (_, link) = question.split_once("](").unwrap();
    let (link, _) = link.split_once(')').unwrap();
    assert!(link.starts_with(&page) && !link.contains("t="), "{link}");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(http.get(link).send().await.unwrap().status(), 200);

    let lets_in = async |who: Who, id: u64| {
        let body = "/yunta decide approve-run";
        let command = comment("acme/app", &issue_from_outside(42), id, body, who);
        let delivery = format!("comment-{id}");
        let sent = github.sends(&bridge, "issue_comment", &delivery, &command);
        sent.await.0
    };
    let stranger = (101, "unknown-reviewer", "MEMBER");
    assert_eq!(lets_in(stranger, 1).await, 403);
    let waits = |run: &RunId| app.read(run).decisions.iter().any(|decision| decision.open);
    assert!(waits(&run));
    assert_eq!(lets_in(ALICE, 2).await, 200);
    let log = app.log(&run);
    let let_in = log
        .iter()
        .find(|event| matches!(event.body, EventBody::DecisionResolved { .. }));
    let by = &let_in.unwrap().actor;
    let expected = ("alice", Some("github"));
    assert_eq!((by.id.as_str(), by.relayed_by.as_deref()), expected);

    let asks = comment("acme/app", &issue_from_outside(43), 3, "/yunta run", ALICE);
    let (_, answer) = github.sends(&bridge, "issue_comment", "3", &asks).await;
    let started = &answer["ingested"]["runs"][0];
    assert_eq!(started["gated_untrusted"], json!(true), "{answer}");
}

/// The bridge reads what it writes, as anybody does. None of it is a command or an event for it.
#[tokio::test]
async fn what_the_bridge_does_itself_is_left_out() {
    let app = App::start().await;
    let bridge = app.bridge(config(), app.forge.clone()).await;
    let github = GitHub::new();
    let issue = issue_from_outside(42);
    let bot = (99, "Yunta-Bot", "MEMBER");
    let stop = "/yunta stop";
    let marked = format!("{stop}\n<!-- yunta:bridge-github -->");
    for (id, who, body, why) in [
        (1, ALICE, marked.as_str(), "bridge_marker"),
        (2, bot, stop, "bot_sender"),
        (3, ALICE, "Looks good to me", "no_command"),
    ] {
        let event = comment("acme/app", &issue, id, body, who);
        let (status, answer) = github
            .sends(&bridge, "issue_comment", &id.to_string(), &event)
            .await;
        assert_eq!((status, &answer["ignored"]), (200, &json!(why)), "{body}");
    }
}

/// A run that waits for its pull request looks at it when GitHub says that it changed, once for each
/// event, also after the bridge starts again. An event that is not about it changes nothing: one of a
/// fork, where anybody can push, one that only names the run, and one of another repository.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/bridge/src/deliveries.rs`
#[tokio::test]
async fn a_change_of_a_pull_request_has_its_run_look_at_it_once() {
    let app = App::start().await;
    knows(&app.forge, 41);
    let run = app.run_of(41).await.id;
    let of_app = GitHubBridgeConfig {
        repository: Repository::parse("acme/app"),
        deliveries: Some(app.file("deliveries.log")),
        ..config()
    };
    let bridge = app.bridge(of_app.clone(), app.forge.clone()).await;
    let github = GitHub::new();
    let approve = comment(
        "acme/app",
        &json!({"number": 41, "title": "Fix the cart"}),
        1,
        "/yunta decide approve",
        ALICE,
    );
    let (status, answer) = github.sends(&bridge, "issue_comment", "1", &approve).await;
    assert_eq!(status, 200, "{answer}");
    until("the run waiting for its pull request", || {
        let run = app.read(&run);
        run.pull_request.is_some() && run.status == RunStatus::Waiting
    })
    .await;
    assert_eq!(app.read(&run).pull_request.unwrap().number, 42);

    let changed = |repository: &str, number: u64, head: Value, (id, login, _): Who| {
        json!({
            "action": "synchronize",
            "repository": {"full_name": repository},
            "sender": {"id": id, "login": login, "type": "User"},
            "pull_request": {
                "number": number,
                "html_url": format!("https://github.com/{repository}/pull/{number}"),
                "body": format!("<!-- yunta:run={run} -->"),
                "head": {"repo": head},
                "base": {"repo": {"full_name": repository}},
            },
        })
    };
    let own = || json!({"full_name": "acme/app"});
    let asked = app.forge.get_pull_request_calls(42);
    let fork = json!({"full_name": "outsider/app"});
    for (delivery, event, why) in [
        (
            "fork",
            changed("acme/app", 42, fork, OUTSIDER),
            "fork_pull_request",
        ),
        (
            "deleted-fork",
            changed("acme/app", 42, Value::Null, ALICE),
            "fork_pull_request",
        ),
        (
            "another",
            changed("acme/app", 99, own(), OUTSIDER),
            "untracked_pr",
        ),
    ] {
        let (status, answer) = github
            .sends(&bridge, "pull_request", delivery, &event)
            .await;
        assert_eq!(
            (status, &answer["ignored"]),
            (200, &json!(why)),
            "{delivery}"
        );
    }
    let elsewhere = changed("acme/other", 42, json!({"full_name": "acme/other"}), ALICE);
    let (status, answer) = github
        .sends(&bridge, "pull_request", "elsewhere", &elsewhere)
        .await;
    assert_eq!(status, 403);
    assert_eq!(answer["error"]["rule"], "repository_mismatch", "{answer}");
    let bot = (1, "yunta-bot", "MEMBER");
    for who in [ALICE, bot] {
        let event = changed("acme/app", 42, own(), who);
        let (status, answer) = github.sends(&bridge, "pull_request", "", &event).await;
        assert_eq!(status, 400, "without a delivery, by {who:?}: {answer}");
    }
    assert_eq!(app.forge.get_pull_request_calls(42), asked);

    let event = changed("acme/app", 42, own(), ALICE);
    let (status, answer) = github.sends(&bridge, "pull_request", "sync", &event).await;
    let synced = json!({"ok": true, "synced": true, "run_id": run});
    assert_eq!((status, answer), (200, synced));
    assert_eq!(app.forge.get_pull_request_calls(42), asked + 1);
    let (status, answer) = github.sends(&bridge, "pull_request", "sync", &event).await;
    assert_eq!(status, 409, "{answer}");
    bridge.stop().await;
    let again = app.bridge(of_app, app.forge.clone()).await;
    let (status, answer) = github.sends(&again, "pull_request", "sync", &event).await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(app.forge.get_pull_request_calls(42), asked + 1);
}
