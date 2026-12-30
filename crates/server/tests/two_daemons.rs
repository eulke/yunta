//! Two daemons over one PostgreSQL. One of them builds the plan of a run, and a person answers on
//! the other, which has no loop for that run and nothing to do with the answer but write it.
//!
//! The first daemon reaches the database through a [`Wire`], where a test cuts the connection that
//! hears of what others write and keeps it down. Runs whenever `YUNTA_TEST_POSTGRES_URL` is
//! configured.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use yunta_domain::document::TaskCriterion;
use yunta_domain::event::{DecisionKind, Event, EventBody, Surface};
use yunta_domain::id::{DecisionId, RunId, Timestamp};
use yunta_domain::plan::{AskFirst, PlanDocument, PlanStep};
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::RunView;
use yunta_server::auth::AuthContext;
use yunta_server::cluster_runtime::{ClusterRuntimeConfig, ClusterRuntimeHandle};
use yunta_server::dispatch::Dispatcher;
use yunta_store::backend::{BlobBackend, ControlStore};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::postgres::PostgresConfig;
use yunta_testkit::agent_double::{OpenHold, ProtocolTestMode};
use yunta_testkit::parity::until;
use yunta_testkit::plans;
use yunta_workspace::git::HermeticGit;

const CONFIG: &str = "version: 1
agent_profiles:
  builder: { provider: claude, model: sonnet }
";

const WORKFLOW: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: Plan it, outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, concurrency: 3, prompt: Build one step }
"#;

/// The database as one daemon sees it: every connection goes through, and a test can cut the one
/// that listens and keep any other from listening.
struct Wire {
    port: u16,
    listens: watch::Sender<bool>,
}

impl Wire {
    async fn to(host: String, port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let here = listener.local_addr().unwrap().port();
        let listens = watch::Sender::new(true);
        let may_listen = listens.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let database = TcpStream::connect((host.as_str(), port)).await.unwrap();
                tokio::spawn(carries(client, database, may_listen.subscribe()));
            }
        });
        Self {
            port: here,
            listens,
        }
    }
}

/// Carries what both sides say, until one of them hangs up or the connection listens and may not.
async fn carries(mut client: TcpStream, mut database: TcpStream, mut may: watch::Receiver<bool>) {
    let (mut asks, mut says) = ([0; 16 * 1024], [0; 16 * 1024]);
    let mut listens = false;
    loop {
        tokio::select! {
            asked = client.read(&mut asks) => {
                let Ok(length @ 1..) = asked else { return };
                let asked = asks.get(..length).unwrap();
                // A simple query: its kind, its length and its text.
                listens |= asked.first() == Some(&b'Q')
                    && asked.get(5..).is_some_and(|text| text.starts_with(b"LISTEN "));
                if listens && !*may.borrow() || database.write_all(asked).await.is_err() {
                    return;
                }
            }
            said = database.read(&mut says) => {
                let Ok(length @ 1..) = said else { return };
                if client.write_all(says.get(..length).unwrap()).await.is_err() {
                    return;
                }
            }
            changed = may.changed() => {
                if changed.is_err() || listens && !*may.borrow() {
                    return;
                }
            }
        }
    }
}

struct Daemon {
    engine: Arc<Engine>,
    disp: Arc<Dispatcher>,
    cluster: ClusterRuntimeHandle,
}

impl Daemon {
    async fn starts(name: &str, root: &Path, database: PostgresConfig, lock: i64) -> Self {
        let data = root.join(name);
        std::fs::create_dir_all(&data).unwrap();
        let engine = Engine::open_with_backends(
            root.join("project"),
            root.join("person"),
            data.clone(),
            ControlStore::connect_postgres(database).unwrap(),
            BlobBackend::Local(LocalBlobStore::open(root.join("blobs")).unwrap()),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_780_000_000_000)),
            true,
            yunta_testkit::host::host_paths(root.join("home")),
        );
        let engine = Arc::new(engine.unwrap());
        let socket = data.join("yunta.sock");
        let disp = Dispatcher::new(Arc::clone(&engine), socket, "local-admin".into());
        let disp = Arc::new(disp.unwrap());
        disp.attach_self(&disp);
        let mut cluster = ClusterRuntimeConfig::new(name, format!("http://{name}"));
        cluster.advisory_lock_key = Some(lock);
        let cluster = ClusterRuntimeHandle::start(Arc::clone(&disp), cluster);
        let cluster = cluster.await.unwrap();
        Self {
            engine,
            disp,
            cluster,
        }
    }

    async fn is_told(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let who = AuthContext::local_admin("local-admin".to_owned());
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let answer = self
            .disp
            .handle_with_auth(request, Surface::Cli, &who)
            .await;
        assert!(answer.error.is_none(), "{:?}", answer.error);
        answer.result.unwrap()
    }

    fn events(&self, run: &RunId) -> Vec<Event> {
        self.engine.events_for_run(run).unwrap()
    }

    fn started(&self, run: &RunId) -> Vec<String> {
        let events = self.events(run).into_iter();
        let started = events.filter_map(|event| match event.body {
            EventBody::TaskStarted { task, .. } => Some(task.to_string()),
            _ => None,
        });
        started.collect()
    }

    fn question(&self, run: &RunId) -> Option<DecisionId> {
        let events = self.events(run).into_iter();
        let mut asked = events.filter_map(|event| match event.body {
            EventBody::DecisionOpened {
                decision,
                decision_kind: DecisionKind::StartStep,
                ..
            } => Some(decision),
            _ => None,
        });
        asked.next()
    }
}

/// `long` can start at once, and somebody lets `asked` start.
fn plan() -> PlanDocument {
    let step = |id: &str, ask_first| PlanStep {
        scope: vec![format!("{id}.txt")],
        criteria: vec![TaskCriterion::Cmd {
            cmd: format!("grep -q done {id}.txt"),
            proves: format!("{id} is done"),
            proof: Vec::new(),
            guard: false,
            environment: None,
        }],
        changes: vec![yunta_domain::plan::PlannedChange {
            at: format!("{id}.txt"),
            what: "Say that it is done".to_owned(),
            code: None,
        }],
        ask_first,
        ..plans::step(id, "Do it")
    };
    let ask = AskFirst {
        what: "Let it start".to_owned(),
        when: None,
        wait: None,
        on: None,
    };
    let steps = vec![step("long", None), step("asked", Some(ask))];
    plans::plan("Both are done", steps)
}

fn project(root: &Path) {
    let repo = root.join("project");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(root.join("person")).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), CONFIG).unwrap();
    std::fs::write(repo.join(".yunta/workflows/built.yaml"), WORKFLOW).unwrap();
    let git = HermeticGit::new(root.join("git"), &yunta_testkit::host::path_var()).unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.commit_all(&repo, "initial").unwrap();
}

/// The answer a person gives on the daemon that does not build the plan starts the step on the one
/// that does, beside the step at work there. One that was given while that daemon heard nothing
/// starts it once it listens again, and not before anybody else writes.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/run_wake.rs`,
/// `crates/store/src/postgres/pubsub.rs`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_given_on_one_daemon_starts_the_step_on_the_other() {
    let Ok(dsn) = std::env::var("YUNTA_TEST_POSTGRES_URL") else {
        assert!(
            std::env::var("YUNTA_REQUIRE_FACTORY_SERVICES").is_err(),
            "YUNTA_TEST_POSTGRES_URL must be set when YUNTA_REQUIRE_FACTORY_SERVICES=1"
        );
        return;
    };
    for (number, hears) in [true, false].into_iter().enumerate() {
        let root = TempDir::new().unwrap();
        project(root.path());
        let started = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
        let straight = PostgresConfig {
            dsn: dsn.clone(),
            schema: format!("yunta_two_{}_{started}_{number}", std::process::id()),
            ..PostgresConfig::default()
        };
        let mut wired = url::Url::parse(&dsn).unwrap();
        let host = wired.host_str().unwrap().to_owned();
        let wire = Wire::to(host, wired.port().unwrap_or(5432)).await;
        wired.set_host(Some("127.0.0.1")).unwrap();
        wired.set_port(Some(wire.port)).unwrap();
        let through_the_wire = PostgresConfig {
            dsn: wired.to_string(),
            ..straight.clone()
        };
        let lock = i64::from(std::process::id()) << 8 | i64::from(hears);
        let builds = Daemon::starts("builds", root.path(), through_the_wire, lock).await;
        let answers = Daemon::starts("answers", root.path(), straight, lock).await;
        let hold = OpenHold::default();
        let mode = ProtocolTestMode::AutoFulfillWithPlan {
            plan: Box::new(plan()),
        };
        builds.engine.set_provider_factory(hold.factory_in(mode));

        let asked = json!({"workflow": "built", "return_after_commit": true});
        let run: RunView =
            serde_json::from_value(builds.is_told("run.start", asked).await).unwrap();
        hold.opening.notified().await;
        hold.release.notify_one();
        // The session of the long step opens, and nobody lets it go on.
        hold.opening.notified().await;
        until("the question about the other step", || {
            answers.question(&run.id).is_some()
        })
        .await;
        if !hears {
            wire.listens.send_replace(false);
        }

        let decision = answers.question(&run.id).unwrap();
        let start = json!({"run_id": run.id, "decision_id": decision, "option": "start_it"});
        answers.is_told("decision.resolve", start).await;
        if !hears {
            assert_eq!(builds.started(&run.id), ["long"], "it heard nothing");
            wire.listens.send_replace(true);
        }
        until("the step somebody lets start", || {
            builds.started(&run.id) == ["long", "asked"]
        })
        .await;
        hold.opening.notified().await;
        let ends = builds.events(&run.id).into_iter();
        let mut ends = ends.filter(|event| matches!(event.body, EventBody::TaskClosed { .. }));
        assert!(ends.next().is_none(), "the long one is still at work");
        for daemon in [answers, builds] {
            daemon.engine.let_go_of_the_runs().await;
            daemon.cluster.shutdown().await;
        }
    }
}
