//! What the tests share: a GitHub that signs its events, projects, and a daemon with one of them.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_bridge::webhook::hmac_sha256_hex;
use yunta_bridge::{Bridge, DefaultPlace, RunningBridge};
use yunta_bridge_github::{description, start, GitHubBridgeConfig};
use yunta_domain::bridges::AccountLink;
use yunta_domain::event::{Actor, Event, RunStatus, Surface};
use yunta_domain::id::{BridgeName, RunId, Timestamp};
use yunta_domain::ingestion::{Destination, WorkItemEnvelope};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Engine, WorkToAdmit};
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::methods::{
    AdoptionPromoteParams, EventsSinceParams, Role, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::RunView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::outbox::Readers;
use yunta_testkit::agent_double::ProtocolTestProvider;
use yunta_testkit::parity::until;

/// What GitHub and the bridge sign the events with.
const SECRET: &str = "gh-secret";

/// How long a test waits for an answer or a comment before it fails. Each comes in well under a
/// second, so only one that never comes reaches it on a loaded machine.
const WAIT_BOUND: Duration = Duration::from_secs(30);

/// What `wait` gives, failing the test with `what` when it gives nothing within [`WAIT_BOUND`].
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT_BOUND, wait)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within {WAIT_BOUND:?}"))
}

/// Somebody on GitHub: the id of their account, their login, and what they are to the repository.
pub type Who = (u64, &'static str, &'static str);

pub const ALICE: Who = (10, "alice", "MEMBER");

/// GitHub, as the bridge hears it.
pub struct GitHub {
    http: reqwest::Client,
    secret: &'static str,
}

impl GitHub {
    pub fn new() -> Self {
        Self::signing_with(SECRET)
    }

    pub fn signing_with(secret: &'static str) -> Self {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self { http, secret }
    }

    /// Sends `payload` to `bridge` as an event of this `kind`, and gives the status and the body it
    /// is answered with. An empty `delivery` is one that GitHub does not name.
    pub async fn sends(
        &self,
        bridge: &RunningBridge,
        kind: &str,
        delivery: &str,
        payload: &Value,
    ) -> (u16, Value) {
        let payload = payload.to_string();
        let signature = hmac_sha256_hex(self.secret, payload.as_bytes());
        let url = format!("http://{}/webhook", bridge.address().unwrap());
        let mut event = self
            .http
            .post(url)
            .header("x-github-event", kind)
            .header("x-hub-signature-256", format!("sha256={signature}"));
        if !delivery.is_empty() {
            event = event.header("x-github-delivery", delivery);
        }
        let answer = within("the bridge answering", event.body(payload).send());
        let answer = answer.await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }
}

/// What GitHub is answered about an event that the bridge handled before: that it arrived, so that it
/// does not come again.
pub fn seen() -> (u16, Value) {
    (200, json!({"ok": true, "ignored": "delivery_seen"}))
}

/// The event of the comment `id`, which `who` writes on `issue`.
pub fn comment(
    repository: &str,
    issue: &Value,
    id: u64,
    body: &str,
    (account, login, association): Who,
) -> Value {
    let person = json!({"id": account, "login": login, "type": "User"});
    json!({
        "action": "created",
        "repository": {"full_name": repository},
        "sender": person,
        "issue": issue,
        "comment": {
            "id": id, "body": body, "author_association": association, "user": person,
        },
    })
}

/// The event of `label`, which `who` adds to `issue`.
pub fn labeled(issue: &Value, label: &str, (account, login, _): Who) -> Value {
    json!({
        "action": "labeled",
        "repository": {"full_name": "acme/app"},
        "sender": {"id": account, "login": login, "type": "User"},
        "label": {"name": label},
        "issue": issue,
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

/// Has `forge` know the issue or the pull request `number`, which are numbered together. It takes
/// comments on the ones it knows, and the next pull request gets the number after the last one.
pub fn knows(forge: &InMemoryForge, number: u64) {
    let known = json!({
        "number": number, "url": format!("https://github.com/acme/app/issues/{number}"),
        "title": "Fix the cart", "body": "", "state": "open", "draft": false, "head_branch": "",
        "base_branch": "main", "head_sha": "",
    });
    forge.seed_pull_request(serde_json::from_value(known).unwrap());
}

/// A token of `role` with this `name`, which for a bridge is how the daemon calls it.
pub fn token(daemon: &Dispatcher, name: &str, role: Role) -> String {
    let token = TokenCreateParams {
        name: name.into(),
        role,
        project: None,
        purpose: TokenPurpose::Service,
        expires_at_ms: None,
    };
    daemon.tokens().create(&token).unwrap().token
}

/// Has the daemon follow `policy` as the one its organization signed.
pub fn follow(daemon: &Dispatcher, policy: OrgPolicy) {
    // It compares the age of a policy with the system's clock.
    let now = UNIX_EPOCH.elapsed().unwrap().as_millis();
    let now = i64::try_from(now).unwrap();
    let saved = daemon.policy().save_policy(policy, now, None, false);
    saved.unwrap();
    let engine = daemon.engine();
    engine.set_active_policy(daemon.policy().active_policy());
}

/// Waits until the bridge is done with all that happened in the runs of `daemon`.
pub async fn hears_all(daemon: &Dispatcher) {
    let readers = Readers::of(Some(&BridgeName::parse("github").unwrap()), None);
    let next = EventsSinceParams {
        since: None,
        reader: Some(config().reader),
        limit: None,
    };
    until("the bridge reading the events", || {
        let left = daemon.outbox().since_filtered(&next, &readers, |_| true);
        left.unwrap().events.is_empty()
    })
    .await;
}

/// Links the GitHub account `login` to `person`.
pub fn link(daemon: &Dispatcher, login: &str, person: &str) {
    let link = AccountLink {
        bridge: BridgeName::parse("github").unwrap(),
        account: login.into(),
        subject: person.into(),
    };
    assert_eq!(daemon.engine().link_account(&link).unwrap(), person);
}

/// A bridge that sends work to `ship` of the first project when nobody says where.
pub fn config() -> GitHubBridgeConfig {
    GitHubBridgeConfig {
        installation: None,
        listen: ([127, 0, 0, 1], 0).into(),
        webhook_secret: SECRET.into(),
        bot_account: "yunta-bot".into(),
        trigger_label: "ai-ready".into(),
        repository: None,
        place: DefaultPlace {
            project: None,
            workflow: Some("ship".into()),
        },
        public_url: None,
        reader: "github".into(),
        poll_interval: Duration::from_millis(25),
        deliveries: None,
    }
}

/// The connection of the bridge with the daemon at `address`.
pub async fn connect(address: &str, token: &str) -> Bridge {
    Bridge::connect(address, token, &description())
        .await
        .unwrap()
}

/// A daemon with one project. Its workflow `ship` plans a change, asks a person about the plan, opens
/// a pull request, waits until somebody approves it and says what changed. Approvals count from
/// GitHub too, and alice is linked to her account there.
pub struct App {
    folder: TempDir,
    pub daemon: Arc<Dispatcher>,
    /// Where the runs open their pull requests.
    pub forge: Arc<InMemoryForge>,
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
                (
                    ".yunta/config.yaml",
                    "version: 1\nagent_profiles:\n  builder: {provider: codex, model: gpt-5.3-codex}\n",
                ),
                (".yunta/workflows/ship.yaml", include_str!("ship.yaml")),
            ],
        );
        let forge = Arc::new(InMemoryForge::new());
        forge.set_repository_url("https://github.com/acme/app");
        let data = folder.path().join("data");
        let engine = Engine::open(
            project,
            person,
            data.clone(),
            forge.clone(),
            Arc::new(|| Timestamp::from_millis(1_700_000_000_000)),
            true,
            yunta_testkit::host::host_paths(folder.path().join("home")),
        )
        .unwrap();
        engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        // `ship` edits outside the test paths, which the run of an item does from level 1 on.
        let level = AdoptionPromoteParams {
            project_id: Some("default".into()),
            pack_ref: "project/ship".into(),
            target_level: 1,
        };
        engine.adoption_promote(&level, None).unwrap();
        let socket = data.join("daemon.sock");
        let daemon = Dispatcher::new(Arc::new(engine), socket, "admin".into()).unwrap();
        let daemon = Arc::new(daemon);
        let approves_from_a_bridge = OrgPolicy {
            trusted_identity_mapping: true,
            ..OrgPolicy::default()
        };
        follow(&daemon, approves_from_a_bridge);
        link(&daemon, "alice", "alice");
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&daemon));
        Self {
            relay: token(&daemon, "github", Role::BridgeRelay),
            remote: remote.await.unwrap(),
            folder,
            daemon,
            forge,
        }
    }

    pub fn engine(&self) -> &Arc<Engine> {
        self.daemon.engine()
    }

    /// The path of `file` in a folder of this test.
    pub fn file(&self, file: &str) -> PathBuf {
        self.folder.path().join(file)
    }

    /// The connection of the bridge, for what a test asks by itself.
    pub async fn connection(&self) -> Bridge {
        connect(&self.remote.local_addr().to_string(), &self.relay).await
    }

    /// The bridge at work as `config` says, which writes its comments in `forge`.
    pub async fn bridge(
        &self,
        config: GitHubBridgeConfig,
        forge: Arc<dyn ForgePort>,
    ) -> RunningBridge {
        start(config, self.connection().await, forge).await.unwrap()
    }

    /// Starts a run of `ship` for the issue `number` and gives it once it waits for a person.
    pub async fn run_of(&self, number: u64) -> RunView {
        let work = WorkToAdmit::new(item(number), Destination::of_target(&item(number).target));
        let alice = Actor::person("alice", Surface::Cli);
        let admitted = self.engine().ingest_work_item(&work, None, alice).await;
        let run = self.read(&admitted.unwrap().run_id);
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        run
    }

    pub fn read(&self, run: &RunId) -> RunView {
        self.engine().get_run(run).unwrap()
    }

    pub fn log(&self, run: &RunId) -> Vec<Event> {
        self.engine().events_for_run(run).unwrap()
    }
}

/// The issue `number` of `acme/app`, as work for `ship`.
pub fn item(number: u64) -> WorkItemEnvelope {
    let item = json!({
        "source": "github",
        "external_id": format!("acme/app#{number}"),
        "fingerprint": format!("github:acme/app#{number}"),
        "idempotency_key": number.to_string(),
        "target": {"project_id": "default", "workflow": "ship"},
        "content_trust": "internal",
        "payload": {"title": "Add feature"},
    });
    serde_json::from_value(item).unwrap()
}
