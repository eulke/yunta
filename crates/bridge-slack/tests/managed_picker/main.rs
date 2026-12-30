//! Private project selection through Slack's signed HTTP endpoints and the installed bridge.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod fake;

use fake::Host;
use serde_json::{json, Value};
use yunta_protocol::error::ProtocolError;

fn button(message: &Value) -> Value {
    let button = message["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|block| block.get("elements"))
        .unwrap();
    json!({
        "type": "block_actions", "channel": {"id": "C1"}, "trigger_id": "button-click",
        "actions": [{"action_id": button[0]["action_id"], "value": button[0]["value"]}],
    })
}

async fn open(host: &Host, message: &Value) -> Value {
    let previous = host.posts("views.open").len();
    host.interact(button(message)).await;
    let opened = host.posted("views.open", previous).await;
    assert_eq!(opened["trigger_id"], "button-click");
    let mut view = opened["view"].clone();
    view["id"] = json!(format!("VROOT{}", previous + 1));
    view["root_view_id"] = view["id"].clone();
    view
}

fn field(view: &Value, kind: &str) -> (String, String) {
    let block = view["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["element"]["type"] == kind)
        .unwrap();
    (
        block["block_id"].as_str().unwrap().into(),
        block["element"]["action_id"].as_str().unwrap().into(),
    )
}

fn search(view: &Value, query: &str) -> Value {
    let (block, action) = field(view, "multi_external_select");
    json!({"type": "block_suggestion", "view": view, "block_id": block, "action_id": action, "value": query})
}

fn submit(view: &Value, selected: &[Value]) -> Value {
    let (block, action) = field(view, "multi_external_select");
    let mut view = view.clone();
    let mut values =
        json!({block: {action: {"type": "multi_external_select", "selected_options": selected}}});
    for field in view["blocks"].as_array().unwrap() {
        if field["element"]["type"] == "plain_text_input" {
            let block = field["block_id"].as_str().unwrap();
            let action = field["element"]["action_id"].as_str().unwrap();
            values[block] = json!({action: {"type": "plain_text_input", "value": field["element"]["initial_value"]}});
        }
    }
    view["state"] = json!({"values": values});
    json!({"type": "view_submission", "view": view})
}

fn confirm(review: &Value) -> Value {
    assert_eq!(review["response_action"], "push", "{review}");
    let mut view = review["view"].clone();
    view["id"] = json!("VREVIEW");
    view["root_view_id"] = json!("VROOT1");
    view["previous_view_id"] = json!("VROOT1");
    json!({"type": "view_submission", "view": view})
}

async fn review_all(host: &Host, text: &str) -> Value {
    let offer = host.command("request", text).await;
    let view = open(host, &offer).await;
    let options = host.interact(search(&view, "")).await;
    host.interact(submit(&view, options["options"].as_array().unwrap()))
        .await
}

/// Search filters every eligible destination before applying Slack's option limit. Only a
/// confirmation starts work, and each destination keeps its own identity across retries.
/// Reached by: `crates/bridge-slack/src/lib.rs`, `crates/bridge-slack/src/picker.rs`, `crates/bridge/src/managed.rs`
#[tokio::test]
async fn a_plain_channel_searches_all_projects_and_submits_only_the_reviewed_pair() {
    let projects = (1..=120)
        .map(|i| json!({"project": format!("app-{i:03}")}))
        .collect();
    let host = Host::start(projects).await;
    let offered = host
        .command("request-one", "run fix check the basket")
        .await;
    assert_eq!(offered["response_type"], "ephemeral", "{offered}");
    assert!(host.data.path().join("signed-delivery").exists());
    let view = open(&host, &offered).await;
    let first = host.interact(search(&view, "")).await;
    assert!(first["options"].as_array().unwrap().len() <= 100);
    let last = host.interact(search(&view, "APP-120")).await;
    assert_eq!(last["options"].as_array().unwrap().len(), 1);
    assert_eq!(last["options"][0]["text"]["text"], "app-120");
    let pair = [first["options"][0].clone(), last["options"][0].clone()];
    let review = host.interact(submit(&view, &pair)).await;
    let visible = review["view"]["blocks"].to_string();
    for detail in ["app-001", "app-120", "fix", "check the basket"] {
        assert!(visible.contains(detail), "{visible}");
    }
    assert!(host.calls("ingestion.submit").is_empty());
    assert!(host.calls("work.submit").is_empty());
    let confirmation = confirm(&review);
    let (one, two) = tokio::join!(
        host.interact(confirmation.clone()),
        host.interact(confirmation)
    );
    assert!(one["response_action"] == "clear" || two["response_action"] == "clear");
    let receipt = host.posted("chat.postEphemeral", 0).await;
    assert_eq!(receipt["user"], "U1");
    assert_eq!(receipt["channel"], "C1");
    let submissions = host.calls("ingestion.submit");
    assert_eq!(submissions.len(), 2);
    let mut actual = Vec::new();
    for submission in &submissions {
        let envelope = &submission["envelope"];
        assert_eq!(envelope["trigger_actor"]["external_account_id"], "T1/U1");
        assert_eq!(envelope["trigger_actor"]["trusted"], false);
        assert_eq!(envelope["payload"]["facts"]["channel"], "T1/C1");
        assert_eq!(envelope["asked"]["workflow"], "fix");
        assert_eq!(envelope["asked"]["words"], "check the basket");
        actual.push(envelope["asked"]["project"].as_str().unwrap());
    }
    actual.sort();
    assert_eq!(actual, ["app-001", "app-120"]);
    for key in ["idempotency_key", "fingerprint"] {
        assert_ne!(
            submissions[0]["envelope"][key],
            submissions[1]["envelope"][key]
        );
    }
    for query in host.calls("connector.choices") {
        assert_eq!(query["on_behalf_of"]["account"], "T1/U1");
        assert_eq!(query["facts"], json!({"channel":"T1/C1"}));
        assert_eq!(query["workflow"], "fix");
    }
    assert!(host.posts("chat.postMessage").is_empty());
}

/// Slack caps each search result separately. A review can combine every selection across
/// searches and still show a long request and every destination in full. Each gets one run.
/// Reached by: `crates/bridge-slack/src/picker/views.rs`, `crates/bridge-slack/src/picker/journal.rs`, `crates/bridge-slack/src/mentions.rs`
#[tokio::test]
async fn a_private_review_keeps_all_120_choices_across_searches() {
    let projects = (1..=120)
        .map(|i| json!({"workspace":"engineering", "project": format!("application-{i:03}")}))
        .collect();
    let host = Host::start(projects).await;
    let text = format!("Check {} before release", "Δ".repeat(3000));
    host.mention(&text).await;
    let offer = host.posted("chat.postEphemeral", 0).await;
    let mut action = button(&offer);
    action.as_object_mut().unwrap().remove("channel");
    action["container"] = json!({"type":"message", "channel_id":"C1"});
    host.interact(action).await;
    let mut view = host.posted("views.open", 0).await["view"].clone();
    view["id"] = json!("VROOT1");
    let mut projects = Vec::new();
    for prefix in ["application-0", "application-1"] {
        let options = host.interact(search(&view, prefix)).await;
        projects.extend_from_slice(options["options"].as_array().unwrap());
    }
    assert_eq!(projects.len(), 120);
    let review = host.interact(submit(&view, &projects)).await;
    assert_eq!(review["response_action"], "push");
    assert_eq!(review["view"]["submit"]["text"], "Confirm 120 runs");
    let mut shown = String::new();
    for block in review["view"]["blocks"].as_array().unwrap() {
        let section = block["text"]["text"].as_str().unwrap();
        assert!(section.chars().count() <= 3000);
        shown.push_str(section);
    }
    assert!(shown.contains(&text));
    for i in 1..=120 {
        assert!(shown.contains(&format!("application-{i:03} · engineering")));
    }
    assert!(host.calls("work.submit").is_empty());
    host.interact(confirm(&review)).await;
    let receipt = host.posted("chat.postEphemeral", 1).await;
    assert_eq!(receipt["user"], "U1");
    let sent = host.calls("work.submit");
    assert_eq!(sent.len(), 120);
    for (i, request) in sent.iter().enumerate() {
        assert_eq!(request["workspace"], "engineering");
        assert_eq!(request["project"], format!("application-{:03}", i + 1));
    }
    assert_eq!(host.calls("work.respond").len(), 120);
    assert!(host.calls("ingestion.submit").is_empty());
    assert!(host.posts("chat.postMessage").is_empty());
}

/// An explicit destination narrows the channel's choices and still needs review. A duplicate
/// button delivery must leave the original modal usable.
/// Reached by: `crates/bridge-slack/src/workspaces.rs`, `crates/bridge-slack/src/picker.rs`
#[tokio::test]
async fn an_explicit_project_still_needs_one_private_confirmation() {
    let projects = (1..=10)
        .map(|i| json!({"workspace":"web", "project":format!("app-{i}")}))
        .collect();
    let host = Host::start(projects).await;
    let offer = host
        .command(
            "explicit",
            "run fix --project app-10 --workspace web check checkout",
        )
        .await;
    let view = open(&host, &offer).await;
    host.interact(button(&offer)).await;
    assert_eq!(host.posts("views.open").len(), 1);
    let options = host.interact(search(&view, "")).await;
    let projects = options["options"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["text"]["text"], "app-10 · web");
    let review = host.interact(submit(&view, projects)).await;
    assert_eq!(review["view"]["submit"]["text"], "Confirm 1 run");
    host.command("old-start", "start item").await;
    assert!(host.calls("work.submit").is_empty());
    assert!(host.calls("work.respond").is_empty());
    host.interact(confirm(&review)).await;
    host.posted("chat.postEphemeral", 0).await;
    let sent = host.calls("work.submit");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["project"], "app-10");
    assert_eq!(sent[0]["request"], "check checkout");
    assert_eq!(host.calls("work.respond").len(), 1);
}

/// The command and the duplicate Slack message for a mention share no public delivery path.
/// A workspace can give the same project name to another destination.
/// Reached by: `crates/bridge-slack/src/lib.rs`, `crates/bridge-slack/src/picker/launch.rs`, `crates/bridge-slack/src/workspaces.rs`
#[tokio::test]
async fn a_mention_keeps_the_thread_and_asks_each_workspace_once() {
    let host = Host::start(vec![
        json!({"workspace":"ops", "project":"shop"}),
        json!({"workspace":"web", "project":"shop"}),
    ])
    .await;
    let answer = host.mention("run fix check the basket").await;
    assert!(!answer.to_string().contains("shop"));
    let offer = host.posted("chat.postEphemeral", 0).await;
    assert_eq!(offer["channel"], "C1");
    assert_eq!(offer["user"], "U1");
    assert_eq!(offer["thread_ts"], "100.001");
    host.mention("run fix check the basket").await;
    host.event("message", "run fix check the basket").await;
    assert_eq!(host.calls("connector.choices").len(), 1);
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "shop")).await;
    let projects = options["options"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_ne!(projects[0]["value"], projects[1]["value"]);
    let review = host.interact(submit(&view, projects)).await;
    assert!(host.calls("work.submit").is_empty());
    let visible = review["view"]["blocks"].to_string();
    assert!(visible.contains("ops") && visible.contains("web"));
    let approval = confirm(&review);
    host.interact(approval.clone()).await;
    host.interact(approval).await;
    let receipt = host.posted("chat.postEphemeral", 1).await;
    assert_eq!(receipt["thread_ts"], "100.001");
    assert_eq!(receipt["user"], "U1");
    assert_eq!(host.posts("chat.postEphemeral").len(), 2);
    let submitted = host.calls("work.submit");
    assert_eq!(submitted.len(), 2);
    assert_ne!(submitted[0]["workspace"], submitted[1]["workspace"]);
    assert_ne!(
        submitted[0]["idempotency_key"],
        submitted[1]["idempotency_key"]
    );
    for params in submitted {
        assert_eq!(params["project"], "shop");
        assert_eq!(params["workflow"], "fix");
        assert_eq!(params["request"], "check the basket");
        assert_eq!(params["facts"], json!({"channel":"T1/C1"}));
        assert_eq!(params["external_ref"], "slack:T1/C1/100.001");
        assert_eq!(params["on_behalf_of"]["account"], "T1/U1");
    }
    let started = host.calls("work.respond");
    assert_eq!(started.len(), 2);
    for start in started {
        assert_eq!(start["action"], "start");
        assert_eq!(start["on_behalf_of"]["account"], "T1/U1");
    }
    assert!(host.calls("ingestion.submit").is_empty());
    assert!(host.posts("chat.postMessage").is_empty());
}

/// An operation without a followup asks each selected workspace once, independent of which
/// projects grant access to it. The owner decides where to run the operation.
/// Reached by: `crates/bridge-slack/src/picker.rs`, `crates/bridge-slack/src/picker/views.rs`, `crates/bridge-slack/src/picker/launch.rs`
#[tokio::test]
async fn an_operation_alone_offers_workspaces_and_sends_no_project() {
    let host = Host::start(vec![
        json!({"workspace":"web", "project":"shop"}),
        json!({"workspace":"ops", "project":"billing"}),
        json!({"workspace":"web", "project":"basket"}),
    ])
    .await;
    let offer = host
        .command("operation", "request reconcile Check totals")
        .await;
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "")).await;
    let choices = options["options"].as_array().unwrap();
    let labels: Vec<_> = choices
        .iter()
        .map(|c| c["text"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["ops", "web"]);
    assert!(offer["text"].as_str().unwrap().contains("2 workspaces"));
    assert_eq!(view["title"]["text"], "Choose workspaces");
    let review = host.interact(submit(&view, choices)).await;
    assert_eq!(review["view"]["submit"]["text"], "Confirm 2 requests");
    assert!(!review.to_string().contains("shop"));
    assert!(host.calls("work.submit").is_empty());
    let confirmation = confirm(&review);
    tokio::join!(
        host.interact(confirmation.clone()),
        host.interact(confirmation)
    );
    let receipt = host.posted("chat.postEphemeral", 0).await;
    assert!(receipt["text"].as_str().unwrap().contains("2 requests"));
    let sent = host.calls("work.submit");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["workspace"], "ops");
    assert_eq!(sent[1]["workspace"], "web");
    assert_ne!(sent[0]["idempotency_key"], sent[1]["idempotency_key"]);
    for request in sent {
        assert!(request.get("project").is_none());
        assert_eq!(request["workflow"], "");
        assert_eq!(request["operation"], "reconcile");
    }
    for query in host.calls("connector.choices") {
        assert_eq!(query["operation"], "reconcile");
        assert!(query.get("workflow").is_none());
    }
    assert!(host.calls("work.respond").is_empty());
    assert!(host.posts("chat.postMessage").is_empty());
}

/// Owner approval can arrive while the bridge is offline. Recovering the receipt is not
/// permission to start the followup.
/// Reached by: `crates/bridge-slack/src/picker/journal.rs`, `crates/bridge-slack/src/picker/launch.rs`
#[tokio::test]
async fn a_recovered_operation_never_starts_its_ready_followup() {
    let mut host = Host::start(vec![json!({"workspace":"web", "project":"shop"})]).await;
    host.peers.lock().unwrap().interrupt = Some("web".into());
    let review = review_all(&host, "run review --operation reconcile Check totals").await;
    host.interact(confirm(&review)).await;
    yunta_testkit::parity::until("the operation submission", || {
        !host.calls("work.submit").is_empty()
    })
    .await;
    {
        let mut peers = host.peers.lock().unwrap();
        peers.interrupt = None;
        peers.operation_ready = true;
    }
    host.restart().await;
    let receipt = host.posted("chat.postEphemeral", 0).await;
    let sent = host.calls("work.submit");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
    assert_eq!(sent[0]["project"], "shop");
    assert_eq!(sent[0]["workflow"], "review");
    assert!(host.calls("work.respond").is_empty());
    assert!(receipt["text"]
        .as_str()
        .unwrap()
        .contains("accepts 1 request"));
}

/// Inputs travel to the operation owner only through Yunta. Confirmation asks the owner for
/// approval and gives Slack neither raw values nor an action on the owner's behalf.
/// Reached by: `crates/bridge-slack/src/picker/views.rs`, `crates/bridge-slack/src/picker/launch.rs`, `crates/bridge-slack/src/workspaces.rs`
#[tokio::test]
async fn a_workspace_operation_keeps_inputs_private_and_leaves_approval_to_the_owner() {
    let host = Host::start(vec![
        json!({"workspace":"web", "project":"basket"}),
        json!({"workspace":"web", "project":"shop"}),
    ])
    .await;
    let offer = host
        .command(
            "operation",
            r#"run review --operation reconcile --input order-id="ORD 42" Check totals"#,
        )
        .await;
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "")).await;
    let projects = options["options"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[1]["text"]["text"], "shop · web");
    let review = host.interact(submit(&view, &projects[1..])).await;
    assert!(review["view"]["blocks"].to_string().contains("reconcile"));
    assert!(host.calls("work.submit").is_empty());
    host.interact(confirm(&review)).await;
    let receipt = host.posted("chat.postEphemeral", 0).await;
    for message in [offer, view, review, receipt] {
        assert!(!message.to_string().contains("ORD 42"));
    }
    let submitted = host.calls("work.submit");
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0]["inputs"]["order-id"], "ORD 42");
    assert_eq!(submitted[0]["request"], "Check totals");
    assert_eq!(submitted[0]["operation"], "reconcile");
    assert_eq!(submitted[0]["workflow"], "review");
    assert_eq!(submitted[0]["project"], "shop");
    assert!(host.calls("work.respond").is_empty());
    assert!(host.posts("chat.postMessage").is_empty());
}

/// A new link can have the same grants. A previous account's approval does not transfer.
/// Reached by: `crates/bridge-slack/src/picker.rs`, `crates/bridge-slack/src/picker/journal.rs`
#[tokio::test]
async fn relinking_the_same_slack_user_invalidates_review() {
    let host = Host::start(vec![json!({"project":"shop"})]).await;
    let review = review_all(&host, "run review Check totals").await;
    assert!(!review.to_string().contains("same-link"));
    host.peers.lock().unwrap().identity = "different-link".into();
    let response = host.interact(confirm(&review)).await;
    assert_eq!(response["response_action"], "update");
    assert!(host.calls("ingestion.submit").is_empty());
}

/// Recovery must not look up or submit work under a different account with the same grants.
/// Reached by: `crates/bridge-slack/src/picker.rs`, `crates/bridge-slack/src/picker/journal.rs`
#[tokio::test]
async fn relinking_the_same_slack_user_stops_recovery() {
    let mut host = Host::start(vec![json!({"project":"shop"})]).await;
    let review = review_all(&host, "run review Check totals").await;
    host.peers.lock().unwrap().interrupt = Some("shop".into());
    host.interact(confirm(&review)).await;
    yunta_testkit::parity::until("the interrupted submission", || {
        !host.calls("ingestion.submit").is_empty()
    })
    .await;
    {
        let mut peers = host.peers.lock().unwrap();
        peers.identity = "different-link".into();
        peers.interrupt = None;
    }
    host.restart().await;
    let receipt = host.posted("chat.postEphemeral", 0).await;
    assert!(receipt["text"]
        .as_str()
        .unwrap()
        .contains("accepts 0 of 1 request"));
    assert_eq!(host.calls("ingestion.submit").len(), 1);
    assert!(host.calls("run.list").is_empty());
}

/// No part of an old selection can start after a grant changes during review.
/// Reached by: `crates/bridge-slack/src/picker.rs`, `crates/bridge-slack/src/picker/views.rs`
#[tokio::test]
async fn a_changed_grant_invalidates_the_whole_review() {
    let host = Host::start(vec![
        json!({"workspace":"ops", "project":"keep"}),
        json!({"workspace":"ops", "project":"withdraw"}),
    ])
    .await;
    let offer = host.command("one", "run fix check both").await;
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "")).await;
    let projects = options["options"].as_array().unwrap();
    let review = host.interact(submit(&view, projects)).await;
    host.peers.lock().unwrap().targets.pop();
    let response = host.interact(confirm(&review)).await;
    assert_eq!(response["response_action"], "update");
    assert!(!response.to_string().contains("withdraw"));
    assert!(host.calls("work.submit").is_empty());
    assert!(host.calls("work.respond").is_empty());
    let remaining = host.interact(search(&view, "")).await;
    assert_eq!(remaining["options"].as_array().unwrap().len(), 1);
    assert!(!remaining.to_string().contains("withdraw"));
    let stale = host.interact(submit(&view, projects)).await;
    assert_eq!(stale["response_action"], "errors");
    let fresh = host.interact(submit(&view, &projects[..1])).await;
    host.interact(confirm(&fresh)).await;
    host.posted("chat.postEphemeral", 0).await;
    assert_eq!(host.calls("work.submit").len(), 1);
    assert_eq!(host.calls("work.submit")[0]["project"], "keep");
    assert_eq!(host.calls("work.respond").len(), 1);
}

/// A button, a suggested value and a review only work for their requester and delivery.
/// Reached by: `crates/bridge-slack/src/lib.rs`, `crates/bridge-slack/src/picker.rs`
#[tokio::test]
async fn a_different_actor_channel_delivery_or_review_gets_no_work_or_project_names() {
    let host = Host::start(vec![
        json!({"project":"basket"}),
        json!({"project":"store"}),
    ])
    .await;
    let (status, _) = host.send("commands", "text=run+fix".into(), "wrong").await;
    assert_eq!(status, 401);
    assert!(!host.data.path().join("signed-delivery").exists());
    let offer = host.command("one", "run fix review this").await;
    let mut wrong = button(&offer);
    wrong["channel"]["id"] = json!("C2");
    host.interact(wrong).await;
    let mut conflict = button(&offer);
    conflict["container"] = json!({"type":"message", "channel_id":"C2"});
    host.interact(conflict).await;
    assert!(host.posts("views.open").is_empty());
    let view = open(&host, &offer).await;
    let mut alien = search(&view, "basket");
    alien["user"] = json!({"id": "U2"});
    assert_eq!(host.interact(alien).await, json!({"options":[]}));
    let mut elsewhere = search(&view, "basket");
    elsewhere["team"] = json!({"id":"T2"});
    assert_eq!(host.interact(elsewhere).await, json!({"options":[]}));
    let mut enterprise = search(&view, "basket");
    enterprise["team"] = json!({"id":"T1", "enterprise_id":"E1"});
    enterprise["user"] = json!({"id":"U1", "team_id":"E1"});
    assert_eq!(
        host.interact(enterprise).await["options"][0]["text"]["text"],
        "basket"
    );
    let mut unrelated = search(&view, "basket");
    unrelated["container"] = json!({"type":"view", "view_id":"VOTHER"});
    assert_eq!(host.interact(unrelated).await, json!({"options":[]}));
    let options = host.interact(search(&view, "")).await;
    let pair = options["options"].as_array().unwrap();
    let other = host.command("two", "run fix another job").await;
    let other_view = open(&host, &other).await;
    let rejected = host.interact(submit(&other_view, pair)).await;
    assert_eq!(rejected["response_action"], "errors");
    let repeated = host
        .interact(submit(&view, &[pair[0].clone(), pair[0].clone()]))
        .await;
    assert_eq!(repeated["response_action"], "errors");
    let first = host.interact(submit(&view, &pair[..1])).await;
    let second = host.interact(submit(&view, &pair[1..])).await;
    let mut wrong = confirm(&second);
    wrong["user"] = json!({"id":"U2"});
    let mut mismatched = confirm(&second);
    mismatched["view"]["root_view_id"] = other_view["id"].clone();
    for invalid in [wrong, mismatched, confirm(&first)] {
        let response = host.interact(invalid).await;
        assert_eq!(response["response_action"], "update");
        assert!(!response.to_string().contains("basket"));
    }
    assert!(host.calls("ingestion.submit").is_empty());
    host.interact(confirm(&second)).await;
    host.posted("chat.postEphemeral", 0).await;
    let submitted = host.calls("ingestion.submit");
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0]["envelope"]["asked"]["project"], "store");
}

/// A crash after one receipt and during another submission leaves only the unfinished request.
/// Reached by: `crates/bridge-slack/src/picker/journal.rs`, `crates/bridge-slack/src/picker/launch.rs`, `crates/bridge/src/managed.rs`
#[tokio::test]
async fn a_restart_resumes_only_unfinished_destinations_with_the_original_key() {
    let mut host = Host::start(vec![json!({"project":"apple"}), json!({"project":"berry"})]).await;
    host.peers.lock().unwrap().interrupt = Some("berry".into());
    let offer = host.command("restart", "run fix keep both").await;
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "")).await;
    let reviewed = host
        .interact(submit(&view, options["options"].as_array().unwrap()))
        .await;
    let confirmation = confirm(&reviewed);
    host.interact(confirmation.clone()).await;
    yunta_testkit::parity::until("the second submission", || {
        host.calls("ingestion.submit").len() == 2
    })
    .await;
    let sent = host.calls("ingestion.submit");
    assert_eq!(sent[0]["envelope"]["asked"]["project"], "apple");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = host.data.path().join("slack-requests");
        let entry = std::fs::read_dir(directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(entry.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    host.peers.lock().unwrap().interrupt = None;
    host.restart().await;
    host.posted("chat.postEphemeral", 0).await;
    host.interact(confirmation).await;
    host.command("restart", "run fix keep both").await;
    let all = host.calls("ingestion.submit");
    assert_eq!(all.len(), 3);
    assert_eq!(all[2], sent[1]);
    assert_eq!(host.calls("run.list").len(), 1);
    assert_eq!(
        host.calls("run.list")[0]["external_refs"][0],
        sent[1]["envelope"]["fingerprint"]
    );
    assert!(host.posts("chat.postMessage").is_empty());
}

/// A link, a message in a thread, and a read-only question start nothing. The plain command
/// accepts the request in the modal, even when nobody configures a default workspace.
/// Reached by: `crates/bridge-slack/src/mentions.rs`, `crates/bridge-slack/src/picker.rs`
#[tokio::test]
async fn a_bare_command_collects_the_request_privately_and_a_question_never_submits_work() {
    let host = Host::start(Vec::new()).await;
    host.event("message", "check links").await;
    assert!(host.calls("events.since").is_empty());
    assert!(host.calls("connector.choices").is_empty());
    assert!(host.peers.lock().unwrap().posts.is_empty());
    let unavailable = host.command("no-projects", "").await;
    assert_eq!(unavailable["response_type"], "ephemeral");
    assert_eq!(unavailable["blocks"].as_array().unwrap().len(), 0);
    host.mention("diagnose").await;
    host.posted("chat.postEphemeral", 0).await;
    assert!(host.calls("work.submit").is_empty());
    host.peers.lock().unwrap().targets = vec![json!({"project":"apple"})];
    let offer = host.command("empty", "").await;
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "apple")).await;
    let mut choice = submit(&view, options["options"].as_array().unwrap());
    let missing = host.interact(choice.clone()).await;
    assert_eq!(missing["response_action"], "errors");
    let (block, action) = field(&view, "plain_text_input");
    choice["view"]["state"]["values"][block][action]["value"] = json!("Check the basket");
    let review = host.interact(choice).await;
    assert!(review["view"]["blocks"]
        .to_string()
        .contains("Check the basket"));
    assert!(host.calls("ingestion.submit").is_empty());
    host.interact(confirm(&review)).await;
    host.posted("chat.postEphemeral", 1).await;
    let submitted = host.calls("ingestion.submit");
    assert_eq!(submitted.len(), 1);
    assert_eq!(
        submitted[0]["envelope"]["asked"]["words"],
        "Check the basket"
    );
}

/// A policy change before commit invites a retry. Only a project that still allows the
/// request receives it again.
/// Reached by: `crates/bridge-slack/src/picker/journal.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn retry_after_a_policy_change_rechecks_the_grant() {
    for revoked in [false, true] {
        let host = Host::start(vec![json!({"project":"shop"})]).await;
        host.peers.lock().unwrap().ingestion_error = Some(ProtocolError::conflict(
            "policy_changed",
            Value::Null,
            "Policy changes before commit.",
        ));
        let review = review_all(&host, "run review Check totals").await;
        host.interact(confirm(&review)).await;
        let retry = host.posted("chat.postEphemeral", 0).await;
        assert!(retry.to_string().contains("Retry unfinished"), "{retry}");
        if revoked {
            host.peers.lock().unwrap().targets.clear();
        }
        host.interact(button(&retry)).await;
        let receipt = host.posted("chat.postEphemeral", 1).await;
        let sent = host.calls("ingestion.submit");
        if revoked {
            assert_eq!(sent.len(), 1);
            assert!(receipt["text"]
                .as_str()
                .unwrap()
                .contains("accepts 0 of 1 request"));
        } else {
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0], sent[1]);
            assert!(receipt["text"]
                .as_str()
                .unwrap()
                .contains("accepts 1 request"));
        }
    }
}

/// The server can start a workspace run even if the bridge never sees the receipt. Retrying
/// recovers that item and leaves completed destinations alone.
/// Reached by: `crates/bridge-slack/src/picker/journal.rs`, `crates/bridge-slack/src/picker/launch.rs`
#[tokio::test]
async fn a_lost_workspace_reply_offers_the_requester_a_safe_retry() {
    let host = Host::start(vec![
        json!({"workspace":"ops", "project":"first"}),
        json!({"workspace":"ops", "project":"second"}),
    ])
    .await;
    host.peers.lock().unwrap().lose_start_reply = true;
    let offer = host
        .command("one", "run review --workspace ops check both")
        .await;
    let view = open(&host, &offer).await;
    let options = host.interact(search(&view, "")).await;
    let review = host
        .interact(submit(&view, options["options"].as_array().unwrap()))
        .await;
    host.interact(confirm(&review)).await;
    let retry = host.posted("chat.postEphemeral", 0).await;
    assert_eq!(retry["user"], "U1");
    assert!(!retry.to_string().contains("private failure"));
    let mut invalid = button(&retry);
    invalid["user"] = json!({"id":"U2"});
    host.interact(invalid).await;
    assert_eq!(host.calls("work.submit").len(), 2);
    host.interact(button(&retry)).await;
    host.posted("chat.postEphemeral", 1).await;
    let sent = host.calls("work.submit");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0], sent[2]);
    assert_eq!(host.calls("work.respond").len(), 2);
    assert!(host.posts("chat.postMessage").is_empty());
}

/// A valid signature can belong to another installation of the same app. Check both IDs
/// before exposing even a private option or recording a verified delivery.
///
/// Reached by: `crates/bridge-slack/src/lib.rs`, `crates/bridge-slack/src/discover.rs`
#[tokio::test]
async fn oauth_binds_commands_mentions_and_interactions_to_one_installation() {
    let host = Host::with_grant(vec![json!({"project":"private-project"})], true).await;
    for (team, app) in [("T2", "A1"), ("T1", "A2"), ("T1", "")] {
        let command = format!("team_id={team}&api_app_id={app}&channel_id=C1&user_id=U1&text=run+fix&trigger_id=request");
        let event = json!({"type":"event_callback","team_id":team,"api_app_id":app,
            "event":{"type":"app_mention","channel":"C1","user":"U1","text":"run fix"}})
        .to_string();
        let payload = json!({"type":"block_suggestion","team":{"id":team},"api_app_id":app,"user":{"id":"U1"}});
        let interaction = serde_urlencoded::to_string([("payload", payload.to_string())]).unwrap();
        for (endpoint, body) in [
            ("commands", command),
            ("events", event),
            ("interactions", interaction),
        ] {
            let (status, reply) = host.send(endpoint, body, "signing-secret").await;
            assert_eq!(status, 403, "{reply}");
            assert!(!reply.to_string().contains("private-project"));
        }
    }
    assert!(!host.data.path().join("signed-delivery").exists());
    assert!(host.calls("connector.choices").is_empty());
    assert!(host.posts("chat.postEphemeral").is_empty());
    let review = review_all(&host, "run fix check this").await;
    let confirmation = confirm(&review);
    host.interact(confirmation).await;
    let receipt = host.posted("chat.postEphemeral", 0).await;
    assert_eq!(receipt["user"], "U1");
    assert_eq!(receipt["channel"], "C1");
    assert_eq!(host.calls("ingestion.submit").len(), 1);
}
