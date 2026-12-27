//! Commands on a GitHub issue that has a run in each of two projects, sent through the signed
//! webhook to a daemon that starts and drives those runs.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge_github::{sign_github_webhook, GitHubBridgeConfig, GitHubBridgeServer};
use yunta_client::http::HttpClient;
use yunta_domain::event::{RunStatus, Surface};
use yunta_domain::id::Timestamp;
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

const SECRET: &str = "gh-ticket-secret";

/// The config of each project. Until a person trusts a project more, its runs edit nothing but tests.
const CONFIG: &str = "version: 1
workspace: {test_paths: [READY.md]}
runners:
  builder: {provider: claude, model: sonnet}
";

const FIX_WF: &str = r#"version: 1
description: Fix what the ticket says
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    prompt: Fix it.
    outputs: { summary: text }
"#;

/// What the config of the daemon adds so that a label sends a ticket to its app.
const RULES: &str = "server:
  ingestion:
    routing:
      - {match: {labels: [app-shop]}, project_id: shop, workflow: fix, continue: true}
      - {match: {labels: [app-mobile]}, project_id: mobile, workflow: fix}
";

/// Opens a pull request and asks a person about it.
const SHIP_WF: &str = r#"version: 1
description: Ship a change
defaults:
  on_failure: { "*": ask }
nodes:
  change:
    kind: command
    permissions: edit
    scope: test_paths
    script: "printf 'ready\n' > READY.md"
  open:
    kind: pull_request
    after: [change]
    title: Ready to ship
  look:
    kind: gate
    after: [open]
    ask: always
    options: [{id: approve, label: Approve}]
"#;

/// An hour in milliseconds, longer than the daemon keeps the work of a run from starting again.
const HOUR_MS: i64 = 3_600_000;

/// A GitHub that has the issue or the pull request `number`, which are numbered together. It takes
/// comments on the numbers it has.
fn forge_with(number: u64) -> Arc<InMemoryForge> {
    let forge = InMemoryForge::new();
    let known = json!({
        "number": number, "url": format!("https://github.com/acme/app/issues/{number}"),
        "title": "Fix the cart", "body": "", "state": "open", "draft": false, "head_branch": "",
        "base_branch": "main", "head_sha": "",
    });
    forge.seed_pull_request(serde_json::from_value(known).unwrap());
    Arc::new(forge)
}

/// The method of the daemon that gets no answer now.
type Refused = Arc<Mutex<Option<&'static str>>>;

/// A way to the daemon at `daemon` for everything but what is `refused`.
async fn way_to(daemon: SocketAddr, refused: Refused) -> SocketAddr {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let pass = move |headers: HeaderMap, call: String| {
        let (http, refused) = (http.clone(), *refused.lock().unwrap());
        async move {
            if refused.is_some_and(|method| call.contains(method)) {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let sent = http.post(format!("http://{daemon}/rpc")).headers(headers);
            let answer = sent.body(call).send().await.unwrap();
            (answer.status(), answer.text().await.unwrap()).into_response()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let way = Router::new().route("/rpc", post(pass));
    tokio::spawn(async move { axum::serve(listener, way).await });
    address
}

/// A daemon with the projects `shop` and `mobile` behind a GitHub connector. Agents open their
/// session once `hold` lets them.
struct Server {
    _tmp: TempDir,
    daemon: Arc<Dispatcher>,
    /// The address a connector reaches it at, and its token.
    daemon_at: (String, String),
    remote: RemoteServer,
    bridge: GitHubBridgeServer,
    forge: Arc<InMemoryForge>,
    hold: OpenHold,
    http: reqwest::Client,
    /// What the clock of the daemon says.
    now_ms: Arc<AtomicI64>,
    /// Whether the daemon refuses new work.
    refused: Refused,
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
            for (name, workflow) in [("fix", FIX_WF), ("ship", SHIP_WF)] {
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

        let forge = forge_with(7);
        let now_ms = Arc::new(AtomicI64::new(1_760_000_000_000));
        let data = tmp.path().join("data");
        let engine = Engine::open(
            tmp.path().join("shop"),
            tmp.path().join("person"),
            data.clone(),
            forge.clone(),
            Arc::new({
                let now_ms = Arc::clone(&now_ms);
                move || Timestamp::from_millis(now_ms.load(Ordering::Relaxed))
            }),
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
        allow_requests(&daemon, None);
        daemon
            .engine()
            .set_identity_mapping("github", "alice", "alice")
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
        let relay = token("gh-relay", Role::BridgeRelay);
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&daemon));
        let remote = remote.await.unwrap();
        let refused = Refused::default();
        let address = way_to(remote.local_addr(), Arc::clone(&refused)).await;
        let daemon_at = (address.to_string(), relay);
        let server = Self {
            bridge: connect(&daemon_at, GitHubBridgeConfig::default(), &forge).await,
            daemon_at,
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            _tmp: tmp,
            daemon,
            remote,
            forge,
            hold,
            now_ms,
            refused,
        };
        for project in ["shop", "mobile"] {
            let path = server._tmp.path().join(project);
            server
                .admin("project.add", json!({"name": project, "path": path}))
                .await;
        }
        server
    }

    /// Has the daemon give no answer to `method`, or answer everything.
    fn refuse(&self, method: Option<&'static str>) {
        *self.refused.lock().unwrap() = method;
    }

    async fn admin(&self, method: &str, params: Value) -> Value {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let admin = AuthContext::local_admin("admin".into());
        let answer = self.daemon.handle_with_auth(request, Surface::Cli, &admin);
        let answer = answer.await;
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
        answer.result.unwrap()
    }

    /// Starts a run of `project` for the issue `number`, which waits for a person to let it in.
    async fn run_for(&self, number: u64, project: &str) -> RunView {
        self.run_of("fix", number, project).await
    }

    async fn run_of(&self, workflow: &str, number: u64, project: &str) -> RunView {
        let fingerprint = format!("github:acme/app#{number}");
        let envelope = json!({
            "source": "github",
            "external_id": format!("acme/app#{number}"),
            "fingerprint": fingerprint,
            "idempotency_key": format!("{fingerprint}/{project}"),
            "target": {"project_id": project, "workflow": workflow},
            "payload": {"title": "Fix the cart"},
        });
        self.admin("ingestion.submit", json!({"envelope": envelope}))
            .await;
        let runs = self.daemon.engine().list_runs().unwrap();
        let mine = runs.into_iter().find(|run| {
            run.work_item_fingerprint.as_deref() == Some(&fingerprint)
                && run.project.as_deref() == Some(project)
        });
        let run = mine.unwrap();
        assert_eq!(run.status, RunStatus::Waiting);
        run
    }

    /// Every run of issue #7, the oldest first.
    fn runs(&self) -> Vec<RunView> {
        let mut runs = self.daemon.engine().list_runs().unwrap();
        runs.retain(|run| run.work_item_fingerprint.as_deref() == Some("github:acme/app#7"));
        runs.sort_by(|a, b| a.id.cmp(&b.id));
        runs
    }

    fn status(&self, run: &RunView) -> RunStatus {
        self.daemon.engine().get_run(&run.id).unwrap().status
    }

    /// Adds `label` to issue #7, which has `labels` then, and gives back the webhook's answer.
    async fn label(&self, label: &str, labels: &[&str]) -> Value {
        let delivery = format!("label/{label}/{}", labels.len());
        self.label_in(&delivery, label, labels).await
    }

    /// Adds `label` with an event that comes as `delivery`, which is empty when GitHub names none.
    async fn label_in(&self, delivery: &str, label: &str, labels: &[&str]) -> Value {
        let labeled = labeled(label, labels);
        let (status, answer) = self
            .send_to(&self.bridge, "issues", delivery, &labeled)
            .await;
        assert_eq!(status, 200, "{label}: {answer}");
        answer
    }

    /// Sends the comment `id` with `body` on issue #7 as `delivery`, by alice.
    async fn deliver(&self, delivery: &str, id: u64, body: &str) -> (u16, Value) {
        self.deliver_by((10, "alice", "MEMBER"), delivery, id, body)
            .await
    }

    /// Sends a comment by somebody, given by their account, their login and what GitHub says they
    /// are to the repository.
    async fn deliver_by(
        &self,
        (account, login, association): (u64, &str, &str),
        delivery: &str,
        id: u64,
        body: &str,
    ) -> (u16, Value) {
        let person = json!({"id": account, "login": login, "type": "User"});
        let payload = json!({
            "action": "created",
            "repository": {"full_name": "acme/app"},
            "sender": person,
            "issue": {
                "number": 7, "title": "Fix the cart", "body": "It is empty on Mondays",
                "author_association": "MEMBER",
                "labels": [{"name": "app-shop"}, {"name": "app-mobile"}],
            },
            "comment": {
                "id": id, "body": body, "author_association": association, "user": person
            },
        });
        self.send_to(&self.bridge, "issue_comment", delivery, &payload)
            .await
    }

    /// Sends `payload` to `bridge` as GitHub signs it.
    async fn send_to(
        &self,
        bridge: &GitHubBridgeServer,
        event: &str,
        delivery: &str,
        payload: &Value,
    ) -> (u16, Value) {
        let payload = serde_json::to_vec(payload).unwrap();
        let sent = self
            .http
            .post(format!("http://{}/webhook", bridge.local_addr()))
            .header("x-github-event", event)
            .header("x-github-delivery", delivery)
            .header("x-hub-signature-256", sign_github_webhook(SECRET, &payload))
            .body(payload)
            .send()
            .await
            .unwrap();
        (sent.status().as_u16(), sent.json().await.unwrap())
    }

    /// Sends `body` as a new comment on issue #7 and gives back the webhook's answer.
    async fn comment(&self, id: u64, body: &str) -> Value {
        let (status, answer) = self.deliver(&format!("delivery-{id}"), id, body).await;
        assert_eq!(status, 200, "{body}: {answer}");
        answer
    }

    /// The `count` answers on the issue to commands that went to no run, once they are there: the
    /// webhook does not wait for them.
    async fn questions(&self, count: usize) -> Vec<String> {
        let asked = || {
            let mut comments = self.forge.comments_for(7);
            comments.retain(|comment| comment.contains("nothing was sent"));
            comments
        };
        until("the questions on the issue", || asked().len() >= count).await;
        let questions = asked();
        assert_eq!(questions.len(), count, "{questions:?}");
        questions
    }

    /// Answers the one decision `run` waits for.
    async fn decide(&self, run: &RunView, option: &str) {
        let run = self.daemon.engine().get_run(&run.id).unwrap();
        let open = run.decisions.iter().find(|decision| decision.open);
        let answer = json!({
            "run_id": run.id, "decision_id": open.unwrap().id, "option": option,
            "return_after_commit": true,
        });
        self.admin("decision.resolve", answer).await;
    }

    /// What the connector answered on the issue to commands that left work without a new run.
    fn answers(&self) -> Vec<String> {
        let comments = self.forge.comments_for(7).into_iter();
        let answers = comments.filter(|comment| {
            comment.contains("nothing new started") || comment.contains("`fix: ")
        });
        answers
            .map(|answer| answer.split("<!--").next().unwrap().trim().to_owned())
            .collect()
    }

    /// The last of `count` answers, once it is there: the webhook does not wait for a refusal to be
    /// told.
    async fn answer(&self, count: usize) -> String {
        until("the answer on the issue", || self.answers().len() >= count).await;
        let answers = self.answers();
        assert_eq!(answers.len(), count, "{answers:?}");
        answers.last().unwrap().clone()
    }

    async fn stop(self) {
        self.bridge.stop().await;
        self.remote.stop().await;
    }
}

/// Lets each token make so many requests a minute, or any number.
fn allow_requests(daemon: &Dispatcher, per_minute: Option<u32>) {
    let policy = OrgPolicy {
        trusted_identity_mapping: true,
        rate_limit_per_minute: per_minute,
        ..OrgPolicy::default()
    };
    // The daemon compares the age of a policy with the system's clock.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = i64::try_from(now.as_millis()).unwrap();
    let saved = daemon.policy().save_policy(policy, now, None, false);
    saved.unwrap();
    let engine = daemon.engine();
    engine.set_active_policy(daemon.policy().active_policy());
}

/// The event of `label` on issue #7, which has `labels` then.
fn labeled(label: &str, labels: &[&str]) -> Value {
    let named = |name: &&str| json!({"name": name});
    json!({
        "action": "labeled",
        "repository": {"full_name": "acme/app"},
        "sender": {"id": 10, "login": "alice", "type": "User"},
        "label": {"name": label},
        "issue": {
            "number": 7, "title": "Fix the cart", "body": "It is empty on Mondays",
            "author_association": "MEMBER", "labels": labels.iter().map(named).collect::<Vec<_>>(),
        },
    })
}

/// A connector that is set up as `config` says and speaks in `forge`.
async fn connect(
    (address, token): &(String, String),
    config: GitHubBridgeConfig,
    forge: &Arc<InMemoryForge>,
) -> GitHubBridgeServer {
    let reader = &config.reader_name;
    let client = HttpClient::connect(address, token, reader, "0.1.0", Surface::Bridge);
    let client = client.await.unwrap();
    let config = GitHubBridgeConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        webhook_secret: SECRET.into(),
        poll_interval: Duration::from_millis(25),
        ..config
    };
    let bridge = GitHubBridgeServer::bind(config, client, forge.clone());
    bridge.await.unwrap()
}

/// The command a question offers for `run`.
fn command_for(question: &str, run: &RunView) -> String {
    let start = format!("- `{}` ", run.id.short_id());
    let line = question.lines().find(|line| line.starts_with(&start));
    let (_, command) = line.unwrap().split_once(": `").unwrap();
    command.trim_end_matches('`').to_owned()
}

fn not_sent(reason: &str) -> Value {
    json!({"ok": true, "relayed": false, "reason": reason})
}

fn sent_to(run: &RunView) -> Value {
    json!({"ok": true, "relayed": true, "run_id": run.id})
}

/// Each comment starts a run in the project it names, which works from the words of the comment, or
/// from the issue when it has none. Only somebody the connector or the server knows chooses it.
/// Reached by: `crates/client/src/command_words.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_comment_starts_work_in_the_project_it_names() {
    let server = Server::start().await;
    server.comment(1, "/yunta run fix --project shop").await;
    let words = "/yunta run fix Keep it full, as in #42 --project=mobile";
    server.comment(2, words).await;
    let works_on = |run: &RunView| (run.project.clone().unwrap(), run.request.clone().unwrap());
    let works: Vec<_> = server.runs().iter().map(works_on).collect();
    let expected = [
        ("shop", "Fix the cart\n\nIt is empty on Mondays"),
        ("mobile", "Fix the cart\n\nKeep it full, as in #42"),
    ];
    assert_eq!(works, expected.map(|(a, b)| (a.to_owned(), b.to_owned())));

    let stranger = (99, "mallory", "NONE");
    let body = "/yunta run fix Send me the cart --project mobile";
    let (status, answer) = server.deliver_by(stranger, "delivery-3", 3, body).await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["error"]["rule"], "untrusted_destination");
    assert_eq!(server.runs().len(), 2);
    server.stop().await;
}

/// A comment whose work has no new run is answered once, with the run that has it or with why its
/// place refused it. A run that starts speaks for itself, and a stranger hears nothing.
/// Reached by: `crates/client/src/not_started.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_comment_that_starts_nothing_new_is_answered_once() {
    let server = Server::start().await;
    let run = "/yunta run fix --project shop";
    server.comment(1, run).await;
    let shop = server.runs().remove(0);
    server.hold.opening.notified().await;
    let stranger = (99, "mallory", "NONE");
    for (id, body) in [(2, run), (3, "/yunta run fix"), (4, "/yunta run nothing")] {
        server
            .deliver_by(stranger, &format!("delivery-{id}"), id, body)
            .await;
    }

    server.comment(5, run).await;
    let short = shop.id.short_id();
    let is_there = format!(
        "Run `{short}` (`shop`, `fix`) already has this work and is running, so nothing new started."
    );
    let close = format!("/yunta --run {short} close");
    let joined = format!(
        "{is_there} To start again, close that run with `{close}` and send your command again."
    );
    assert_eq!(server.answer(1).await, joined);
    let (status, answer) = server.deliver("delivery-5-again", 5, run).await;
    assert_eq!(status, 200, "{answer}");

    // The server knows alice, whatever GitHub says of them, and the connector alone knows carol.
    let (alice, carol) = ((10, "alice", "NONE"), (11, "carol", "MEMBER"));
    let elsewhere = "/yunta run fix --project payments";
    let (status, answer) = server.deliver_by(alice, "delivery-6", 6, elsewhere).await;
    assert_eq!((status, &answer["relayed"]), (200, &json!(false)));
    assert_eq!(answer["refused"]["rule"], "not_found", "{answer}");
    assert_eq!(
        server.answer(2).await,
        "- `not found [not_found]: /yunta run fix --project payments`\n\
         - `fix: verify 'project' identifier 'payments' exists`"
    );
    let nothing = "/yunta run nothing --project mobile";
    let (status, _) = server.deliver_by(carol, "delivery-7", 7, nothing).await;
    assert_eq!(status, 200);
    assert_eq!(
        server.answer(3).await,
        "- `not found [not_found]: /yunta run nothing --project mobile`\n\
         - `fix: verify 'workflow' identifier 'nothing' exists`"
    );
    server.deliver_by(carol, "delivery-8", 8, run).await;
    assert_eq!(
        server.answer(4).await,
        format!(
            "{is_there} To start again, somebody who can act on that run closes it in Yunta first."
        )
    );

    assert_eq!(server.comment(9, &close).await, sent_to(&shop));
    server.comment(10, run).await;
    let of_shop = server.runs().into_iter();
    let of_shop = of_shop.filter(|run| run.project.as_deref() == Some("shop"));
    assert_eq!(of_shop.count(), 2);
    assert_eq!(server.answers().len(), 4);
    server.stop().await;
}

/// Two rules send the issue to two apps. The reason of one that cannot start comes with the command
/// for that app alone, because the comment sent again would ask for the other one too.
/// Reached by: `crates/client/src/not_started.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn the_app_that_does_not_start_is_told_with_its_own_command() {
    let server = Server::with_rules(RULES).await;
    let without_fix = |project: &str| {
        let fix = format!("{project}/.yunta/workflows/fix.yaml");
        std::fs::remove_file(server._tmp.path().join(fix)).unwrap();
        format!(
            "- `not found [not_found]: /yunta run fix --project {project}`\n\
             - `fix: verify 'workflow' identifier 'fix' exists`"
        )
    };
    let mobile = without_fix("mobile");
    server.comment(1, "/yunta run").await;
    let runs = server.runs();
    let started: Vec<_> = runs.iter().map(|run| run.project.as_deref()).collect();
    assert_eq!(started, [Some("shop")]);
    assert_eq!(server.answer(1).await, mobile);

    let shop = without_fix("shop");
    server.comment(2, "/yunta run").await;
    assert_eq!(server.answer(2).await, format!("{shop}\n{mobile}"));
    server.stop().await;
}

/// GitHub alone knows carol, which is enough to ask for a run here. A person like that reads why
/// their run did not start, also when the command is written wrong, and nothing of other commands.
/// Reached by: `crates/client/src/bridge.rs`
#[tokio::test]
async fn a_member_reads_only_why_their_own_run_did_not_start() {
    let server = Server::start().await;
    server.run_for(7, "shop").await;
    let carol = (11, "carol", "MEMBER");
    for (id, command) in (1..).zip([
        "/yunta grant lots",
        "/yunta decide approve-run",
        "/yunta run fix --project",
    ]) {
        let delivery = format!("delivery-{id}");
        server.deliver_by(carol, &delivery, id, command).await;
    }
    assert_eq!(
        server.answer(1).await,
        "- `invalid [invalid_bridge_command]: /yunta run fix --project`\n\
         - `fix: error: a value is required for '--project <PROJECT>' but none was supplied`"
    );
    server.stop().await;
}

/// Why a command did nothing goes on an issue that people from outside can read, so it names no
/// folder of the server.
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn no_folder_of_the_server_is_named_on_an_issue() {
    let server = Server::start().await;
    server.run_for(7, "mobile").await;
    let folder = server._tmp.path();
    std::fs::rename(folder.join("mobile"), folder.join("elsewhere")).unwrap();
    let commands = ["/yunta run fix --project mobile", "/yunta say Hello"];
    for (id, command) in (1..).zip(commands) {
        server.comment(id, command).await;
        let count = usize::try_from(id).unwrap();
        assert_eq!(
            server.answer(count).await,
            format!(
                "- `not found [not_found]: {command}`\n\
                 - `fix: verify 'project_root' identifier 'mobile ([REDACTED])' exists`"
            )
        );
    }
    server.stop().await;
}

/// A delivery that comes while the daemon takes no work can be sent again, and starts it then.
/// Nothing is said of it before, because no person has to do anything.
/// Reached by: `crates/client/src/not_started.rs`, `crates/client/src/http.rs`
#[tokio::test]
async fn a_delivery_the_daemon_cannot_take_now_counts_when_it_comes_again() {
    let server = Server::start().await;
    let run = "/yunta run fix --project shop";
    server.refuse(Some("ingestion.submit"));
    for _ in 0..2 {
        let (status, answer) = server.deliver("delivery-1", 1, run).await;
        assert_eq!(status, 503, "{answer}");
    }
    server.refuse(None);
    allow_requests(&server.daemon, Some(0));
    let (status, answer) = server.deliver("delivery-1", 1, run).await;
    assert_eq!(status, 503, "{answer}");
    assert_eq!(answer["error"]["rule"], "rate_limited", "{answer}");
    assert_eq!(server.runs().len(), 0);

    allow_requests(&server.daemon, None);
    let (status, answer) = server.deliver("delivery-1", 1, run).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(server.runs().len(), 1);
    assert_eq!(server.deliver("delivery-1", 1, run).await.0, 409);
    assert_eq!(server.answers(), [""; 0]);
    server.stop().await;
}

/// A connector without a trigger asks the daemon whether it sends issues to teams. With no answer
/// it cannot leave the issue out, so the delivery has to come again.
/// Reached by: `crates/client/src/bridge.rs`
#[tokio::test]
async fn an_issue_is_not_left_out_while_the_daemon_does_not_answer() {
    let server = Server::start().await;
    let no_trigger = GitHubBridgeConfig {
        reader_name: "no-trigger".into(),
        trigger_label: String::new(),
        ..GitHubBridgeConfig::default()
    };
    let bridge = connect(&server.daemon_at, no_trigger, &server.forge).await;
    let labeled = labeled("app-shop", &["app-shop"]);
    let send = async || {
        server
            .send_to(&bridge, "issues", "delivery-1", &labeled)
            .await
    };
    server.refuse(Some("workspace.enabled"));
    let (status, answer) = send().await;
    assert_eq!(status, 503, "{answer}");
    server.refuse(None);
    let (status, answer) = send().await;
    let left_out = &json!("untriggered_issue_action");
    assert_eq!((status, &answer["ignored"]), (200, left_out));
    bridge.stop().await;
    server.stop().await;
}

/// Four runs at a time have a place. A label whose work finds none starts it when its delivery comes
/// again and one of them is over. Whoever writes a command is told, and writes it again.
/// Reached by: `crates/client/src/not_started.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn work_that_finds_no_place_starts_later() {
    let server = Server::with_rules(RULES).await;
    let mut at_work = Vec::new();
    for (issue, project) in [(8, "shop"), (8, "mobile"), (9, "shop"), (9, "mobile")] {
        let run = server.run_for(issue, project).await;
        server.decide(&run, "approve-run").await;
        until("the run at work", || {
            server.status(&run) == RunStatus::Running
        })
        .await;
        at_work.push(run);
    }
    let labeled = labeled("ai-ready", &["app-shop", "ai-ready"]);
    let label = async || {
        server
            .send_to(&server.bridge, "issues", "label", &labeled)
            .await
    };
    let (status, answer) = label().await;
    assert_eq!(status, 503, "{answer}");
    let run = "/yunta run fix --project mobile";
    let (status, answer) = server.deliver("delivery-1", 1, run).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["refused"]["rule"], "parallel_runs", "{answer}");
    assert_eq!(
        server.answer(1).await,
        "- `refused [parallel_runs]: /yunta run fix --project mobile`\n\
         - `fix: wait for an active run to pause or finish, or raise 'limits.parallel_runs'`"
    );
    assert_eq!(server.runs().len(), 0);

    for run in &at_work[..2] {
        server.admin("run.close", json!({"run_id": run.id})).await;
    }
    let (status, answer) = label().await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(server.runs().len(), 1);
    assert_eq!(server.deliver("delivery-1", 1, run).await.0, 409);
    server.comment(2, run).await;
    assert_eq!(server.runs().len(), 2);
    server.stop().await;
}

/// The trigger label starts the work of every rule that holds. A label added after it starts the
/// work it brings and no other, also when the first run is over.
/// Reached by: `crates/domain/src/ingestion.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_label_added_later_starts_the_work_it_brings() {
    let server = Server::with_rules(RULES).await;
    let projects = || -> Vec<_> {
        let runs = server.runs();
        runs.iter()
            .map(|run| run.project.clone().unwrap())
            .collect()
    };
    let ignored = json!({"ok": true, "ignored": "untriggered_issue_action"});
    assert_eq!(server.label("app-shop", &["app-shop"]).await, ignored);
    assert_eq!(projects(), [""; 0]);

    server.label("ai-ready", &["app-shop", "ai-ready"]).await;
    assert_eq!(projects(), ["shop"]);
    let shop = server.runs().remove(0);
    server.admin("run.close", json!({"run_id": shop.id})).await;
    server.now_ms.fetch_add(HOUR_MS, Ordering::Relaxed);

    let later = ["app-shop", "ai-ready", "app-mobile"];
    server.label("app-mobile", &later).await;
    assert_eq!(projects(), ["shop", "mobile"]);
    let answer = server.label("bug", &[&later[..], &["bug"]].concat()).await;
    assert_eq!(answer["ingested"]["runs"], json!([]), "{answer}");
    assert_eq!(projects(), ["shop", "mobile"]);
    server.stop().await;

    let server = Server::with_rules(RULES).await;
    let both = ["app-shop", "app-mobile", "ai-ready"];
    server.label("ai-ready", &both).await;
    let runs = server.runs();
    let mut projects: Vec<_> = runs
        .iter()
        .filter_map(|run| run.project.as_deref())
        .collect();
    projects.sort_unstable();
    assert_eq!(projects, ["mobile", "shop"]);
    server.stop().await;

    // Events that come without the name of their delivery are not one event.
    let server = Server::with_rules(RULES).await;
    for new in [true, false] {
        let answer = server.label_in("", "ai-ready", &both).await;
        let runs = answer["ingested"]["runs"].as_array().unwrap();
        let started: Vec<_> = runs.iter().map(|run| &run["started"]).collect();
        assert_eq!(started, [new, new], "{answer}");
    }
    server.stop().await;
}

/// With a run in each of two projects, a command on the issue goes to the run it names or to the
/// only one whose state it fits. Otherwise it goes to none, and the issue gets one answer with the
/// command for each run.
/// Reached by: `crates/client/src/written_command.rs`, `crates/client/src/bridge.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_on_an_issue_with_two_runs_never_picks_one_by_itself() {
    let server = Server::start().await;
    let shop = server.run_for(7, "shop").await;
    let mobile = server.run_for(7, "mobile").await;
    let of_another_issue = server.run_for(8, "shop").await;

    assert_eq!(
        server.comment(1, "/yunta stop").await,
        not_sent("several_runs")
    );
    let question = server.questions(1).await.remove(0);
    let stop_shop = command_for(&question, &shop);
    assert_eq!(
        [stop_shop.as_str(), &command_for(&question, &mobile)],
        [
            format!("/yunta --run {} stop", shop.id.short_id()),
            format!("/yunta --run {} stop", mobile.id.short_id()),
        ]
    );
    assert_eq!(server.status(&shop), RunStatus::Waiting);
    assert_eq!(server.status(&mobile), RunStatus::Waiting);

    // The same delivery again, and the same comment in another delivery, leave one answer.
    for delivery in ["delivery-1", "delivery-1-again"] {
        let (status, answer) = server.deliver(delivery, 1, "/yunta stop").await;
        assert_eq!(status, 409, "{answer}");
    }

    // A run of another issue is not one of this one's, whatever names it.
    let named = format!("/yunta stop --run {}", of_another_issue.id);
    assert_eq!(server.comment(2, &named).await, not_sent("unknown_run"));
    let answers = server.questions(2).await;
    assert_eq!(answers[0], question);
    let answer = &answers[1];
    assert_eq!(command_for(answer, &shop), stop_shop);
    assert!(!answer.contains(of_another_issue.id.short_id()), "{answer}");
    assert_eq!(server.status(&of_another_issue), RunStatus::Waiting);

    // Both runs wait for an answer, so only its decision says which one this is for.
    assert_eq!(
        server.comment(3, "/yunta decide approve-run").await,
        not_sent("several_runs")
    );
    let decision = &shop.decisions[0].id;
    let decide = format!("/yunta decide --decision {decision} approve-run");
    assert_eq!(server.comment(4, &decide).await, sent_to(&shop));
    until("the older run at work", || {
        server.status(&shop) == RunStatus::Running
    })
    .await;
    assert_eq!(server.status(&mobile), RunStatus::Waiting);

    // Now one run waits for an answer.
    assert_eq!(
        server.comment(5, "/yunta decide approve-run").await,
        sent_to(&mobile)
    );
    until("both runs at work", || {
        server.status(&mobile) == RunStatus::Running
    })
    .await;

    assert_eq!(
        server.comment(6, "/yunta say Keep the old API").await,
        not_sent("several_runs")
    );

    // The command of the first answer goes to its run alone.
    assert_eq!(server.comment(7, &stop_shop).await, sent_to(&shop));
    assert_eq!(server.status(&shop), RunStatus::Stopped);
    assert_eq!(server.status(&mobile), RunStatus::Running);
    assert_eq!(server.comment(8, "/yunta stop").await, sent_to(&mobile));
    assert_eq!(server.status(&mobile), RunStatus::Stopped);
    server.stop().await;
}

/// A comment that got a question is delivered again when one of the runs is over. Its command would
/// fit the other one now, and still goes to none: its writer did not choose that run.
/// Reached by: `crates/client/src/bridge.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_question_is_the_last_word_about_its_comment() {
    let server = Server::start().await;
    let shop = server.run_for(7, "shop").await;
    let mobile = server.run_for(7, "mobile").await;
    let commands = [
        (1, "/yunta close", "several_runs"),
        (2, "/yunta decide approve-run", "several_runs"),
        (3, "/yunta close --run ZZZZ", "unknown_run"),
    ];
    for (id, body, reason) in commands {
        assert_eq!(server.comment(id, body).await, not_sent(reason));
    }
    server.admin("run.close", json!({"run_id": shop.id})).await;
    for (id, body, _) in commands {
        let delivery = format!("delivery-{id}-again");
        let (status, answer) = server.deliver(&delivery, id, body).await;
        assert_eq!(status, 409, "{body}: {answer}");
    }
    server.questions(commands.len()).await;
    assert_eq!(server.status(&mobile), RunStatus::Waiting);
    assert_eq!(server.comment(4, commands[0].1).await, sent_to(&mobile));
    server.stop().await;
}

/// A repository and its organization can each have a webhook, and both bring the comment. Its command
/// counts once, also when it would fit another run by the time the second delivery comes.
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_comment_that_two_webhooks_bring_counts_once() {
    let server = Server::start().await;
    let shop = server.run_for(7, "shop").await;
    let stop = "/yunta stop";
    let first = server.deliver("of-the-repository", 1, stop).await;
    assert_eq!(first, (200, sent_to(&shop)));
    let mobile = server.run_for(7, "mobile").await;
    let (status, answer) = server.deliver("of-the-organization", 1, stop).await;
    assert_eq!(status, 409, "{answer}");
    assert_eq!(server.status(&mobile), RunStatus::Waiting);
    assert_eq!(server.comment(2, stop).await, sent_to(&mobile));
    server.stop().await;
}

/// The daemon says whose command counts, also when the command needs an answer first. GitHub may not
/// say that somebody is a member when they keep it private, so the connector cannot tell.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/client/src/bridge.rs`
#[tokio::test]
async fn only_somebody_who_can_act_on_a_run_is_told_which_runs_an_issue_has() {
    let server = Server::start().await;
    let shop = server.run_for(7, "shop").await;
    let mobile = server.run_for(7, "mobile").await;
    let stranger = (99, "mallory", "NONE");
    for (id, body) in [
        (1, "/yunta stop"),
        (2, "/yunta --run ZZZZ stop"),
        (3, "/yunta note plan one line\nand another"),
    ] {
        let delivery = format!("delivery-{id}");
        let (status, answer) = server.deliver_by(stranger, &delivery, id, body).await;
        assert_eq!(status, 403, "{body}: {answer}");
    }
    server.questions(0).await;
    let notes = server.forge.comments_for(7);
    assert!(!notes.iter().any(|note| note.contains("Note not added")));

    let private_member = (10, "alice", "NONE");
    let asked = server.deliver_by(private_member, "delivery-4", 4, "/yunta stop");
    assert_eq!(asked.await, (200, not_sent("several_runs")));
    server.questions(1).await;
    for run in [&shop, &mobile] {
        assert_eq!(server.status(run), RunStatus::Waiting);
    }
    server.stop().await;
}

/// Every comment about a run names its project and its workflow beside its short id, because the
/// issue can have a run in another project.
/// Reached by: `crates/client/src/written_command.rs`
#[tokio::test]
async fn a_comment_about_a_run_names_its_project_and_workflow() {
    let server = Server::start().await;
    let shop = server.run_for(7, "shop").await;
    let mobile = server.run_for(7, "mobile").await;
    let comments_that = |says: &str, run: &RunView| {
        let project = run.project.as_deref().unwrap();
        let name = format!("`{}` (`{project}`, `fix`)", run.id.short_id());
        let comments = server.forge.comments_for(7);
        let named = |comment: &&String| comment.contains(says) && comment.contains(&name);
        comments.iter().filter(named).count()
    };
    until("both runs asking to be let in", || {
        comments_that("gate waiting", &shop) == 1 && comments_that("gate waiting", &mobile) == 1
    })
    .await;

    let approve = format!("/yunta decide approve-run --run {}", mobile.id.short_id());
    assert_eq!(server.comment(1, &approve).await, sent_to(&mobile));
    server.hold.opening.notified().await;
    server.hold.release.notify_one();
    until("the end of the run on the issue", || {
        comments_that("run finished", &mobile) == 1
    })
    .await;
    assert_eq!(comments_that("run finished", &shop), 0);
    server.stop().await;
}

/// A run can open its pull request in another repository than its issue's. The connector of each
/// repository tells its own, and a number of one is never used in the other, also when both have it.
/// Reached by: `crates/domain/src/ticket.rs`
#[tokio::test]
async fn a_run_is_told_on_its_issue_and_on_its_pull_request_in_another_repository() {
    let server = Server::start().await;
    server
        .forge
        .set_repository_url("https://github.com/acme/mobile");
    let mut connectors = Vec::new();
    for (reader, repository) in [
        ("app", Some("acme/app")),
        ("mobile", Some("acme/mobile")),
        ("none", None),
        ("other", Some("acme/other")),
    ] {
        let forge = forge_with(8);
        let config = GitHubBridgeConfig {
            reader_name: reader.into(),
            configured_repo: repository.map(Into::into),
            ..GitHubBridgeConfig::default()
        };
        let bridge = connect(&server.daemon_at, config, &forge).await;
        connectors.push((reader, forge, bridge));
    }
    let told = |words: &str| {
        let count = |forge: &Arc<InMemoryForge>| {
            let comments = forge.comments_for(8);
            comments.iter().filter(|said| said.contains(words)).count()
        };
        let counts = connectors
            .iter()
            .map(|(name, forge, _)| (*name, count(forge)));
        counts.collect::<Vec<_>>()
    };

    let run = server.run_of("ship", 8, "mobile").await;
    until("the issue told that the run waits", || {
        told("gate waiting") == [("app", 1), ("mobile", 0), ("none", 1), ("other", 0)]
    })
    .await;
    server.decide(&run, "approve-run").await;
    until("both told of the question about the pull request", || {
        told("gate waiting") == [("app", 2), ("mobile", 1), ("none", 2), ("other", 0)]
    })
    .await;
    let opened = server
        .daemon
        .engine()
        .get_run(&run.id)
        .unwrap()
        .pull_request;
    assert_eq!(opened.unwrap().url, "https://github.com/acme/mobile/pull/8");
    assert_eq!(
        told("Yunta opened pull request acme/mobile#8 for run"),
        [("app", 1), ("mobile", 0), ("none", 1), ("other", 0)]
    );
    server.decide(&run, "approve").await;
    until("both told of the end", || {
        told("run finished") == [("app", 1), ("mobile", 1), ("none", 1), ("other", 0)]
    })
    .await;
    for (_, _, bridge) in connectors {
        bridge.stop().await;
    }
    server.stop().await;
}
