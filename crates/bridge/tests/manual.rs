//! A server answers the requests of a bridge as the manual says. Every block marked `json bridge`
//! goes to one, page by page and in order, from a bridge that is not one of Yunta's, and the block
//! marked `json answer` after it has to be part of what comes back.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::bridges::AccountLink;
use yunta_domain::id::Timestamp;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{Role, TokenCreateParams, TokenPurpose};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_testkit::manual;

/// The run that the manual writes in its requests, in place of one the reader has.
const EXAMPLE_RUN: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

/// A run of it waits for a person until it is stopped.
const SHIP: &str = "version: 1
description: Do what an item asks for
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
";

/// A server with the project and the people of the manual, and the bridge that asks it.
struct Server {
    daemon: Arc<Dispatcher>,
    remote: RemoteServer,
    http: reqwest::Client,
    token: String,
    _folder: TempDir,
}

impl Server {
    async fn start() -> Self {
        let folder = TempDir::new().unwrap();
        let (project, person) = (folder.path().join("app"), folder.path().join("person"));
        std::fs::create_dir_all(&person).unwrap();
        commit_project(&project);
        let data = folder.path().join("data");
        let engine = Engine::open(
            project,
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_700_000_000_000)),
            true,
            yunta_testkit::host::host_paths(folder.path().join("home")),
        );
        let engine = Arc::new(engine.unwrap());
        let account: AccountLink = serde_json::from_value(
            json!({"bridge": "tracker", "account": "A-42", "subject": "alice"}),
        )
        .unwrap();
        assert_eq!(engine.link_account(&account).unwrap(), "alice");
        let daemon = Dispatcher::new(engine, data.join("daemon.sock"), "admin".into());
        let daemon = Arc::new(daemon.unwrap());
        let token = TokenCreateParams {
            name: "tracker".into(),
            role: Role::BridgeRelay,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        };
        let address = "127.0.0.1:0".parse().unwrap();
        Self {
            token: daemon.tokens().create(&token).unwrap().token,
            remote: RemoteServer::bind(address, Arc::clone(&daemon))
                .await
                .unwrap(),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            daemon,
            _folder: folder,
        }
    }

    /// What the server answers `request`, sent as the manual says to send it.
    async fn answers(&self, request: &Value) -> Value {
        let mut request = request.clone();
        request["jsonrpc"] = "2.0".into();
        request["id"] = 1.into();
        let url = format!("http://{}/rpc", self.remote.local_addr());
        let sent = self.http.post(url).bearer_auth(&self.token);
        let answer = sent.json(&request).send().await.unwrap();
        answer.json().await.unwrap()
    }

    /// The run that the item of the manual started.
    fn run(&self) -> Option<String> {
        let runs = self.daemon.engine().list_runs().unwrap();
        runs.first().map(|run| run.id.to_string())
    }
}

fn commit_project(root: &Path) {
    std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
    std::fs::write(root.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(root.join(".yunta/workflows/ship.yaml"), SHIP).unwrap();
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

/// Whether `real` has everything that `shown` does. An example leaves out what it does not explain.
fn has(real: &Value, shown: &Value) -> bool {
    match (real, shown) {
        (Value::Object(real), Value::Object(shown)) => shown
            .iter()
            .all(|(name, shown)| real.get(name).is_some_and(|real| has(real, shown))),
        (Value::Array(real), Value::Array(shown)) => {
            real.len() == shown.len()
                && real.iter().zip(shown).all(|(real, shown)| has(real, shown))
        }
        _ => real == shown,
    }
}

#[tokio::test]
async fn a_server_answers_what_the_manual_says() {
    let mut asked = 0usize;
    for page in manual::pages().unwrap() {
        let blocks: Vec<_> = page
            .blocks()
            .into_iter()
            .filter(|block| matches!(block.kind.as_str(), "json bridge" | "json answer"))
            .collect();
        if blocks.is_empty() {
            continue;
        }
        let server = Server::start().await;
        let mut answer = Value::Null;
        for block in blocks {
            let place = format!("{}:{}", page.path.display(), block.line);
            let run = server.run().unwrap_or_default();
            let shown = serde_json::from_str(&block.text.replace(EXAMPLE_RUN, &run));
            let shown: Value = shown.unwrap_or_else(|why| panic!("{place}: {why}"));
            if block.kind == "json answer" {
                assert!(
                    has(&answer, &shown),
                    "{place}: the server answers {answer:#}"
                );
                continue;
            }
            asked += 1;
            answer = server.answers(&shown).await;
            assert_eq!(answer.get("error"), None, "{place}");
            answer = answer["result"].take();
        }
    }
    assert!(asked >= 5, "the manual shows {asked} requests of a bridge");
}
