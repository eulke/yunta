//! What GitHub sends that is no command: what counts, what it starts, and what it wakes.

use serde_json::{json, Value};
use yunta_bridge::RunningBridge;
use yunta_bridge_github::{GitHubBridgeConfig, Repository};
use yunta_domain::event::{EventBody, RunStatus};
use yunta_domain::id::RunId;
use yunta_domain::policy::OrgPolicy;
use yunta_testkit::parity::until;

use crate::support::{comment, config, follow, knows, labeled, seen, App, GitHub, Who, ALICE};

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

async fn waiting_for_pull_request_review(
    app: &App,
    bridge: &RunningBridge,
    github: &GitHub,
    issue: u64,
) -> RunId {
    knows(&app.forge, issue);
    let run = app.run_of(issue).await.id;
    let approve = comment(
        "acme/app",
        &json!({"number": issue, "title": "Fix the cart"}),
        issue,
        "/yunta decide approve",
        ALICE,
    );
    let (status, answer) = github
        .sends(bridge, "issue_comment", &issue.to_string(), &approve)
        .await;
    assert_eq!(status, 200, "{answer}");
    until("the run waiting for its pull request", || {
        let run = app.read(&run);
        run.pull_request.is_some() && run.status == RunStatus::Waiting
    })
    .await;
    assert_eq!(app.read(&run).pull_request.unwrap().number, issue + 1);
    run
}

fn for_app() -> GitHubBridgeConfig {
    GitHubBridgeConfig {
        repository: Repository::parse("acme/app"),
        ..config()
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
    let of_app = GitHubBridgeConfig {
        deliveries: Some(app.file("deliveries.log")),
        ..for_app()
    };
    let bridge = app.bridge(of_app.clone(), app.forge.clone()).await;
    let github = GitHub::new();
    let run = waiting_for_pull_request_review(&app, &bridge, &github, 41).await;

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
    let again = github.sends(&bridge, "pull_request", "sync", &event).await;
    assert_eq!(again, seen());
    bridge.stop().await;
    let again = app.bridge(of_app, app.forge.clone()).await;
    let after_a_restart = github.sends(&again, "pull_request", "sync", &event).await;
    assert_eq!(after_a_restart, seen());
    assert_eq!(app.forge.get_pull_request_calls(42), asked + 1);
}

/// An ordinary comment on the pull request wakes its run. Inline comments have their own numbers
/// and never give commands. Resolving or reopening the thread also asks for a fresh read.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/bridge/src/deliveries.rs`
#[tokio::test]
async fn a_conversation_on_a_pull_request_wakes_its_run_without_giving_commands() {
    let app = App::start().await;
    let bridge = app.bridge(for_app(), app.forge.clone()).await;
    let github = GitHub::new();
    let run = waiting_for_pull_request_review(&app, &bridge, &github, 41).await;
    let pr = app.read(&run).pull_request.unwrap();
    let issue = json!({"number": pr.number, "html_url": pr.url, "pull_request": {}});
    let mut conversation = issue.clone();
    conversation["pull_request"]["html_url"] = json!(pr.url);
    conversation["html_url"] = json!("https://github.com/acme/app/issues/42");
    let ordinary = comment("acme/app", &conversation, 2, "What's left?", OUTSIDER);
    let here = json!({"repo": {"full_name": "acme/app"}});
    let review = json!({
        "repository": {"full_name": "acme/app"}, "sender": {"login": "alice"},
        "pull_request": {"number": pr.number, "html_url": pr.url, "head": here, "base": here},
    });
    let mut inline = review.clone();
    inline["action"] = json!("created");
    inline["comment"] = json!({"id": 2, "body": "/yunta stop", "user": {"login": "alice"}});
    let mut thread = review.clone();
    thread["action"] = json!("resolved");
    for (kind, event, reads) in [
        ("issue_comment", ordinary, 2),
        ("pull_request_review_comment", inline.clone(), 1),
        ("pull_request_review_thread", thread, 1),
    ] {
        let before = app.forge.get_pull_request_calls(42);
        let sent = github.sends(&bridge, kind, kind, &event).await;
        assert_eq!(
            sent,
            (200, json!({"ok": true, "synced": true, "run_id": run})),
            "{kind}"
        );
        let again = if event.get("comment").is_some() {
            "another-delivery"
        } else {
            kind
        };
        assert_eq!(github.sends(&bridge, kind, again, &event).await, seen());
        assert_eq!(app.forge.get_pull_request_calls(42), before + reads);
        assert_eq!(app.read(&run).status, RunStatus::Waiting);
    }
    let mut another = review.clone();
    another["pull_request"]["number"] = json!(99);
    let mut other_repo = review.clone();
    other_repo["pull_request"]["html_url"] = json!("https://github.com/acme/other/pull/42");
    let mut other_host = review.clone();
    other_host["repository"]["html_url"] = json!("https://github.example/acme/app");
    let mut foreign = review;
    foreign["pull_request"]["head"]["repo"]["full_name"] = json!("other/app");
    foreign["pull_request"]["base"]["repo"]["full_name"] = json!("other/app");
    let mut marked = inline.clone();
    marked["comment"] = json!({"id": 3, "body": "<!-- yunta:bridge-github -->"});
    let mut bot = inline;
    bot["comment"] = json!({"id": 4, "user": {"login": "yunta-bot"}});
    for (delivery, event, why) in [
        ("another", another, "invalid_pull_request"),
        ("other-repo", other_repo, "invalid_pull_request"),
        ("other-host", other_host, "invalid_pull_request"),
        ("foreign", foreign, "fork_pull_request"),
        ("marked", marked, "bridge_marker"),
        ("bot", bot, "bot_commenter"),
    ] {
        let before = app.forge.get_pull_request_calls(42);
        let (status, answer) = github
            .sends(&bridge, "pull_request_review_comment", delivery, &event)
            .await;
        assert_eq!((status, &answer["ignored"]), (200, &json!(why)), "{answer}");
        assert_eq!(app.forge.get_pull_request_calls(42), before);
    }
    let unknown = json!({
        "number": 99, "html_url": "https://github.com/acme/app/pull/99", "pull_request": {}
    });
    let elsewhere = comment("acme/app", &unknown, 6, "Ready?", OUTSIDER);
    let (_, answer) = github
        .sends(&bridge, "issue_comment", "unknown", &elsewhere)
        .await;
    assert_eq!(answer["ignored"], "untracked_pr", "{answer}");
    assert_eq!(app.forge.get_pull_request_calls(99), 0);
    app.forge.set_is_fork(42, true).unwrap();
    let from_fork = comment("acme/app", &issue, 5, "Pending", OUTSIDER);
    let (_, answer) = github
        .sends(&bridge, "issue_comment", "fork", &from_fork)
        .await;
    assert_eq!(answer["ignored"], "fork_pull_request", "{answer}");
    knows(&app.forge, 42);
    let before = app.forge.get_pull_request_calls(42);
    let different = comment("acme/app", &issue, 7, "Pending", OUTSIDER);
    let (_, answer) = github
        .sends(&bridge, "issue_comment", "different", &different)
        .await;
    assert_eq!(answer["ignored"], "fork_pull_request", "{answer}");
    assert_eq!(app.forge.get_pull_request_calls(42), before + 1);
}

/// A check names pull requests by number and repository IDs. Their API addresses cannot name a run,
/// and success in the payload cannot approve a pull request. Some checks name no pull request.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/bridge/src/deliveries.rs`
#[tokio::test]
async fn checks_wake_only_the_runs_of_pull_requests_from_the_same_repository() {
    let app = App::start().await;
    let bridge = app.bridge(for_app(), app.forge.clone()).await;
    let github = GitHub::new();
    let run = waiting_for_pull_request_review(&app, &bridge, &github, 41).await;
    let pr = |number: u64, head: u64, base: u64| {
        json!({
            "number": number, "url": "https://api.github.com/repos/acme/app/pulls/42",
            "head": {"repo": {"id": head}}, "base": {"repo": {"id": base}},
        })
    };
    let sent = |kind: &str, prs: Value| {
        json!({
            "action": "completed", "sender": {"login": "github-actions[bot]"},
            "repository": {"id": 7, "full_name": "Acme/App", "html_url": "https://github.com/acme/app"},
            (kind): {"conclusion": "success", "pull_requests": prs},
        })
    };
    let own = pr(42, 7, 7);
    for kind in ["check_run", "check_suite"] {
        let before = app.forge.get_pull_request_calls(42);
        let event = sent(kind, json!([own]));
        let (status, answer) = github.sends(&bridge, kind, "", &event).await;
        assert_eq!(status, 400, "{answer}");
        let mut bot = event.clone();
        bot["sender"]["login"] = json!("Yunta-Bot");
        let (_, answer) = github
            .sends(&bridge, kind, &format!("{kind}-bot"), &bot)
            .await;
        assert_eq!(answer["ignored"], "bot_sender", "{answer}");
        let mut other = event;
        other["repository"]["html_url"] = json!("https://github.com/other/app");
        let (_, answer) = github
            .sends(&bridge, kind, &format!("{kind}-other"), &other)
            .await;
        assert!(answer["ignored"].is_string(), "{answer}");
        for (name, prs) in [
            ("unknown", json!([])),
            ("fork", json!([pr(42, 8, 7)])),
            ("elsewhere", json!([pr(42, 8, 8)])),
            ("untracked", json!([pr(99, 7, 7)])),
            ("missing", json!([{"number":42}])),
        ] {
            let event = sent(kind, prs);
            let (status, answer) = github
                .sends(&bridge, kind, &format!("{kind}-{name}"), &event)
                .await;
            assert_eq!(status, 200, "{answer}");
            assert!(answer["ignored"].is_string(), "{answer}");
        }
        assert_eq!(app.forge.get_pull_request_calls(42), before);
        let event = sent(kind, json!([pr(99, 7, 7), pr(42, 8, 7), own, own]));
        let synced = json!({"ok": true, "synced": true, "run_id": run});
        assert_eq!(
            github.sends(&bridge, kind, kind, &event).await,
            (200, synced)
        );
        assert_eq!(github.sends(&bridge, kind, kind, &event).await, seen());
        assert_eq!(app.forge.get_pull_request_calls(42), before + 1);
        assert_eq!(app.read(&run).status, RunStatus::Waiting);
    }
    let second = waiting_for_pull_request_review(&app, &bridge, &github, 43).await;
    let both = sent("check_suite", json!([pr(44, 7, 7), own, own]));
    let synced = json!({"ok": true, "synced": true, "run_ids": [run, second]});
    assert_eq!(
        github.sends(&bridge, "check_suite", "both", &both).await,
        (200, synced)
    );
    let pr = app.read(&run).pull_request.unwrap();
    let status = json!({
        "repository": {"id": 7, "full_name": "acme/app"}, "state": "success",
        "sha": "abc123", "branches": [{"name": pr.head_branch, "commit": {"sha": "abc123"}}],
        "target_url": pr.url,
    });
    let before = app.forge.get_pull_request_calls(42);
    let (_, answer) = github.sends(&bridge, "status", "status", &status).await;
    assert!(answer["ignored"].is_string(), "{answer}");
    assert_eq!(app.forge.get_pull_request_calls(42), before);
}
