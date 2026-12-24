//! What somebody asks about a run is theirs: no other person, whatever their role, reads a word
//! of it from the daemon, and no subscriber hears it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::event::{Actor, Surface};
use yunta_domain::id::Timestamp;
use yunta_engine::engine::Engine;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Method, Role, RunRequest};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::side_chat::{ExchangeState, SideChat};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ProviderError, ProviderRuntime, Session, SessionControl, SessionEvent, SessionSpec,
    StopReason, Turn,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_workspace::git::HermeticGit;

/// How long a test waits for something that must happen. Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(60);

/// Words that are nowhere but in one question and its answer.
const ASKED: &str = "Does the marmot sleep?";
const TOLD: &str = "The capybara does not say.";

/// Answers every question with [`TOLD`].
struct Answers(ProviderKind);

/// Holds the session open: a CLI ends a turn, not its session.
struct Control(#[allow(dead_code)] tokio::sync::mpsc::Sender<SessionEvent>);

impl ProviderRuntime for Answers {
    fn kind(&self) -> ProviderKind {
        self.0
    }

    fn open(&self, _: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
        Box::pin(async {
            let (says, events) = tokio::sync::mpsc::channel(4);
            let delta = TOLD.to_string();
            says.send(SessionEvent::Voice { delta }).await.unwrap();
            says.send(SessionEvent::TurnEnded {
                turn_id: "question".to_string(),
                stop_reason: StopReason::EndTurn,
                usage: None,
                response_text: TOLD.to_string(),
            })
            .await
            .unwrap();
            Ok(Session {
                control: Arc::new(Control(says)),
                events,
                capabilities: CapabilitySet::default(),
                backend: yunta_domain::launch::SandboxBackend::External,
            })
        })
    }
}

impl SessionControl for Control {
    fn send(&self, _: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        None
    }
}

async fn call(
    daemon: &Dispatcher,
    caller: &AuthContext,
    method: Method,
    params: Value,
) -> Result<Value, ProtocolError> {
    let request = RpcRequest::new(RpcId::Number(1), method.name(), params);
    let answered = daemon.handle_with_auth(request, Surface::Web, caller).await;
    match answered.error {
        Some(refused) => Err(refused.data),
        None => Ok(answered.result.unwrap_or_default()),
    }
}

/// One person asks and is answered. Everybody else looks everywhere a run can be read, and
/// everything the daemon pushes is heard: the question and its answer are in none of it. The
/// audit log says that somebody asked.
///
/// Reached by: `crates/engine/src/side_chat/chat.rs`, `crates/store/src/side_chat.rs`,
/// `crates/server/src/topic.rs`, `crates/server/src/auth.rs`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_else_reads_what_a_person_asked() {
    let root = TempDir::new().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/ship.yaml"),
        "version: 1\nnodes:\n  ship:\n    kind: gate\n    ask: always\n    options: [{id: ship, label: Ship it}]\n",
    )
    .unwrap();
    let git = HermeticGit::new(root.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.commit_all(&repo, "initial").unwrap();
    let engine = Engine::open(
        repo.clone(),
        root.path().join("person"),
        root.path().join("data"),
        Arc::new(InMemoryForge::new()),
        Arc::new(|| Timestamp::from_millis(1_740_000_000_000)),
        false,
        yunta_testkit::host::host_paths(root.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(Arc::new(|kind| Box::new(Answers(kind))));
    let engine = Arc::new(engine);
    let request = RunRequest {
        workflow: "ship".into(),
        ..RunRequest::default()
    };
    let run = engine
        .start_run(&request, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    let decision = &run.decisions.first().unwrap().id;
    let daemon =
        Dispatcher::new(engine, root.path().join("daemon.sock"), "alice".to_string()).unwrap();
    let mut pushed = daemon.subscribe_notifications();
    let mut spoken = daemon.shared_state().subscribe_voice();

    let person = |name: &str, role| AuthContext::remote_principal(name.to_string(), role, None);
    let alice = person("alice", Role::Runner);
    let about = json!({ "run_id": run.id });
    let ask = json!({ "run_id": run.id, "question": ASKED });
    call(&daemon, &alice, Method::SideChatAsk, ask.clone())
        .await
        .unwrap();
    let asked = tokio::time::timeout(PATIENCE, async {
        let mut after = Value::Null;
        loop {
            let params = json!({ "run_id": run.id, "after": after });
            let told = call(&daemon, &alice, Method::SideChatGet, params).await;
            let chat: SideChat = serde_json::from_value(told.unwrap()).unwrap();
            let last = chat.exchanges.last().unwrap().clone();
            if !matches!(last.state, ExchangeState::Answering { .. }) {
                return last;
            }
            after = json!(chat.mark);
        }
    })
    .await
    .unwrap();
    assert_eq!(
        (asked.question.as_str(), asked.answer.as_str()),
        (ASKED, TOLD)
    );

    let here = AuthContext::local_admin("alice".to_string());
    let project = json!({ "name": "payments", "path": repo });
    call(&daemon, &here, Method::ProjectAdd, project)
        .await
        .unwrap();
    let everybody = [
        // The person of this machine, who is the daemon's admin, is not a remote `alice`.
        here,
        person("root", Role::Admin),
        person("bob", Role::Runner),
        person("vera", Role::Viewer),
        AuthContext::remote_principal("ci".to_string(), Role::Admin, Some("payments".into())),
    ];
    let mut read = 0;
    for reader in &everybody {
        for method in Method::ALL {
            let looks = !method.is_internal()
                && (method.min_role() == Role::Viewer
                    || matches!(method, Method::AuditExport | Method::DaemonDiagnose));
            if !looks {
                continue;
            }
            let params = json!({
                "run_id": run.id, "decision_id": decision, "since_seq": 0, "limit": 1_000,
                "query": "ship",
            });
            let told = match call(&daemon, reader, *method, params).await {
                Ok(told) => {
                    read += 1;
                    told.to_string()
                }
                Err(refused) => format!("{refused:?}"),
            };
            for words in ["marmot", "capybara"] {
                assert!(
                    !told.contains(words),
                    "{} told {} `{words}`: {told}",
                    method.name(),
                    reader.actor_id
                );
            }
        }
    }
    assert!(
        read > 3 * everybody.len(),
        "only {read} calls were answered"
    );

    let vera = person("vera", Role::Viewer);
    for method in [Method::SideChatAsk, Method::SideChatStop] {
        let refused = call(&daemon, &vera, method, ask.clone()).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Forbidden, "{}", method.name());
    }
    let theirs = call(&daemon, &vera, Method::SideChatGet, about).await;
    assert_eq!(
        theirs.unwrap().pointer("/unavailable/code"),
        Some(&json!("side_chat_viewer"))
    );

    let log = json!({ "since_seq": 0, "limit": 1_000 });
    let log = call(
        &daemon,
        &person("root", Role::Admin),
        Method::AuditExport,
        log,
    )
    .await
    .unwrap()
    .to_string();
    assert!(log.contains("side_chat.ask"), "{log}");
    while let Ok(heard) = pushed.try_recv() {
        let heard = format!("{heard:?}");
        assert!(!heard.contains("marmot") && !heard.contains("capybara"));
    }
    let heard = spoken.try_recv();
    assert!(heard.is_err(), "a subscriber of the run heard {heard:?}");
}
