//! The card of a decision, the dialog that confirms an answer to it, and what of it goes in the log
//! of the run: the same as from the terminal.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge::{DefaultPlace, RunningBridge};
use yunta_bridge_slack::{start_with_clock, Place, SlackApiClient, SlackBridgeConfig};
use yunta_client::http::HttpClient;
use yunta_domain::document::Part;
use yunta_domain::event::{Actor, CapKind, Event, EventBody, RunStatus, Surface};
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::spend::{SpendLimit, Usd};
use yunta_protocol::methods::{
    AckResult, DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, EventsSincePage,
    Role, RunGrantParams, RunGrantResult, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::{DecisionView, RunView};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::agent_double::ProtocolTestProvider;
use yunta_testkit::parity::{assert_canonical_event_logs_match, until, CanonicalizeOptions};

use crate::support::{
    approves_from_a_bridge, commit_project, config, connect, follow, hears_all, leads_to, link,
    open_server, relay, thread_of, token, told_in_the_dialog, At, Slack, SlackApi,
};

const CONFIG: &str = "version: 1
agent_profiles:
  builder: {provider: codex, model: gpt-5.3-codex}
";

/// A plan that a person approves. The agent of the tests plans one step, with a risk and with
/// something out of scope: with the overview, four places to open.
pub const REVIEW_WF: &str = r#"version: 1
description: Plan gate for Slack bridge parity
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: plan, max: 2 }
"#;

/// Two steps, whose first one leaves the run at its limit. An agent of the tests uses 220 tokens.
const LIMITED_WF: &str = "version: 1
description: Two steps with room for one
max_tokens: 200
defaults:
  role: builder
  on_failure: { \"*\": ask }
nodes:
  first: { kind: agent, prompt: Plan the change., outputs: { tasks: tasks } }
  second: { kind: agent, after: [first], prompt: Plan it again., outputs: { tasks: tasks } }
";

/// The only step of the plan, as a place to open.
const STEP: &str = "step:implement-change";

const ALICE: At = At::channel("U_ALICE");
const BOB: At = At::channel("U_BOB");
const CAROL: At = At::channel("U_CAROL");

/// A project with the workflows `review`, `limited` and `unlimited`, which is `limited` with room for
/// both steps, and a server on it.
pub fn review_server() -> (TempDir, Arc<Dispatcher>) {
    let folder = TempDir::new().unwrap();
    let unlimited = LIMITED_WF.replace("max_tokens: 200\n", "");
    let files = [
        ("README.md", "hello\n"),
        (".yunta/config.yaml", CONFIG),
        (".yunta/workflows/review.yaml", REVIEW_WF),
        (".yunta/workflows/limited.yaml", LIMITED_WF),
        (".yunta/workflows/unlimited.yaml", &unlimited),
    ];
    commit_project(&folder.path().join("app"), &files);
    let dispatcher = open_server(folder.path(), "app");
    let agents = ProtocolTestProvider::auto_fulfill_factory();
    dispatcher.engine().set_provider_factory(agents);
    (folder, dispatcher)
}

/// A server on the project that others reach over the network.
struct Review {
    folder: TempDir,
    dispatcher: Arc<Dispatcher>,
    remote: RemoteServer,
}

impl Review {
    async fn start() -> Self {
        let (folder, dispatcher) = review_server();
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher));
        Self {
            remote: remote.await.unwrap(),
            dispatcher,
            folder,
        }
    }

    /// Starts one that follows `policy` and knows whose these accounts of `T1` are.
    async fn with(policy: OrgPolicy, people: &[(&str, &str)]) -> Self {
        let review = Self::start().await;
        follow(&review.dispatcher, policy);
        for (account, person) in people {
            link(&review.dispatcher, &format!("T1/{account}"), person);
        }
        review
    }

    fn address(&self) -> String {
        self.remote.local_addr().to_string()
    }

    /// The bridge at work for everybody in `people`, which starts `review` and hears the time of
    /// `slack`.
    async fn bridge(
        &self,
        slack: &Slack,
        people: &[At<'_>],
        config: SlackBridgeConfig,
        api: Option<SlackApiClient>,
    ) -> RunningBridge {
        let config = SlackBridgeConfig {
            allowed_users: people.iter().map(|person| person.user.into()).collect(),
            place: DefaultPlace {
                project: None,
                workflow: Some("review".into()),
            },
            public_url: Some(format!("http://{}", self.address())),
            ..config
        };
        let connection = connect(&self.address(), &relay(&self.dispatcher)).await;
        let started = start_with_clock(config, connection, api, slack.clock());
        started.await.unwrap()
    }

    /// The terminal of `person`.
    async fn terminal(&self, person: &str) -> HttpClient {
        let token = token(&self.dispatcher, person, Role::Admin, TokenPurpose::Service);
        HttpClient::connect(&self.address(), &token, "cli", "0.1.0", Surface::Cli)
            .await
            .unwrap()
    }

    fn read(&self, run: &RunId) -> RunView {
        self.dispatcher.engine().get_run(run).unwrap()
    }

    fn log(&self, run: &RunId) -> Vec<Event> {
        self.dispatcher.engine().events_for_run(run).unwrap()
    }

    async fn ends(&self, run: &RunId) {
        let ended = || self.read(run).status == RunStatus::Finished;
        until("the approved run ending", ended).await;
    }
}

fn asks_for(request: &str) -> RunRequest {
    RunRequest {
        workflow: "review".into(),
        request: Some(request.into()),
        ..RunRequest::default()
    }
}

/// The decision that `run` waits for.
fn waits_for(run: &RunView) -> DecisionId {
    run.decisions.iter().find(|d| d.open).unwrap().id.clone()
}

fn note_of(run: &RunView, text: &str) -> DecisionNoteParams {
    DecisionNoteParams {
        run_id: run.id.clone(),
        decision_id: waits_for(run),
        part: Part::Plan,
        passage: None,
        text: text.into(),
    }
}

/// The event of `log` that `is` the one.
fn event_of<'a>(log: &'a [Event], what: &str, is: impl Fn(&EventBody) -> bool) -> &'a Event {
    let found = log.iter().find(|event| is(&event.body));
    found.unwrap_or_else(|| panic!("no {what} in the log"))
}

fn is_note(body: &EventBody) -> bool {
    matches!(body, EventBody::DecisionNoted { .. })
}

fn is_answer(body: &EventBody) -> bool {
    matches!(body, EventBody::DecisionResolved { .. })
}

/// The buttons of `message`.
fn buttons_of(message: &Value) -> Vec<Value> {
    let blocks = message["blocks"].as_array().into_iter().flatten();
    let actions = blocks.filter(|block| block["type"] == "actions");
    actions
        .flat_map(|block| block["elements"].as_array().unwrap().clone())
        .collect()
}

/// The text of the dialog `opened`, without its fields.
fn text_of(opened: &Value) -> String {
    let blocks = opened["modal"]["blocks"].as_array().unwrap().iter();
    let texts = blocks.filter_map(|block| block["text"]["text"].as_str());
    texts.collect::<Vec<_>>().join("\n")
}

/// A command typed in Slack leaves in the log what the same command of the terminal leaves, but for
/// who carried it, and is answered with the same words. Whoever may not use the bridge changes
/// nothing, and an answer to a decision needs its dialog.
///
/// Reached by: `crates/bridge/src/apply.rs`, `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/bridges.rs`
#[tokio::test]
async fn slack_bridge_note_matches_cli_and_enforces_user_allowlist() {
    let by_terminal = Review::start().await;
    let by_slack = Review::with(approves_from_a_bridge(), &[("U_ALICE", "alice")]).await;
    let asked = asks_for("Add feature");

    let alice = by_terminal.terminal("alice").await;
    let run_a: RunView = alice.call("run.start", &asked).await.unwrap();
    let note = note_of(&run_a, "Tighter scope.");
    let _: DecisionView = alice.call("decision.note", &note).await.unwrap();

    let starts = by_slack.terminal("alice").await;
    let run_b: RunView = starts.call("run.start", &asked).await.unwrap();
    let decision = waits_for(&run_b);
    let slack = Slack::new();
    let bridge = by_slack.bridge(&slack, &[ALICE], config(), None).await;

    let button = format!("yunta:decide:{decision}:approve");
    let value = format!("{}:{decision}:approve", run_b.id);
    let intruder = At::channel("U_INTRUDER");
    let (status, denied) = slack
        .clicks(&bridge, intruder, "1700000001.0001", &button, &value)
        .await;
    assert_eq!(status, 403, "{denied}");
    assert_eq!(denied["error"]["code"], "forbidden");

    let types = async |trigger: &str, text: &str| {
        let text = format!("--run {} {text}", run_b.id);
        let (status, answer) = slack.command(&bridge, ALICE, trigger, &text).await;
        assert_eq!(status, 200, "{text}: {answer}");
        answer["text"].as_str().unwrap().to_owned()
    };
    types("trig-note", "note plan Tighter scope.").await;
    let (log_a, log_b) = (by_terminal.log(&run_a.id), by_slack.log(&run_b.id));
    let noted_a = event_of(&log_a, "note of the terminal", is_note);
    let noted_b = event_of(&log_b, "note of Slack", is_note);
    assert_eq!(noted_a.actor.via, Surface::Cli);
    assert_eq!(noted_b.actor.via, Surface::Bridge);
    let said = |event: &Event| match &event.body {
        EventBody::DecisionNoted {
            part,
            passage,
            text,
            ..
        } => (part.clone(), *passage, text.clone()),
        other => panic!("{other:?}"),
    };
    assert_eq!(said(noted_a), said(noted_b));

    let more = RunGrantParams {
        run_id: run_a.id.clone(),
        cap: CapKind::Visits,
        amount: "5".into(),
        node: None,
    };
    let granted: RunGrantResult = alice.call("run.grant", &more).await.unwrap();
    assert_eq!(
        types("trig-grant", "grant 5 --cap visits").await,
        format!(
            "Relayed command for run `{}`.\n{}",
            run_b.id, granted.granted
        ),
    );

    // Slack opens no dialog without a trigger.
    let refused = types("", "decide approve").await;
    let opening = format!(
        "refused: /yunta --run {} decide approve\nSlack `/yunta decide` requires a trigger to open the confirmation modal.\nfix: ",
        run_b.id
    );
    assert!(refused.starts_with(&opening), "{refused}");
    assert_eq!(by_slack.read(&run_b.id).status, RunStatus::Waiting);

    bridge.stop().await;
    by_terminal.remote.stop().await;
    by_slack.remote.stop().await;
}

/// The bridge takes only what Slack signs, and lately.
#[tokio::test]
async fn a_request_that_slack_did_not_just_sign_is_refused() {
    let review = Review::start().await;
    let slack = Slack::new();
    let bridge = review.bridge(&slack, &[], config(), None).await;
    let hello = json!({"type": "url_verification", "challenge": "hello-slack"}).to_string();
    let kind = "application/json";
    let now = slack.clock()() / 1_000;
    let signed = async |at: i64, secret: &str| {
        let hello = hello.clone();
        let sent = slack.sends_signed(&bridge, "/slack/events", kind, hello, at, secret);
        sent.await
    };
    let (status, answer) = signed(now, "slack-signing-secret").await;
    assert_eq!((status, &answer["challenge"]), (200, &json!("hello-slack")));
    // Slack signs with a new time each time, and this is six minutes old.
    assert_eq!(signed(now - 360, "slack-signing-secret").await.0, 401);
    assert_eq!(signed(now, "another secret").await.0, 401);
    bridge.stop().await;
    review.remote.stop().await;
}

/// From `/yunta run` to the end of the run: Slack sending a command twice starts one run and
/// introduces it once, its decision comes as a card with a button for each answer and a link, and an
/// answer is taken from its dialog alone. The dialog takes none in the first moments, from another
/// person, of a review that went on since, or twice, and it says how much of the evidence they
/// opened, anywhere. Whoever started the run does not approve it when the organization says so.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/server/src/dispatch/ingestion.rs`, `crates/server/src/dispatch/bridges.rs`, `crates/server/src/http.rs`, `crates/bridge/src/links.rs`
#[tokio::test]
async fn slack_bridge_http_server_verifies_v0_signature_posts_block_kit_and_handles_interactions() {
    let policy = OrgPolicy {
        no_self_approval: true,
        ..approves_from_a_bridge()
    };
    let people = [
        ("U_ALICE", "oidc:alice@acme.test"),
        ("U_BOB", "oidc:bob@acme.test"),
    ];
    let review = Review::with(policy, &people).await;
    let slack = Slack::new();
    let (api, client) = SlackApi::start().await;
    let config = SlackBridgeConfig {
        default_channel: Place::of_channel("T1/C1"),
        ..config()
    };
    let bridge = review.bridge(&slack, &[ALICE, BOB], config, Some(client));
    let bridge = bridge.await;

    let submit = async || {
        let asked = "run review Ship from Slack";
        let (status, answer) = slack.command(&bridge, ALICE, "trig-1", asked).await;
        assert_eq!(status, 200, "{answer}");
        answer["run_ids"].clone()
    };
    let runs = submit().await;
    let run: RunId = serde_json::from_value(runs[0].clone()).unwrap();
    assert_eq!(submit().await, runs, "Slack sent the command twice");
    assert_eq!(review.dispatcher.engine().list_runs().unwrap().len(), 1);
    leads_to(&review.dispatcher, &run, &thread_of(0)).await;
    let introduces = |message: &Value| {
        let text = message["text"].as_str().unwrap();
        text.starts_with("Started Yunta run")
    };
    let introductions = api.public().iter().filter(|m| introduces(m)).count();
    assert_eq!(introductions, 1);
    let in_thread = |at: At<'static>| At {
        thread: "1700000000.000000",
        ..at
    };
    let (alice, bob) = (in_thread(ALICE), in_thread(BOB));
    assert_eq!(alice.thread, thread_of(0));

    let card = || {
        let messages = api.public().into_iter();
        messages
            .rev()
            .find(|message| !buttons_of(message).is_empty())
    };
    until("the card of the decision", || card().is_some()).await;
    let card = card().unwrap();
    assert_ne!(card["text"], "", "what a notification says");
    for block in card["blocks"].as_array().unwrap() {
        let text = block["text"]["text"].as_str().unwrap_or_default();
        assert!(text.len() <= 3_000, "Slack takes no longer text: {text}");
    }
    let buttons = buttons_of(&card);
    for button in &buttons {
        let label = button["text"]["text"].as_str().unwrap();
        assert!(label.chars().count() <= 24, "{label}");
    }
    let id_of = |button: &Value| button["action_id"].as_str().unwrap().to_owned();
    let answers = buttons
        .iter()
        .filter(|button| id_of(button).starts_with("yunta:decide:"));
    assert_eq!(answers.count(), 2, "{buttons:?}");
    let ends = |button: &&Value| id_of(button).ends_with(":approve");
    let approve = buttons.iter().find(ends).unwrap();
    let approve = (id_of(approve), approve["value"].as_str().unwrap());
    let link = buttons.iter().find(|button| button["url"].is_string());
    let link = link.expect("a link to the decision");
    let decision = waits_for(&review.read(&run));
    let url = link["url"].as_str().unwrap();
    // A token in it would open the decision to whoever reads the channel.
    assert!(
        url.contains(&format!("/runs/{run}/decisions/{decision}"))
            && url.contains("place=overview")
            && !url.contains("?t="),
        "{url}"
    );

    let bot = json!({
        "type": "event_callback", "team_id": "T1", "event_id": "EvBot",
        "event": {
            "type": "message", "bot_id": "B123", "channel": alice.channel,
            "thread_ts": alice.thread, "text": "/yunta stop",
        },
    });
    let bot = slack.sends(
        &bridge,
        "/slack/events",
        "application/json",
        bot.to_string(),
    );
    assert_eq!(bot.await.1["ignored"], "bot");

    // What each opened is theirs: bob in the web, alice from the card.
    let web = token(
        &review.dispatcher,
        "oidc:bob@acme.test",
        Role::Viewer,
        TokenPurpose::Service,
    );
    let visit = browser().get(url).bearer_auth(web).send();
    assert_eq!(visit.await.unwrap().status(), 200);
    let findings = format!("{run}:findings");
    let (status, opened) = slack
        .clicks(&bridge, alice, "1700000000.0100", &id_of(link), &findings)
        .await;
    assert_eq!(status, 200, "{opened}");
    assert_eq!(opened["opened_places_count"], 1);

    // Nothing answers a decision in one step.
    let (status, told) = slack
        .writes(&bridge, bob, "EvDecide", "/yunta decide approve")
        .await;
    assert_eq!(status, 200, "{told}");
    assert_eq!(told["refused"]["rule"], "confirmation_modal_required");
    let (status, told) = slack.command(&bridge, bob, "", "decide approve").await;
    assert_eq!(status, 200, "{told}");
    let refused = "refused: /yunta decide approve\nSlack `/yunta decide` requires a trigger to open the confirmation modal.\nfix: ";
    let told = told["text"].as_str().unwrap();
    assert!(told.starts_with(refused), "{told}");

    let clicks = async |by: At<'static>, at: &str| {
        let (action, value) = &approve;
        slack.clicks(&bridge, by, at, action, value).await
    };
    let (status, opened) = clicks(alice, "1700000001.0000").await;
    assert_eq!(status, 200, "{opened}");
    let title = opened["modal"]["title"]["text"].as_str().unwrap();
    assert!(title.chars().count() <= 24, "{title}");
    slack.moves_on(150);
    assert_eq!(clicks(alice, "1700000001.0000").await.0, 409);
    slack.moves_on(50);
    let early = slack.confirms(&bridge, alice, &opened["modal"]).await;
    let early = told_in_the_dialog(&early);
    assert!(
        early.contains("Wait at least 400ms before confirming"),
        "{early}"
    );
    assert!(!early.contains("confirm_lock_active"), "{early}");
    slack.waits_for_the_lock();
    let of_another = slack.confirms(&bridge, bob, &opened["modal"]).await;
    let of_another = told_in_the_dialog(&of_another);
    assert!(
        of_another.contains("does not match the person or option"),
        "{of_another}"
    );
    assert!(
        !of_another.contains("confirmation_actor_mismatch"),
        "{of_another}"
    );
    let own = slack.confirms(&bridge, alice, &opened["modal"]).await;
    let own = told_in_the_dialog(&own);
    assert!(
        own.contains("cannot approve its own gate") || own.contains("self"),
        "{own}"
    );
    assert!(!own.contains("no_self_approval"), "{own}");

    let (_, stale) = clicks(bob, "1700000001.0001").await;
    assert_eq!(stale["opened_places_count"], 1);
    let text = text_of(&stale);
    assert!(text.contains("*Reviewed places:* 1/4"), "{text}");
    assert!(!api.kept("views.open").is_empty());
    let note = note_of(&review.read(&run), "Goes on before they confirm");
    let carol = Actor::person("carol", Surface::Web);
    let noted = review.dispatcher.engine().note_decision(&note, carol);
    noted.unwrap();
    slack.waits_for_the_lock();
    let stale = slack.confirms(&bridge, bob, &stale["modal"]).await;
    let stale = told_in_the_dialog(&stale);
    assert!(stale.contains("Decision review changed"), "{stale}");
    assert!(!stale.contains("stale_review_revision"), "{stale}");

    let (_, fresh) = clicks(bob, "1700000002.0002").await;
    slack.waits_for_the_lock();
    assert_eq!(
        slack.confirms(&bridge, bob, &fresh["modal"]).await,
        json!({"response_action": "clear"})
    );
    let again = slack.confirms(&bridge, bob, &fresh["modal"]).await;
    let again = told_in_the_dialog(&again);
    assert!(
        again.contains("unknown, expired, or already submitted"),
        "{again}"
    );
    assert!(
        !again.contains("invalid_or_replayed_confirmation"),
        "{again}"
    );

    review.ends(&run).await;
    let log = review.log(&run);
    let created = |body: &EventBody| matches!(body, EventBody::RunCreated { .. });
    for (event, person) in [
        (event_of(&log, "start", created), "oidc:alice@acme.test"),
        (event_of(&log, "answer", is_answer), "oidc:bob@acme.test"),
    ] {
        assert_eq!(event.actor.id, person);
        assert_eq!(event.actor.relayed_by.as_deref(), Some("slack"));
    }
    bridge.stop().await;
    review.remote.stop().await;
}

/// A run at its limit asks for room in Slack with a button for each amount, both in the card of its
/// decision and in the reply to whoever asks how it goes. The dialog says what the amount somebody
/// picked leaves, and once they confirm it the run goes on with it. A button that only opens a page
/// asks the bridge for nothing.
///
/// Reached by: `crates/engine/src/limit_stops.rs`, `crates/render/src/plan.rs`, `crates/render/src/views.rs`, `crates/bridge/src/apply.rs`, `crates/bridge/src/links.rs`
#[tokio::test]
async fn a_run_at_its_limit_goes_on_with_the_amount_somebody_picks_in_slack() {
    let review = Review::with(approves_from_a_bridge(), &[("U_BOB", "bob")]).await;
    let slack = Slack::new();
    let (api, client) = SlackApi::start().await;
    let config = SlackBridgeConfig {
        default_channel: Place::of_channel("T1/C1"),
        ..config()
    };
    let bridge = review.bridge(&slack, &[ALICE, BOB], config, Some(client));
    let bridge = bridge.await;
    let types = async |trigger: &str, text: &str| {
        let (status, answer) = slack.command(&bridge, BOB, trigger, text).await;
        assert_eq!(status, 200, "{text}: {answer}");
        answer
    };
    let started = types("trig-run", "run limited Ship from Slack").await;
    let run: RunId = serde_json::from_value(started["run_ids"][0].clone()).unwrap();

    let label = |button: &Value| button["text"]["text"].as_str().unwrap().to_owned();
    let amounts_of = |message: &Value| -> Vec<Value> {
        let grants = |button: &Value| label(button).starts_with("Grant ");
        buttons_of(message).into_iter().filter(grants).collect()
    };
    let in_the_card = || {
        let sent = api.public().into_iter();
        sent.map(|it| amounts_of(&it)).find(|them| !them.is_empty())
    };
    until("the card of the limit", || in_the_card().is_some()).await;
    let amounts = in_the_card().unwrap();
    let labels: Vec<_> = amounts.iter().map(label).collect();
    assert_eq!(labels, ["Grant 50", "Grant 100", "Grant 250"]);

    let page = format!("http://{}/runs/{run}", review.address());
    let says = types("trig-status", "status").await;
    assert_eq!(
        says["text"],
        format!(
            "Open run {page}\nShip from Slack\n\n\
             The run reached its limit: 220 tokens, over the run's limit of 200\n\n\
             220 of 200 tokens · <$0.01, 20 over"
        )
    );
    assert_eq!(amounts_of(&says), amounts, "{says:#}");
    let opens = buttons_of(&says).split_off(amounts.len());
    let pages: Vec<_> = opens.iter().map(|it| (label(it), &it["url"])).collect();
    let raises = json!(format!("{page}?raise=limit"));
    assert_eq!(
        pages,
        [
            ("Open run".to_owned(), &json!(page)),
            ("Raise the limit".to_owned(), &raises),
        ]
    );
    let named = types("trig-named", &format!("--run {run} status")).await;
    assert_eq!(named, says);
    let there = thread_of(0);
    leads_to(&review.dispatcher, &run, &there).await;
    let asked = slack.writes(&bridge, BOB.thread(&there), "Ev-status", "/yunta status");
    assert_eq!(asked.await.0, 200);
    until("the status in the thread", || {
        !api.kept("chat.postEphemeral").is_empty()
    })
    .await;
    assert_eq!(api.private()["blocks"], says["blocks"]);

    let taps = async |button: &Value, at: &str| {
        let part = |name: &str| button[name].as_str().unwrap_or_default();
        let (action, value) = (part("action_id"), part("value"));
        slack.clicks(&bridge, BOB, at, action, value).await
    };
    let opened = taps(&opens[0], "1700000001.0000").await;
    assert_eq!(opened, (200, json!({ "ok": true })));
    let (status, opened) = taps(&amounts[1], "1700000002.0000").await;
    assert_eq!(status, 200, "{opened}");
    let says = text_of(&opened);
    assert!(says.contains("New limit 300, 80 left"), "{says}");
    let mut parts = opened["modal"]["blocks"].as_array().unwrap().iter();
    let writes = parts.any(|part| part["type"] == "input");
    assert!(!writes, "the amount is what the grant needs: {opened:#}");
    let early = slack.confirms(&bridge, BOB, &opened["modal"]).await;
    let why = told_in_the_dialog(&early);
    assert!(
        why.contains("Wait at least 400ms before confirming"),
        "{why}"
    );
    assert!(!why.contains("confirm_lock_active"), "{why}");
    let mut again = early["view"].clone();
    again["blocks"].as_array_mut().unwrap().remove(0);
    assert_eq!(again, opened["modal"], "the dialog is there to confirm");
    let of_another = slack.confirms(&bridge, ALICE, &opened["modal"]).await;
    let why = told_in_the_dialog(&of_another);
    assert!(why.contains("does not match the person or option"), "{why}");
    assert!(!why.contains("confirmation_actor_mismatch"), "{why}");
    let shows = of_another["view"]["blocks"].as_array().unwrap();
    assert_eq!(shows.len(), 1, "only its reader sees it: {of_another:#}");
    slack.waits_for_the_lock();
    let answer = slack.confirms(&bridge, BOB, &early["view"]).await;
    assert_eq!(answer["response_action"], "update", "{answer}");
    let says = &answer["view"]["blocks"][0]["text"]["text"];
    assert_eq!(says, "Granted the run 100 more tokens");

    review.ends(&run).await;
    let log = review.log(&run);
    let grants = |body: &EventBody| matches!(body, EventBody::GrantRecorded { .. });
    let granted = event_of(&log, "grant", grants);
    let bob = Actor {
        relayed_by: Some("slack".into()),
        ..Actor::person("bob", Surface::Bridge)
    };
    assert_eq!(granted.actor, bob);
    let hundred = EventBody::GrantRecorded {
        cap: CapKind::Tokens,
        amount: 100,
        node: None,
    };
    assert_eq!(granted.body, hundred);
    let over = slack.confirms(&bridge, BOB, &early["view"]).await;
    let why = told_in_the_dialog(&over);
    assert!(why.contains("already submitted"), "{why}");
    assert_eq!(over["view"].get("submit"), None, "{over:#}");
    bridge.stop().await;
    review.remote.stop().await;
}

/// A bridge that stopped before it said how far it got hears again what it told. An organization
/// that hides its prices by then has the event say something else, and it is told once all the same.
///
/// Reached by: `crates/bridge/src/events.rs`, `crates/server/src/outbox.rs`, `crates/engine/src/limit_stops.rs`
#[tokio::test]
async fn a_stop_is_told_once_also_when_its_prices_are_hidden_since() {
    let policy = |hidden: &[&str]| OrgPolicy {
        per_day: SpendLimit {
            cost: Some(Usd::from_micros(1)),
            tokens: None,
        },
        metrics_groups_deny: hidden.iter().map(|group| (*group).to_owned()).collect(),
        ..approves_from_a_bridge()
    };
    let review = Review::with(policy(&[]), &[("U_BOB", "bob")]).await;
    let slack = Slack::new();
    let (api, client) = SlackApi::start().await;
    let config = SlackBridgeConfig {
        default_channel: Place::of_channel("T1/C1"),
        deliveries: Some(review.folder.path().join("deliveries.log")),
        ..config()
    };
    let bridge = review.bridge(&slack, &[BOB], config.clone(), Some(client.clone()));
    let bridge = bridge.await;
    let starts = slack.command(&bridge, BOB, "trig-run", "run unlimited Ship from Slack");
    let (status, answer) = starts.await;
    assert_eq!(status, 200, "{answer}");
    let stops = |said: &Value| said["text"].as_str().unwrap().contains("Run stopped");
    until("the channel reading that the run stopped", || {
        api.public().iter().any(stops)
    })
    .await;
    hears_all(&review.dispatcher).await;
    bridge.stop().await;
    let told = api.public();

    let connection = connect(&review.address(), &relay(&review.dispatcher)).await;
    let from_the_start = json!({ "reader": config.reader, "cursor": 0 });
    let kept = connection.call("events.ack", &from_the_start).await;
    let _: AckResult = kept.unwrap();
    let hears = json!({ "reader": config.reader });
    let shown: EventsSincePage = connection.call("events.since", &hears).await.unwrap();
    follow(&review.dispatcher, policy(&["economics"]));
    let hidden: EventsSincePage = connection.call("events.since", &hears).await.unwrap();
    assert_ne!(shown, hidden, "the stop says no dollars any more");
    let bridge = review.bridge(&slack, &[BOB], config, Some(client)).await;
    hears_all(&review.dispatcher).await;
    assert_eq!(api.public(), told);
    bridge.stop().await;
    review.remote.stop().await;
}

/// What somebody opened of a decision is kept for them alone. A token of another project neither
/// reads nor marks it, also when the decision is over, and a link opened in a browser where
/// somebody else is signed in counts for whom the link is.
///
/// Reached by: `crates/server/src/http.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn the_places_somebody_opened_of_a_decision_are_theirs_alone() {
    let review = Review::start().await;
    let alice = review.terminal("alice").await;
    let run: RunView = alice.call("run.start", &asks_for("Ship")).await.unwrap();
    let decision = waits_for(&run);
    let approves = approval_of(&run);
    let _: DecisionResolveResult = alice.call("decision.resolve", &approves).await.unwrap();
    review.ends(&run.id).await;

    let http = browser();
    let server = format!("http://{}", review.address());
    let places = format!("{server}/internal/opened-places");
    let page = format!("{server}/runs/{}/decisions/{decision}", run.id);
    let elsewhere = TokenCreateParams {
        name: "elsewhere".into(),
        role: Role::Viewer,
        project: Some("other-project".into()),
        purpose: TokenPurpose::Service,
        expires_at_ms: None,
    };
    let elsewhere = review.dispatcher.tokens().create(&elsewhere);
    let elsewhere = elsewhere.unwrap().token;
    let mark = json!({"decision_id": decision, "place": "overview"});
    for asked in [
        http.get(format!("{places}?decision_id={decision}")),
        http.post(&places).json(&mark),
    ] {
        let refused = asked.bearer_auth(&elsewhere).send().await.unwrap();
        assert_eq!(refused.status(), 403);
        let refused: Value = refused.json().await.unwrap();
        assert_eq!(refused["rule"], "project_scope_denied", "{refused}");
    }
    let visit = http.get(format!("{page}?place=findings"));
    let visit = visit.bearer_auth(&elsewhere).send().await.unwrap();
    assert_eq!(visit.status(), 200);

    let link_for = |person: &str| {
        let purpose = TokenPurpose::GateLink;
        token(&review.dispatcher, person, Role::Approver, purpose)
    };
    let signs_in = http.get(format!("{server}/?t={}", link_for("signed-in")));
    let signed_in = signs_in.send().await.unwrap();
    assert_eq!(signed_in.status(), 303);
    let link = format!("{page}?t={}&place=findings", link_for("recipient"));
    let opened = http.get(link).header("cookie", cookie_of(&signed_in));
    assert_eq!(opened.send().await.unwrap().status(), 303);
    let opened_by = |person: &str| {
        let dispatcher = &review.dispatcher;
        dispatcher.opened_places_for_actor(person, &decision, None)
    };
    assert!(opened_by("recipient").unwrap().contains("findings"));
    for nobody in ["elsewhere", "signed-in"] {
        assert_eq!(opened_by(nobody).unwrap(), BTreeSet::new(), "{nobody}");
    }
    review.remote.stop().await;
}

/// A browser that shows where a link leads instead of following it.
fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// The session that `answer` opens in a browser.
fn cookie_of(answer: &reqwest::Response) -> String {
    let cookie = answer.headers()["set-cookie"].to_str().unwrap();
    cookie.split(';').next().unwrap().to_owned()
}

fn approval_of(run: &RunView) -> DecisionResolveParams {
    DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: waits_for(run),
        option: OptionId::parse("approve").unwrap(),
        text: None,
        answers: BTreeMap::new(),
        model: None,
        expected_revision: None,
        notes: Vec::new(),
        outside_plan: None,
    }
}

/// A server that started again since a dialog opened can have forgotten what the person saw, so the
/// dialog takes no answer, also when the server is of the same build. Without a server no dialog
/// opens.
///
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn slack_confirmation_modal_detects_same_build_daemon_restart_via_instance_id_and_fails_closed(
) {
    let review = Review::with(approves_from_a_bridge(), &[("U_BOB", "bob")]).await;
    let alice = Actor::person("alice", Surface::Cli);
    let engine = review.dispatcher.engine();
    let run = engine.start_run(&asks_for("Ship"), alice).await.unwrap();
    let decision = waits_for(&run);
    let slack = Slack::new();
    let bridge = review.bridge(&slack, &[BOB], config(), None).await;
    let clicks = async |at: &str| {
        let action = format!("yunta:decide:{decision}:approve");
        let value = format!("{}:{decision}:approve", run.id);
        slack.clicks(&bridge, BOB, at, &action, &value).await
    };
    let (status, opened) = clicks("1700000001.0000").await;
    assert_eq!(status, 200, "{opened}");

    let Review {
        folder,
        dispatcher,
        remote,
    } = review;
    let address = remote.local_addr();
    remote.stop().await;
    drop(dispatcher);
    let again = open_server(folder.path(), "app");
    let policy = again.policy().active_policy();
    again.engine().set_active_policy(policy);
    let remote = RemoteServer::bind(address, again).await.unwrap();

    slack.waits_for_the_lock();
    let stale = slack.confirms(&bridge, BOB, &opened["modal"]).await;
    let stale = told_in_the_dialog(&stale);
    assert!(stale.contains("Decision review changed"), "{stale}");
    assert!(!stale.contains("stale_review_revision"), "{stale}");

    remote.stop().await;
    slack.waits_for_the_lock();
    let (status, answer) = clicks("1700000002.0000").await;
    assert!(status >= 500, "{status}: {answer}");
    bridge.stop().await;
}

/// The server remembers by its name each confirmation that it took. One that a bridge opens after it
/// started again is never taken for one of those.
#[tokio::test]
async fn a_dialog_of_a_bridge_that_started_again_is_a_new_one() {
    let review = Review::with(approves_from_a_bridge(), &[("U_BOB", "bob")]).await;
    let slack = Slack::new();
    for trigger in ["trigger-1", "trigger-2"] {
        let bridge = review.bridge(&slack, &[BOB], config(), None).await;
        let alice = Actor::person("alice", Surface::Cli);
        let engine = review.dispatcher.engine();
        let run = engine.start_run(&asks_for("Ship"), alice).await.unwrap();
        let command = format!("--run {} decide approve", run.id);
        let (_, opened) = slack.command(&bridge, BOB, trigger, &command).await;
        slack.waits_for_the_lock();
        let answer = slack.confirms(&bridge, BOB, &opened["modal"]).await;
        assert_eq!(answer, json!({"response_action": "clear"}), "{trigger}");
        review.ends(&run.id).await;
        bridge.stop().await;
    }
    review.remote.stop().await;
}

/// The same run, noted and approved from the terminal and from Slack, leaves the same log. The dialog
/// counts what the person opened in the web and in Slack together, and names the rest.
///
/// Reached by: `crates/server/src/http.rs`, `crates/server/src/dispatch.rs`, `crates/bridge/src/apply.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn slack_bridge_canonical_event_log_parity_and_bidirectional_web_opened_places_gatelink() {
    let (bob, carol) = ("oidc:bob@acme.test", "oidc:carol@acme.test");
    let by_terminal = Review::start().await;
    let people = [("U_BOB", bob), ("U_CAROL", carol)];
    let by_slack = Review::with(approves_from_a_bridge(), &people).await;
    let asked = asks_for("Slack canonical parity");

    let starts = by_terminal.terminal("oidc:alice@acme.test").await;
    let run_a: RunView = starts.call("run.start", &asked).await.unwrap();
    let approves = by_terminal.terminal(bob).await;
    let note = note_of(&run_a, "Looks sharp from Slack.");
    let _: DecisionView = approves.call("decision.note", &note).await.unwrap();
    let approval = approval_of(&run_a);
    let _: DecisionResolveResult = approves.call("decision.resolve", &approval).await.unwrap();

    let admin = token(
        &by_slack.dispatcher,
        "oidc:alice@acme.test",
        Role::Admin,
        TokenPurpose::Service,
    );
    let address = by_slack.address();
    let starts = HttpClient::connect(&address, &admin, "starter", "0.1.0", Surface::Bridge);
    let starts = starts.await.unwrap();
    let run_b: RunView = starts.call("run.start", &asked).await.unwrap();
    let decision = waits_for(&run_b);

    // Bob opens the link to the decision, and the step in the page it leads to.
    let http = browser();
    let server = format!("http://{}", by_slack.address());
    let link = token(
        &by_slack.dispatcher,
        bob,
        Role::Approver,
        TokenPurpose::GateLink,
    );
    let page = format!("/runs/{}/decisions/{decision}", run_b.id);
    let link = http.get(format!("{server}{page}?t={link}&place=overview"));
    let opened = link.send().await.unwrap();
    assert_eq!(opened.status(), 303);
    assert_eq!(
        opened.headers()["location"],
        format!("{page}?place=overview")
    );
    let cookie = cookie_of(&opened);
    let places = format!("{server}/internal/opened-places");
    let marked = http
        .post(&places)
        .header("origin", &server)
        .header("cookie", &cookie)
        .json(&json!({"decision_id": decision, "place": STEP}));
    let marked = marked.send().await.unwrap();
    assert_eq!(marked.status(), 200);
    assert_eq!(marked.headers()["cache-control"], "no-store");

    // And the risks from the card, which the page then has as opened.
    let slack = Slack::new();
    let bridge = by_slack.bridge(&slack, &[BOB, CAROL], config(), None).await;
    let (action, value) = (
        format!("yunta:gate_link:{decision}"),
        format!("{}:risks", run_b.id),
    );
    let (status, opened) = slack
        .clicks(&bridge, BOB, "1700000000.0001", &action, &value)
        .await;
    assert_eq!(status, 200, "{opened}");
    assert_eq!(opened["opened_places_count"], 3);
    let in_the_page = http
        .get(format!("{places}?decision_id={decision}"))
        .header("cookie", &cookie);
    let in_the_page = in_the_page.send().await.unwrap();
    assert_eq!(in_the_page.status(), 200);
    assert_eq!(in_the_page.headers()["cache-control"], "no-store");
    let in_the_page: Value = in_the_page.json().await.unwrap();
    assert_eq!(in_the_page["places"], json!(["overview", "risks", STEP]));

    let noted = format!(
        "--run {} note --decision {decision} plan Looks sharp from Slack.",
        run_b.id
    );
    let (status, noted) = slack.command(&bridge, BOB, "trig-note", &noted).await;
    assert_eq!(status, 200, "{noted}");

    let opens = async |by: At<'static>| {
        let action = format!("yunta:decide:{decision}:approve");
        let value = format!("{}:{decision}:approve", run_b.id);
        let clicked = slack.clicks(&bridge, by, "1700000200.0000", &action, &value);
        let (status, opened) = clicked.await;
        assert_eq!(status, 200, "{opened}");
        opened
    };
    let of_bob = opens(BOB).await;
    let of_carol = opens(CAROL).await;
    for (opened, reviewed, unopened) in [
        (&of_bob, "3/4", "Unopened place: left_out.".to_owned()),
        (
            &of_carol,
            "0/4",
            format!("Unopened places: overview, {STEP}, left_out, risks."),
        ),
    ] {
        let text = text_of(opened);
        let reviewed = format!("*Reviewed places:* {reviewed}");
        assert!(text.contains(&reviewed), "{text}");
        assert!(text.contains(&unopened), "{text}");
    }
    slack.waits_for_the_lock();
    let answer = slack.confirms(&bridge, BOB, &of_bob["modal"]).await;
    assert_eq!(answer, json!({"response_action": "clear"}));
    by_slack.ends(&run_b.id).await;
    by_terminal.ends(&run_a.id).await;

    let (log_a, log_b) = (by_terminal.log(&run_a.id), by_slack.log(&run_b.id));
    for event in [
        event_of(&log_b, "note", is_note),
        event_of(&log_b, "answer", is_answer),
    ] {
        assert_eq!(event.actor.via, Surface::Bridge);
        assert_eq!(event.actor.id, bob);
        assert_eq!(event.actor.relayed_by.as_deref(), Some("slack"));
    }
    assert_canonical_event_logs_match(
        "cli",
        &log_a,
        Surface::Cli,
        "slack_bridge",
        &log_b,
        Surface::Bridge,
        CanonicalizeOptions {
            normalize_timestamps: false,
            normalize_relayed_by: true,
        },
    );

    let stop = format!("--run {} stop", run_b.id);
    let in_thread = BOB.thread("1700000001.000100");
    let (status, refused) = slack.command(&bridge, in_thread, "trig-stop", &stop).await;
    assert_eq!(status, 200, "{refused}");
    let refused = refused["text"].as_str().unwrap();
    let opening = format!(
        "invalid: /yunta {stop}\nA thread belongs to one run, so its commands do not take `--run`.\nfix: "
    );
    assert!(refused.starts_with(&opening), "{refused}");

    bridge.stop().await;
    by_terminal.remote.stop().await;
    by_slack.remote.stop().await;
}

/// Somebody who cannot answer from Slack reads the decision and gets its dialog, and there, where only
/// they read it, what to do: how to be linked when their account is nobody's, or where to answer when
/// their organization takes no approval from a bridge. An amount is told as any other answer. Their
/// answer changes nothing.
///
/// Reached by: `crates/server/src/dispatch/bridges.rs`, `crates/server/src/auth.rs`
#[tokio::test]
async fn whoever_cannot_answer_from_slack_learns_what_to_do_when_they_confirm() {
    let review = Review::with(OrgPolicy::default(), &[("U_ALICE", "alice")]).await;
    let slack = Slack::new();
    let bridge = review.bridge(&slack, &[ALICE, BOB], config(), None).await;
    let people = [
        (BOB, ["T1/U_BOB", "yunta identity link"]),
        (ALICE, ["trusted_identity_mapping", "do it in Yunta"]),
    ];
    for (workflow, answer) in [("review", "approve"), ("limited", "grant:100")] {
        let asked = RunRequest {
            workflow: workflow.into(),
            ..asks_for("Ship")
        };
        let alice = Actor::person("alice", Surface::Cli);
        let engine = review.dispatcher.engine();
        let run = engine.start_run(&asked, alice).await.unwrap();
        let decision = waits_for(&run);
        let action = format!("yunta:decide:{decision}:{answer}");
        let value = format!("{}:{decision}:{answer}", run.id);
        let before = review.log(&run.id).len();
        for (person, what_to_do) in people {
            let name = format!("1700000001.{}", person.user);
            let clicked = slack.clicks(&bridge, person, &name, &action, &value);
            let (status, opened) = clicked.await;
            assert_eq!(status, 200, "{opened}");
            slack.waits_for_the_lock();
            let answer = slack.confirms(&bridge, person, &opened["modal"]).await;
            let told = told_in_the_dialog(&answer);
            for words in what_to_do {
                assert!(told.contains(words), "{workflow}, {words}: {told}");
            }
            assert!(!told.contains("eligible project approver"), "{told}");
        }
        assert_eq!(review.log(&run.id).len(), before, "{workflow}");
    }
    bridge.stop().await;
    review.remote.stop().await;
}
