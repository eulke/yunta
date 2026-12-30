//! What the tests share: a Slack that signs its requests and keeps the messages it gets, projects,
//! and a server.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::extract::{Path as InPath, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use yunta_bridge::webhook::hmac_sha256_hex;
use yunta_bridge::{Bridge, DefaultPlace, RunningBridge};
use yunta_bridge_slack::{description, SlackApiClient, SlackBridgeConfig, SlackClock};
use yunta_domain::bridges::AccountLink;
use yunta_domain::event::Surface;
use yunta_domain::id::{BridgeName, RunId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{EventsSinceParams, Role, TokenCreateParams, TokenPurpose};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::outbox::Readers;
use yunta_testkit::parity::until;

/// What Slack and the bridge sign the requests with.
const SECRET: &str = "slack-signing-secret";

/// The time of the server, and of Slack until a test moves it.
pub const NOW_MS: i64 = 1_700_000_000_000;

/// How long a confirmation waits before it takes an answer.
const CONFIRM_LOCK_MS: i64 = 400;

/// How long a test waits for an answer or a message before it fails. Each comes in well under a
/// second, so only one that never comes reaches it on a loaded machine.
const WAIT_BOUND: Duration = Duration::from_secs(30);

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// Somebody in a channel of a team of Slack, or in a thread of it.
#[derive(Debug, Clone, Copy)]
pub struct At<'a> {
    pub team: &'a str,
    pub channel: &'a str,
    /// Empty in no thread, as Slack sends it.
    pub thread: &'a str,
    pub user: &'a str,
}

impl<'a> At<'a> {
    /// `user` in the channel `C1` of the team `T1`.
    pub const fn channel(user: &'a str) -> Self {
        Self {
            team: "T1",
            channel: "C1",
            thread: "",
            user,
        }
    }

    pub const fn thread(self, thread: &'a str) -> Self {
        Self { thread, ..self }
    }
}

/// Slack, as the bridge hears it.
pub struct Slack {
    http: reqwest::Client,
    clock_ms: Arc<AtomicI64>,
}

impl Slack {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            clock_ms: Arc::new(AtomicI64::new(NOW_MS)),
        }
    }

    /// The time Slack signs at, for the bridge to read too.
    pub fn clock(&self) -> SlackClock {
        let clock_ms = Arc::clone(&self.clock_ms);
        Arc::new(move || clock_ms.load(Ordering::SeqCst))
    }

    pub fn moves_on(&self, by_ms: i64) {
        self.clock_ms.fetch_add(by_ms, Ordering::SeqCst);
    }

    /// Moves the time on until a confirmation that opened before takes an answer.
    pub fn waits_for_the_lock(&self) {
        self.moves_on(CONFIRM_LOCK_MS);
    }

    /// Sends `body` to `path` of `bridge`, signed at the time of Slack, and gives the status and the
    /// body it is answered with.
    pub async fn sends(
        &self,
        bridge: &RunningBridge,
        path: &str,
        kind: &str,
        body: String,
    ) -> (u16, Value) {
        let at = self.clock_ms.load(Ordering::SeqCst) / 1_000;
        self.sends_signed(bridge, path, kind, body, at, SECRET)
            .await
    }

    /// As [`Self::sends`], signed with `secret` at the second `at`.
    pub async fn sends_signed(
        &self,
        bridge: &RunningBridge,
        path: &str,
        kind: &str,
        body: String,
        at: i64,
        secret: &str,
    ) -> (u16, Value) {
        let signature = hmac_sha256_hex(secret, format!("v0:{at}:{body}").as_bytes());
        let sent = self
            .http
            .post(format!("http://{}{path}", bridge.address().unwrap()))
            .header("content-type", kind)
            .header("x-slack-request-timestamp", at.to_string())
            .header("x-slack-signature", format!("v0={signature}"))
            .body(body)
            .send();
        let answer = within("the bridge answering", sent).await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    async fn form(
        &self,
        bridge: &RunningBridge,
        path: &str,
        form: &[(&str, &str)],
    ) -> (u16, Value) {
        let form = serde_urlencoded::to_string(form).unwrap();
        let kind = "application/x-www-form-urlencoded";
        self.sends(bridge, path, kind, form).await
    }

    /// `/yunta <text>`, which `by` types. An empty `trigger` is a command that Slack gives none.
    pub async fn command(
        &self,
        bridge: &RunningBridge,
        by: At<'_>,
        trigger: &str,
        text: &str,
    ) -> (u16, Value) {
        let form = [
            ("command", "/yunta"),
            ("team_id", by.team),
            ("channel_id", by.channel),
            ("thread_ts", by.thread),
            ("user_id", by.user),
            ("trigger_id", trigger),
            ("text", text),
        ];
        self.form(bridge, "/slack/commands", &form).await
    }

    /// The `event` of what `by` writes, which Slack calls `name`.
    pub async fn event(
        &self,
        bridge: &RunningBridge,
        by: At<'_>,
        name: &str,
        mut event: Value,
    ) -> (u16, Value) {
        event["channel"] = json!(by.channel);
        event["user"] = json!(by.user);
        if !by.thread.is_empty() {
            event["thread_ts"] = json!(by.thread);
        }
        let event = json!({
            "type": "event_callback", "team_id": by.team, "event_id": name, "event": event,
        });
        let kind = "application/json";
        self.sends(bridge, "/slack/events", kind, event.to_string())
            .await
    }

    /// The message `text`, which `by` writes. The same `name` is the same delivery.
    pub async fn writes(
        &self,
        bridge: &RunningBridge,
        by: At<'_>,
        name: &str,
        text: &str,
    ) -> (u16, Value) {
        let message = json!({"type": "message", "text": text});
        self.event(bridge, by, name, message).await
    }

    /// The message `text` at the time `ts`, in which `by` mentions the bridge.
    pub async fn mentions(
        &self,
        bridge: &RunningBridge,
        by: At<'_>,
        ts: &str,
        text: &str,
    ) -> (u16, Value) {
        let text = format!("<@{BOT}> {text}");
        let mention = json!({"type": "app_mention", "ts": ts, "text": text});
        self.event(bridge, by, &format!("Ev{ts}"), mention).await
    }

    /// What `by` does with a message or a dialog, which `payload` says.
    pub async fn interaction(
        &self,
        bridge: &RunningBridge,
        by: At<'_>,
        mut payload: Value,
    ) -> (u16, Value) {
        payload["team"] = json!({"id": by.team});
        payload["user"] = json!({"id": by.user, "team_id": by.team});
        let form = [("payload", payload.to_string())];
        let form = form.each_ref().map(|(name, value)| (*name, value.as_str()));
        self.form(bridge, "/slack/interactions", &form).await
    }

    /// The click of `by` on the button that has this `action_id` and this `value`.
    pub async fn clicks(
        &self,
        bridge: &RunningBridge,
        by: At<'_>,
        name: &str,
        action_id: &str,
        value: &str,
    ) -> (u16, Value) {
        let click = json!({
            "type": "block_actions",
            "trigger_id": format!("trigger-{name}"),
            "channel": {"id": by.channel},
            "message": {"ts": by.thread},
            "actions": [{"action_id": action_id, "value": value, "action_ts": name}],
        });
        self.interaction(bridge, by, click).await
    }

    /// The answer of `by` to `dialog`, as Slack has it from what the bridge opened. Slack takes an
    /// error only about a field that the dialog has.
    pub async fn confirms(&self, bridge: &RunningBridge, by: At<'_>, dialog: &Value) -> Value {
        let confirms = json!({
            "type": "view_submission",
            "view": {
                "callback_id": dialog["callback_id"],
                "private_metadata": dialog["private_metadata"],
            },
        });
        let (status, answer) = self.interaction(bridge, by, confirms).await;
        // Slack shows what is wrong in a dialog only from an answer that says 200.
        assert_eq!(status, 200, "{answer}");
        let blocks = dialog["blocks"].as_array().unwrap().iter();
        let fields = blocks.filter(|block| block["type"] == "input");
        let fields: Vec<_> = fields
            .filter_map(|field| field["block_id"].as_str())
            .collect();
        let mut errors = answer["errors"].as_object().into_iter().flatten();
        assert!(
            errors.all(|(about, _)| fields.contains(&about.as_str())),
            "the fields are {fields:?}: {answer}"
        );
        answer
    }
}

/// What Slack is answered about an event that was handled before: that it arrived, because Slack sends
/// again whatever is answered with anything else.
pub fn seen() -> (u16, Value) {
    (200, json!({"ok": true, "ignored": "delivery_seen"}))
}

/// The id of the user the bridge writes as.
const BOT: &str = "U_BOT";

/// Why a dialog did not take its answer: beside the field for a note, or on top of the dialog that
/// grants an amount, which has no field.
pub fn told_in_the_dialog(answer: &Value) -> &str {
    let why = if answer["response_action"] == "update" {
        assert_ne!(answer["view"]["title"]["text"], "Decision recorded");
        &answer["view"]["blocks"][0]["text"]["text"]
    } else {
        assert_eq!(answer["response_action"], "errors", "{answer}");
        &answer["errors"]["yunta_confirm_note"]
    };
    why.as_str().unwrap_or_else(|| panic!("{answer}"))
}

/// The Web API of Slack. It keeps what the bridge sends, by method.
#[derive(Debug, Clone, Default)]
pub struct SlackApi {
    kept: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    /// Whether it refuses what it gets, and how many times it did.
    down: Arc<AtomicBool>,
    refused: Arc<AtomicUsize>,
}

impl SlackApi {
    /// Starts one, with what the bridge writes to it through.
    pub async fn start() -> (Self, SlackApiClient) {
        let api = Self::default();
        let routes = Router::new().route("/api/{method}", post(keep));
        let client = client_of(routes.with_state(api.clone())).await;
        (api, client)
    }

    pub fn goes(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    pub fn has_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst) > 0
    }

    /// What came to `method`, in order.
    pub fn kept(&self, method: &str) -> Vec<Value> {
        let kept = self.kept.lock().unwrap();
        kept.get(method).cloned().unwrap_or_default()
    }

    /// The messages in the channels, which everybody there reads.
    pub fn public(&self) -> Vec<Value> {
        self.kept("chat.postMessage")
    }

    /// The last message that one person alone reads.
    pub fn private(&self) -> Value {
        let told = self.kept("chat.postEphemeral").pop();
        told.expect("a private message")
    }
}

async fn keep(
    State(api): State<SlackApi>,
    InPath(method): InPath<String>,
    Json(sent): Json<Value>,
) -> Json<Value> {
    if api.down.load(Ordering::SeqCst) {
        api.refused.fetch_add(1, Ordering::SeqCst);
        return Json(json!({"ok": false, "error": "fatal_error"}));
    }
    let mut kept = api.kept.lock().unwrap();
    let kept = kept.entry(method).or_default();
    let ts = thread_of(kept.len());
    kept.push(sent);
    Json(json!({"ok": true, "ts": ts, "message_ts": ts, "view": {"id": "V024BE7LR"}}))
}

/// The time Slack gives the message at `place`, which names its thread.
pub fn thread_of(place: usize) -> String {
    format!("1700000000.{place:06}")
}

/// Waits until the bridge is done with all that happened in the runs of `server`.
pub async fn hears_all(server: &Dispatcher) {
    let readers = Readers::of(Some(&BridgeName::parse("slack").unwrap()), None);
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

/// Waits until `server` finds `run` by its `thread` in the channel `C1` of `T1`, as a reply there does.
pub async fn leads_to(server: &Dispatcher, run: &RunId, thread: &str) {
    let reference = format!("slack:T1/C1/{thread}");
    until("the thread leading to its run", || {
        let run = server.engine().get_run(run).unwrap();
        run.external_refs.contains(&reference)
    })
    .await;
}

/// What the bridge writes to Slack through, when `routes` answer under `/api`.
pub async fn client_of(routes: Router) -> SlackApiClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/api", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await });
    let http = reqwest::Client::builder().no_proxy();
    SlackApiClient::new(&address, "xoxb-token", http).unwrap()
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

/// Opens a server on `project` of `folder`, with what an earlier one left there.
pub fn open_server(folder: &Path, project: &str) -> Arc<Dispatcher> {
    let (person, data) = (folder.join("person"), folder.join("data"));
    std::fs::create_dir_all(&person).unwrap();
    let engine = Engine::open(
        folder.join(project),
        person,
        data.clone(),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(NOW_MS)),
        true,
        yunta_testkit::host::host_paths(folder.join("home")),
    )
    .unwrap();
    let socket = data.join("daemon.sock");
    Arc::new(Dispatcher::new(Arc::new(engine), socket, "admin".into()).unwrap())
}

/// What `server` gives its administrator for `method`.
pub async fn admin(server: &Dispatcher, method: &str, params: Value) -> Value {
    let admin = AuthContext::local_admin("admin".into());
    let request = RpcRequest::new(RpcId::Number(1), method, params);
    let answer = server.handle_with_auth(request, Surface::Cli, &admin).await;
    assert!(answer.error.is_none(), "{method}: {:?}", answer.error);
    answer.result.unwrap()
}

/// A token of `role` with this `name`, which for a bridge is how the server calls it.
pub fn token(server: &Dispatcher, name: &str, role: Role, purpose: TokenPurpose) -> String {
    let token = TokenCreateParams {
        name: name.into(),
        role,
        project: None,
        purpose,
        expires_at_ms: None,
    };
    server.tokens().create(&token).unwrap().token
}

/// A new token of the bridge, which every server here knows as `slack`.
pub fn relay(server: &Dispatcher) -> String {
    token(server, "slack", Role::BridgeRelay, TokenPurpose::Service)
}

/// Has `server` follow `policy` as the one its organization signed.
pub fn follow(server: &Dispatcher, policy: OrgPolicy) {
    // It compares the age of a policy with the system's clock.
    let now = UNIX_EPOCH.elapsed().unwrap().as_millis();
    let now = i64::try_from(now).unwrap();
    let saved = server.policy().save_policy(policy, now, None, false);
    saved.unwrap();
    let engine = server.engine();
    engine.set_active_policy(server.policy().active_policy());
}

/// A policy that takes approvals from a bridge.
pub fn approves_from_a_bridge() -> OrgPolicy {
    OrgPolicy {
        trusted_identity_mapping: true,
        ..OrgPolicy::default()
    }
}

/// Links the Slack `account`, written `T1/U1`, to `person`.
pub fn link(server: &Dispatcher, account: &str, person: &str) {
    let link = AccountLink {
        bridge: BridgeName::parse("slack").unwrap(),
        account: account.into(),
        subject: person.into(),
    };
    assert_eq!(server.engine().link_account(&link).unwrap(), person);
}

/// A bridge that lets everybody in, vouches for nobody and has no place of its own.
pub fn config() -> SlackBridgeConfig {
    SlackBridgeConfig {
        workspace: None,
        listen: ([127, 0, 0, 1], 0).into(),
        signing_secret: SECRET.into(),
        bot_user: BOT.into(),
        default_channel: None,
        allowed_users: BTreeSet::new(),
        place: DefaultPlace::default(),
        public_url: None,
        reader: "bridge-slack".into(),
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
