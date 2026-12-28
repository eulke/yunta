//! The commands and the answers a person gives a run in its thread, and what each says back.

use std::sync::Arc;

use axum::routing::{post, MethodRouter};
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use yunta_bridge::RunningBridge;
use yunta_bridge_slack::{start_with_clock, SlackBridgeConfig};
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::{ProviderId, RunId};
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::Engine;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::views::RunView;
use yunta_server::http::RemoteServer;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_testkit::parity::until;

use crate::decisions::review_server;
use crate::support::{
    approves_from_a_bridge, client_of, config, connect, follow, link, relay, seen, within, At,
    Slack,
};

/// The thread the run belongs to.
const RUN_THREAD: &str = "1700000000.000100";

/// Whoever is linked to a person.
const ALICE: At = At::channel("U_ALICE");
/// Whoever may use the bridge, and is linked to nobody.
const NEW: At = At::channel("U_NEW");
/// Whoever may not use the bridge.
const INTRUDER: At = At::channel("U_INTRUDER");

/// A run whose first step waits for an answer because its account is out of quota, and the bridge
/// of the thread it belongs to. From here on every session works only once a person interrupts
/// it. The provider of Claude Code lists Haiku 5.5 alone.
struct RunInSlack {
    _folder: TempDir,
    engine: Arc<Engine>,
    run: RunId,
    server: RemoteServer,
    slack: Slack,
    bridge: RunningBridge,
}

impl RunInSlack {
    /// The bridge talks to a Slack that keeps the private messages for the test.
    async fn start() -> (Self, UnboundedReceiver<Value>) {
        let (sent, told) = unbounded_channel();
        let keeps = move |Json(message): Json<Value>| async move {
            sent.send(message).unwrap();
            Json(json!({ "ok": true, "message_ts": "1.2" }))
        };
        (Self::with(post(keeps)).await, told)
    }

    /// The bridge talks to a Slack that takes everything the route of `private` does not.
    async fn with(private: MethodRouter) -> Self {
        let (folder, dispatcher) = review_server();
        let engine = Arc::clone(dispatcher.engine());
        let from_here_on = |mode| {
            engine.set_provider_factory(ProtocolTestProvider::factory(
                mode,
                TestProviderTrace::new(),
            ));
        };
        from_here_on(ProtocolTestMode::AlwaysQuotaExhausted);
        let haiku = ListedModel {
            id: "claude-haiku-5-5".into(),
            ..ListedModel::default()
        };
        let claude = ProviderModels {
            cli: Some(KnownCli::Claude),
            default_model: None,
            models: models(Some(KnownCli::Claude), vec![haiku]),
        };
        let provider = ProviderId::parse("claude").unwrap();
        engine.record_models(&HostConfig::default(), &provider, claude);
        follow(&dispatcher, approves_from_a_bridge());
        link(&dispatcher, "T1/U_ALICE", "alice");

        let request = RunRequest {
            workflow: "review".into(),
            ..RunRequest::default()
        };
        let alice = Actor::person("alice", Surface::Cli);
        let run = engine.start_run(&request, alice).await.unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        from_here_on(ProtocolTestMode::WaitForSteerOrInterrupt);

        let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher))
            .await
            .unwrap();
        let (thread, itself) = (
            format!("slack:T1/C1/{RUN_THREAD}"),
            Actor::person("slack", Surface::Bridge),
        );
        engine.link_run(&run.id, &thread, &itself).unwrap();
        let config = SlackBridgeConfig {
            allowed_users: ["U_ALICE", "U_NEW"].map(String::from).into(),
            ..config()
        };
        let takes = || async { Json(json!({ "ok": true, "ts": "1.1" })) };
        let routes = Router::new().route("/api/chat.postEphemeral", private);
        let api = client_of(routes.fallback(takes)).await;
        let connection = connect(&server.local_addr().to_string(), &relay(&dispatcher)).await;
        let slack = Slack::new();
        let bridge = start_with_clock(config, connection, Some(api), slack.clock());
        Self {
            _folder: folder,
            engine,
            run: run.id,
            server,
            bridge: bridge.await.unwrap(),
            slack,
        }
    }

    /// What `/yunta --run <the run> <text>`, typed in the channel by alice, is answered with.
    async fn slash(&self, trigger: &str, text: &str) -> Value {
        self.slash_as(ALICE, trigger, text).await.1
    }

    /// As [`Self::slash`], typed `by` anybody, with the status of the answer.
    async fn slash_as(&self, by: At<'_>, trigger: &str, text: &str) -> (u16, Value) {
        let text = format!("--run {} {text}", self.run);
        self.slack.command(&self.bridge, by, trigger, &text).await
    }

    /// The dialog that `/yunta decide <answer>` opens.
    async fn dialog(&self, answer: &str) -> Value {
        let opened = self.slash("trig-decide", &format!("decide {answer}")).await;
        assert_eq!(opened["modal_opened"], true, "{opened}");
        opened["modal"].clone()
    }

    /// What the dialog answers once the person confirms it, after its lock.
    async fn confirm(&self, dialog: &Value) -> Value {
        // More than the lock, so that the same answer can be asked for again.
        self.slack.moves_on(1_000);
        self.slack.confirms(&self.bridge, ALICE, dialog).await
    }

    /// The status the bridge answers Slack with once alice writes `text` in the run's thread. The
    /// same `event` is the same delivery.
    async fn writes(&self, event: &str, text: &str) -> u16 {
        self.writes_as(ALICE.thread(RUN_THREAD), event, text).await
    }

    /// Slack sends again what it takes for lost.
    async fn writes_again(&self, event: &str, text: &str) {
        let by = ALICE.thread(RUN_THREAD);
        let answered = self.slack.writes(&self.bridge, by, event, text).await;
        assert_eq!(answered, seen(), "{text}");
    }

    /// As [`Self::writes`], `by` anybody in any thread.
    async fn writes_as(&self, by: At<'_>, event: &str, text: &str) -> u16 {
        self.slack.writes(&self.bridge, by, event, text).await.0
    }

    /// Waits until a session works on the run's step, which it does until a person interrupts it.
    async fn works(&self) {
        let works = || self.read().sessions.iter().any(|session| session.active);
        until("a session working", works).await;
    }

    fn read(&self) -> RunView {
        self.engine.get_run(&self.run).unwrap()
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.server.stop().await;
    }
}

/// The private message of `text` to alice, in the run's thread.
fn told_in_thread(text: &str) -> Value {
    told_to(ALICE.thread(RUN_THREAD), text)
}

/// The private message of `text` to whoever is `there`.
fn told_to(there: At<'_>, text: &str) -> Value {
    json!({
        "channel": there.channel,
        "user": there.user,
        "thread_ts": there.thread,
        "text": text,
    })
}

/// What somebody reads of their `command` while their account is linked to nobody.
fn has_no_link(user: &str, command: &str) -> String {
    format!(
        "forbidden [account_not_linked]: {command}\n\
         fix: nobody is linked to the account `T1/{user}` of `slack`; an administrator links it to \
         a person with `yunta identity link`"
    )
}

/// A person who gives a command from Slack reads there what the engine applied and what it warns
/// about, once and where they gave it: the dialog of an answer says it after they confirm, a
/// command in the run's thread in a private message, a command in the channel in its reply. A
/// command that applies nothing says nothing, and its dialog closes. No answer waits for the run,
/// because Slack gives three seconds: its step works the whole time, until a person interrupts it.
///
/// Reached by: `crates/bridge/src/apply.rs`, `crates/bridge/src/refusal.rs`, `crates/bridge-slack/src/blocks.rs`, `crates/bridge-slack/src/lib.rs`, `crates/render/src/plan.rs`
#[tokio::test]
async fn a_run_goes_on_from_slack_with_the_model_a_command_names() {
    let (slack, mut told) = RunInSlack::start().await;

    let dialog = slack.dialog("retry --model claude/claude-haiku-9-9").await;
    assert!(
        dialog["blocks"]
            .to_string()
            .contains("Goes on with the model `claude/claude-haiku-9-9`."),
        "{dialog}"
    );
    let run = slack.engine.get_run(&slack.run).unwrap();
    assert_eq!(run.status, RunStatus::Waiting);
    let section =
        |text: &str| json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } });
    assert_eq!(
        slack.confirm(&dialog).await,
        json!({
            "response_action": "update",
            "view": {
                "type": "modal",
                "title": { "type": "plain_text", "text": "Decision recorded" },
                "close": { "type": "plain_text", "text": "Close" },
                "blocks": [
                    section("Goes on with Haiku 9.9"),
                    section(
                        "warning: Claude Code does not list `claude-haiku-9-9`. Yunta passes it as \
                         you wrote it."
                    ),
                ],
            },
        })
    );
    slack.works().await;
    let run = slack.engine.get_run(&slack.run).unwrap();
    let ran = run.sessions.last().map(|ran| ran.model_name.as_str());
    assert_eq!(ran, Some("Haiku 9.9"), "{run:#?}");

    assert_eq!(slack.writes("Ev-stop-1", "/yunta stop").await, 200);
    let resumed = slack
        .slash("trig-resume", "resume --model claude/claude-haiku-9-9")
        .await;
    let reply = format!(
        "Relayed command for run `{}`.\nGoes on with Haiku 9.9\nwarning: Claude Code does not \
         list `claude-haiku-9-9`. Yunta passes it as you wrote it.",
        slack.run
    );
    assert_eq!(resumed["text"].as_str(), Some(reply.as_str()), "{resumed}");
    slack.works().await;

    assert_eq!(slack.writes("Ev-stop-2", "/yunta stop").await, 200);
    let resume = "/yunta resume --model 'claude/<!here>&co'";
    assert_eq!(slack.writes("Ev-resume", resume).await, 200);
    assert_eq!(
        within("Slack getting what the resume applied", told.recv()).await,
        Some(told_in_thread(
            "Goes on with &lt;!here&gt;&amp;co\nwarning: Claude Code does not list \
             `&lt;!here&gt;&amp;co`. Yunta passes it as you wrote it."
        ))
    );
    slack.works().await;
    slack.writes_again("Ev-resume", resume).await;
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(slack.writes("Ev-grant", grant).await, 200);
    assert_eq!(
        within("Slack getting what the grant applied", told.recv()).await,
        Some(told_in_thread("Granted the run 5 more visits"))
    );

    let goes_on = "/yunta say --interrupt go on";
    assert_eq!(slack.writes("Ev-say", goes_on).await, 200);
    let asks = || slack.read().status == RunStatus::Waiting;
    until("the run asking at its gate", asks).await;
    let dialog = slack.dialog("approve").await;
    assert_eq!(
        slack.confirm(&dialog).await,
        json!({ "response_action": "clear" })
    );
    assert!(told.try_recv().is_err(), "nothing else is said");
    slack.stop().await;
}

/// A person whose command is refused reads why where they gave it: a private message in the
/// thread, or the reply of a command in the channel. It names the command and says what the shell
/// prints, for a command nobody can read, a model that is not there or that the organization
/// forbids, a step that is not there, a thread with no run, and an answer that needs its dialog.
/// The event counts as handled, so Slack does not send it again. The run keeps its log, and the
/// same event again says nothing and runs nothing, even when the command would be taken by then.
///
/// Somebody linked to nobody reads how to be, also after a command nobody can read, and not after
/// words that can be for the people of the thread. Whoever may not use the bridge reads no more than
/// that it is not for them.
///
/// Reached by: `crates/bridge/src/apply.rs`, `crates/bridge/src/refusal.rs`, `crates/bridge-slack/src/lib.rs`, `crates/render/src/plan.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_refused_in_slack_is_answered_there_once() {
    let (slack, mut told) = RunInSlack::start().await;
    let log = || slack.engine.events_for_run(&slack.run).unwrap().len();
    slack.engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["haiku".into()],
        ..approves_from_a_bridge()
    }));
    let before = log();

    let no_node = format!(
        "run `{}` has no node `nowhere`; name a node of its workflow",
        slack.run
    );
    let decision = slack.engine.get_run(&slack.run).unwrap().decisions[0]
        .id
        .clone();
    let early = "/yunta resume --model claude/claude-haiku-5-5";
    let refused = [
        (
            "Ev-typo",
            "/yunta stopp <!here>",
            "invalid [invalid_bridge_command]: /yunta stopp &lt;!here&gt;\n\
             fix: error: unrecognized subcommand 'stopp'\n\
             tip: a similar subcommand exists: 'stop'\n\
             Usage: /yunta [OPTIONS] &lt;COMMAND&gt;",
        ),
        (
            "Ev-step",
            "/yunta grant 10m --cap wall_time --node nowhere",
            &format!(
                "invalid [unknown_node]: /yunta grant 10m --cap wall_time --node nowhere\nfix: {no_node}"
            ),
        ),
        (
            "Ev-decide",
            "/yunta decide retry",
            "refused [confirmation_modal_required]: /yunta decide retry\n\
             fix: Slack decisions require the 2-step confirmation modal; click the decision card \
             button or run `/yunta decide`",
        ),
        (
            "Ev-early",
            early,
            "invalid [failure_waits]: /yunta resume --model claude/claude-haiku-5-5\n\
             fix: plan failed and waits for an answer. Answer it with retry and the model.",
        ),
    ];
    for (event, command, text) in refused {
        assert_eq!(slack.writes(event, command).await, 200, "{command}");
        assert_eq!(
            within("Slack getting why a command is refused", told.recv()).await,
            Some(told_in_thread(text))
        );
        slack.writes_again(event, command).await;
    }
    let elsewhere = "1700000000.000900";
    let stop = "/yunta stop";
    let no_run = slack.writes_as(ALICE.thread(elsewhere), "Ev-no-run", stop);
    assert_eq!(no_run.await, 200);
    assert_eq!(
        within("Slack getting that no run is there", told.recv()).await,
        Some(told_to(
            ALICE.thread(elsewhere),
            "not found [run_not_found]: /yunta stop\n\
             fix: no active Yunta run associated with this Slack message thread"
        ))
    );
    let chat = slack.writes_as(ALICE.thread(elsewhere), "Ev-chat", "is it done?");
    assert_eq!(chat.await, 200);

    for (trigger, command, title, fix) in [
        (
            "trig-typo",
            "stopp",
            "invalid [invalid_bridge_command]",
            "error: unrecognized subcommand 'stopp'\n\
             tip: a similar subcommand exists: 'stop'\n\
             Usage: /yunta [OPTIONS] &lt;COMMAND&gt;",
        ),
        (
            "trig-step",
            "grant 10m --cap wall_time --node nowhere",
            "invalid [unknown_node]",
            &no_node,
        ),
        (
            "trig-option",
            "decide ship",
            "invalid [option_not_offered]",
            &format!("option `ship` is not offered for decision `{decision}`"),
        ),
    ] {
        let (status, reply) = slack.slash_as(ALICE, trigger, command).await;
        let run = &slack.run;
        let text = format!("{title}: /yunta --run {run} {command}\nfix: {fix}");
        assert_eq!(
            (status, reply),
            (200, json!({ "response_type": "ephemeral", "text": text }))
        );
        let again = slack.slash_as(ALICE, trigger, command).await;
        assert_eq!(again, seen(), "{command}");
    }

    let new = NEW.thread(RUN_THREAD);
    for (event, command) in [("Ev-new-1", "/yunta stopp"), ("Ev-new-2", "/yunta stop")] {
        assert_eq!(slack.writes_as(new, event, command).await, 200);
        assert_eq!(
            within("Slack getting that the account has no link", told.recv()).await,
            Some(told_to(new, &has_no_link(NEW.user, command)))
        );
    }
    let ignored = |rule: &str| (200, json!({ "ok": true, "ignored": rule }));
    let intruder = INTRUDER.thread(RUN_THREAD);
    for (by, event, text, why) in [
        (new, "Ev-new-3", "is it done?", "account_not_linked"),
        (intruder, "Ev-in", "/yunta stop", "slack_user_not_allowed"),
    ] {
        let answer = slack.slack.writes(&slack.bridge, by, event, text).await;
        assert_eq!(answer, ignored(why), "{text}");
    }
    let stop = format!("/yunta --run {} stop", slack.run);
    let not_here =
        "This request is unavailable here. Check the workspace, channel and your access in Yunta.";
    for (by, trigger, text) in [
        (NEW, "trig-new", has_no_link(NEW.user, &stop)),
        (INTRUDER, "trig-in", not_here.into()),
    ] {
        let (status, reply) = slack.slash_as(by, trigger, "stop").await;
        assert_eq!((status, &reply["text"]), (200, &json!(text)), "{reply}");
        assert_eq!(reply["response_type"], "ephemeral");
    }
    assert_eq!(log(), before, "a refused command changes nothing");

    let dialog = slack.dialog("retry --model claude/claude-haiku-5-5").await;
    let confirmed = slack.confirm(&dialog).await;
    assert_eq!(confirmed["response_action"], "update", "{confirmed}");
    slack.works().await;
    assert_eq!(slack.writes("Ev-stop", "/yunta stop").await, 200);
    let stopped = log();
    slack.writes_again("Ev-early", early).await;
    let no_provider = "/yunta resume --model acme/haiku";
    assert_eq!(slack.writes("Ev-model", no_provider).await, 200);
    assert_eq!(
        within("Slack getting which providers there are", told.recv()).await,
        Some(told_in_thread(
            "invalid [unknown_provider]: /yunta resume --model acme/haiku\n\
             fix: There is no provider `acme`. Use one of: claude, codex, antigravity."
        )),
        "nothing was said of an event sent again, to an intruder, or of words without a command"
    );
    let forbidden = "/yunta resume --model claude/claude-opus-5-6";
    assert_eq!(slack.writes("Ev-policy", forbidden).await, 200);
    assert_eq!(
        within("Slack getting which models are allowed", told.recv()).await,
        Some(told_in_thread(
            "refused [policy_model_denied]: /yunta resume --model claude/claude-opus-5-6\n\
             fix: model `claude-opus-5-6` is not allowed by organization policy (allowed: haiku)"
        ))
    );
    assert_eq!(log(), stopped, "a refused command does not run later");
    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(slack.writes("Ev-grant", grant).await, 200);
    assert_eq!(
        within("Slack getting what the grant applied", told.recv()).await,
        Some(told_in_thread("Granted the run 5 more visits"))
    );
    slack.stop().await;
}

/// Whoever asks how a run goes reads it alone: in the reply of the command, and in a private message
/// in the thread of the run, once. Asking changes nothing.
///
/// Reached by: `crates/bridge-slack/src/workspaces.rs`, `crates/render/src/views.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn the_status_of_a_run_is_told_to_whoever_asks_for_it() {
    let (slack, mut told) = RunInSlack::start().await;
    let log = || slack.engine.events_for_run(&slack.run).unwrap().len();
    let before = log();
    let says = "review\n\n\
                Codex ran out of quota\n\n\
                The plan step was using GPT 5.3 Codex, and builder has no fallback. \
                Wait and retry, or go on with another model.";
    let reply = slack.slash("trig-status", "status").await;
    let section = json!({
        "type": "section", "text": { "type": "mrkdwn", "text": says },
    });
    assert_eq!(
        reply,
        json!({
            "response_type": "ephemeral", "text": says, "blocks": [section], "run_id": slack.run,
        })
    );
    let asked = "/yunta status";
    assert_eq!(slack.writes("Ev-status", asked).await, 200);
    let mut in_thread = told_in_thread(says);
    in_thread["blocks"] = reply["blocks"].clone();
    assert_eq!(
        within("Slack getting how the run goes", told.recv()).await,
        Some(in_thread)
    );
    slack.writes_again("Ev-status", asked).await;
    assert!(told.try_recv().is_err(), "nothing else is said");
    assert_eq!(log(), before);
    slack.stop().await;
}

/// A server without workspaces has no request to tell of, so a status names a run where a request goes.
/// One that finds the server away says that, and asks about no run.
///
/// Reached by: `crates/bridge-slack/src/workspaces.rs`, `crates/bridge/src/command.rs`
#[tokio::test]
async fn a_status_names_its_run_and_says_when_the_server_is_away() {
    let (slack, _told) = RunInSlack::start().await;
    let RunInSlack {
        _folder,
        run,
        server,
        bridge,
        slack,
        ..
    } = slack;
    let asks = async |trigger: &str, text: &str| {
        let (status, answer) = slack.command(&bridge, ALICE, trigger, text).await;
        assert_eq!(status, 200, "{answer}");
        answer["text"].as_str().unwrap().to_owned()
    };
    let says = asks("trig-status", &format!("status --run {run}")).await;
    assert!(says.contains("ran out of quota"), "{says}");
    let named = asks("trig-named", &format!("status {run}")).await;
    assert_eq!(named, says);
    server.stop().await;
    let away = asks("trig-away", "status").await;
    assert!(
        away.starts_with("This request is unavailable here."),
        "{away}"
    );
    bridge.stop().await;
}

/// An app that hears the messages of a channel and the mentions of the bridge gets a mention in a
/// thread as two events of one message. Its command counts once.
#[tokio::test]
async fn a_mention_in_a_thread_counts_once() {
    let (slack, mut told) = RunInSlack::start().await;
    let (by, sent_at) = (ALICE.thread(RUN_THREAD), "1700000009.000100");
    let grant = "\n/yunta grant 5 --cap visits";
    let mention = slack.slack.mentions(&slack.bridge, by, sent_at, grant);
    let (status, answer) = mention.await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        within("Slack getting what the grant applied", told.recv()).await,
        Some(told_in_thread("Granted the run 5 more visits"))
    );
    let message = json!({"type": "message", "ts": sent_at, "text": grant});
    let message = slack.slack.event(&slack.bridge, by, "Ev-message", message);
    assert_eq!(message.await, seen());
    slack.stop().await;
}

/// Slack that is slow to take the message of what a command applied, and then refuses it, changes
/// nothing: the bridge answers the delivery at once, and the same delivery again neither runs the
/// command nor says it a second time. The same holds for a command that is refused.
///
/// Reached by: `crates/bridge-slack/src/lib.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_message_slack_refuses_changes_nothing_of_its_command() {
    let (sent, mut tried) = unbounded_channel();
    let refuses = Arc::new(tokio::sync::Notify::new());
    let refused = Arc::clone(&refuses);
    let slack = RunInSlack::with(post(move |Json(message): Json<Value>| async move {
        sent.send(message["text"].clone()).unwrap();
        refused.notified().await;
        Json(json!({ "ok": false, "error": "not_in_channel" }))
    }))
    .await;

    let grant = "/yunta grant 5 --cap visits";
    assert_eq!(slack.writes("Ev-grant", grant).await, 200);
    let said = within("the bridge saying what the grant applied", tried.recv()).await;
    assert_eq!(said, Some("Granted the run 5 more visits".into()));
    slack.writes_again("Ev-grant", grant).await;
    refuses.notify_one();
    slack.writes_again("Ev-grant", grant).await;
    let events = slack.engine.events_for_run(&slack.run).unwrap();
    let granted = events
        .iter()
        .filter(|event| matches!(event.body, EventBody::GrantRecorded { .. }));
    assert_eq!(granted.count(), 1);

    let another = "/yunta grant 7 --cap visits";
    assert_eq!(slack.writes("Ev-again", another).await, 200);
    let said = within(
        "the bridge saying what the second grant applied",
        tried.recv(),
    )
    .await;
    assert_eq!(said, Some("Granted the run 7 more visits".into()));

    let refused = "/yunta grant 5 --cap bananas";
    let log = slack.engine.events_for_run(&slack.run).unwrap().len();
    assert_eq!(slack.writes("Ev-refused", refused).await, 200);
    let said = within("the bridge saying why the grant is refused", tried.recv()).await;
    let text = "invalid [invalid_cap]: /yunta grant 5 --cap bananas\n\
                fix: unknown cap `bananas`; expected one of cost, tokens, session_cost, \
                session_tokens, wall_time, visits, memory, processes, disk";
    assert_eq!(said, Some(text.into()));
    slack.writes_again("Ev-refused", refused).await;
    refuses.notify_waiters();
    slack.writes_again("Ev-refused", refused).await;
    let after = slack.engine.events_for_run(&slack.run).unwrap().len();
    assert_eq!(after, log, "a refused command changes nothing");
    assert!(tried.try_recv().is_err(), "nothing else is said");
    slack.stop().await;
}
