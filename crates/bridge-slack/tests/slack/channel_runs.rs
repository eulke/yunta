//! A Slack channel on a server without workspaces that has two projects: what a signed `/yunta run`
//! starts, the message and the thread each run gets, and where what is written in the channel and in
//! the threads goes.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge::{DefaultPlace, RunningBridge};
use yunta_bridge_slack::{start_with_clock, Place, SlackApiClient, SlackBridgeConfig};
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::RunId;
use yunta_protocol::methods::RunRequest;
use yunta_protocol::views::RunView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::agent_double::{
    OpenHold, ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
};
use yunta_testkit::parity::until;

use crate::support::{
    admin, approves_from_a_bridge, commit_project, config, connect, follow, hears_all, leads_to,
    link, open_server, relay, seen, thread_of, At, Slack, SlackApi,
};

/// Whoever types the commands, in the channel of the two apps.
const ALICE: At = At::channel("U_ALICE");

const FIX_WF: &str = r#"version: 1
description: Fix what the person says
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    prompt: Fix it.
    outputs: { summary: text }
"#;

/// The config of each project.
const CONFIG: &str = "version: 1
agent_profiles:
  builder: {provider: claude, model: sonnet}
  reader: {provider: claude, model: opus}
";

/// What the config of the server adds so that a command goes to both apps.
const BOTH_APPS: &str = "server:
  ingestion:
    routing:
      - {project_id: shop, workflow: fix, continue: true}
      - {project_id: mobile, workflow: fix}
";

/// A workflow that only waits for a person.
const CHECK_WF: &str = r#"version: 1
description: Ask a person
nodes:
  approve:
    kind: gate
    ask: always
    options: [{id: approve, label: Approve}]
"#;

/// A workflow whose step has two agents at work at once.
const PAIR_WF: &str = r#"version: 1
description: Read the change twice
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  read:
    kind: agent
    permissions: read
    roles: [builder, reader]
    prompt: Read the change.
    criteria: [{ expect: 'open("major") == 0', proves: Nothing major is missing }]
"#;

/// What the way between the bridge and the server does.
#[derive(Default)]
struct Way {
    /// The methods that the server answered, in order.
    calls: Mutex<Vec<String>>,
    /// Held to keep back the answer to new work.
    answers: tokio::sync::Mutex<()>,
    /// Held to keep back what says whose a thread is.
    links: tokio::sync::Mutex<()>,
    /// The method that does not get through the next time it is called.
    lost: Mutex<Option<&'static str>>,
}

/// A way to the server at `server`.
async fn way_to(server: SocketAddr, way: Arc<Way>) -> SocketAddr {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let pass = move |headers: HeaderMap, call: String| {
        let (http, way) = (http.clone(), Arc::clone(&way));
        async move {
            let read: Value = serde_json::from_str(&call).unwrap();
            let method = read["method"].as_str().unwrap().to_owned();
            let is_lost = way.lost.lock().unwrap().take_if(|lost| *lost == method);
            if is_lost.is_some() {
                return (StatusCode::SERVICE_UNAVAILABLE, "away".to_owned());
            }
            if method == "run.link" {
                let _kept_back = way.links.lock().await;
            }
            let sent = http.post(format!("http://{server}/rpc")).headers(headers);
            let answer = sent.body(call).send().await.unwrap();
            let answer = (answer.status(), answer.text().await.unwrap());
            way.calls.lock().unwrap().push(method.clone());
            if method == "ingestion.submit" {
                let _kept_back = way.answers.lock().await;
            }
            answer
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/rpc", post(pass));
    tokio::spawn(async move { axum::serve(listener, app).await });
    address
}

/// A server with the projects `shop` and `mobile` behind a bridge that knows alice, and that tells
/// what nobody asked for in Slack in her channel. Agents open their session once `hold` lets them.
struct Server {
    folder: TempDir,
    dispatcher: Arc<Dispatcher>,
    remote: RemoteServer,
    connection: Connection,
    slack: Slack,
    bridge: RunningBridge,
    way: Arc<Way>,
    api: SlackApi,
    _hold: OpenHold,
}

/// What the bridge needs each time it starts.
struct Connection {
    /// The address it reaches the server at, and its token.
    server: (String, String),
    api: SlackApiClient,
    config: SlackBridgeConfig,
}

impl Connection {
    async fn open(&self, slack: &Slack) -> RunningBridge {
        let bridge = connect(&self.server.0, &self.server.1).await;
        let (config, api) = (self.config.clone(), self.api.clone());
        let started = start_with_clock(config, bridge, Some(api), slack.clock());
        started.await.unwrap()
    }
}

impl Server {
    async fn start() -> Self {
        Self::with_rules("").await
    }

    /// Starts with `rules` added to the config that the server reads its rules from.
    async fn with_rules(rules: &str) -> Self {
        let folder = TempDir::new().unwrap();
        for project in ["shop", "mobile"] {
            // The server reads its rules from the project it is opened in.
            let rules = if project == "shop" { rules } else { "" };
            let files = [
                (".yunta/config.yaml", &*format!("{CONFIG}{rules}")),
                (".yunta/workflows/fix.yaml", FIX_WF),
                (".yunta/workflows/check.yaml", CHECK_WF),
                (".yunta/workflows/pair.yaml", PAIR_WF),
            ];
            commit_project(&folder.path().join(project), &files);
        }
        let dispatcher = open_server(folder.path(), "shop");
        let hold = OpenHold::default();
        dispatcher.engine().set_provider_factory(hold.factory());
        dispatcher.attach_self(&dispatcher);
        follow(&dispatcher, approves_from_a_bridge());
        link(&dispatcher, "T1/U_ALICE", "alice");
        for project in ["shop", "mobile"] {
            let path = folder.path().join(project);
            admin(
                &dispatcher,
                "project.add",
                json!({"name": project, "path": path}),
            )
            .await;
        }

        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher));
        let remote = remote.await.unwrap();
        let way = Arc::<Way>::default();
        let address = way_to(remote.local_addr(), Arc::clone(&way)).await;
        let (api, client) = SlackApi::start().await;
        let connection = Connection {
            server: (address.to_string(), relay(&dispatcher)),
            api: client,
            config: SlackBridgeConfig {
                allowed_users: BTreeSet::from(["U_ALICE".to_owned()]),
                default_channel: Place::of_channel("T1/C1"),
                place: DefaultPlace {
                    project: None,
                    workflow: Some("fix".into()),
                },
                deliveries: Some(folder.path().join("deliveries.log")),
                ..config()
            },
        };
        let slack = Slack::new();
        Self {
            bridge: connection.open(&slack).await,
            connection,
            slack,
            folder,
            dispatcher,
            remote,
            way,
            api,
            _hold: hold,
        }
    }

    /// Stops the bridge and starts it again.
    async fn restart_bridge(&mut self) {
        let again = self.connection.open(&self.slack).await;
        std::mem::replace(&mut self.bridge, again).stop().await;
    }

    /// Types `/yunta <text>` in the channel, by alice, as the command `trigger`.
    async fn command(&self, trigger: &str, text: &str) -> Value {
        self.command_in("", trigger, text).await
    }

    /// Types a command in `thread`, or in the channel when it is empty.
    async fn command_in(&self, thread: &str, trigger: &str, text: &str) -> Value {
        let by = ALICE.thread(thread);
        let sent = self.slack.command(&self.bridge, by, trigger, text);
        let (status, answer) = sent.await;
        assert_eq!(status, 200, "{text}: {answer}");
        answer
    }

    /// Writes `text` in `thread`, by alice, who writes there once.
    async fn reply(&self, thread: &str, text: &str) -> Value {
        self.writes(thread, &format!("Ev{thread}"), text).await
    }

    /// Writes `text` in `thread`, by alice. The same `event` is the same delivery.
    async fn writes(&self, thread: &str, event: &str, text: &str) -> Value {
        let by = ALICE.thread(thread);
        let (status, answer) = self.slack.writes(&self.bridge, by, event, text).await;
        assert_eq!(status, 200, "{text}: {answer}");
        answer
    }

    /// The run of `project`, the only one it has.
    fn run_of(&self, project: &str) -> RunView {
        let mut runs = self.dispatcher.engine().list_runs().unwrap();
        runs.retain(|run| run.project.as_deref() == Some(project));
        assert_eq!(runs.len(), 1, "{project}");
        runs.remove(0)
    }

    /// The command that `answer` offers for `run`, without `/yunta`, as it is typed in Slack.
    fn offered(answer: &Value, run: &RunView) -> String {
        let start = format!("- `{}` ", run.id.short_id());
        let mut lines = answer["text"].as_str().unwrap().lines();
        let line = lines.find(|line| line.starts_with(&start)).unwrap();
        let (_, command) = line.split_once(": `/yunta ").unwrap();
        command.trim_end_matches('`').to_owned()
    }

    fn status(&self, run: &RunId) -> RunStatus {
        self.dispatcher.engine().get_run(run).unwrap().status
    }

    /// The places of the messages that introduce `run` in the channel.
    fn introductions(&self, run: &RunView) -> Vec<usize> {
        let messages = self.api.public();
        let introduces = |message: &Value| {
            let text = message["text"].as_str().unwrap();
            text.starts_with(&format!("Started Yunta run `{}`", run.id.short_id()))
        };
        let places = (0..messages.len()).filter(|place| introduces(&messages[*place]));
        places.collect()
    }

    /// The place of the only message that introduces `run`, once its thread leads to it.
    async fn message_of(&self, run: &RunView) -> usize {
        until("the run is introduced", || {
            !self.introductions(run).is_empty()
        })
        .await;
        let places = self.introductions(run);
        assert_eq!(places.len(), 1, "one message introduces a run");
        leads_to(&self.dispatcher, &run.id, &thread_of(places[0])).await;
        places[0]
    }

    /// Whether the bridge handled the event of a run that started.
    fn knows_of_a_run(&self) -> bool {
        let calls = self.way.calls.lock().unwrap();
        let read = calls.iter().position(|call| call == "run.get");
        read.is_some_and(|read| calls[read..].iter().any(|call| call == "events.ack"))
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.remote.stop().await;
    }
}

/// `--project` stands anywhere in the command. Each run has a message that names it and its project,
/// and a thread that leads to it alone, also after the bridge started again.
/// Reached by: `crates/bridge/src/command_words.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn each_project_gets_a_run_with_a_thread_of_its_own() {
    let mut server = Server::start().await;
    server
        .command("one", "run fix --project mobile Fix the cart in #42")
        .await;
    server
        .command("two", "run fix Fix the cart too --project shop")
        .await;

    let (mobile, shop) = (server.run_of("mobile"), server.run_of("shop"));
    for (run, project, request) in [
        (&mobile, "mobile", "Fix the cart in #42"),
        (&shop, "shop", "Fix the cart too"),
    ] {
        assert_eq!(run.request.as_deref(), Some(request));
        let place = server.message_of(run).await;
        let message = server.api.public()[place].clone();
        let name = format!("(`{project}`, `fix`): {request}");
        assert!(
            message["text"].as_str().unwrap().ends_with(&name),
            "{message}"
        );
        assert_eq!(message["channel"], ALICE.channel);
        assert_eq!(message["thread_ts"], Value::Null);
    }

    server.restart_bridge().await;
    for (run, other) in [(&mobile, Some(&shop)), (&shop, None)] {
        let thread = thread_of(server.message_of(run).await);
        let answer = server.reply(&thread, "/yunta stop").await;
        assert_eq!(answer["run_id"], json!(run.id));
        until("the run of the thread stopped", || {
            server.status(&run.id) == RunStatus::Stopped
        })
        .await;
        if let Some(other) = other {
            assert_eq!(server.status(&other.id), RunStatus::Running);
        }
    }
    server.stop().await;
}

/// The event of its start introduces a run, once: also when it comes before the answer to the command,
/// when Slack sends the command again and when the bridge started again since. While Slack takes no
/// message it waits, and a server that is away for a moment does not leave its thread without it.
/// Reached by: `crates/bridge/src/events.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_run_is_introduced_once() {
    let mut server = Server::start().await;
    let of_mobile = "run fix --project mobile";
    let answers = server.way.answers.lock().await;
    let event_first = async {
        until("the bridge knows of the run", || server.knows_of_a_run()).await;
        drop(answers);
    };
    let (first, ()) = tokio::join!(server.command("one", of_mobile), event_first);
    let mobile = server.run_of("mobile");
    assert_eq!(first["run_ids"], json!([mobile.id]));
    let introduced = server.message_of(&mobile).await;
    for _ in 0..2 {
        assert_eq!(server.command("one", of_mobile).await, first);
        hears_all(&server.dispatcher).await;
        assert_eq!(server.message_of(&mobile).await, introduced);
        server.restart_bridge().await;
    }

    server.api.goes(true);
    server.command("two", "run fix --project shop").await;
    let shop = server.run_of("shop");
    until("Slack refusing the message", || server.api.has_refused()).await;
    server.restart_bridge().await;
    assert!(server.introductions(&shop).is_empty());
    *server.way.lost.lock().unwrap() = Some("run.link");
    server.api.goes(false);
    server.message_of(&shop).await;
    server.stop().await;
}

/// One command asks for work in two apps, from a thread. That thread is of neither run, so what is
/// written in it goes to none, also after the bridge started again. Each has its own.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn the_thread_of_a_command_is_of_none_of_its_runs() {
    let mut server = Server::with_rules(BOTH_APPS).await;
    let asked_in = "1700000001.000000";
    let asked = server.command_in(asked_in, "one", "run fix Fix the cart");
    asked.await;
    let runs = ["mobile", "shop"].map(|project| server.run_of(project));
    for run in &runs {
        server.message_of(run).await;
    }
    server.restart_bridge().await;

    let nobody = server.reply(asked_in, "/yunta stop").await;
    assert_eq!(nobody["refused"]["rule"], "run_not_found", "{nobody}");
    for run in &runs {
        assert_eq!(server.status(&run.id), RunStatus::Running);
        let thread = thread_of(server.message_of(run).await);
        let answer = server.reply(&thread, "/yunta stop").await;
        assert_eq!(answer["run_id"], json!(run.id));
    }
    server.stop().await;
}

/// A run that nobody asked for in Slack is told in the default channel. A reply to what is told there
/// goes to it. A command typed in the channel does not, unless it names the run: whoever types it
/// means what was asked for there.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_from_elsewhere_is_reached_in_its_thread_or_by_its_name() {
    let server = Server::start().await;
    let asked = RunRequest {
        workflow: "check".into(),
        ..RunRequest::default()
    };
    let bob = Actor::person("bob", Surface::Cli);
    let run = server.dispatcher.engine().start_run(&asked, bob);
    let run = run.await.unwrap();
    let thread = thread_of(0);
    leads_to(&server.dispatcher, &run.id, &thread).await;
    let told = &server.api.public()[0];
    assert_eq!(told["channel"], ALICE.channel, "{told}");
    assert_eq!(told["thread_ts"], Value::Null, "{told}");
    assert!(server.introductions(&run).is_empty());

    let answer = server.command("one", "stop").await;
    let answer = answer["text"].as_str().unwrap();
    assert!(answer.starts_with("not found: /yunta stop"), "{answer}");
    assert!(!answer.contains("run_not_found"), "{answer}");
    assert_eq!(server.status(&run.id), RunStatus::Waiting);
    let answer = server.reply(&thread, "/yunta stop").await;
    assert_eq!(answer["run_id"], json!(run.id));
    let resume = format!("--run {} resume", run.id.short_id());
    server.command("two", &resume).await;
    until("the run it names at work again", || {
        server.status(&run.id) == RunStatus::Waiting
    })
    .await;
    server.stop().await;
}

/// Slack waits a few seconds for the answer to a command. The run is introduced also when it takes
/// longer.
#[tokio::test]
async fn a_run_is_introduced_after_slack_hangs_up() {
    let server = Server::start().await;
    let answers = server.way.answers.lock().await;
    tokio::select! {
        answer = server.command("one", "run fix --project mobile") => panic!("{answer}"),
        () = until("the bridge knows of the run", || server.knows_of_a_run()) => {}
    }
    drop(answers);
    server.message_of(&server.run_of("mobile")).await;
    server.stop().await;
}

/// Everybody in the channel can answer the message that introduces a run before the server knows
/// whose thread it begins. What they write waits for that and reaches the run.
#[tokio::test]
async fn a_reply_right_after_the_introduction_reaches_the_run() {
    let server = Server::start().await;
    let links = server.way.links.lock().await;
    server.command("one", "run fix --project mobile").await;
    let mobile = server.run_of("mobile");
    until("the run is introduced", || {
        !server.introductions(&mobile).is_empty()
    })
    .await;
    let looked = || {
        let calls = server.way.calls.lock().unwrap();
        calls.iter().filter(|call| *call == "run.list").count()
    };
    let before = looked();
    let known_later = async {
        until("the bridge finding no run there", || looked() > before).await;
        drop(links);
    };
    let thread = thread_of(server.introductions(&mobile)[0]);
    let (answer, ()) = tokio::join!(server.reply(&thread, "/yunta stop"), known_later);
    assert_eq!(answer["run_id"], json!(mobile.id), "{answer}");
    server.stop().await;
}

/// What gives no command is for the only agent at work. With two, the person alone reads how to say
/// which one, and the same event again reaches none when one is left. With no agent, people talk to
/// each other there, and nothing is said of it.
/// Reached by: `crates/bridge/src/apply.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn words_in_a_thread_reach_the_agent_they_are_for_or_none() {
    let server = Server::start().await;
    let engine = server.dispatcher.engine();
    let works = ProtocolTestMode::WaitForSteerOrInterrupt;
    let agents = ProtocolTestProvider::factory(works, TestProviderTrace::new());
    engine.set_provider_factory(agents);
    server.command("one", "run pair --project mobile").await;
    let run = server.run_of("mobile");
    let thread = thread_of(server.message_of(&run).await);
    let at_work = || {
        let mut sessions = engine.get_run(&run.id).unwrap().sessions;
        sessions.retain(|session| session.active);
        sessions
    };
    let heard_by = || {
        let events = engine.events_for_run(&run.id).unwrap().into_iter();
        let heard = events.filter_map(|event| match event.body {
            EventBody::MessageAccepted { session, .. } => Some(session),
            _ => None,
        });
        heard.collect::<Vec<_>>()
    };
    until("both agents at work", || at_work().len() == 2).await;
    let pair = at_work();
    let [first, second] = [0, 1].map(|place| pair[place].id.clone());

    let words = "Keep the old API";
    server.writes(&thread, "Ev-two", words).await;
    let told = || server.api.kept("chat.postEphemeral");
    until("alice asked which one", || !told().is_empty()).await;
    let step = &pair[0].node;
    assert_eq!(
        told()[0]["text"],
        format!(
            "invalid: /yunta say {words}\n\
             Several agents are at work in run `{}`.\n\
             fix: Name one with `--session`: \
             {step} ({first}), {step} ({second}).",
            run.id
        )
    );
    let to_one = format!("/yunta say --interrupt --session {first} {words}");
    server.writes(&thread, "Ev-first", &to_one).await;
    until("one agent left", || at_work().len() == 1).await;
    assert_eq!(server.writes(&thread, "Ev-two", words).await, seen().1);
    assert_eq!(heard_by(), std::slice::from_ref(&first));
    server.writes(&thread, "Ev-one", words).await;
    assert_eq!(heard_by(), [first, second]);

    for (event, command, rule) in [
        ("Ev-stop", "/yunta stop", "session_unavailable"),
        ("Ev-close", "/yunta close", "run_already_final"),
    ] {
        server.writes(&thread, event, command).await;
        let answer = server.writes(&thread, rule, "What do you think?").await;
        assert_eq!(answer, json!({ "ok": true, "ignored": rule }));
    }
    assert_eq!(told().len(), 1, "{:?}", told());
    server.stop().await;
}

/// Somebody the bridge knows reads why a place started nothing. The channel hears nothing of it.
/// Reached by: `crates/bridge/src/refusal.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_command_that_starts_nothing_is_answered_in_private() {
    let server = Server::start().await;
    let answer = server
        .command("one", "run nothing Fix the cart --project mobile")
        .await;
    assert_eq!(answer["response_type"], "ephemeral");
    assert_eq!(
        answer["text"],
        "not found: /yunta run nothing Fix the cart --project mobile\n\
         workflow `nothing` was not found"
    );
    hears_all(&server.dispatcher).await;
    assert_eq!(server.api.public().len(), 0);
    server.stop().await;
}

/// A command goes to two apps. The reason of one that cannot start comes with the command for that
/// app alone, which asks for the same work.
/// Reached by: `crates/bridge/src/refusal.rs`, `crates/bridge/src/command_words.rs`
#[tokio::test]
async fn the_app_that_does_not_start_is_told_with_its_own_command() {
    let server = Server::with_rules(BOTH_APPS).await;
    let without_fix = |project: &str| {
        let fix = format!("{project}/.yunta/workflows/fix.yaml");
        std::fs::remove_file(server.folder.path().join(fix)).unwrap();
        format!(
            "not found: /yunta run fix --project {project} 'Fix the cart, as in #42'\n\
             workflow `fix` was not found"
        )
    };
    let mobile = without_fix("mobile");
    let run = "run fix Fix the cart, as in #42";
    let answer = server.command("one", run).await;
    let started = format!("Run submitted ({}).", server.run_of("shop").id);
    assert_eq!(answer["text"], format!("{started}\n\n{mobile}"));

    let shop = without_fix("shop");
    let answer = server.command("two", run).await;
    assert_eq!(answer["text"], format!("{shop}\n{mobile}"));
    server.stop().await;
}

/// A command typed in a channel that has the runs of two projects goes to the one its state fits.
/// When both fit it goes to none, also when it comes again and only one is left, and the person
/// alone gets the command for each. One that names both is refused.
/// Reached by: `crates/bridge/src/written_command.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_in_a_channel_with_two_runs_never_picks_one_by_itself() {
    let server = Server::start().await;
    server
        .command("one", "run fix --project mobile Fix the cart")
        .await;
    server
        .command("two", "run fix --project shop Fix the cart too")
        .await;
    let (mobile, shop) = (server.run_of("mobile"), server.run_of("shop"));
    let states = || [&mobile, &shop].map(|run| server.status(&run.id));
    until("both runs at work", || states() == [RunStatus::Running; 2]).await;
    hears_all(&server.dispatcher).await;
    let posted = server.api.public().len();

    let several = "2 runs can take this command, so nothing was sent. ";
    let unknown = "The `--run` of this command names none of the runs here, so nothing was sent. ";
    let say = "say Keep the old API, as in #42";
    for (trigger, flag, command, opening) in [
        ("three", "", say, several),
        ("four", "", "stop", several),
        ("mistyped", "--run ZZZZZZ ", "stop", unknown),
    ] {
        let answer = server.command(trigger, &format!("{flag}{command}")).await;
        assert_eq!(answer["response_type"], "ephemeral");
        assert!(
            answer["text"].as_str().unwrap().starts_with(opening),
            "{answer}"
        );
        for run in [&mobile, &shop] {
            let named = format!("--run {} {command}", run.id.short_id());
            assert_eq!(Server::offered(&answer, run), named);
        }
    }
    let (one, other) = (mobile.id.short_id(), shop.id.short_id());
    let both = format!("stop --run {one} --run {other}");
    let answer = server.command("both", &both).await;
    let refused =
        format!("invalid: /yunta {both}\nFlag `--run` cannot be used more than once.\nfix: ");
    assert!(
        answer["text"].as_str().unwrap().starts_with(&refused),
        "{answer}"
    );
    assert_eq!(states(), [RunStatus::Running; 2]);
    assert_eq!(server.api.public().len(), posted);

    // The newest run is the one of the shop.
    let answer = server.command("five", "stop").await;
    server
        .command("six", &Server::offered(&answer, &mobile))
        .await;
    let one_is_left = || states() == [RunStatus::Stopped, RunStatus::Running];
    until("the run it names stopped", one_is_left).await;
    assert_eq!(server.command("five", "stop").await, seen().1);
    assert!(one_is_left());
    server.command("seven", "resume").await;
    until("the only stopped run at work again", || {
        states() == [RunStatus::Running; 2]
    })
    .await;
    server.stop().await;
}

/// A confirmation opens for a run, so `decide` with a decision waiting in each of two runs asks
/// which one before it opens any.
/// Reached by: `crates/bridge/src/written_command.rs`
#[tokio::test]
async fn a_decision_is_confirmed_once_its_run_is_known() {
    let server = Server::start().await;
    server.command("one", "run check --project mobile").await;
    server.command("two", "run check --project shop").await;
    let (mobile, shop) = (server.run_of("mobile"), server.run_of("shop"));
    until("both runs waiting", || {
        [&mobile, &shop].map(|run| server.status(&run.id)) == [RunStatus::Waiting; 2]
    })
    .await;

    let answer = server.command("three", "decide approve").await;
    let named = Server::offered(&answer, &mobile);
    assert_eq!(server.api.kept("views.open").len(), 0);
    server.command("four", &named).await;
    let modals = server.api.kept("views.open");
    let [modal] = modals.as_slice() else {
        panic!("one confirmation: {modals:?}");
    };
    let about = modal["view"]["private_metadata"].as_str().unwrap();
    assert!(about.contains(mobile.id.as_str()), "{about}");
    server.stop().await;
}
