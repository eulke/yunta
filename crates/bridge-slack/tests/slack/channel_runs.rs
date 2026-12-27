//! A Slack channel on a server without workspaces that has two projects: what a signed `/yunta run`
//! starts, the message and the thread each run gets, and where the commands of the channel go.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge_slack::api::SlackApiClient;
use yunta_bridge_slack::{sign_slack_request, SlackBridgeConfig, SlackBridgeServer};
use yunta_client::http::{ClientCaBundle, HttpClient};
use yunta_domain::event::{RunStatus, Surface};
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::RunView;
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::agent_double::OpenHold;
use yunta_testkit::parity::until;

const SECRET: &str = "slack-channel-secret";

/// The time of the daemon and of the connector, which signs and checks its requests with it.
const NOW_SECS: i64 = 1_760_000_000;

const FIX_WF: &str = r#"version: 1
description: Fix what the person says
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    prompt: Fix it.
    outputs: { summary: text }
"#;

/// The config of each project.
const CONFIG: &str = "version: 1
runners:
  builder: {provider: claude, model: sonnet}
";

/// What the config of the daemon adds so that a command goes to both apps.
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

/// What the connector sent to Slack.
type Messages = Arc<Mutex<Vec<Value>>>;

/// Keeps a message and gives it the timestamp that names its thread. When it is `down`, refuses it.
async fn keep(
    State((messages, down)): State<(Messages, Arc<AtomicBool>)>,
    Json(message): Json<Value>,
) -> Json<Value> {
    if down.load(Ordering::Relaxed) {
        return Json(json!({"ok": false, "error": "fatal_error"}));
    }
    let mut messages = messages.lock().unwrap();
    messages.push(message);
    Json(json!({"ok": true, "ts": thread_of(messages.len() - 1)}))
}

/// The timestamp Slack gives the message at `place`.
fn thread_of(place: usize) -> String {
    format!("1700000000.{place:06}")
}

/// What the way between the connector and the daemon does.
#[derive(Default)]
struct Way {
    /// The methods called, in order.
    calls: Mutex<Vec<String>>,
    /// Held to keep back the answer to new work.
    answers: tokio::sync::Mutex<()>,
}

/// A way to the daemon at `daemon`.
async fn way_to(daemon: SocketAddr, way: Arc<Way>) -> SocketAddr {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let pass = move |headers: HeaderMap, call: String| {
        let (http, way) = (http.clone(), Arc::clone(&way));
        async move {
            let read: Value = serde_json::from_str(&call).unwrap();
            let method = read["method"].as_str().unwrap().to_owned();
            way.calls.lock().unwrap().push(method.clone());
            let sent = http.post(format!("http://{daemon}/rpc")).headers(headers);
            let answer = sent.body(call).send().await.unwrap();
            let answer = (answer.status(), answer.text().await.unwrap());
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

/// A daemon with the projects `shop` and `mobile` behind a Slack connector that knows alice. Agents
/// open their session once `hold` lets them.
struct Server {
    _tmp: TempDir,
    daemon: Arc<Dispatcher>,
    remote: RemoteServer,
    connection: Connection,
    bridge: SlackBridgeServer,
    way: Arc<Way>,
    messages: Messages,
    /// Whether Slack refuses messages.
    slack_down: Arc<AtomicBool>,
    /// The confirmations it opened.
    modals: Messages,
    _hold: OpenHold,
    http: reqwest::Client,
}

/// What the connector needs each time it starts.
struct Connection {
    /// The address it reaches the daemon at, and its token.
    daemon_at: (String, String),
    slack: SlackApiClient,
    threads: PathBuf,
}

impl Connection {
    async fn open(&self) -> SlackBridgeServer {
        let (address, token) = &self.daemon_at;
        let client = HttpClient::connect(address, token, "slack-runs", "0.1.0", Surface::Bridge);
        let config = SlackBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            signing_secret: SECRET.into(),
            default_workflow: "fix".into(),
            allowed_users: BTreeSet::from(["U_ALICE".to_owned()]),
            poll_interval: Duration::from_millis(25),
            thread_store_path: Some(self.threads.clone()),
            ..SlackBridgeConfig::default()
        };
        let bridge = SlackBridgeServer::bind_with_clock(
            config,
            client.await.unwrap(),
            Some(self.slack.clone()),
            Arc::new(|| NOW_SECS * 1_000),
        );
        bridge.await.unwrap()
    }
}

impl Server {
    async fn start() -> Self {
        Self::with_rules("").await
    }

    /// Starts with `rules` added to the config that the daemon reads its rules from.
    async fn with_rules(rules: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("person")).unwrap();
        for project in ["shop", "mobile"] {
            let root = tmp.path().join(project);
            std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
            // The daemon reads its rules from the project it is opened in.
            let rules = if project == "shop" { rules } else { "" };
            let config = format!("{CONFIG}{rules}");
            std::fs::write(root.join(".yunta/config.yaml"), config).unwrap();
            for (name, workflow) in [("fix", FIX_WF), ("check", CHECK_WF)] {
                let path = root.join(format!(".yunta/workflows/{name}.yaml"));
                std::fs::write(path, workflow).unwrap();
            }
            for args in [
                &["init", "-b", "main"][..],
                &["config", "user.email", "test@example.com"][..],
                &["config", "user.name", "Test"][..],
                &["add", "."][..],
                &["commit", "-m", "init"][..],
            ] {
                let git = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .output();
                assert!(git.unwrap().status.success());
            }
        }

        let data = tmp.path().join("data");
        let engine = Engine::open(
            tmp.path().join("shop"),
            tmp.path().join("person"),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(NOW_SECS * 1_000)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let hold = OpenHold::default();
        engine.set_provider_factory(hold.factory());
        let daemon =
            Dispatcher::new(Arc::new(engine), data.join("daemon.sock"), "admin".into()).unwrap();
        let daemon = Arc::new(daemon);
        daemon.attach_self(&daemon);
        let policy = OrgPolicy {
            trusted_identity_mapping: true,
            ..OrgPolicy::default()
        };
        // The daemon compares the age of a policy with the system's clock.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = i64::try_from(now.as_millis()).unwrap();
        let saved = daemon.policy().save_policy(policy, now, None, false);
        saved.unwrap();
        let engine = daemon.engine();
        engine.set_active_policy(daemon.policy().active_policy());
        engine
            .set_identity_mapping("slack", "U_ALICE", "alice")
            .unwrap();

        let token = |name: &str, role| {
            let token = TokenCreateParams {
                name: name.into(),
                role,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            };
            daemon.tokens().create(&token).unwrap().token
        };
        token("alice", Role::Admin);
        let relay = token("slack-relay", Role::BridgeRelay);
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&daemon));
        let remote = remote.await.unwrap();
        let (messages, modals) = (Messages::default(), Messages::default());
        let slack_down = Arc::<AtomicBool>::default();
        let keeps = |kept: &Messages| post(keep).with_state((Arc::clone(kept), slack_down.clone()));
        let slack = Router::new()
            .route("/chat.postMessage", keeps(&messages))
            .route("/views.open", keeps(&modals));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, slack).await });
        let api = SlackApiClient::new(&api, "token", &ClientCaBundle::default()).unwrap();

        let way = Arc::<Way>::default();
        let address = way_to(remote.local_addr(), Arc::clone(&way)).await;
        let connection = Connection {
            daemon_at: (address.to_string(), relay),
            slack: api,
            threads: tmp.path().join("threads.json"),
        };
        let server = Self {
            bridge: connection.open().await,
            connection,
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            _tmp: tmp,
            daemon,
            remote,
            way,
            messages,
            slack_down,
            modals,
            _hold: hold,
        };
        for project in ["shop", "mobile"] {
            let path = server._tmp.path().join(project);
            server
                .admin("project.add", json!({"name": project, "path": path}))
                .await;
        }
        server
    }

    /// Stops the connector and starts it again.
    async fn restart_connector(&mut self) {
        let again = self.connection.open().await;
        std::mem::replace(&mut self.bridge, again).stop().await;
    }

    async fn admin(&self, method: &str, params: Value) -> Value {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let admin = AuthContext::local_admin("admin".into());
        let answer = self.daemon.handle_with_auth(request, Surface::Cli, &admin);
        let answer = answer.await;
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
        answer.result.unwrap()
    }

    /// Sends `body` to `path` as Slack does and gives back what the connector answers.
    async fn send(&self, path: &str, kind: &str, body: String) -> (u16, Value) {
        let signature = sign_slack_request(SECRET, NOW_SECS, body.as_bytes());
        let sent = self
            .http
            .post(format!("http://{}{path}", self.bridge.local_addr()))
            .header("content-type", kind)
            .header("x-slack-request-timestamp", NOW_SECS.to_string())
            .header("x-slack-signature", signature)
            .body(body)
            .send()
            .await
            .unwrap();
        (sent.status().as_u16(), sent.json().await.unwrap())
    }

    /// Types `/yunta <text>` in the channel, by alice, as the command `trigger`.
    async fn command(&self, trigger: &str, text: &str) -> Value {
        self.command_in("", trigger, text).await
    }

    /// Types a command in `thread`, or in the channel when it is empty.
    async fn command_in(&self, thread: &str, trigger: &str, text: &str) -> Value {
        let form = [
            ("command", "/yunta"),
            ("text", text),
            ("user_id", "U_ALICE"),
            ("channel_id", "C_APPS"),
            ("thread_ts", thread),
            ("trigger_id", trigger),
        ];
        let form = serde_urlencoded::to_string(form).unwrap();
        let kind = "application/x-www-form-urlencoded";
        let (status, answer) = self.send("/slack/commands", kind, form).await;
        assert_eq!(status, 200, "{text}: {answer}");
        answer
    }

    /// Writes `text` in `thread`, by alice.
    async fn reply(&self, thread: &str, text: &str) -> Value {
        let event = json!({
            "type": "event_callback",
            "event_id": format!("{thread}/{text}"),
            "event": {
                "type": "message", "user": "U_ALICE", "channel": "C_APPS",
                "thread_ts": thread, "text": text,
            },
        });
        let sent = self.send("/slack/events", "application/json", event.to_string());
        let (status, answer) = sent.await;
        assert_eq!(status, 200, "{text}: {answer}");
        answer
    }

    /// The run of `project`, the only one it has.
    fn run_of(&self, project: &str) -> RunView {
        let mut runs = self.daemon.engine().list_runs().unwrap();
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
        self.daemon.engine().get_run(run).unwrap().status
    }

    /// The places of the messages that introduce `run` in the channel.
    fn introductions(&self, run: &RunView) -> Vec<usize> {
        let messages = self.messages.lock().unwrap();
        let introduces = |message: &Value| {
            let text = message["text"].as_str().unwrap();
            text.starts_with(&format!("Started Yunta run `{}`", run.id))
        };
        let places = (0..messages.len()).filter(|place| introduces(&messages[*place]));
        places.collect()
    }

    /// The place of the only message that introduces `run`.
    fn message_of(&self, run: &RunView) -> usize {
        let places = self.introductions(run);
        assert_eq!(places.len(), 1, "one message introduces a run");
        places[0]
    }

    /// Whether the connector handled the event of a run that started.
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
/// and a thread that leads to it alone.
/// Reached by: `crates/client/src/command_words.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn each_project_gets_a_run_with_a_thread_of_its_own() {
    let server = Server::start().await;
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
        let place = server.message_of(run);
        let message = server.messages.lock().unwrap()[place].clone();
        let name = format!("(`{project}`, `fix`): {request}");
        assert!(
            message["text"].as_str().unwrap().ends_with(&name),
            "{message}"
        );
        assert_eq!(message["channel"], "C_APPS");
        assert_eq!(message["thread_ts"], Value::Null);
    }

    for (run, other) in [(&mobile, Some(&shop)), (&shop, None)] {
        let thread = thread_of(server.message_of(run));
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

/// A command that comes again does not introduce its run again, also when an event of the run came
/// before the answer to the command and when the connector started again since. A message that did
/// not get through goes out the next time.
/// Reached by: `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_run_is_introduced_once() {
    let mut server = Server::start().await;
    let of_mobile = "run fix --project mobile";
    let answers = server.way.answers.lock().await;
    let event_first = async {
        until("the connector knows of the run", || server.knows_of_a_run()).await;
        drop(answers);
    };
    let (first, ()) = tokio::join!(server.command("one", of_mobile), event_first);
    let mobile = server.run_of("mobile");
    assert_eq!(first["run_ids"], json!([mobile.id]));
    for _ in 0..2 {
        assert_eq!(server.command("one", of_mobile).await, first);
        assert_eq!(server.introductions(&mobile).len(), 1);
        server.restart_connector().await;
    }

    let (thread, of_shop) = ("1700000001.000000", "run fix --project shop");
    for (down, introductions) in [(true, 0), (false, 1), (false, 1)] {
        server.slack_down.store(down, Ordering::Relaxed);
        server.command_in(thread, "two", of_shop).await;
        let shop = server.run_of("shop");
        assert_eq!(server.introductions(&shop).len(), introductions);
        server.restart_connector().await;
    }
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
        () = until("the connector knows of the run", || server.knows_of_a_run()) => {}
    }
    drop(answers);
    let mobile = server.run_of("mobile");
    until("the run is introduced", || {
        !server.introductions(&mobile).is_empty()
    })
    .await;
    server.stop().await;
}

/// Somebody the connector knows reads why a place started nothing, or which run has the work
/// already. The channel hears nothing of it.
/// Reached by: `crates/client/src/not_started.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_command_that_starts_nothing_is_answered_in_private() {
    let server = Server::start().await;
    let answer = server
        .command("one", "run nothing Fix the cart --project mobile")
        .await;
    assert_eq!(answer["response_type"], "ephemeral");
    assert_eq!(
        answer["text"],
        "not found [not_found]: /yunta run nothing Fix the cart --project mobile\n\
         fix: verify `workflow` identifier `nothing` exists"
    );
    assert_eq!(server.messages.lock().unwrap().len(), 0);

    let thread = "1700000001.000000";
    let work = "run fix --project shop";
    server.command_in(thread, "two", work).await;
    let shop = server.run_of("shop");
    let posted = server.messages.lock().unwrap().len();
    let answer = server.command_in(thread, "three", work).await;
    let (id, text) = (shop.id.short_id(), answer["text"].as_str().unwrap());
    assert!(
        text.starts_with(&format!("Run `{id}` (`shop`, `fix`) already has this work")),
        "{text}"
    );
    assert!(
        text.contains(&format!("`/yunta --run {id} close`")),
        "{text}"
    );
    assert_eq!(answer["run_ids"], json!([shop.id]));
    assert_eq!(server.messages.lock().unwrap().len(), posted);
    server.stop().await;
}

/// A command goes to two apps. The reason of one that cannot start comes with the command for that
/// app alone, which asks for the same work.
/// Reached by: `crates/client/src/not_started.rs`, `crates/client/src/command_words.rs`
#[tokio::test]
async fn the_app_that_does_not_start_is_told_with_its_own_command() {
    let server = Server::with_rules(BOTH_APPS).await;
    let without_fix = |project: &str| {
        let fix = format!("{project}/.yunta/workflows/fix.yaml");
        std::fs::remove_file(server._tmp.path().join(fix)).unwrap();
        format!(
            "not found [not_found]: /yunta run fix --project {project} 'Fix the cart, as in #42'\n\
             fix: verify `workflow` identifier `fix` exists"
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
/// When both fit it goes to none, and the person alone gets the command for each. One that names
/// both is refused.
/// Reached by: `crates/client/src/written_command.rs`, `crates/server/src/dispatch.rs`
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
    let posted = server.messages.lock().unwrap().len();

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
    let refused = format!("invalid [invalid_bridge_command]: /yunta {both}\nfix: ");
    assert!(
        answer["text"].as_str().unwrap().starts_with(&refused),
        "{answer}"
    );
    assert_eq!(states(), [RunStatus::Running; 2]);
    assert_eq!(server.messages.lock().unwrap().len(), posted);

    // The newest run is the one of the shop.
    let answer = server.command("five", "stop").await;
    server
        .command("six", &Server::offered(&answer, &mobile))
        .await;
    until("the run it names stopped", || {
        states() == [RunStatus::Stopped, RunStatus::Running]
    })
    .await;
    server.command("seven", "resume").await;
    until("the only stopped run at work again", || {
        states() == [RunStatus::Running; 2]
    })
    .await;
    server.stop().await;
}

/// A confirmation opens for a run, so `decide` with a decision waiting in each of two runs asks
/// which one before it opens any.
/// Reached by: `crates/client/src/written_command.rs`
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
    assert_eq!(server.modals.lock().unwrap().len(), 0);
    server.command("four", &named).await;
    let modals = server.modals.lock().unwrap().clone();
    let [modal] = modals.as_slice() else {
        panic!("one confirmation: {modals:?}");
    };
    let about = modal["view"]["private_metadata"].as_str().unwrap();
    assert!(about.contains(mobile.id.as_str()), "{about}");
    server.stop().await;
}
