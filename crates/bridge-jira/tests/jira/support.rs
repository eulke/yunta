//! What the tests share: a Jira that signs its events and takes what the bridge writes, projects, and
//! a server with one of them.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::{Path as Of, State};
use axum::http::StatusCode;
use axum::routing::{get, post, MethodRouter};
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge::{Bridge, DefaultPlace, RunningBridge};
use yunta_bridge_jira::{
    description, sign_jira_jwt, sign_jira_webhook, start, JiraApiClient, JiraApiConfig,
    JiraBridgeConfig, JiraJwtClaims, JiraTransitions,
};
use yunta_domain::bridges::AccountLink;
use yunta_domain::event::{Event, EventBody};
use yunta_domain::id::{BridgeName, RunId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{EventsSinceParams, Role, TokenCreateParams, TokenPurpose};
use yunta_protocol::views::RunView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::outbox::Readers;
use yunta_testkit::agent_double::ProtocolTestProvider;
use yunta_testkit::parity::until;

/// What Jira signs its events and its tokens with.
pub const SECRET: &str = "jira-secret";

/// The transition to Done.
pub const DONE: &str = "41";

/// The transition that asks for a person.
pub const NEEDS_HUMAN: &str = "21";

/// How long a test waits for an answer or a comment before it fails. Each comes in well under a
/// second, so only one that never comes reaches it on a loaded machine.
const WAIT_BOUND: Duration = Duration::from_secs(30);

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// Somebody in Jira: their account, and what Jira says it is.
pub type Who = (&'static str, &'static str);

/// Somebody who works there and is linked to a person of Yunta.
pub const BOB: Who = ("acct-bob", "atlassian");

/// Somebody from outside.
pub const CUSTOMER: Who = ("acct-mallory", "customer");

/// Who Yunta knows [`BOB`] as.
pub const BOB_IN_YUNTA: &str = "oidc:bob@acme.test";

/// What Jira holds of an issue. A transition to Done from Done is refused, as Jira does with one
/// that does not leave the status an issue is in.
#[derive(Default)]
pub struct Issue {
    pub comments: Vec<Value>,
    /// Whether Jira answers that it gets too many requests to who reads the comments.
    pub too_many_reads: bool,
    pub links: Vec<Value>,
    /// Every transition it took, in order.
    pub moves: Vec<String>,
    /// The transition that the account of the bridge may not do.
    pub denied: Option<&'static str>,
    pub refused: usize,
}

impl Issue {
    pub fn is_done(&self) -> bool {
        self.moves.last().is_some_and(|last| last == DONE)
    }

    /// The comments that say `words`, as a person reads them.
    pub fn comments_that_say(&self, words: &str) -> Vec<String> {
        let comments = self
            .comments
            .iter()
            .map(|comment| text_of(&comment["body"]));
        comments.filter(|text| text.contains(words)).collect()
    }
}

pub type Issues = Arc<Mutex<BTreeMap<String, Issue>>>;

async fn read_comments(
    State(issues): State<Issues>,
    Of(key): Of<String>,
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
    Of(key): Of<String>,
    Json(comment): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut issues = issues.lock().unwrap();
    issues.entry(key).or_default().comments.push(comment);
    (StatusCode::CREATED, Json(json!({"id": "10001"})))
}

async fn transition(
    State(issues): State<Issues>,
    Of(key): Of<String>,
    Json(body): Json<Value>,
) -> StatusCode {
    let mut issues = issues.lock().unwrap();
    let issue = issues.entry(key).or_default();
    let to = body["transition"]["id"].as_str().unwrap();
    if issue.denied == Some(to) || (to == DONE && issue.is_done()) {
        issue.refused += 1;
        return StatusCode::BAD_REQUEST;
    }
    issue.moves.push(to.into());
    StatusCode::NO_CONTENT
}

async fn add_link(
    State(issues): State<Issues>,
    Of(key): Of<String>,
    Json(link): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut issues = issues.lock().unwrap();
    issues.entry(key).or_default().links.push(link);
    (StatusCode::CREATED, Json(json!({"id": 10001})))
}

/// The text of a comment, one line per block, as a person reads it.
pub fn text_of(node: &Value) -> String {
    if let Some(text) = node["text"].as_str() {
        return text.to_owned();
    }
    let children = node["content"].as_array().into_iter().flatten();
    let inline = matches!(node["type"].as_str(), Some("paragraph" | "heading"));
    let children: Vec<String> = children.map(text_of).collect();
    children.join(if inline { "" } else { "\n" })
}

/// A site of Jira.
pub struct Jira {
    http: reqwest::Client,
    address: String,
    issues: Issues,
}

impl Jira {
    pub async fn start() -> Self {
        Self::taking_comments_with(get(read_comments).post(add_comment)).await
    }

    /// A Jira that answers what is asked of its comments with `comments`.
    pub async fn taking_comments_with(comments: MethodRouter<Issues>) -> Self {
        let issues = Issues::default();
        let of_issue = |what: &str| format!("/rest/api/3/issue/{{key}}/{what}");
        let site = Router::new()
            .route(&of_issue("comment"), comments)
            .route(&of_issue("transitions"), post(transition))
            .route(&of_issue("remotelink"), post(add_link))
            .with_state(Arc::clone(&issues));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, site).await });
        Self {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            address,
            issues,
        }
    }

    /// What the bridge writes there with.
    pub fn api(&self) -> JiraApiClient {
        let config = JiraApiConfig {
            base_url: self.address.clone(),
            email: Some("bot@acme.test".into()),
            api_token: "token".into(),
        };
        JiraApiClient::new(config, reqwest::Client::builder().no_proxy()).unwrap()
    }

    /// Does `what` with `issue`, which has nothing yet when Jira was told nothing of it.
    pub fn issue<T>(&self, issue: &str, what: impl FnOnce(&mut Issue) -> T) -> T {
        let mut issues: MutexGuard<'_, _> = self.issues.lock().unwrap();
        what(issues.entry(issue.to_owned()).or_default())
    }

    pub fn comments_that_say(&self, issue: &str, words: &str) -> Vec<String> {
        self.issue(issue, |issue| issue.comments_that_say(words))
    }

    /// Sends `event` to `bridge` as Jira signs it, and gives the status and the body it is answered
    /// with.
    pub async fn sends(&self, bridge: &RunningBridge, event: &Value) -> (u16, Value) {
        self.sends_signed_with(SECRET, bridge, event).await
    }

    pub async fn sends_signed_with(
        &self,
        secret: &str,
        bridge: &RunningBridge,
        event: &Value,
    ) -> (u16, Value) {
        let signature = sign_jira_webhook(secret, event.to_string().as_bytes());
        let signed = ("x-hub-signature", signature);
        self.posts(bridge, "/webhook", signed, event).await
    }

    /// Sends `event` to `path` of `bridge` as an app of Atlassian Connect does, with a token that
    /// says `claims`.
    pub async fn sends_with_token(
        &self,
        bridge: &RunningBridge,
        path: &str,
        claims: &JiraJwtClaims,
        event: &Value,
    ) -> (u16, Value) {
        let token = sign_jira_jwt(SECRET, claims).unwrap();
        let signed = ("authorization", format!("JWT {token}"));
        self.posts(bridge, path, signed, event).await
    }

    async fn posts(
        &self,
        bridge: &RunningBridge,
        path: &str,
        (header, signature): (&str, String),
        event: &Value,
    ) -> (u16, Value) {
        let url = format!("http://{}{path}", bridge.address().unwrap());
        let sent = self.http.post(url).header(header, signature);
        let answer = within("the bridge answering", sent.body(event.to_string()).send());
        let answer = answer.await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }
}

/// What Jira is answered about an event that the bridge handled before: that it arrived, because Jira
/// sends again what is answered with a conflict.
pub fn seen() -> (u16, Value) {
    (200, json!({"ok": true, "ignored": "delivery_seen"}))
}

/// The event of the comment `id`, which `who` writes on `issue`. `body` is text, or a document as
/// Jira keeps it.
pub fn comment(issue: &str, id: u64, body: impl Into<Value>, (account, kind): Who) -> Value {
    json!({
        "webhookEvent": "comment_created",
        "issue": {"key": issue, "fields": {
            "summary": "Fix the cart", "description": "It is empty on Mondays",
        }},
        "comment": {
            "id": id.to_string(), "body": body.into(),
            "author": {"accountId": account, "accountType": kind},
        },
    })
}

/// The event of an update by `who` of `issue`, which has the trigger label and which `reporter`
/// wrote. Each `delivery` is an event of its own.
pub fn labeled(delivery: &str, issue: &str, who: Who, reporter: Who) -> Value {
    let person = |(account, kind): Who| json!({"accountId": account, "accountType": kind});
    json!({
        "webhookEvent": "jira:issue_updated",
        "webhook_event_id": delivery,
        "user": person(who),
        "issue": {"key": issue, "fields": {
            "summary": "Fix the cart", "description": "It is empty on Mondays",
            "issuetype": {"name": "Bug"}, "labels": ["ai-ready"], "status": {"name": "To Do"},
            "reporter": person(reporter),
        }},
    })
}

/// Writes `files` in a new repository at `root` and commits them.
pub fn commit_project(root: &Path, files: &[(&str, &str)]) {
    for (file, text) in files {
        let file = root.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let git = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output();
        assert!(git.unwrap().status.success(), "{args:?}");
    }
}

/// A token of `role` with this `name`, which for a bridge is how the server calls it.
pub fn token(server: &Dispatcher, name: &str, role: Role) -> String {
    let token = TokenCreateParams {
        name: name.into(),
        role,
        project: None,
        purpose: TokenPurpose::Service,
        expires_at_ms: None,
    };
    server.tokens().create(&token).unwrap().token
}

/// Has the server follow `policy` as the one its organization signed.
pub fn follow(server: &Dispatcher, policy: OrgPolicy) {
    // It compares the age of a policy with the system's clock.
    let now = UNIX_EPOCH.elapsed().unwrap().as_millis();
    let now = i64::try_from(now).unwrap();
    let saved = server.policy().save_policy(policy, now, None, false);
    saved.unwrap();
    let engine = server.engine();
    engine.set_active_policy(server.policy().active_policy());
}

/// Waits until the bridge is done with all that happened in the runs of `server`.
pub async fn hears_all(server: &Dispatcher) {
    let readers = Readers::of(Some(&BridgeName::parse("jira").unwrap()), None);
    let next = EventsSinceParams {
        since: None,
        reader: Some(config().reader),
        limit: None,
    };
    until("the bridge reading the events", || {
        let left = server.outbox().since_filtered(&next, &readers, |_| true);
        left.unwrap().events.is_empty()
    })
    .await;
}

/// Links the Jira account `account` to `person`.
pub fn link(server: &Dispatcher, account: &str, person: &str) {
    let link = AccountLink {
        bridge: BridgeName::parse("jira").unwrap(),
        account: account.into(),
        subject: person.into(),
    };
    assert_eq!(server.engine().link_account(&link).unwrap(), person);
}

/// The bridge of the site `acme`, which is told of no project and no workflow.
pub fn config() -> JiraBridgeConfig {
    JiraBridgeConfig {
        projects: None,
        listen: ([127, 0, 0, 1], 0).into(),
        webhook_secret: SECRET.into(),
        site_id: "acme".into(),
        bot_account_id: "yunta-bot".into(),
        expected_jwt_iss: None,
        expected_jwt_aud: None,
        trigger_label: "ai-ready".into(),
        trigger_status: None,
        allowed_org_groups: Vec::new(),
        transitions: JiraTransitions {
            in_review: Some("31".into()),
            done: Some(DONE.into()),
            needs_human: Some(NEEDS_HUMAN.into()),
        },
        place: DefaultPlace::default(),
        public_url: None,
        reader: "jira".into(),
        poll_interval: Duration::from_millis(25),
        deliveries: None,
    }
}

/// The connection of the bridge with the server at `address`.
pub async fn connect(address: &str, token: &str) -> Bridge {
    Bridge::connect(address, token, &description())
        .await
        .unwrap()
}

/// What a run of `log` started from: its inputs, by their names.
pub fn inputs_in(log: &[Event]) -> &BTreeMap<String, String> {
    let inputs = log.iter().find_map(|event| match &event.body {
        EventBody::RunCreated { inputs, .. } => Some(inputs),
        _ => None,
    });
    inputs.unwrap()
}

/// A server with one project, whose workflow `ship` checks it and ends. Approvals count from Jira
/// too, never those of the person who asked, and [`BOB`] is linked to a person.
pub struct App {
    folder: TempDir,
    pub server: Arc<Dispatcher>,
    pub remote: RemoteServer,
    /// The token of the bridge.
    relay: String,
}

impl App {
    pub async fn start() -> Self {
        let folder = TempDir::new().unwrap();
        let (project, person) = (folder.path().join("app"), folder.path().join("person"));
        std::fs::create_dir_all(&person).unwrap();
        commit_project(
            &project,
            &[
                ("README.md", "hello\n"),
                (".yunta/config.yaml", include_str!("config.yaml")),
                (".yunta/workflows/ship.yaml", include_str!("ship.yaml")),
                (".yunta/workflows/plan.yaml", include_str!("plan.yaml")),
                (".yunta/workflows/review.yaml", include_str!("review.yaml")),
            ],
        );
        let data = folder.path().join("data");
        let engine = Engine::open(
            project,
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_700_000_000_000)),
            true,
            yunta_testkit::host::host_paths(folder.path().join("home")),
        )
        .unwrap();
        engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        let socket = data.join("daemon.sock");
        let server = Dispatcher::new(Arc::new(engine), socket, "admin".into()).unwrap();
        let server = Arc::new(server);
        let approves_from_a_bridge = OrgPolicy {
            trusted_identity_mapping: true,
            no_self_approval: true,
            ..OrgPolicy::default()
        };
        follow(&server, approves_from_a_bridge);
        link(&server, BOB.0, BOB_IN_YUNTA);
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&server));
        Self {
            relay: token(&server, "jira", Role::BridgeRelay),
            remote: remote.await.unwrap(),
            folder,
            server,
        }
    }

    pub fn engine(&self) -> &Arc<Engine> {
        self.server.engine()
    }

    /// The path of `file` in a folder of this test.
    pub fn file(&self, file: &str) -> PathBuf {
        self.folder.path().join(file)
    }

    /// The connection of the bridge, for what a test asks by itself.
    pub async fn connection(&self) -> Bridge {
        connect(&self.remote.local_addr().to_string(), &self.relay).await
    }

    /// The bridge at work as `config` says, which writes in Jira through `api` when there is one.
    pub async fn bridge(
        &self,
        config: JiraBridgeConfig,
        api: Option<JiraApiClient>,
    ) -> RunningBridge {
        start(config, self.connection().await, api).await.unwrap()
    }

    pub fn read(&self, run: &RunId) -> RunView {
        self.engine().get_run(run).unwrap()
    }

    pub fn log(&self, run: &RunId) -> Vec<Event> {
        self.engine().events_for_run(run).unwrap()
    }
}

/// [`config`] for a bridge that sends every issue to `ship` when nobody says where.
pub fn ships() -> JiraBridgeConfig {
    JiraBridgeConfig {
        place: DefaultPlace {
            project: None,
            workflow: Some("ship".into()),
        },
        ..config()
    }
}
