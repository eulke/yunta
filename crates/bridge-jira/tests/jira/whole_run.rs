//! A run of an issue from its start to its end, as Jira and its log tell it.

use serde_json::{json, Value};
use yunta_bridge::Bridge;
use yunta_bridge_jira::JiraBridgeConfig;
use yunta_client::http::HttpClient;
use yunta_domain::event::{EventBody, RunStatus, Surface};
use yunta_domain::id::RunId;
use yunta_protocol::methods::{DecisionResolveResult, EventsSincePage, Role, RunRequest};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_testkit::parity::{assert_canonical_event_logs_match, until, CanonicalizeOptions};

use crate::support::{
    comment, config, labeled, ships, text_of, token, within, App, Jira, BOB, BOB_IN_YUNTA,
    CUSTOMER, DONE, NEEDS_HUMAN,
};

/// A second reader of `app`, which the server keeps the events for from now on. A bridge that starts
/// with its name later hears all that happened since.
struct Late(Bridge);

impl Late {
    const READER: &'static str = "late";

    async fn of(app: &App) -> Self {
        let late = Self(app.connection().await);
        assert_eq!(late.unread().await, 0);
        late
    }

    /// How many events it has not read.
    async fn unread(&self) -> usize {
        let next = json!({"reader": Self::READER, "limit": 100});
        let page: EventsSincePage = self.0.call("events.since", &next).await.unwrap();
        page.events.len()
    }

    async fn hears_all(&self) {
        let hears_all = async { while self.unread().await > 0 {} };
        within("the late reader hearing all of it", hears_all).await;
    }
}

/// The trigger label of an issue starts its run, whose question goes on the issue with a link that
/// holds nothing to sign in with, and its receipt at the end, once. The status of the issue goes with
/// them. Jira can refuse a status, and the comment is there all the same. A bridge that hears all of
/// it again after a restart repeats nothing.
///
/// Reached by: `crates/bridge/src/events.rs`, `crates/bridge/src/deliveries.rs`, `crates/bridge/src/links.rs`, `crates/server/src/outbox.rs`
#[tokio::test]
async fn a_run_is_followed_on_its_issue() {
    let app = App::start().await;
    let jira = Jira::start().await;
    let late = Late::of(&app).await;
    let linked = JiraBridgeConfig {
        public_url: Some("https://review.example/?t=temporary".into()),
        ..ships()
    };
    let bridge = app.bridge(linked.clone(), Some(jira.api())).await;
    let issue = "PAY-77";
    jira.issue(issue, |issue| issue.denied = Some(NEEDS_HUMAN));
    let event = labeled("label", issue, CUSTOMER, CUSTOMER);
    let (_, answer) = jira.sends(&bridge, &event).await;
    let run = answer["ingested"]["runs"][0]["run_id"].clone();
    let run: RunId = serde_json::from_value(run).unwrap();
    until("Jira refusing the status", || {
        jira.issue(issue, |issue| issue.refused == 1)
    })
    .await;
    let asked = jira.issue(issue, |issue| issue.comments.clone());
    let [question] = &asked[..] else {
        panic!("one question: {asked:?}");
    };
    assert_eq!(question["body"]["type"], "doc");
    assert_eq!(question["properties"][0]["key"], "yunta.bridge");
    let text = text_of(&question["body"]);
    assert!(
        text.contains("Yunta waits for an answer at untrusted-entry"),
        "{text}"
    );
    // Jira would show a hidden mark of the text to everybody.
    let written = question["body"].to_string();
    assert!(!written.contains("<!--"), "{written}");
    let page = format!("https://review.example/runs/{run}/decisions/");
    assert!(written.contains(&page), "{written}");

    let approve = comment(issue, 1, "/yunta decide approve-run", BOB);
    let (status, answer) = jira.sends(&bridge, &approve).await;
    assert_eq!((status, &answer["relayed"]), (200, &json!("decide")));
    until("the issue being done", || {
        jira.issue(issue, |issue| issue.is_done())
    })
    .await;
    assert_eq!(app.read(&run).status, RunStatus::Finished);
    bridge.stop().await;

    let all_told = || {
        jira.issue(issue, |issue| {
            (issue.comments.clone(), issue.moves.clone(), issue.refused)
        })
    };
    let before = all_told();
    let receipt = format!("https://review.example/runs/{run}?record=receipt");
    let receipts = (before.0.iter()).filter(|told| told["body"].to_string().contains(&receipt));
    assert_eq!(receipts.count(), 1, "{before:?}");
    assert!(!json!(before.0).to_string().contains("temporary"));
    assert_eq!(before.1, [DONE]);

    assert!(late.unread().await > 0);
    let again = JiraBridgeConfig {
        reader: Late::READER.into(),
        ..linked
    };
    let again = app.bridge(again, Some(jira.api())).await;
    late.hears_all().await;
    again.stop().await;
    assert_eq!(all_told(), before);
}

/// The bridge keeps no list of which run is of which issue: a bridge that starts later finds the run
/// of an issue for a command, and the issue of a run that is over by then.
///
/// Reached by: `crates/bridge/src/connection.rs`, `crates/server/src/outbox.rs`
#[tokio::test]
async fn a_bridge_that_starts_again_knows_the_runs_of_its_issues() {
    let app = App::start().await;
    let jira = Jira::start().await;
    Late::of(&app).await;
    let issue = "PAY-55";
    let bridge = app.bridge(ships(), None).await;
    let event = labeled("label", issue, CUSTOMER, CUSTOMER);
    let (_, answer) = jira.sends(&bridge, &event).await;
    let run = answer["ingested"]["runs"][0]["run_id"].clone();
    let run: RunId = serde_json::from_value(run).unwrap();
    bridge.stop().await;

    let bridge = app.bridge(ships(), None).await;
    let approve = comment(issue, 1, "/yunta decide approve-run", BOB);
    let (status, answer) = jira.sends(&bridge, &approve).await;
    assert_eq!((status, &answer["relayed"]), (200, &json!("decide")));
    until("the run finishing", || {
        app.read(&run).status == RunStatus::Finished
    })
    .await;
    bridge.stop().await;
    assert_eq!(jira.issue(issue, |issue| issue.comments.len()), 0);

    let late = JiraBridgeConfig {
        reader: Late::READER.into(),
        ..ships()
    };
    let bridge = app.bridge(late, Some(jira.api())).await;
    until("the issue being done", || {
        jira.issue(issue, |issue| issue.is_done())
    })
    .await;
    bridge.stop().await;
}

/// A run that people drive from Jira leaves the log of the same run driven from a terminal, event by
/// event. Only the surface differs, and that a bridge brought what they said. The run is of no issue,
/// so what comes from Jira names it and its decision, as a relay in front of the bridge can.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/bridge/src/apply.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_driven_from_jira_leaves_the_log_of_one_driven_from_a_terminal() {
    let (on_terminal, in_jira) = (App::start().await, App::start().await);
    let person = async |app: &App, name: &str, surface: Surface| {
        let token = token(&app.server, name, Role::Admin);
        let address = app.remote.local_addr().to_string();
        let client = HttpClient::connect(&address, &token, "test", "0.1.0", surface);
        client.await.unwrap()
    };
    let start = async |app: &App, surface: Surface| {
        let request = RunRequest {
            workflow: "review".into(),
            request: Some("Fix the cart".into()),
            idempotency_key: Some("review-1".into()),
            ..RunRequest::default()
        };
        let alice = person(app, "oidc:alice@acme.test", surface).await;
        let run: RunView = alice.call("run.start", &request).await.unwrap();
        let open = run.decisions.iter().find(|decision| decision.open);
        let decision = open.unwrap().id.clone();
        (run.id, decision)
    };

    let (first, decision) = start(&on_terminal, Surface::Cli).await;
    let bob = person(&on_terminal, BOB_IN_YUNTA, Surface::Cli).await;
    let of_decision = |more: Value| {
        let mut params = json!({"run_id": first, "decision_id": decision});
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        params
    };
    let note = json!({"part": {"kind": "plan"}, "text": "Tighter scope."});
    let _: DecisionView = bob.call("decision.note", &of_decision(note)).await.unwrap();
    let approve = of_decision(json!({"option": "approve"}));
    let _: DecisionResolveResult = bob.call("decision.resolve", &approve).await.unwrap();

    let (second, decision) = start(&in_jira, Surface::Bridge).await;
    let jira = Jira::start().await;
    let bridge = in_jira.bridge(config(), None).await;
    for (verb, command) in [
        ("note", "/yunta note plan Tighter scope."),
        ("decide", "/yunta decide approve"),
    ] {
        let event = json!({
            "webhook_event_id": verb,
            "issue_key": "PAR-1",
            "summary": "Fix the cart",
            "actor_account_id": BOB.0,
            "actor_account_type": BOB.1,
            "comment_body": command,
            "run_id": second,
            "decision_id": decision,
        });
        let (status, answer) = jira.sends(&bridge, &event).await;
        assert_eq!(
            (status, &answer["relayed"]),
            (200, &json!(verb)),
            "{answer}"
        );
    }
    for (app, run) in [(&on_terminal, &first), (&in_jira, &second)] {
        until("the approved run finishing", || {
            app.read(run).status == RunStatus::Finished
        })
        .await;
    }
    let log = in_jira.log(&second);
    let said = log.iter().filter(|event| {
        matches!(
            event.body,
            EventBody::DecisionNoted { .. } | EventBody::DecisionResolved { .. }
        )
    });
    let by: Vec<_> = said
        .map(|event| (event.actor.id.as_str(), event.actor.relayed_by.as_deref()))
        .collect();
    assert_eq!(by, [(BOB_IN_YUNTA, Some("jira")); 2]);
    assert_canonical_event_logs_match(
        "cli",
        &on_terminal.log(&first),
        Surface::Cli,
        "jira_bridge",
        &log,
        Surface::Bridge,
        CanonicalizeOptions {
            normalize_timestamps: false,
            normalize_relayed_by: true,
        },
    );
    bridge.stop().await;
}
