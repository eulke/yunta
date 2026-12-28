//! What Jira sends that is no command: what counts, and what it starts.

use std::time::UNIX_EPOCH;

use serde_json::json;
use yunta_bridge_jira::{compute_jira_qsh, JiraBridgeConfig, JiraJwtClaims};
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::RunId;
use yunta_domain::ingestion::facts_in;

use crate::support::{
    comment, inputs_in, labeled, seen, ships, App, Jira, Who, BOB, BOB_IN_YUNTA, CUSTOMER, SECRET,
};

/// How long a token of the tests counts for (`300` seconds), longer than any of them takes.
const TOKEN_SECS: u64 = 300;

/// What the token of an app says when the person `sub` posts to `path`.
fn claims(sub: Option<&str>, path: &str) -> JiraJwtClaims {
    let now = UNIX_EPOCH.elapsed().unwrap().as_secs();
    JiraJwtClaims {
        iss: Some("jira-cloud".into()),
        aud: Some("yunta-bridge".into()),
        sub: sub.map(Into::into),
        qsh: Some(compute_jira_qsh("POST", path)),
        iat: Some(now),
        nbf: None,
        exp: now + TOKEN_SECS,
    }
}

/// Anybody can reach the address of a webhook, so an event counts only when it is signed with the
/// secret of the bridge. A bridge without a secret takes none, not even one signed with nothing.
///
/// Reached by: `crates/bridge/src/webhook.rs`
#[tokio::test]
async fn only_what_is_signed_with_the_secret_counts() {
    let app = App::start().await;
    let bridge = app.bridge(ships(), None).await;
    let without_a_secret = JiraBridgeConfig {
        webhook_secret: String::new(),
        reader: "without-a-secret".into(),
        ..ships()
    };
    let without_a_secret = app.bridge(without_a_secret, None).await;
    let jira = Jira::start().await;
    let talk = comment("PAY-1", 1, "Looks good to me", BOB);
    for (secret, bridge, status) in [
        (SECRET, &bridge, 200),
        ("another", &bridge, 401),
        ("", &bridge, 401),
        ("", &without_a_secret, 401),
    ] {
        let (answered, answer) = jira.sends_signed_with(secret, bridge, &talk).await;
        assert_eq!(answered, status, "{secret:?}: {answer}");
    }
}

/// The token of an app counts for the request it was made for, from the app and for the bridge that
/// somebody chose. It says who the event is by, so one that names nobody or somebody else than the
/// event is turned away: nobody acts as another.
#[tokio::test]
async fn a_token_counts_for_its_own_request_and_its_own_person() {
    let app = App::start().await;
    let of_an_app = JiraBridgeConfig {
        expected_jwt_iss: Some("jira-cloud".into()),
        expected_jwt_aud: Some("yunta-bridge".into()),
        ..ships()
    };
    let bridge = app.bridge(of_an_app, None).await;
    let jira = Jira::start().await;
    let path = "/webhook?issue=PAY-77";
    let good = || claims(Some(BOB.0), path);
    let event = labeled("label", "PAY-77", BOB, BOB);
    for (token, status, rule) in [
        (claims(Some(BOB.0), "/wrong-path"), 401, None),
        (
            JiraJwtClaims {
                iss: Some("another".into()),
                ..good()
            },
            401,
            None,
        ),
        (
            JiraJwtClaims {
                aud: Some("another".into()),
                ..good()
            },
            401,
            None,
        ),
        (
            JiraJwtClaims {
                iss: None,
                ..good()
            },
            401,
            None,
        ),
        (
            JiraJwtClaims {
                aud: None,
                ..good()
            },
            401,
            None,
        ),
        (claims(None, path), 403, Some("missing_jira_jwt_sub")),
        (
            claims(Some("acct-attacker"), path),
            403,
            Some("jira_actor_mismatch"),
        ),
    ] {
        let (answered, answer) = jira.sends_with_token(&bridge, path, &token, &event).await;
        assert_eq!(answered, status, "{token:?}: {answer}");
        if let Some(rule) = rule {
            assert_eq!(answer["error"]["rule"], rule, "{token:?}");
        }
    }
    assert!(app.engine().list_runs().unwrap().is_empty());

    let (status, answer) = jira.sends_with_token(&bridge, path, &good(), &event).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["ingested"]["runs"][0]["started"], true, "{answer}");
    let by_nobody = labeled("nobody", "PAY-77", ("", "atlassian"), BOB);
    let (status, answer) = jira
        .sends_with_token(&bridge, path, &good(), &by_nobody)
        .await;
    assert_eq!(status, 200, "{answer}");
}

/// The bridge reads what it writes, as anybody does. None of it is a command or an event for it, and
/// neither is what people say to each other on an issue that has the trigger label.
#[tokio::test]
async fn what_the_bridge_does_itself_is_left_out() {
    let app = App::start().await;
    let bridge = app.bridge(ships(), None).await;
    let jira = Jira::start().await;
    let stop = "/yunta stop";
    let bot: Who = ("yunta-bot", "app");
    let marked = format!("{stop}\n<!-- yunta:bridge-jira -->");
    let mut posted_here = comment("PAY-1", 3, stop, BOB);
    posted_here["comment"]["properties"] =
        json!([{"key": "yunta.bridge", "value": {"origin": "bridge-jira"}}]);
    let mut talk = comment("PAY-1", 4, "Just checking in on this one.", BOB);
    talk["issue"]["fields"]["labels"] = json!(["ai-ready"]);
    for (event, why) in [
        (labeled("by-the-bot", "PAY-1", bot, BOB), "loop"),
        (comment("PAY-1", 1, stop, bot), "loop"),
        (comment("PAY-1", 2, marked, BOB), "loop"),
        (posted_here, "loop"),
        (talk, "no_trigger"),
    ] {
        let (status, answer) = jira.sends(&bridge, &event).await;
        assert_eq!((status, &answer["ignored"]), (200, &json!(why)), "{event}");
    }
    assert!(app.engine().list_runs().unwrap().is_empty());
}

/// Words from outside work only once somebody lets them in: also when somebody who works there adds
/// the label, because the words of the issue are not theirs. The same event counts once, and another
/// one of the same issue finds its run. Yunta says who may answer, and the log says who did and
/// through which bridge.
///
/// Reached by: `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn an_issue_from_outside_waits_until_somebody_lets_it_in() {
    let app = App::start().await;
    let jira = Jira::start().await;
    let remembers = JiraBridgeConfig {
        deliveries: Some(app.file("deliveries.log")),
        ..ships()
    };
    let bridge = app.bridge(remembers, Some(jira.api())).await;
    let labels = |delivery: &str| labeled(delivery, "PAY-100", CUSTOMER, CUSTOMER);
    let (_, answer) = jira.sends(&bridge, &labels("first")).await;
    let first = &answer["ingested"]["runs"][0];
    assert_eq!(
        (&first["started"], &first["gated_untrusted"]),
        (&json!(true), &json!(true)),
        "{answer}"
    );
    let run: RunId = serde_json::from_value(first["run_id"].clone()).unwrap();
    assert_eq!(jira.sends(&bridge, &labels("first")).await, seen());
    let (_, answer) = jira.sends(&bridge, &labels("second")).await;
    let again = &answer["ingested"]["runs"][0];
    assert_eq!(
        (
            &again["run_id"],
            &again["started"],
            &again["occurrence_count"]
        ),
        (&json!(run), &json!(false), &json!(2)),
        "{answer}"
    );

    let lets_in = "/yunta decide approve-run";
    let stranger = ("acct-stranger", "atlassian");
    let (status, answer) = jira
        .sends(&bridge, &comment("PAY-100", 1, lets_in, stranger))
        .await;
    assert_eq!(status, 403, "{answer}");
    assert!(app
        .read(&run)
        .decisions
        .iter()
        .any(|decision| decision.open));
    // Jira keeps the text of a comment as a document.
    let lets_in = json!({"type": "doc", "version": 1, "content": [
        {"type": "paragraph", "content": [{"type": "text", "text": lets_in}]},
    ]});
    let by_bob = comment("PAY-100", 2, lets_in, BOB);
    let (status, answer) = jira.sends(&bridge, &by_bob).await;
    assert_eq!((status, &answer["relayed"]), (200, &json!("decide")));
    assert_eq!(jira.sends(&bridge, &by_bob).await, seen());
    let log = app.log(&run);
    let let_in = log
        .iter()
        .find(|event| matches!(event.body, EventBody::DecisionResolved { .. }));
    let by = &let_in.unwrap().actor;
    assert_eq!(
        (by.id.as_str(), by.via, by.relayed_by.as_deref()),
        (BOB_IN_YUNTA, Surface::Bridge, Some("jira"))
    );

    let labeled_by_bob = labeled("by-bob", "PAY-78", BOB, CUSTOMER);
    let (_, answer) = jira.sends(&bridge, &labeled_by_bob).await;
    let of_a_customer = &answer["ingested"]["runs"][0];
    assert_eq!(of_a_customer["gated_untrusted"], true, "{answer}");
    let of_their_own = labeled("own", "PAY-79", BOB, BOB);
    let (_, answer) = jira.sends(&bridge, &of_their_own).await;
    let own = &answer["ingested"]["runs"][0];
    assert_eq!(own["gated_untrusted"], false, "{answer}");
}

/// Yunta knows an issue by a reference that begins with the name of the bridge, and by what the
/// bridge says of it. The key of an issue is what people call it, so a rule and a branch use it.
///
/// Reached by: `crates/bridge/src/work.rs`, `crates/bridge/src/connection.rs`, `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn the_server_gets_the_reference_and_the_facts_of_an_issue() {
    let app = App::start().await;
    let bridge = app.bridge(ships(), None).await;
    let jira = Jira::start().await;
    let mut without_a_type = labeled("2", "WEB-7", BOB, BOB);
    let fields = &mut without_a_type["issue"]["fields"];
    fields.as_object_mut().unwrap().remove("issuetype");
    for (event, key, facts) in [
        (
            labeled("1", "PAY-42", BOB, BOB),
            "PAY-42",
            json!({"project": "PAY", "site": "acme", "type": "Bug"}),
        ),
        (
            without_a_type,
            "WEB-7",
            json!({"project": "WEB", "site": "acme"}),
        ),
    ] {
        let (_, answer) = jira.sends(&bridge, &event).await;
        let run = answer["ingested"]["runs"][0]["run_id"].clone();
        let run: RunId = serde_json::from_value(run).unwrap();
        let references = app.read(&run).external_refs;
        assert_eq!(references, [format!("jira:acme:{key}")]);
        let log = app.log(&run);
        let inputs = inputs_in(&log);
        assert_eq!(serde_json::to_value(facts_in(inputs)).unwrap(), facts);
        assert_eq!(inputs.get("work_item_id").map(String::as_str), Some(key));
    }
}

/// Somebody chose the groups whose people are of the organization, so the account alone is not
/// enough to have an issue work at once.
#[tokio::test]
async fn an_issue_works_at_once_only_for_the_groups_somebody_chose() {
    let app = App::start().await;
    let of_engineering = JiraBridgeConfig {
        allowed_org_groups: vec!["engineering".into()],
        ..ships()
    };
    let bridge = app.bridge(of_engineering, None).await;
    let jira = Jira::start().await;
    for (issue, groups, waits) in [
        ("PAY-1", json!(["sales"]), true),
        ("PAY-2", json!({"items": [{"name": "engineering"}]}), false),
    ] {
        let mut event = labeled(issue, issue, BOB, BOB);
        event["user"]["groups"] = groups.clone();
        event["issue"]["fields"]["reporter"]["groups"] = groups;
        let (_, answer) = jira.sends(&bridge, &event).await;
        let run = &answer["ingested"]["runs"][0];
        assert_eq!(run["gated_untrusted"], waits, "{issue}: {answer}");
    }
}
