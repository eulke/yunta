//! What a client can ask on one connection while another answer is on its way, over the local
//! socket and over the remote WebSocket alike. A request that takes long holds up neither the
//! next ones nor the news of the runs, it goes on when its client hangs up, and a daemon that
//! stops answers it first. What says who the client is and what it follows is taken in order.
//!
//! The request that takes long is a start that waits for its run, whose agent works only once the
//! test lets it ([`OpenHold`]), or a command that reads from a pipe until the test closes it. So a
//! test knows what came before what without a clock, and each of its waits is bounded, which fails
//! a test that would hang.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpStream, UnixStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use yunta_domain::id::Timestamp;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose, PROTOCOL_VERSION};
use yunta_server::auth::{AuthContext, WEB_SESSION_COOKIE_NAME};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::socket::LocalDaemon;
use yunta_testkit::agent_double::{
    OpenHold, ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
};
use yunta_testkit::parity::until;

/// How long a test waits for a frame or for the agent to open its session before it fails: each
/// takes well under a second, so only a wait that would never end reaches it on a loaded machine.
/// It is shorter than the 20 s a chat waits for news, which a daemon that stops cuts short.
const WAIT_BOUND: Duration = Duration::from_secs(15);

const PROJECT_CONFIG: &str =
    "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n";

/// One agent node, which works until the test lets it end.
const HELD_WORKFLOW: &str = r#"version: 1
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    prompt: Summarize the repository
    outputs:
      summary: text
"#;

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// The two ways to stay connected to a daemon.
#[derive(Debug, Clone, Copy)]
enum Over {
    Socket,
    WebSocket,
}

/// A daemon over a repository with the workflow `held`, reachable both ways.
struct World {
    tmp: TempDir,
    engine: Arc<Engine>,
    disp: Arc<Dispatcher>,
    hold: OpenHold,
    daemon: LocalDaemon,
    remote: RemoteServer,
    token: String,
}

impl World {
    async fn opens() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        for dir in [&repo.join(".yunta/workflows"), &person, &data] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(repo.join(".yunta/config.yaml"), PROJECT_CONFIG).unwrap();
        std::fs::write(repo.join(".yunta/workflows/held.yaml"), HELD_WORKFLOW).unwrap();
        let git = yunta_workspace::git::HermeticGit::new(
            tmp.path().join("git"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.run(&repo, &["add", "."]).unwrap();
        git.run(&repo, &["commit", "-m", "initial"]).unwrap();

        let clock: Clock = Arc::new(|| Timestamp::from_millis(1_780_000_000_000));
        let engine = Arc::new(
            Engine::open(
                repo,
                person,
                data,
                Arc::new(InMemoryForge::new()),
                clock,
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap(),
        );
        let hold = OpenHold::default();
        engine.set_provider_factory(hold.factory());
        let socket = tmp.path().join("d.sock");
        let disp =
            Arc::new(Dispatcher::new(Arc::clone(&engine), socket.clone(), "alice".into()).unwrap());
        disp.attach_self(&disp);
        let token = disp
            .tokens()
            .create(&TokenCreateParams {
                name: "ana".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap()
            .token;
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp))
            .await
            .unwrap();
        let daemon = LocalDaemon::bind(socket, Arc::clone(&disp)).await.unwrap();
        Self {
            tmp,
            engine,
            disp,
            hold,
            daemon,
            remote,
            token,
        }
    }

    /// A connection that said nothing yet.
    async fn connects(&self, over: Over) -> Line {
        match over {
            Over::Socket => {
                let stream = UnixStream::connect(self.daemon.socket_path())
                    .await
                    .unwrap();
                let (reads, writes) = stream.into_split();
                Line::Socket {
                    reads: BufReader::new(reads).lines(),
                    writes,
                }
            }
            Over::WebSocket => {
                let bearer = format!("Bearer {}", self.token);
                self.upgrades(&[("Authorization", bearer)]).await
            }
        }
    }

    /// A WebSocket that says with `headers` who opens it.
    async fn upgrades(&self, headers: &[(&'static str, String)]) -> Line {
        let url = format!("ws://{}/ws", self.remote.local_addr());
        let mut upgrade = url.into_client_request().unwrap();
        for (name, value) in headers {
            upgrade.headers_mut().insert(*name, value.parse().unwrap());
        }
        let (stream, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
        Line::WebSocket(Box::new(stream))
    }

    /// A connection that said who it is.
    async fn says_hello(&self, over: Over) -> Line {
        let mut line = self.connects(over).await;
        line.asks(1, "initialize", hello()).await;
        line.until_answered(1).await;
        line
    }

    /// Asks as request `id` for a command that is under way until the pipe it reads from closes,
    /// which happens when the test drops it.
    async fn runs_a_command(&self, line: &mut Line, id: u32) -> File {
        let pipe = self.tmp.path().join(format!("pipe-{id}"));
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let reads = json!({ "command": ["cat", pipe] });
        line.asks(id, "box.run", reads).await;
        // A pipe that nobody reads refuses its writer, who does not wait.
        let mut writes = OpenOptions::new();
        writes.write(true);
        writes.custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits());
        let mut opened = None;
        until("the command reading its pipe", || {
            opened = writes.open(&pipe).ok();
            opened.is_some()
        })
        .await;
        opened.unwrap()
    }

    /// A connection that said who it is, follows the runs, and waits as request 3 for a run whose
    /// agent works until [`World::hold`] is released.
    async fn waits_for_a_run(&self, over: Over) -> Line {
        let mut line = self.says_hello(over).await;
        line.asks(2, "subscribe", json!({ "topic": "runs" })).await;
        line.until_answered(2).await;
        line.asks(3, "run.start", json!({ "workflow": "held" }))
            .await;
        within(
            "the agent opening its session",
            self.hold.opening.notified(),
        )
        .await;
        line
    }
}

fn hello() -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "client_name": "one-connection",
        "client_version": "0.1.0",
        "surface": "cli",
    })
}

/// One connection of a client, whose frames are read in the order the daemon wrote them.
enum Line {
    Socket {
        reads: Lines<BufReader<OwnedReadHalf>>,
        writes: OwnedWriteHalf,
    },
    WebSocket(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
}

impl Line {
    async fn asks(&mut self, id: u32, method: &str, params: Value) {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        match self {
            Self::Socket { writes, .. } => {
                let line = format!("{request}\n");
                writes.write_all(line.as_bytes()).await.unwrap();
            }
            Self::WebSocket(stream) => {
                let text = Message::Text(request.to_string().into());
                stream.send(text).await.unwrap();
            }
        }
    }

    /// The next frame, or `None` once the daemon closed the connection.
    async fn hears(&mut self) -> Option<Value> {
        let frame = within("a frame", async {
            match self {
                Self::Socket { reads, .. } => reads.next_line().await.unwrap(),
                Self::WebSocket(stream) => match stream.next().await {
                    Some(Ok(Message::Text(text))) => Some(text.to_string()),
                    _ => None,
                },
            }
        });
        frame.await.map(|text| serde_json::from_str(&text).unwrap())
    }

    /// Every frame until `sought` finds what it looks for among them.
    async fn until(&mut self, what: &str, sought: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let mut heard = Vec::new();
        while !sought(&heard) {
            let Some(frame) = self.hears().await else {
                panic!("the daemon closed the connection before {what}: {heard:#?}");
            };
            heard.push(frame);
        }
        heard
    }

    /// The answer to `id`, with every frame before it left out.
    async fn until_answered(&mut self, id: u32) -> Value {
        let heard = self
            .until(&format!("answer {id}"), |heard| answer(heard, id).is_some())
            .await;
        answer(&heard, id).unwrap().clone()
    }
}

fn answer(heard: &[Value], id: u32) -> Option<&Value> {
    heard.iter().find(|frame| frame["id"] == json!(id))
}

fn tells_of_a_run(frame: &Value) -> bool {
    frame["method"] == "subscription.event" && frame["params"]["kind"] == "run_changed"
}

/// While a start waits for its run, its connection answers what is asked next and hears of the
/// run, and then the start answers too.
///
/// Reached by: `crates/server/src/requests.rs`, `crates/server/src/socket.rs`, `crates/server/src/ws.rs`
#[tokio::test]
async fn a_request_that_takes_long_holds_up_nothing_else() {
    for over in [Over::Socket, Over::WebSocket] {
        let world = World::opens().await;
        let mut line = world.waits_for_a_run(over).await;
        line.asks(4, "run.list", json!({})).await;
        let heard = line
            .until("the list and the news", |heard| {
                answer(heard, 4).is_some() && heard.iter().any(tells_of_a_run)
            })
            .await;
        assert!(answer(&heard, 3).is_none(), "{over:?}: {heard:#?}");
        let listed = &answer(&heard, 4).unwrap()["result"]["items"];
        assert_eq!(listed[0]["status"], "running", "{over:?}: {listed:#}");

        world.hold.release.notify_one();
        let ended = line.until_answered(3).await;
        assert_eq!(ended["result"]["status"], "finished", "{over:?}: {ended:#}");
    }
}

/// A run goes on to its end when the client whose call waits for it hangs up while an agent works,
/// as it does when a person closes their terminal.
///
/// Reached by: `crates/server/src/requests.rs`, `crates/server/src/socket.rs`, `crates/server/src/ws.rs`
#[tokio::test]
async fn a_run_goes_on_when_the_client_that_waits_for_it_hangs_up() {
    for over in [Over::Socket, Over::WebSocket] {
        let world = World::opens().await;
        drop(world.waits_for_a_run(over).await);
        until("the daemon seeing that its client is gone", || {
            world.disp.active_clients() == 0
        })
        .await;
        let mut other = world.says_hello(over).await;
        let topic = json!({ "topic": "runs" });
        other.asks(2, "subscribe", topic).await;
        other.until_answered(2).await;

        world.hold.release.notify_one();
        other
            .until("the run ending", |heard| {
                let ended =
                    |frame: &Value| frame["params"]["change"]["snapshot"]["status"] == "finished";
                heard.iter().any(ended)
            })
            .await;
    }
}

/// A daemon that does something for somebody is not idle, also when the one it does it for is who
/// asks it to stop if it is. Once that is done, it stops.
///
/// Reached by: `crates/server/src/requests.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_daemon_with_a_request_under_way_is_not_idle() {
    for over in [Over::Socket, Over::WebSocket] {
        let world = World::opens().await;
        let mut line = world.says_hello(over).await;
        let pipe = world.runs_a_command(&mut line, 2).await;
        let if_idle = json!({ "only_if_idle": true });
        line.asks(3, "daemon.stop", if_idle.clone()).await;
        let refused = line.until_answered(3).await;
        let rule = &refused["error"]["data"]["rule"];
        assert_eq!(rule, "daemon_busy", "{over:?}: {refused:#}");

        drop(pipe);
        line.until_answered(2).await;
        line.asks(4, "daemon.stop", if_idle).await;
        let told = line.until_answered(4).await;
        assert_eq!(told["result"]["ok"], true, "{over:?}: {told:#}");
    }
}

/// A daemon that is told to stop says that it will, waits for what it was asked before that,
/// answers it, and then closes the connection.
///
/// Reached by: `crates/server/src/requests.rs`, `crates/server/src/maintenance.rs`, `crates/server/src/socket.rs`, `crates/server/src/ws.rs`
#[tokio::test]
async fn a_daemon_that_stops_answers_what_it_was_asked() {
    /// Longer than a daemon that waits for no request takes to stop, which gives its clients
    /// 200 ms twice, and shorter than the 2 s it gives its requests.
    const MEANWHILE: Duration = Duration::from_millis(800);

    for over in [Over::Socket, Over::WebSocket] {
        let world = World::opens().await;
        let mut line = world.says_hello(over).await;
        let pipe = world.runs_a_command(&mut line, 2).await;
        line.asks(3, "daemon.stop", json!({})).await;
        let told = line.until_answered(3).await;
        assert_eq!(told["result"]["ok"], true, "{over:?}: {told:#}");

        let socket = world.daemon.socket_path().to_path_buf();
        let mut stops = tokio::spawn(world.daemon.stop());
        // By then the daemon said that it stops to whoever asked, and takes nobody new.
        until("the daemon leaving its socket", || !socket.exists()).await;
        let stopped = tokio::time::timeout(MEANWHILE, &mut stops).await;
        assert!(stopped.is_err(), "{over:?}: a request is under way");
        drop(pipe);
        let left = line.until_answered(2).await;
        assert_eq!(left["result"]["exit_code"], 0, "{over:?}: {left:#}");
        assert_eq!(line.hears().await, None, "{over:?}");
        within("the daemon stopping", stops).await.unwrap();
    }
}

/// A page that waits for its run, at the address the daemon opens for the web, is told how far the
/// run came when the daemon stops while an agent works.
///
/// Reached by: `crates/server/src/maintenance.rs`, `crates/server/src/http.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_page_hears_how_far_its_run_came_when_the_daemon_stops() {
    let world = World::opens().await;
    let works_until_told = ProtocolTestMode::WaitForSteerOrInterrupt;
    let agent = ProtocolTestProvider::factory(works_until_told, TestProviderTrace::new());
    world.engine.set_provider_factory(agent);
    let mut words = world.daemon.service().subscribe_voice();
    let opened = world.daemon.service().ensure_local_web_listener().await;
    let at = opened.unwrap().unwrap();
    let session = world
        .disp
        .web_sessions()
        .create_session(
            AuthContext::local_admin("ana".to_string()),
            jiff::Timestamp::now().as_millisecond(),
        )
        .unwrap();
    let asks = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "run.start",
        "params": { "workflow": "held" },
    })
    .to_string();
    let mut page = TcpStream::connect(at).await.unwrap();
    let request = format!(
        "POST /rpc HTTP/1.1\r\nHost: {at}\r\nOrigin: http://{at}\r\n\
         Cookie: {WEB_SESSION_COOKIE_NAME}={session}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{asks}",
        asks.len()
    );
    page.write_all(request.as_bytes()).await.unwrap();
    within("the agent at work", words.recv()).await.unwrap();

    within("the daemon stopping", world.daemon.stop()).await;
    let mut answered = String::new();
    within(
        "the page being answered",
        page.read_to_string(&mut answered),
    )
    .await
    .unwrap();
    let (_, body) = answered.split_once("\r\n\r\n").unwrap_or_default();
    let answer: Value = serde_json::from_str(body).unwrap_or_default();
    assert_eq!(answer["result"]["status"], "running", "{answered}");
}

/// Who waits for the news of their chat about a run reads the chat as it is when the daemon
/// stops, which nothing they wait for holds up.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/side_chat/chat.rs`
#[tokio::test]
async fn a_wait_for_news_ends_when_the_daemon_stops() {
    for over in [Over::Socket, Over::WebSocket] {
        let world = World::opens().await;
        let mut line = world.waits_for_a_run(over).await;
        let run = &world.engine.list_runs().unwrap()[0].id;
        line.asks(4, "side_chat.get", json!({ "run_id": run }))
            .await;
        let chat = line.until_answered(4).await;
        let mark = &chat["result"]["mark"];
        let news = json!({ "run_id": run, "after": mark });
        line.asks(5, "side_chat.get", news).await;
        // A request sent after it is answered, so the wait is under way.
        line.asks(6, "run.list", json!({})).await;
        line.until_answered(6).await;
        line.asks(7, "daemon.stop", json!({})).await;
        let read = line.until_answered(5).await;
        assert_eq!(read["result"]["mark"], *mark, "{over:?}: {read:#}");
    }
}

/// A browser whose session ends while the daemon stops hears nothing more, not even the answer it
/// was waiting for.
///
/// Reached by: `crates/server/src/ws.rs`
#[tokio::test]
async fn a_session_that_ends_while_the_daemon_stops_is_answered_no_more() {
    let world = World::opens().await;
    let session = world
        .disp
        .web_sessions()
        .create_session(
            AuthContext::remote_principal("ana".to_string(), Role::Admin, None),
            jiff::Timestamp::now().as_millisecond(),
        )
        .unwrap();
    let origin = format!("http://{}", world.remote.local_addr());
    let cookie = format!("{WEB_SESSION_COOKIE_NAME}={session}");
    let mut line = world
        .upgrades(&[("Origin", origin), ("Cookie", cookie)])
        .await;
    line.asks(1, "initialize", hello()).await;
    line.until_answered(1).await;
    let pipe = world.runs_a_command(&mut line, 2).await;
    line.asks(3, "daemon.stop", json!({})).await;
    line.until_answered(3).await;

    let ended = world.disp.web_sessions().revoke_session_id(&session);
    assert!(ended.unwrap().is_some());
    drop(pipe);
    assert_eq!(line.hears().await, None);
}

/// Who the client is and what it follows count for every request sent after them, also by a client
/// that does not wait for their answers.
///
/// Reached by: `crates/server/src/requests.rs`, `crates/server/src/socket.rs`, `crates/server/src/ws.rs`
#[tokio::test]
async fn what_a_client_says_of_itself_counts_for_what_it_asks_next() {
    let world = World::opens().await;
    // A directory that is no project of the daemon, where a request for the project is refused.
    let elsewhere = world.tmp.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let mut line = world.connects(Over::Socket).await;
    let mut from_elsewhere = hello();
    from_elsewhere["project_root"] = json!(elsewhere);
    line.asks(1, "initialize", from_elsewhere).await;
    line.asks(2, "project.get", json!({})).await;
    let refused = line.until_answered(2).await;
    let rule = &refused["error"]["data"]["rule"];
    assert_eq!(rule, "unregistered_project_root", "{refused:#}");

    for over in [Over::Socket, Over::WebSocket] {
        let world = World::opens().await;
        let mut line = world.connects(over).await;
        line.asks(1, "initialize", hello()).await;
        line.asks(2, "subscribe", json!({ "topic": "runs" })).await;
        let early = json!({ "workflow": "held", "return_after_commit": true });
        line.asks(3, "run.start", early).await;
        let heard = line
            .until("the news of the run", |heard| {
                heard.iter().any(tells_of_a_run)
            })
            .await;
        let answered: Vec<_> = heard
            .iter()
            .filter_map(|frame| frame["id"].as_u64())
            .collect();
        assert_eq!(answered[..2], [1, 2], "{over:?}: {heard:#?}");
    }
}
