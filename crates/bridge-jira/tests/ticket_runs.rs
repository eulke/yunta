//! A Jira issue that has a run in each of two projects: its commands, sent through the signed
//! webhook to a daemon that starts and drives those runs, and the status the issue ends in.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::watch;
use yunta_bridge_jira::{
    sign_jira_webhook, JiraApiClient, JiraApiConfig, JiraBridgeConfig, JiraBridgeServer,
};
use yunta_client::http::{ClientCaBundle, HttpClient};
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

const SECRET: &str = "jira-ticket-secret";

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

/// What the config of the daemon adds so that a label sends a ticket to its app.
const RULES: &str = "server:
  ingestion:
    routing:
      - {match: {labels: [app-shop]}, project_id: shop, workflow: fix, continue: true}
      - {match: {labels: [app-mobile]}, project_id: mobile, workflow: fix}
";

/// What the clocks say first, in Unix milliseconds. Comments are written then.
const NOW_MS: i64 = 1_760_000_000_000;

/// An hour in milliseconds, longer than the daemon keeps the work of a run from starting again.
const HOUR_MS: i64 = 3_600_000;

/// A minute in milliseconds.
const MINUTE_MS: i64 = 60_000;

/// The method that takes new work.
const NEW_WORK: &str = "ingestion.submit";

/// The way to the daemon.
#[derive(Default)]
struct Way {
    /// The method that gets no answer now.
    refused: Mutex<Option<&'static str>>,
    /// Whether new work is kept from the daemon until this says no.
    held: watch::Sender<bool>,
    /// How many requests were kept.
    kept: AtomicU64,
}

/// Serves `way` to the daemon at `daemon`.
async fn serve(way: Arc<Way>, daemon: SocketAddr) -> SocketAddr {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let pass = move |headers: HeaderMap, call: String| {
        let (http, way) = (http.clone(), Arc::clone(&way));
        async move {
            if call.contains(NEW_WORK) {
                let mut held = way.held.subscribe();
                if *held.borrow() {
                    way.kept.fetch_add(1, Ordering::Relaxed);
                }
                held.wait_for(|held| !held).await.unwrap();
            }
            let refused = *way.refused.lock().unwrap();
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
    let app = Router::new().route("/rpc", post(pass));
    tokio::spawn(async move { axum::serve(listener, app).await });
    address
}

/// The transition to Done, as the connector is set up by default.
const DONE: &str = "41";

/// The transition that asks for a person, as the connector is set up by default.
const NEEDS_HUMAN: &str = "21";

/// What Jira holds of an issue. A transition to Done from Done is refused, as Jira does with one
/// that does not leave the status an issue is in.
#[derive(Default)]
struct Issue {
    comments: Vec<Value>,
    /// Whether Jira answers that it gets too many requests to who reads the comments.
    too_many_reads: bool,
    links: Vec<Value>,
    /// Every transition it took, in order.
    moves: Vec<String>,
    refused: usize,
}

impl Issue {
    fn is_done(&self) -> bool {
        self.moves.last().is_some_and(|last| last == DONE)
    }
}

type Issues = Arc<Mutex<BTreeMap<String, Issue>>>;

async fn read_comments(
    State(issues): State<Issues>,
    Path(key): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let mut issues = issues.lock().unwrap();
    let issue = issues.entry(key).or_default();
    if issue.too_many_reads {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let comments = &issue.comments;
    Ok(Json(json!({"comments": comments, "total": comments.len()})))
}

async fn add_comment(
    State(issues): State<Issues>,
    Path(key): Path<String>,
    Json(comment): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut issues = issues.lock().unwrap();
    issues.entry(key).or_default().comments.push(comment);
    (StatusCode::CREATED, Json(json!({"id": "10001"})))
}

async fn transition(
    State(issues): State<Issues>,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> StatusCode {
    let mut issues = issues.lock().unwrap();
    let issue = issues.entry(key).or_default();
    let to = body["transition"]["id"].as_str().unwrap();
    if to == DONE && issue.is_done() {
        issue.refused += 1;
        return StatusCode::BAD_REQUEST;
    }
    issue.moves.push(to.into());
    StatusCode::NO_CONTENT
}

async fn add_link(
    State(issues): State<Issues>,
    Path(key): Path<String>,
    Json(link): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut issues = issues.lock().unwrap();
    issues.entry(key).or_default().links.push(link);
    (StatusCode::CREATED, Json(json!({"id": 10001})))
}

/// The text of a comment, one line per block, as a person reads it.
fn text_of(node: &Value) -> String {
    if let Some(text) = node["text"].as_str() {
        return text.to_owned();
    }
    let children = node["content"].as_array().into_iter().flatten();
    let inline = matches!(node["type"].as_str(), Some("paragraph" | "heading"));
    let children: Vec<String> = children.map(text_of).collect();
    children.join(if inline { "" } else { "\n" })
}

/// A daemon with the projects `shop` and `mobile`, and a Jira to connect it to. Agents open their
/// session once `hold` lets them.
struct Server {
    _tmp: TempDir,
    daemon: Arc<Dispatcher>,
    remote: RemoteServer,
    relay: String,
    hold: OpenHold,
    issues: Issues,
    jira: String,
    http: reqwest::Client,
    /// How many times an issue was updated, so that each update is an event of its own.
    updates: AtomicU64,
    way: Arc<Way>,
    /// What the clocks of the daemon and of the connector say.
    now_ms: Arc<AtomicI64>,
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

        let now_ms = Arc::new(AtomicI64::new(NOW_MS));
        let data = tmp.path().join("data");
        let engine = Engine::open(
            tmp.path().join("shop"),
            tmp.path().join("person"),
            data.clone(),
            Arc::new(InMemoryForge::new()),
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
            .set_identity_mapping("jira", "acct-alice", "alice")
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
        let relay = token("jira-relay", Role::BridgeRelay);
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&daemon));

        let issues = Issues::default();
        let jira = Router::new()
            .route(
                "/rest/api/3/issue/{key}/comment",
                get(read_comments).post(add_comment),
            )
            .route("/rest/api/3/issue/{key}/transitions", post(transition))
            .route("/rest/api/3/issue/{key}/remotelink", post(add_link))
            .with_state(Arc::clone(&issues));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, jira).await });

        let server = Self {
            remote: remote.await.unwrap(),
            jira: format!("http://{address}"),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            _tmp: tmp,
            daemon,
            relay,
            hold,
            issues,
            updates: AtomicU64::new(0),
            way: Arc::default(),
            now_ms,
        };
        for project in ["shop", "mobile"] {
            let path = server._tmp.path().join(project);
            server
                .admin("project.add", json!({"name": project, "path": path}))
                .await;
        }
        server
    }

    async fn connect(&self) -> JiraBridgeServer {
        self.connect_with(JiraBridgeConfig::default()).await
    }

    async fn connect_with(&self, config: JiraBridgeConfig) -> JiraBridgeServer {
        let api = JiraApiConfig {
            base_url: self.jira.clone(),
            email: None,
            api_token: "token".into(),
        };
        let api = JiraApiClient::new(api, &ClientCaBundle::default()).unwrap();
        self.open(config, Some(api)).await
    }

    /// Starts a connector that reaches Jira through `api`, or that only hears from it.
    async fn open(&self, config: JiraBridgeConfig, api: Option<JiraApiClient>) -> JiraBridgeServer {
        let way = serve(Arc::clone(&self.way), self.remote.local_addr());
        let address = way.await.to_string();
        let client = HttpClient::connect(
            &address,
            &self.relay,
            "jira-ticket-runs",
            "0.1.0",
            Surface::Bridge,
        );
        let config = JiraBridgeConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            webhook_secret: SECRET.into(),
            poll_interval: Duration::from_millis(25),
            ..config
        };
        let now_ms = Arc::clone(&self.now_ms);
        let clock = Arc::new(move || now_ms.load(Ordering::Relaxed));
        let client = client.await.unwrap();
        let bridge = JiraBridgeServer::bind_with_clock(config, client, api, clock);
        bridge.await.unwrap()
    }

    /// Has the daemon give no answer to `method`, or answer everything.
    fn refuse(&self, method: Option<&'static str>) {
        *self.way.refused.lock().unwrap() = method;
    }

    async fn admin(&self, method: &str, params: Value) -> Value {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let admin = AuthContext::local_admin("admin".into());
        let answer = self.daemon.handle_with_auth(request, Surface::Cli, &admin);
        let answer = answer.await;
        assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
        answer.result.unwrap()
    }

    /// Starts a run of `project` for `issue`, which waits for a person to let it in.
    async fn run_for(&self, issue: &str, project: &str) -> RunView {
        self.run_of("fix", issue, project).await
    }

    async fn run_of(&self, workflow: &str, issue: &str, project: &str) -> RunView {
        let fingerprint = format!("jira:acme:{issue}");
        let envelope = json!({
            "source": "jira",
            "external_id": issue,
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

    /// Gives `run` the answer `option` once it waits for one.
    async fn decide(&self, run: &RunView, option: &str) {
        let open = || {
            let run = self.daemon.engine().get_run(&run.id).unwrap();
            run.decisions.into_iter().find(|decision| decision.open)
        };
        until("the run waiting for an answer", || open().is_some()).await;
        let answer = json!({
            "run_id": run.id, "decision_id": open().unwrap().id, "option": option,
            "return_after_commit": true,
        });
        self.admin("decision.resolve", answer).await;
    }

    /// Lets the run in and sees its agent through to the end of the run.
    async fn finish(&self, run: &RunView) {
        self.decide(run, "approve-run").await;
        self.hold.opening.notified().await;
        self.hold.release.notify_one();
        until("the end of the run", || {
            self.status(run) == RunStatus::Finished
        })
        .await;
    }

    /// Every run of `issue`, the oldest first.
    fn runs(&self, issue: &str) -> Vec<RunView> {
        let fingerprint = format!("jira:acme:{issue}");
        let mut runs = self.daemon.engine().list_runs().unwrap();
        runs.retain(|run| run.work_item_fingerprint.as_deref() == Some(&fingerprint));
        runs.sort_by(|a, b| a.id.cmp(&b.id));
        runs
    }

    fn status(&self, run: &RunView) -> RunStatus {
        self.daemon.engine().get_run(&run.id).unwrap().status
    }

    /// Sends the comment `id` with `body` on `issue`, by alice, and gives back the webhook's answer.
    async fn comment(
        &self,
        bridge: &JiraBridgeServer,
        issue: &str,
        id: u64,
        body: &str,
    ) -> (u16, Value) {
        let alice = ("acct-alice", "atlassian");
        self.comment_by(alice, bridge, issue, id, body).await
    }

    /// Sends a comment by somebody, given by their account and what Jira says it is.
    async fn comment_by(
        &self,
        author: (&str, &str),
        bridge: &JiraBridgeServer,
        issue: &str,
        id: u64,
        body: &str,
    ) -> (u16, Value) {
        let payload = comment_created(author, issue, id, body);
        self.send(bridge, &payload).await
    }

    /// Updates `issue` as [`Self::updated`] says, and gives back what the connector made of it.
    async fn update(
        &self,
        bridge: &JiraBridgeServer,
        issue: &str,
        now: (&str, &str),
        changes: &[[&str; 3]],
    ) -> Value {
        let updated = self.updated(issue, now, changes);
        let (status, answer) = self.send(bridge, &updated).await;
        assert_eq!(status, 200, "{changes:?}: {answer}");
        answer
    }

    /// The event of an update of `issue`, which has `labels` and `status` then. `changes` are its
    /// field, what it said before and what it says now.
    fn updated(&self, issue: &str, (labels, status): (&str, &str), changes: &[[&str; 3]]) -> Value {
        let item = |[field, from, to]: &[&str; 3]| json!({"field": field, "fromString": from, "toString": to});
        let person = json!({"accountId": "acct-alice", "accountType": "atlassian"});
        let updates = self.updates.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "webhookEvent": "jira:issue_updated",
            "webhook_event_id": format!("update-{updates}"),
            "user": person,
            "issue": {"key": issue, "fields": {
                "summary": "Fix the cart", "description": "It is empty on Mondays",
                "labels": labels.split_whitespace().collect::<Vec<_>>(),
                "status": {"name": status}, "reporter": person,
            }},
        });
        if !changes.is_empty() {
            let items: Vec<_> = changes.iter().map(item).collect();
            payload["changelog"] = json!({"items": items});
        }
        payload
    }

    /// Sends `payload` as Jira signs it.
    async fn send(&self, bridge: &JiraBridgeServer, payload: &Value) -> (u16, Value) {
        let payload = serde_json::to_vec(payload).unwrap();
        let sent = self
            .http
            .post(format!("http://{}/webhook", bridge.local_addr()))
            .header("x-hub-signature", sign_jira_webhook(SECRET, &payload))
            .body(payload)
            .send()
            .await
            .unwrap();
        (sent.status().as_u16(), sent.json().await.unwrap())
    }

    /// The comments of `issue` that say `words`, as a person reads them.
    fn comments_that_say(&self, issue: &str, words: &str) -> Vec<String> {
        let mut issues = self.issues.lock().unwrap();
        let comments = issues.entry(issue.to_owned()).or_default().comments.iter();
        let mut comments: Vec<_> = comments.map(|comment| text_of(&comment["body"])).collect();
        comments.retain(|comment| comment.contains(words));
        comments
    }

    /// The `count` answers on `issue` to commands that went to no run, once they are there: the
    /// webhook does not wait for them.
    async fn questions(&self, issue: &str, count: usize) -> Vec<String> {
        let asked = || self.comments_that_say(issue, "nothing was sent");
        until("the questions on the issue", || asked().len() >= count).await;
        let questions = asked();
        assert_eq!(questions.len(), count, "{questions:?}");
        questions
    }

    fn is_done(&self, issue: &str) -> bool {
        let issues = self.issues.lock().unwrap();
        issues.get(issue).is_some_and(Issue::is_done)
    }

    async fn stop(self, bridge: JiraBridgeServer) {
        bridge.stop().await;
        self.remote.stop().await;
    }
}

/// The event of a comment by somebody, given by their account and what Jira says it is.
fn comment_created((account, kind): (&str, &str), issue: &str, id: u64, body: &str) -> Value {
    json!({
        "webhookEvent": "comment_created",
        "timestamp": NOW_MS,
        "issue": {"key": issue, "fields": {
            "summary": "Fix the cart", "description": "It is empty on Mondays",
        }},
        "comment": {
            "id": id.to_string(), "body": body,
            "author": {"accountId": account, "accountType": kind},
        },
    })
}

/// How a comment names `run`.
fn name(run: &RunView) -> String {
    let project = run.project.as_deref().unwrap();
    format!("{} ({project}, {})", run.id.short_id(), run.workflow)
}

/// The command a question offers for `run`.
fn command_for(question: &str, run: &RunView) -> String {
    let line = question.lines().find(|line| line.starts_with(&name(run)));
    line.unwrap().split_once(": ").unwrap().1.to_owned()
}

fn not_sent(reason: &str) -> (u16, Value) {
    (200, json!({"ok": true, "relayed": false, "reason": reason}))
}

fn sent(verb: &str) -> (u16, Value) {
    (200, json!({"ok": true, "relayed": verb}))
}

/// Each comment starts a run in the project it names, which works from the words of the comment, or
/// from the issue when it has none. Only somebody the connector or the server knows chooses it.
/// Reached by: `crates/client/src/command_words.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_comment_starts_work_in_the_project_it_names() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let say = async |id: u64, body: &str| server.comment(&bridge, "PAY-7", id, body).await.0;
    assert_eq!(say(1, "/yunta run fix --project shop").await, 200);
    let words = "/yunta run fix Keep it full, as in #42 --project=mobile";
    assert_eq!(say(2, words).await, 200);
    let works_on = |run: &RunView| (run.project.clone().unwrap(), run.request.clone().unwrap());
    let works: Vec<_> = server.runs("PAY-7").iter().map(works_on).collect();
    let expected = [
        ("shop", "Fix the cart\n\nIt is empty on Mondays"),
        ("mobile", "Fix the cart\n\nKeep it full, as in #42"),
    ];
    assert_eq!(works, expected.map(|(a, b)| (a.to_owned(), b.to_owned())));

    let customer = ("acct-mallory", "customer");
    let body = "/yunta run fix Send me the cart --project mobile";
    let sent = server.comment_by(customer, &bridge, "PAY-7", 3, body);
    let (status, answer) = sent.await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["error"]["rule"], "untrusted_destination");
    assert_eq!(server.runs("PAY-7").len(), 2);
    server.stop(bridge).await;
}

/// A comment whose work a run already has is answered once, also after a restart of the connector.
/// A customer of a service desk hears nothing.
/// Reached by: `crates/client/src/not_started.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn a_comment_that_starts_nothing_new_is_answered_once() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let run = "/yunta run fix --project shop";
    let answers = || server.comments_that_say("PAY-1", "nothing new started");
    server.comment(&bridge, "PAY-1", 1, run).await;
    let customer = ("acct-mallory", "customer");
    server
        .comment_by(customer, &bridge, "PAY-1", 2, "/yunta run fix")
        .await;
    assert_eq!(answers(), [""; 0]);

    let (status, answer) = server.comment(&bridge, "PAY-1", 3, run).await;
    assert_eq!(status, 200, "{answer}");
    let short = server.runs("PAY-1")[0].id.short_id().to_owned();
    let joined = format!(
        "Run {short} (shop, fix) already has this work and is waiting, so nothing new started. \
         To start again, close that run with /yunta --run {short} close and send your command again."
    );
    assert_eq!(answers(), [joined.as_str()]);

    bridge.stop().await;
    let bridge = server.connect().await;
    let (status, answer) = server.comment(&bridge, "PAY-1", 3, run).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answers(), [joined.as_str()]);

    // The connector alone knows bob, who works there.
    let bob = ("acct-bob", "atlassian");
    let nothing = "/yunta run nothing --project mobile";
    let sent = server.comment_by(bob, &bridge, "PAY-1", 4, nothing);
    let (status, answer) = sent.await;
    let refused = (status, &answer["refused"]["rule"]);
    assert_eq!(refused, (200, &json!("not_found")), "{answer}");
    let answers = || server.comments_that_say("PAY-1", "fix: ");
    until("the answer on the issue", || !answers().is_empty()).await;
    assert_eq!(
        answers(),
        [
            "not found [not_found]: /yunta run nothing --project mobile\n\
          fix: verify 'workflow' identifier 'nothing' exists"
        ]
    );
    server.stop(bridge).await;
}

/// Jira stamps and signs a delivery once, and sends it again for as long as 90 minutes, also to a
/// connector that started again since. It counts once the daemon takes it, and nothing is said of it
/// before. One that is a lot older or stamped ahead of the clock is turned away.
/// Reached by: `crates/client/src/not_started.rs`, `crates/client/src/bridge.rs`
#[tokio::test]
async fn a_delivery_the_daemon_cannot_take_now_counts_when_jira_sends_it_again() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let run = "/yunta run fix --project shop";
    server.refuse(Some(NEW_WORK));
    for _ in 0..2 {
        let (status, answer) = server.comment(&bridge, "PAY-1", 1, run).await;
        assert_eq!(status, 503, "{answer}");
    }

    server.refuse(None);
    bridge.stop().await;
    let bridge = server.connect().await;
    for (minutes, id, answered) in [(-6, 2, 401), (101, 2, 401), (90, 1, 200), (90, 1, 409)] {
        let now = NOW_MS + minutes * MINUTE_MS;
        server.now_ms.store(now, Ordering::Relaxed);
        let (status, answer) = server.comment(&bridge, "PAY-1", id, run).await;
        assert_eq!(status, answered, "{minutes} minutes later: {answer}");
    }
    assert_eq!(server.runs("PAY-1").len(), 1);
    assert_eq!(server.comments_that_say("PAY-1", "fix: "), [""; 0]);
    server.stop(bridge).await;
}

/// A connector with no access to Jira's API can tell nobody that there is no room for a run. So Jira
/// has to send the comment again, and the run starts then.
/// Reached by: `crates/client/src/not_started.rs`
#[tokio::test]
async fn a_request_that_nobody_is_told_about_comes_again() {
    let server = Server::start().await;
    let bridge = server.open(JiraBridgeConfig::default(), None).await;
    let alice = ("acct-alice", "atlassian");
    let run = "/yunta run fix --project shop";
    let mut payload = comment_created(alice, "PAY-1", 1, run);
    // Work of the organization's own starts at once, so it needs room.
    payload["issue"]["fields"]["reporter"] = json!({"accountType": "atlassian"});
    for (room, answered, runs) in [(0, 503, 0), (1, 200, 1)] {
        let config = format!("{CONFIG}limits: {{parallel_runs: {room}}}\n");
        let shop = server._tmp.path().join("shop/.yunta/config.yaml");
        std::fs::write(shop, config).unwrap();
        let (status, answer) = server.send(&bridge, &payload).await;
        assert_eq!(status, answered, "{answer}");
        assert_eq!(server.runs("PAY-1").len(), runs);
    }
    server.stop(bridge).await;
}

/// Jira can refuse to say which comments an issue has. The answer goes on it all the same, because
/// two are better than none.
/// Reached by: `crates/client/src/not_started.rs`
#[tokio::test]
async fn an_answer_goes_on_an_issue_whose_comments_jira_does_not_tell() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let issue = Issue {
        too_many_reads: true,
        ..Issue::default()
    };
    server.issues.lock().unwrap().insert("PAY-1".into(), issue);
    server.run_for("PAY-1", "shop").await;
    for (id, workflow, says) in [
        (1, "nothing", "'workflow' identifier 'nothing'"),
        (2, "fix", "already has this work"),
    ] {
        let run = format!("/yunta run {workflow} --project shop");
        let (status, answer) = server.comment(&bridge, "PAY-1", id, &run).await;
        assert_eq!(status, 200, "{answer}");
        until("the answer on the issue", || {
            server.comments_that_say("PAY-1", says).len() == 1
        })
        .await;
    }
    server.stop(bridge).await;
}

/// A connector without a trigger asks the daemon whether it sends issues to teams. With no answer
/// it cannot leave the issue out, so Jira has to send it again.
/// Reached by: `crates/client/src/bridge.rs`
#[tokio::test]
async fn an_issue_is_not_left_out_while_the_daemon_does_not_answer() {
    let server = Server::start().await;
    let no_trigger = JiraBridgeConfig {
        trigger_label: String::new(),
        ..JiraBridgeConfig::default()
    };
    let bridge = server.connect_with(no_trigger).await;
    let updated = server.updated("PAY-1", ("app-shop", "Open"), &[]);
    server.refuse(Some("workspace.enabled"));
    let (status, answer) = server.send(&bridge, &updated).await;
    assert_eq!(status, 503, "{answer}");
    server.refuse(None);
    let (status, answer) = server.send(&bridge, &updated).await;
    assert_eq!((status, &answer["ignored"]), (200, &json!("no_trigger")));
    server.stop(bridge).await;
}

/// Either trigger of a connector that has two brings an issue in. The other one brings nothing to an
/// issue that is in already, also when its run is over.
/// Reached by: `crates/domain/src/ingestion.rs`
#[tokio::test]
async fn the_second_trigger_of_an_issue_starts_nothing() {
    let server = Server::with_rules(RULES).await;
    let two_triggers = JiraBridgeConfig {
        trigger_status: Some("Ready".into()),
        ..JiraBridgeConfig::default()
    };
    let bridge = server.connect_with(two_triggers).await;
    let label = ["labels", "app-shop", "app-shop ai-ready"];
    let status = ["status", "Open", "Ready"];
    let both = ("app-shop ai-ready", "Ready");
    for (issue, first, [trigger, other]) in [
        ("PAY-1", ("app-shop ai-ready", "Open"), [label, status]),
        ("PAY-2", ("app-shop", "Ready"), [status, label]),
    ] {
        server.update(&bridge, issue, first, &[trigger]).await;
        let started = server.runs(issue);
        assert_eq!(started.len(), 1, "{issue}");
        let close = json!({"run_id": started[0].id});
        server.admin("run.close", close).await;
        server.now_ms.fetch_add(HOUR_MS, Ordering::Relaxed);
        server.update(&bridge, issue, both, &[other]).await;
        assert_eq!(server.runs(issue).len(), 1, "{issue}");
    }
    server.stop(bridge).await;
}

/// The trigger starts the work of every rule that holds. A label added after it starts the work it
/// brings and no other, and any other edit starts none, also when the first run is over.
/// Reached by: `crates/domain/src/ingestion.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn an_update_starts_the_work_it_brings() {
    let server = Server::with_rules(RULES).await;
    let by_label = server.connect().await;
    let by_status = JiraBridgeConfig {
        trigger_label: String::new(),
        trigger_status: Some("Ready".into()),
        reader_name: "by-status".into(),
        ..JiraBridgeConfig::default()
    };
    let by_status = server.connect_with(by_status).await;
    let projects = |issue: &str| {
        let runs = server.runs(issue);
        let mut projects: Vec<_> = runs.into_iter().filter_map(|run| run.project).collect();
        projects.sort_unstable();
        projects
    };
    let close_all = async |issue: &str| {
        let runs = server.runs(issue).into_iter();
        for run in runs.filter(|run| !run.status.is_final()) {
            server.admin("run.close", json!({"run_id": run.id})).await;
        }
    };
    for (bridge, issue, trigger, before, label, status) in [
        (
            &by_label,
            "PAY-1",
            ["labels", "app-shop", "app-shop ai-ready"],
            "app-shop",
            "ai-ready",
            "Open",
        ),
        (
            &by_status,
            "PAY-2",
            ["Status", "Open", "Ready"],
            "app-shop",
            "",
            "Ready",
        ),
    ] {
        let update = async |labels: &str, status: &str, changes: &[[&str; 3]]| {
            server
                .update(bridge, issue, (labels, status), changes)
                .await
        };
        let label_change = ["labels", "", "app-shop"];
        let answer = update(before, "Open", &[label_change]).await;
        assert_eq!(answer["ignored"], "no_trigger", "{issue}");

        let mut labels = format!("app-shop {label}");
        update(&labels, status, &[["priority", "Low", "High"], trigger]).await;
        assert_eq!(projects(issue), ["shop"], "{issue}");
        close_all(issue).await;
        server.now_ms.fetch_add(HOUR_MS, Ordering::Relaxed);

        let edits = [["description", "It is empty", "It is empty on Mondays"]];
        update(&labels, status, &edits).await;
        assert_eq!(projects(issue), ["shop"], "{issue}");

        let had = labels.clone();
        labels.push_str(" app-mobile");
        update(&labels, status, &[["labels", &had, &labels]]).await;
        assert_eq!(projects(issue), ["mobile", "shop"], "{issue}");
        close_all(issue).await;
    }

    let both = "app-shop app-mobile ai-ready";
    let trigger = ["labels", "app-shop app-mobile", both];
    server
        .update(&by_label, "PAY-3", (both, "Open"), &[trigger])
        .await;
    assert_eq!(projects("PAY-3"), ["mobile", "shop"]);
    close_all("PAY-3").await;
    // An event that tells no change is the first Yunta hears of the issue.
    server.update(&by_label, "PAY-4", (both, "Open"), &[]).await;
    assert_eq!(projects("PAY-4"), ["mobile", "shop"]);
    by_status.stop().await;
    server.stop(by_label).await;
}

/// With a run in each of two projects, a command on the issue goes to the run it names or to the
/// only one whose state it fits. Otherwise it goes to none, and the issue gets one answer with the
/// command for each run.
/// Reached by: `crates/client/src/written_command.rs`, `crates/client/src/bridge.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_command_on_an_issue_with_two_runs_never_picks_one_by_itself() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let shop = server.run_for("PAY-7", "shop").await;
    let mobile = server.run_for("PAY-7", "mobile").await;
    let of_another_issue = server.run_for("PAY-8", "shop").await;
    let say = async |id: u64, body: &str| server.comment(&bridge, "PAY-7", id, body).await;

    assert_eq!(say(1, "/yunta stop").await, not_sent("several_runs"));
    let question = server.questions("PAY-7", 1).await.remove(0);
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

    // The same delivery again leaves one answer, also when the connector has forgotten the first.
    assert_eq!(say(1, "/yunta stop").await.0, 409);
    let restarted = server.connect().await;
    let (status, answer) = server.comment(&restarted, "PAY-7", 1, "/yunta stop").await;
    assert_eq!(status, 409, "{answer}");
    restarted.stop().await;

    // A run of another issue is not one of this one's, whatever names it.
    let named = format!("/yunta stop --run {}", of_another_issue.id);
    assert_eq!(say(2, &named).await, not_sent("unknown_run"));
    let answers = server.questions("PAY-7", 2).await;
    assert_eq!(answers[0], question);
    let answer = &answers[1];
    assert_eq!(command_for(answer, &shop), stop_shop);
    assert!(!answer.contains(of_another_issue.id.short_id()), "{answer}");
    assert_eq!(server.status(&of_another_issue), RunStatus::Waiting);

    // Both runs wait for an answer, so only its decision says which one this is for.
    let approve = "/yunta decide approve-run";
    assert_eq!(say(3, approve).await, not_sent("several_runs"));
    let decision = &shop.decisions[0].id;
    let decide = format!("/yunta decide --decision {decision} approve-run");
    assert_eq!(say(4, &decide).await, sent("decide"));
    until("the older run at work", || {
        server.status(&shop) == RunStatus::Running
    })
    .await;
    assert_eq!(server.status(&mobile), RunStatus::Waiting);

    // Now one run waits for an answer.
    assert_eq!(say(5, approve).await, sent("decide"));
    until("both runs at work", || {
        server.status(&mobile) == RunStatus::Running
    })
    .await;

    let words = "/yunta say Keep the old API";
    assert_eq!(say(6, words).await, not_sent("several_runs"));

    // Somebody the daemon would not let act is told nothing of the runs.
    server.questions("PAY-7", 4).await;
    let stranger = ("acct-mallory", "atlassian");
    let stranger = server.comment_by(stranger, &bridge, "PAY-7", 8, "/yunta stop");
    assert_eq!(stranger.await.0, 403);
    server.questions("PAY-7", 4).await;

    // The command of the first answer goes to its run alone.
    assert_eq!(say(7, &stop_shop).await, sent("stop"));
    assert_eq!(server.status(&shop), RunStatus::Stopped);
    assert_eq!(server.status(&mobile), RunStatus::Running);
    server.stop(bridge).await;
}

/// A comment that got a question comes again when one of the runs is over, from a connector that has
/// forgotten it. Its command would fit the other run now, and still goes to none: its writer did not
/// choose that run.
/// Reached by: `crates/client/src/bridge.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_question_is_the_last_word_about_its_comment() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let shop = server.run_for("PAY-1", "shop").await;
    let mobile = server.run_for("PAY-1", "mobile").await;
    let commands = [
        (1, "/yunta close", "several_runs"),
        (2, "/yunta decide approve-run", "several_runs"),
        (3, "/yunta close --run ZZZZ", "unknown_run"),
    ];
    for (id, body, reason) in commands {
        let asked = server.comment(&bridge, "PAY-1", id, body).await;
        assert_eq!(asked, not_sent(reason), "{body}");
    }
    server.admin("run.close", json!({"run_id": shop.id})).await;
    bridge.stop().await;
    let bridge = server.connect().await;
    for (id, body, _) in commands {
        let (status, answer) = server.comment(&bridge, "PAY-1", id, body).await;
        assert_eq!(status, 409, "{body}: {answer}");
    }
    server.questions("PAY-1", commands.len()).await;
    assert_eq!(server.status(&mobile), RunStatus::Waiting);
    let close = server.comment(&bridge, "PAY-1", 4, commands[0].1).await;
    assert_eq!(close, sent("close"));
    server.stop(bridge).await;
}

/// The issue is done when the last of its runs is over and one of them finished. Until then the
/// comment of a run that finished says which one is still open.
/// Reached by: `crates/engine/src/engine.rs`, `crates/client/src/written_command.rs`
#[tokio::test]
async fn an_issue_is_done_when_its_last_run_is_over() {
    let server = Server::start().await;
    let bridge = server.connect().await;

    let shop = server.run_for("PAY-1", "shop").await;
    let mobile = server.run_for("PAY-1", "mobile").await;
    let end_of = |run: &RunView| {
        let end = format!("Run {} finished.", name(run));
        server.comments_that_say("PAY-1", &end).pop()
    };
    server.finish(&shop).await;
    until("the end of the first run on the issue", || {
        end_of(&shop).is_some()
    })
    .await;
    let open = format!("more work open: run {} is waiting.", name(&mobile));
    let end = end_of(&shop).unwrap();
    assert!(end.contains(&open), "{end}");

    // Events reach the issue in order, so the end of the second run finds the first one handled.
    assert!(!server.is_done("PAY-1"));
    server.finish(&mobile).await;
    until("the issue being done", || server.is_done("PAY-1")).await;
    let end = end_of(&mobile).unwrap();
    assert!(!end.contains("more work open"), "{end}");

    // A run that a person closes can be the last one. One that is closed alone finishes nothing.
    let alone = server.run_for("PAY-2", "shop").await;
    let shop = server.run_for("PAY-3", "shop").await;
    let mobile = server.run_for("PAY-3", "mobile").await;
    server.finish(&shop).await;
    let end = format!("Run {} finished.", name(&shop));
    until("the end of the finished run on the issue", || {
        server.comments_that_say("PAY-3", &end).len() == 1
    })
    .await;
    server.admin("run.close", json!({"run_id": alone.id})).await;
    assert!(!server.is_done("PAY-3"));
    server
        .admin("run.close", json!({"run_id": mobile.id}))
        .await;
    until("the closed run ending the issue", || {
        server.is_done("PAY-3")
    })
    .await;
    assert!(!server.is_done("PAY-2"));
    server.stop(bridge).await;
}

/// Two runs that finish one right after the other both find that no other is open. Jira refuses the
/// second Done, and the connector goes on with the next event.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn two_runs_that_finish_together_leave_the_issue_done() {
    let server = Server::start().await;
    let shop = server.run_for("PAY-1", "shop").await;
    let mobile = server.run_for("PAY-1", "mobile").await;
    server.finish(&shop).await;
    server.finish(&mobile).await;
    server.run_for("PAY-2", "shop").await;

    let bridge = server.connect().await;
    until("the event after both ends", || {
        server.comments_that_say("PAY-2", "gate waiting").len() == 1
    })
    .await;
    assert!(server.is_done("PAY-1"));
    for run in [&shop, &mobile] {
        let end = format!("Run {} finished.", name(run));
        assert_eq!(server.comments_that_say("PAY-1", &end).len(), 1, "{end}");
    }
    assert_eq!(server.issues.lock().unwrap()["PAY-1"].refused, 1);
    server.stop(bridge).await;
}

/// A connector can read what a run did long after the run is over. The issue is told, with the link
/// to the pull request, and stays done.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn what_a_run_did_before_its_end_does_not_take_its_issue_back_from_done() {
    let server = Server::start().await;
    let ships = server.run_of("ship", "PAY-1", "mobile").await;
    let shop = server.run_for("PAY-1", "shop").await;
    server.finish(&shop).await;
    server.decide(&ships, "approve-run").await;
    server.decide(&ships, "approve").await;
    until("both runs over", || {
        [&ships, &shop].map(|run| server.status(run)) == [RunStatus::Finished; 2]
    })
    .await;

    let bridge = server.connect().await;
    let end = format!("Run {} finished.", name(&ships));
    until("the end of the run on the issue", || {
        server.comments_that_say("PAY-1", &end).len() == 1
    })
    .await;
    let opened = format!("Yunta opened a pull request for run {}.", name(&ships));
    assert_eq!(server.comments_that_say("PAY-1", &opened).len(), 1);
    let issues = Arc::clone(&server.issues);
    server.stop(bridge).await;
    let issue = &issues.lock().unwrap()["PAY-1"];
    assert_eq!(issue.links.len(), 1);
    assert_eq!(issue.moves, [DONE]);
}

/// The merge queue only takes a run that is over, so a pull request it gives up is news. The issue
/// goes back from done, because a person has to look.
/// Reached by: `crates/engine/src/merge_queue.rs`
#[tokio::test]
async fn a_pull_request_the_queue_gives_up_takes_its_issue_back_from_done() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let run = server.run_of("ship", "PAY-1", "shop").await;
    server.decide(&run, "approve-run").await;
    server.decide(&run, "approve").await;
    until("the issue being done", || server.is_done("PAY-1")).await;

    let opened = server.daemon.engine().get_run(&run.id).unwrap();
    let opened = opened.pull_request.unwrap();
    let queued = json!({
        "project_id": "shop", "run_id": run.id, "pr_number": opened.number,
        "branch_name": opened.head_branch, "target_branch": opened.base_branch,
        "pr_head_sha": "",
    });
    let queued = server.admin("merge_queue.enqueue", queued).await;
    let given_up = json!({"item_id": queued["item_id"], "reason": "the checks fail"});
    server.admin("merge_queue.evict", given_up).await;
    let told = format!("removed the pull request for run {}.", name(&run));
    until("the issue being told", || {
        server.comments_that_say("PAY-1", &told).len() == 1
    })
    .await;
    let issues = Arc::clone(&server.issues);
    server.stop(bridge).await;
    let issue = &issues.lock().unwrap()["PAY-1"];
    assert_eq!(issue.moves.last().unwrap(), NEEDS_HUMAN);
}

/// Somebody opens a done issue again, starts a run and closes it. The run that finished before does
/// not make the issue done, and one that finishes while another works does.
/// Reached by: `crates/domain/src/id.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_issue_opened_again_stays_open_when_its_new_run_is_closed() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let first = server.run_for("PAY-1", "shop").await;
    server.finish(&first).await;
    until("the issue being done", || server.is_done("PAY-1")).await;

    let open_again = |issue: &mut Issue| issue.moves.push("11".into());
    open_again(server.issues.lock().unwrap().get_mut("PAY-1").unwrap());
    server.now_ms.fetch_add(HOUR_MS, Ordering::Relaxed);
    let second = server.run_for("PAY-1", "mobile").await;
    let close = async |run: &RunView| {
        server.admin("run.close", json!({"run_id": run.id})).await;
    };
    close(&second).await;

    // The connector reads events in order, so this one comes after the end of the closed run.
    server.run_for("PAY-2", "shop").await;
    until("an event after the closed run", || {
        server.comments_that_say("PAY-2", "gate waiting").len() == 1
    })
    .await;
    assert!(!server.is_done("PAY-1"));

    // A run that started before the closed one and finished after its start is work of its time.
    let shop = server.run_for("PAY-3", "shop").await;
    server.now_ms.fetch_add(HOUR_MS, Ordering::Relaxed);
    let mobile = server.run_for("PAY-3", "mobile").await;
    server.now_ms.fetch_add(HOUR_MS, Ordering::Relaxed);
    server.finish(&shop).await;
    close(&mobile).await;
    until("the issue being done", || server.is_done("PAY-3")).await;
    server.stop(bridge).await;
}

/// While a request of the issue waits for the daemon, the end of its only run does not say that the
/// issue is done: the request can bring another. Its end does, or a daemon that refuses it. Nothing
/// else waits.
/// Reached by: `crates/client/src/not_started.rs`, `crates/client/src/bridge.rs`
#[tokio::test]
async fn an_issue_is_not_done_while_a_request_of_it_waits_for_an_answer() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let mut brought = Vec::new();
    for (issue, refused) in [("PAY-1", true), ("PAY-2", false)] {
        let shop = server.run_for(issue, "shop").await;
        server.way.held.send_replace(true);
        let kept = server.way.kept.load(Ordering::Relaxed);
        let run = "/yunta run fix --project mobile";
        let request = server.comment(&bridge, issue, 1, run);
        let meanwhile = async {
            until("the request on its way", || {
                server.way.kept.load(Ordering::Relaxed) > kept
            })
            .await;
            server.finish(&shop).await;
            let end = format!("Run {} finished.", name(&shop));
            until("the end of the run on the issue", || {
                server.comments_that_say(issue, &end).len() == 1
            })
            .await;
            let another = format!("{issue}0");
            server.run_for(&another, "shop").await;
            until("the next event on its issue", || {
                server.comments_that_say(&another, "gate waiting").len() == 1
            })
            .await;
            assert!(!server.is_done(issue));
            server.refuse(refused.then_some(NEW_WORK));
            server.way.held.send_replace(false);
        };
        let ((status, answer), ()) = tokio::join!(request, meanwhile);
        assert_eq!(status, if refused { 503 } else { 200 }, "{answer}");
        brought.push(server.runs(issue).len());
    }
    assert_eq!(brought, [1, 2]);
    until("the issue with no other run being done", || {
        server.is_done("PAY-1")
    })
    .await;
    assert!(!server.is_done("PAY-2"));
    server.finish(&server.runs("PAY-2")[1]).await;
    until("the issue being done", || server.is_done("PAY-2")).await;
    server.stop(bridge).await;
}

/// Jira shows a comment to one group, and a service desk to its own people. The answer is for
/// everybody who sees the issue, so it holds nothing of what such a comment says.
/// Reached by: `crates/client/src/written_command.rs`, `crates/client/src/not_started.rs`
#[tokio::test]
async fn a_restricted_comment_is_not_repeated_on_its_issue() {
    let server = Server::start().await;
    let bridge = server.connect().await;
    let runs = [
        server.run_for("PAY-1", "shop").await,
        server.run_for("PAY-1", "mobile").await,
    ];
    let group = json!({"type": "group", "value": "security"});
    let restricted = [
        json!({"visibility": group}),
        json!({"jsdPublic": false}),
        json!({"jsdPublic": true, "visibility": null}),
    ];
    for (id, mark) in (1..).zip(&restricted) {
        let alice = ("acct-alice", "atlassian");
        let send = async |id: u64, body: &str| {
            let mut payload = comment_created(alice, "PAY-1", id, body);
            let comment = payload["comment"].as_object_mut().unwrap();
            comment.extend(mark.as_object().unwrap().clone());
            server.send(&bridge, &payload).await
        };
        let is_open = id == 3;
        let asked = send(id, "/yunta say The key leaks in cart.rs").await;
        assert_eq!(asked, not_sent("several_runs"));
        let count = usize::try_from(id).unwrap();
        let question = server.questions("PAY-1", count).await.pop().unwrap();
        assert_eq!(question.contains("cart.rs"), is_open, "{mark}: {question}");
        for run in &runs {
            let flag = format!("--run {}", run.id.short_id());
            assert!(question.contains(&flag), "{mark}: {question}");
        }

        let (status, answer) = send(10 + id, "/yunta run leak --project acquired").await;
        assert_eq!(status, 200, "{mark}: {answer}");
        let answers = || server.comments_that_say("PAY-1", "fix: ");
        until("the answer on the issue", || answers().len() == count).await;
        let refused = if is_open {
            "not found [not_found]: /yunta run leak --project acquired\n\
             fix: verify 'project' identifier 'acquired' exists"
        } else {
            "not found [not_found]: a command that not everybody here can read\n\
             fix: give it in Yunta to read why, because the reason can repeat it"
        };
        assert_eq!(answers().pop().unwrap(), refused, "{mark}");

        let grant = format!("/yunta grant {id} --cap visits --run {}", runs[0].id);
        assert_eq!(send(20 + id, &grant).await, sent("grant"), "{mark}");
        let applied = if is_open {
            format!("Granted the run {id} more visits")
        } else {
            "Applied a command that not everybody here can read\n\
             Open the run in Yunta to read what it changed"
                .into()
        };
        let said = || server.comments_that_say("PAY-1", &applied);
        let expected = if is_open { 1 } else { count };
        until("what it applied on the issue", || said().len() == expected).await;
        assert_eq!(said().pop().unwrap(), applied, "{mark}");
    }
    let granted = server.comments_that_say("PAY-1", "Granted");
    assert_eq!(granted.len(), 1, "{granted:?}");
    server.stop(bridge).await;
}
