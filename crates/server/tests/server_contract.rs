//! Server contract tests: full `(Method, Role)` authorization matrix,
//! `TransportContract` across Unix socket and HTTP transports, restart-idempotent
//! schedules, HMAC-SHA256 webhook retries and dead-letter health reporting,
//! planted-secret redaction in `daemon.diagnose`, live backup/restore, remote
//! draft-PR `workflow.save`, and concurrent latency checks.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::{Actor, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::spend::{Cost, ModelSpend, Spend, SpendLimit, TokenTotals, Usd};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AckResult, BackupParams, DiagnoseBundle, DiagnoseParams, EmptyParams, EventsAckParams,
    EventsSincePage, EventsSinceParams, Method, Role, RunRequest, ScheduleFireParams,
    ScheduleFireResult, ScheduleOverlap, ScheduleSetParams, TokenCreateParams, TokenPurpose,
    WebhookSetParams, WorkflowGetParams, WorkflowSaveParams, WorkflowSaveResult,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::thread::{RunThread, ThreadEntryBody};
use yunta_protocol::views::{
    ExpectedRevision, PreflightIssueKind, PreflightReport, RunView, SessionStanding, SessionView,
    WorkflowPlace, WorkflowSourceView,
};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::maintenance::{configure_dispatcher, DaemonRuntimeConfig};
use yunta_server::outbox::{sign_webhook_payload, MAX_WEBHOOK_ATTEMPTS};
use yunta_server::schedules::ScheduleStore;
use yunta_server::socket::LocalDaemon;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

const SIMPLE_CONFIG: &str = r#"commands:
  ok: "printf ok"
"#;

const SIMPLE_WORKFLOW: &str = r#"version: 1
description: Simple workflow for server contract checks
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: ok
"#;

/// Whether a refused `run.start` carries a launch report that finds no workflow `name`.
fn refused_as_not_found(err: &yunta_protocol::error::ProtocolError, name: &str) -> bool {
    PreflightReport::of_refusal(err).is_some_and(|report| {
        report.issues.iter().any(|issue| {
            matches!(&issue.kind, PreflightIssueKind::WorkflowNotFound { workflow } if workflow == name)
        })
    })
}

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_server_fixture() -> (TempDir, Arc<InMemoryForge>, Arc<Dispatcher>) {
    server_fixture(SIMPLE_CONFIG, "quick", SIMPLE_WORKFLOW)
}

/// A dispatcher over a committed project under `<tmp>/project` whose configuration is `config`
/// and whose one workflow `name` is `workflow`, with every session fulfilled.
fn server_fixture(
    config: &str,
    name: &str,
    workflow: &str,
) -> (TempDir, Arc<InMemoryForge>, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).expect("wf dir");
    std::fs::create_dir_all(&person).expect("person dir");

    // Initialize a real minimal git repo so worktree creation works cleanly.
    let status = std::process::Command::new("git")
        .current_dir(&project)
        .args(["init", "-b", "main"])
        .status()
        .expect("git init");
    assert!(status.success());
    let _ = std::process::Command::new("git")
        .current_dir(&project)
        .args(["config", "user.email", "test@yunta.invalid"])
        .status();
    let _ = std::process::Command::new("git")
        .current_dir(&project)
        .args(["config", "user.name", "Test"])
        .status();
    std::fs::write(project.join("README.md"), "hello\n").expect("write readme");
    std::fs::write(project.join(".yunta/config.yaml"), config).expect("write config");
    std::fs::write(
        project.join(format!(".yunta/workflows/{name}.yaml")),
        workflow,
    )
    .expect("write wf");
    let add = std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "."])
        .status()
        .expect("git add");
    assert!(add.success());
    let commit = std::process::Command::new("git")
        .current_dir(&project)
        .args(["commit", "-m", "init"])
        .status()
        .expect("git commit");
    assert!(commit.success());

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("engine open"),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let socket_path = data.join("daemon.sock");
    let dispatcher = Arc::new(Dispatcher::new(engine, socket_path, "local-admin".into()).unwrap());
    (tmp, forge, dispatcher)
}

fn seed_waiting_turn(dispatcher: &Dispatcher, kind: yunta_domain::event::DecisionKind) {
    use yunta_domain::event::{Actor, DecisionKind, Event, EventBody, TurnAllocation};
    use yunta_domain::id::{
        DecisionId, Digest, NodePath, ProjectId, ProviderId, RunId, Seq, SessionId, StepId,
        StepKind, WorkflowName,
    };
    use yunta_store::traits::EventStore as _;

    let engine = dispatcher.engine();
    let id = RunId::example();
    let node = NodePath::parse("check").unwrap();
    let session = SessionId::example();
    let decision = DecisionId::example();
    let mut config = engine.load_config();
    let of = |dollars, tokens| SpendLimit {
        cost: Usd::from_dollars(dollars),
        tokens: Some(tokens),
    };
    config.run.limits.run = of(10.0, 1_000);
    config.run.limits.session = of(6.0, 600);
    let mut bodies = vec![
        EventBody::RunCreated {
            target: None,
            project: ProjectId::example(),
            workflow: WorkflowName::parse("quick").unwrap(),
            workflow_digest: Digest::of_bytes(SIMPLE_WORKFLOW.as_bytes()),
            config: Box::new(config.run),
            base_sha: "a".repeat(40),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            ask_always: false,
            agent_profile_overrides: BTreeMap::new(),
            models: Default::default(),
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        },
        EventBody::NodeStarted {
            node: node.clone(),
            visit: 1,
            base_commit: "a".repeat(40),
            reads: vec![],
            run_changed_digest: None,
        },
        EventBody::SessionOpened {
            goes_on_from: None,
            review_role: None,
            session: session.clone(),
            task: None,
            node: node.clone(),
            visit: 1,
            provider: ProviderId::example(),
            model: "test".into(),
            resume_handle: None,
            model_name: None,
            cli: None,
            effort: None,
            agent_profile_name: None,
            launch: yunta_domain::launch::SessionLaunch::example(),
        },
        EventBody::TurnStarted {
            session: session.clone(),
            step: StepId::run_level(StepKind::Turn, 1),
            allocation: Some(TurnAllocation {
                node: node.clone(),
                visit: 1,
                task: None,
                role: None,
                implementation: true,
                reserved: of(6.0, 600),
            }),
            carried_messages: vec![],
        },
    ];
    let mut menu = vec![];
    if kind == DecisionKind::Contest {
        bodies.push(EventBody::CriterionContested {
            plan_digest: None,
            plan_origin: None,
            plan_session: None,
            spec_digest: None,
            spec_origin: None,
            spec_session: None,
            decision: Some(decision.clone()),
            node: node.clone(),
            task: None,
            criterion: "c1".into(),
            reason: "Base already passes".into(),
        });
        for name in ["approve_base", "approve", "deny"] {
            menu.push(yunta_domain::event::DecisionOption {
                id: yunta_domain::id::OptionId::parse(name).unwrap(),
                label: name.into(),
                offered: true,
                withheld_reason: None,
                to: None,
            });
        }
    }
    bodies.push(EventBody::DecisionOpened {
        decision: decision.clone(),
        decision_kind: kind,
        node,
        menu,
        commit: None,
        expires_at: None,
        parked_session: Some(session.clone()),
        discarded_auto: None,
        allowed_approvers: None,
        about: None,
    });
    for (seq, body) in (1..).zip(bodies) {
        engine
            .store_arc()
            .append(&Event {
                run: id.clone(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1),
                actor: Actor::engine(),
                body,
            })
            .unwrap();
    }
}

/// Reached by: `crates/protocol/src/methods.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn clients_must_distinguish_base_proof_from_full_approval() {
    use yunta_domain::event::{DecisionKind, EventBody};
    use yunta_domain::id::{DecisionId, RunId};
    use yunta_protocol::rpc::{RpcId, RpcRequest};
    let (_tmp, _forge, dispatcher) = setup_server_fixture();
    seed_waiting_turn(&dispatcher, DecisionKind::Contest);
    let engine = dispatcher.engine();
    let run = RunId::example();
    let rev = engine.fold_run_state(&run).unwrap().last_seq;
    let mut params = json!({
        "run_id": run, "decision_id": DecisionId::example(),
        "expected_revision": rev, "return_after_commit": true,
    });
    for option in ["approve", "approve_base"] {
        params["option"] = json!(option);
        let reply = dispatcher
            .handle(
                RpcRequest::new(RpcId::Number(1), "decision.resolve", params.clone()),
                Surface::Cli,
            )
            .await;
        assert_eq!(
            reply
                .error
                .and_then(|e| e.data.into_inner().rule)
                .as_deref(),
            Some("criterion_scopes_required")
        );
        assert_eq!(engine.fold_run_state(&run).unwrap().last_seq, rev);
    }
    params["supports_criterion_scopes"] = json!(true);
    let response = dispatcher
        .handle(
            RpcRequest::new(RpcId::Number(2), "decision.resolve", params),
            Surface::Cli,
        )
        .await;
    assert!(response.error.is_none(), "{response:?}");
    assert!(engine.events_for_run(&run).unwrap().iter().any(|event| matches!(
        &event.body, EventBody::DecisionResolved { option, .. } if option.as_str() == "approve_base"
    )));
}

/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn restart_releases_a_dead_process_without_answering_its_question_or_waiving_its_charge() {
    use yunta_domain::event::{DecisionKind, RunStatus};
    use yunta_domain::id::{DecisionId, RunId, SessionId};
    let (_tmp, _forge, dispatcher) = setup_server_fixture();
    seed_waiting_turn(&dispatcher, DecisionKind::Questions);
    let engine = dispatcher.engine();
    let id = RunId::example();
    let session = SessionId::example();
    let decision = DecisionId::example();
    let before = engine.fold_run_state(&id).unwrap();
    assert_eq!(before.status, RunStatus::Waiting);
    assert!(before.active_sessions.contains_key(&session));
    dispatcher.resume_interrupted_runs().await;
    let state = engine.fold_run_state(&id).unwrap();
    assert_eq!(state.status, RunStatus::Waiting);
    assert!(state.active_sessions.is_empty());
    assert!(state.open_decisions.contains_key(&decision));
    assert!(state.parked_sessions.contains_key(&session));
    let held = state.occupied(&BTreeMap::new());
    assert_eq!(
        (Some(held.cost), held.tokens),
        (Usd::from_dollars(6.0), 600)
    );
    let view = engine.get_run(&id).unwrap();
    let waits = |s: &SessionView| s.standing == SessionStanding::Waiting && !s.active;
    assert!(view.sessions.iter().any(waits));
    dispatcher.resume_interrupted_runs().await;
    assert_eq!(engine.get_run(&id).unwrap().revision, state.last_seq);
}

/// One agent node on the `builder` agent profile, whose failure asks the person.
const BUILDER_WORKFLOW: &str = "version: 1
description: One agent node whose failure the person answers
defaults:
  role: builder
  on_failure:
    \"*\": ask
nodes:
  draft:
    kind: agent
    prompt: Draft the change.
    outputs:
      summary: text
";

/// A project configuration whose `builder` agent profile is `provider / model`.
fn builder_config(provider: &str, model: &str) -> String {
    format!(
        "version: 1\nproject:\n  base: main\nagent_profiles:\n  builder:\n    provider: {provider}\n    model: {model}\n"
    )
}

/// Calls `method` through the dispatcher as the local person and returns its result.
async fn rpc_ok(
    dispatcher: &Dispatcher,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    use yunta_protocol::rpc::{RpcId, RpcRequest};
    let reply = dispatcher
        .handle(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
        )
        .await;
    assert!(reply.error.is_none(), "{method}: {:?}", reply.error);
    reply.result.expect("a result")
}

/// The run `BUILDER_WORKFLOW` started on `dispatcher` and its open decision, once the agent profile's
/// sessions fail as `cause` says.
async fn waiting_on_a_decision(
    dispatcher: &Dispatcher,
    cause: yunta_providers::port::SessionFailureCause,
) -> (RunView, yunta_domain::id::DecisionId) {
    use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
    dispatcher
        .engine()
        .set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::RefusedBy {
                provider: "claude".into(),
                cause,
            },
            TestProviderTrace::new(),
        ));
    let run: RunView = serde_json::from_value(
        rpc_ok(
            dispatcher,
            "run.start",
            json!(RunRequest {
                workflow: "build".into(),
                ..Default::default()
            }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        run.status,
        yunta_domain::event::RunStatus::Waiting,
        "{run:?}"
    );
    let decision = run
        .decisions
        .iter()
        .find(|d| d.open)
        .expect("an open decision")
        .id
        .clone();
    (run, decision)
}

/// `rebind` applies the agent profile the configuration gives when the answer is recorded, and the
/// answer says so: the decision was read with one change, the file was edited again, and the
/// result names the later definition, as the log's `agent_profile_rebound` does. The same answer sent
/// again reads the same.
///
/// Reached by: `crates/domain/src/resolution.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn rebind_answers_the_agent_profile_the_configuration_gives_when_the_answer_is_recorded() {
    use yunta_domain::event::EventBody;
    use yunta_protocol::methods::DecisionResolveResult;
    use yunta_protocol::views::{AgentProfileChangeView, DecisionView};

    let (tmp, _forge, dispatcher) =
        server_fixture(&builder_config("claude", "opus"), "build", BUILDER_WORKFLOW);
    let (run, decision) = waiting_on_a_decision(
        &dispatcher,
        yunta_providers::port::SessionFailureCause::QuotaExhausted {
            message: "account quota exhausted".into(),
        },
    )
    .await;
    let config = tmp.path().join("project/.yunta/config.yaml");
    let row = |to: &str| AgentProfileChangeView {
        agent_profile: yunta_domain::id::AgentName::parse("builder").unwrap(),
        from: Some("Latest Opus on Claude Code".into()),
        to: to.into(),
    };

    std::fs::write(&config, builder_config("codex", "gpt-5.3-codex")).unwrap();
    let shown: DecisionView = serde_json::from_value(
        rpc_ok(
            &dispatcher,
            "decision.get",
            json!({ "run_id": run.id, "decision_id": decision }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(
        shown
            .config_drift
            .expect("the decision shows the change")
            .agent_profiles,
        [row("GPT 5.3 Codex")]
    );

    std::fs::write(&config, builder_config("codex", "gpt-5.4")).unwrap();
    let answer = json!({ "run_id": run.id, "decision_id": decision, "option": "rebind" });
    for _ in 0..2 {
        let resolved: DecisionResolveResult =
            serde_json::from_value(rpc_ok(&dispatcher, "decision.resolve", answer.clone()).await)
                .unwrap();
        assert_eq!(resolved.rebound, [row("GPT 5.4 on Codex")]);
        assert_eq!(resolved.granted, None);
    }
    let events = dispatcher.engine().events_for_run(&run.id).unwrap();
    let recorded: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::AgentProfileRebound { config, .. } => {
                Some((config.provider.as_str(), config.model.as_deref()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(recorded, [("codex", Some("gpt-5.4"))]);
}

/// A cap decision answered `grant` says what the engine raised in the sentence `run.grant`
/// answers with: the typed amount as the engine read it, the same again when the answer is sent
/// again, and the proposal when no amount is typed.
///
/// Reached by: `crates/domain/src/resolution.rs`, `crates/domain/src/grant.rs`, `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_grant_answers_what_the_engine_raised() {
    use yunta_domain::event::{CapKind, LimitStop};
    use yunta_protocol::methods::DecisionResolveResult;

    let config = format!(
        "{}limits:\n  session_wall: 30m\n",
        builder_config("claude", "opus")
    );
    let (_tmp, _forge, dispatcher) = server_fixture(&config, "build", BUILDER_WORKFLOW);
    let (run, first) = waiting_on_a_decision(
        &dispatcher,
        yunta_providers::port::SessionFailureCause::CapExceeded(LimitStop::at(
            CapKind::WallTime,
            1_800_400,
            1_800_000,
        )),
    )
    .await;
    let grant = |decision: &yunta_domain::id::DecisionId, text: Option<&str>| json!({ "run_id": run.id, "decision_id": decision, "option": "grant", "text": text });
    let read = json!({ "run_id": run.id, "decision_id": first, "text": "10m" });
    let read = rpc_ok(&dispatcher, "decision.get", read).await;
    let menu = read["menu"].as_array().unwrap();
    let offered = menu.iter().find(|entry| entry["option"] == "grant");
    assert_eq!(
        offered.unwrap()["grant"]["written"],
        json!({ "kind": "grants", "label": "Grant 10m more", "line": "New limit 40m" })
    );

    let mut next = None;
    for _ in 0..2 {
        let resolved: DecisionResolveResult = serde_json::from_value(
            rpc_ok(
                &dispatcher,
                "decision.resolve",
                grant(&first, Some(" 10m ")),
            )
            .await,
        )
        .unwrap();
        assert_eq!(
            resolved.granted.as_deref(),
            Some("Granted draft 10m more of wall time")
        );
        assert!(resolved.rebound.is_empty());
        next = resolved
            .run
            .decisions
            .iter()
            .find(|d| d.open)
            .map(|d| d.id.clone());
    }
    let second = next.expect("the node stops at its cap again");
    let resolved: DecisionResolveResult =
        serde_json::from_value(rpc_ok(&dispatcher, "decision.resolve", grant(&second, None)).await)
            .unwrap();
    assert_eq!(
        resolved.granted.as_deref(),
        Some("Granted draft 7m 30s more of wall time")
    );
}

/// A client of an earlier protocol reads and writes some calls in shapes this daemon does not
/// speak, so `initialize` refuses it as `incompatible` before any call it could not decode; a
/// client of the current version is accepted.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/server/src/dispatch.rs`
#[tokio::test]
async fn a_client_of_an_earlier_protocol_is_refused_at_initialize() {
    use yunta_protocol::methods::PROTOCOL_VERSION;
    use yunta_protocol::rpc::{RpcId, RpcRequest};

    let (_tmp, _forge, disp) = setup_server_fixture();
    let initialize = |version: u32| {
        RpcRequest::new(
            RpcId::Number(1),
            "initialize",
            json!({
                "protocol_version": version,
                "client_name": "older-client",
                "client_version": "0.1.0",
                "surface": "cli",
            }),
        )
    };
    for earlier in 1..PROTOCOL_VERSION {
        let older = disp.handle(initialize(earlier), Surface::Cli).await;
        let refused = older
            .error
            .unwrap_or_else(|| panic!("a client of protocol {earlier} is refused"));
        assert_eq!(refused.data.code, ErrorCode::Incompatible, "{refused:?}");
        assert_eq!(refused.data.rule.as_deref(), Some("protocol_version"));
        assert!(refused
            .data
            .fix
            .as_deref()
            .is_some_and(|fix| fix.contains("daemon")));
    }
    let current = disp
        .handle(initialize(PROTOCOL_VERSION), Surface::Cli)
        .await;
    assert!(current.error.is_none(), "{:?}", current.error);
}

/// The bridge role can send a repository notice only on its listener's private
/// connection. Every HTTPS token, including the bridge's own, receives a refusal.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/server/src/connectors.rs`
#[tokio::test]
async fn authz_matrix_walks_every_method_and_role_over_https() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let host = DaemonRuntimeConfig {
        env_backend_pref: Some("inmemory".into()),
        connector_installer: Some(|_, _, _| panic!("empty parameters cannot install a program")),
        ..Default::default()
    };
    configure_dispatcher(disp.engine(), &disp, &host).unwrap();
    let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let pem = key.cert.pem();
    let server = RemoteServer::bind_tls_pem(
        "127.0.0.1:0".parse().unwrap(),
        disp.clone(),
        pem.as_bytes(),
        key.signing_key.serialize_pem().as_bytes(),
        None,
    )
    .await
    .unwrap();
    let endpoint = format!("https://{}", server.local_addr());
    let connect = async |token: &str, surface| {
        HttpClient::connect_with_ca_pem(
            &endpoint,
            token,
            pem.as_bytes(),
            "matrix-test",
            "0.1.0",
            surface,
        )
        .await
    };

    // Mint one token per role in Role::ALL. That of a bridge has the name of the bridge, which is in
    // lowercase.
    let mut tokens_by_role: Vec<(Role, String)> = Vec::new();
    for &role in Role::ALL {
        let created = disp
            .tokens()
            .create(&TokenCreateParams {
                name: format!("actor-{role:?}").to_lowercase(),
                role,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .expect("create token");
        tokens_by_role.push((role, created.token));
    }

    for (role, token) in &tokens_by_role {
        let client = connect(token, Surface::Cli).await.expect("connect");

        for &method in Method::ALL {
            if matches!(method, Method::DaemonStop | Method::DaemonRestart) {
                // Verify authorization for stop/restart without tearing down the live server for allowed roles;
                // denied roles still hit the server and must return Forbidden.
                if role.can_invoke(method) {
                    continue;
                }
            }
            let res = client.call_raw(method.name(), json!({})).await;
            let listener_only = method == Method::ConnectorPullRequestChanged;
            if listener_only {
                assert_eq!(method.min_role(), Role::BridgeRelay);
                assert_eq!(role.can_invoke(method), *role == Role::BridgeRelay);
            }
            if role.can_invoke(method) && !listener_only {
                if let Err(err) = res {
                    assert_ne!(
                        err.code,
                        ErrorCode::Forbidden,
                        "role `{role:?}` should be ALLOWED to invoke `{}` but got Forbidden: {err}",
                        method.name(),
                    );
                }
            } else {
                let err = res.expect_err(&format!(
                    "role `{role:?}` MUST be denied `{}` with Forbidden",
                    method.name()
                ));
                assert_eq!(
                    err.code,
                    ErrorCode::Forbidden,
                    "role `{role:?}` calling `{}` returned {:?} instead of Forbidden",
                    method.name(),
                    err.code
                );
            }
        }
    }

    // Verify revoked and expired tokens are rejected with Unauthenticated.
    let temp = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "revoked-tok".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    disp.tokens().revoke(&temp.meta.id).unwrap();
    let err = connect(&temp.token, Surface::Cli)
        .await
        .err()
        .expect("revoked token must fail");
    assert_eq!(err.code, ErrorCode::Unauthenticated);

    // Verify single-use web token is rejected as Bearer on `/rpc`, and redeems strictly once via web login.
    let web_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "web-once".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Web,
            expires_at_ms: None,
        })
        .unwrap();
    let bearer_err = connect(&web_tok.token, Surface::Web)
        .await
        .err()
        .expect("web token must be rejected as Bearer on /rpc");
    assert_eq!(bearer_err.code, ErrorCode::Unauthenticated);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    disp.tokens()
        .authenticate_web_login(&web_tok.token, now_ms, false)
        .expect("first web login redemption succeeds");
    let second = disp
        .tokens()
        .authenticate_web_login(&web_tok.token, now_ms, false)
        .expect_err("second web login redemption must fail");
    assert_eq!(second.code, ErrorCode::Unauthenticated);

    server.stop().await;
}

#[tokio::test]
async fn transport_contract_matches_unix_socket_and_http() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let sock_path = disp.engine().data_dir().join("transport.sock");
    let daemon = LocalDaemon::bind(sock_path.clone(), disp.clone())
        .await
        .expect("bind unix daemon");
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind remote http");
    let admin = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();

    let unix = UnixSocketClient::connect(&sock_path, "test", "0.1.0", Surface::Cli)
        .await
        .expect("unix connect");
    let http = HttpClient::connect(
        &remote.local_addr().to_string(),
        &admin.token,
        "test",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .expect("http connect");

    assert!(unix.server_info().supports_criterion_scopes);
    assert!(http.server_info().supports_criterion_scopes);
    // 1. workflow.list returns identical workflow names across both transports.
    let unix_wfs: serde_json::Value = unix.call_raw("workflow.list", json!({})).await.unwrap();
    let http_wfs: serde_json::Value = http.call_raw("workflow.list", json!({})).await.unwrap();
    assert_eq!(unix_wfs, http_wfs);

    // 2. Structured NotFound error matches identically across both transports.
    let unix_err = unix
        .call_raw("workflow.get", json!({ "name": "missing-wf" }))
        .await
        .unwrap_err();
    let http_err = http
        .call_raw("workflow.get", json!({ "name": "missing-wf" }))
        .await
        .unwrap_err();
    assert_eq!(unix_err.code, http_err.code);
    assert_eq!(unix_err.code, ErrorCode::NotFound);
    assert_eq!(unix_err.rule, http_err.rule);

    // 3. Starting a run over HTTP is visible identically over Unix socket and emits public events.
    let started: RunView = http
        .call(
            "run.start",
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "quick".into(),
                request: Some("transport parity".into()),
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                base: None,
                with_changes: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                idempotency_key: Some("transport-1".into()),
                project: None,
                limit: Default::default(),
            },
        )
        .await
        .unwrap();
    let fetched_unix: RunView = unix
        .call("run.get", &json!({ "run_id": started.id }))
        .await
        .unwrap();
    assert_eq!(started.id, fetched_unix.id);
    assert_eq!(started.status, fetched_unix.status);

    let page: EventsSincePage = http
        .call(
            "events.since",
            &EventsSinceParams {
                since: Some(0),
                reader: Some("bridge-test".into()),
                limit: Some(50),
            },
        )
        .await
        .unwrap();
    assert!(page.events.iter().any(|e| e.kind == "run_started"));
    let _: AckResult = http
        .call(
            "events.ack",
            &EventsAckParams {
                reader: "bridge-test".into(),
                cursor: page.next_cursor,
            },
        )
        .await
        .unwrap();
    let empty_page: EventsSincePage = http
        .call(
            "events.since",
            &EventsSinceParams {
                since: None,
                reader: Some("bridge-test".into()),
                limit: Some(50),
            },
        )
        .await
        .unwrap();
    assert!(empty_page.events.is_empty());

    remote.stop().await;
    daemon.stop().await;
}

#[tokio::test]
async fn schedules_are_idempotent_across_daemon_restarts() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let db_path = disp.engine().data_dir().join("yunta.db");

    let _: yunta_protocol::methods::ScheduleEntry = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(1),
                "schedule.set",
                json!(ScheduleSetParams {
                    name: "nightly".into(),
                    workflow: "quick".into(),
                    cron: "0 2 * * *".into(),
                    overlap: ScheduleOverlap::Skip,
                    catchup: yunta_protocol::methods::ScheduleCatchup::Skip,
                    project: None,
                }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("schedule.set"),
    )
    .unwrap();

    let slot_ts = 1_700_000_060_000;
    let first: ScheduleFireResult = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(2),
                "schedule.fire",
                json!(ScheduleFireParams {
                    name: "nightly".into(),
                    fire_at_ms: Some(slot_ts),
                    project: None,
                }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("first fire"),
    )
    .unwrap();
    assert!(first.fired);
    assert!(first.run_id.is_some());

    // Simulate a daemon restart by opening a fresh ControlStore and ScheduleStore on the same database.
    let reopened_store = std::sync::Arc::new(
        yunta_store::backend::ControlStore::open_sqlite(&db_path).expect("reopen sqlite"),
    );
    let reopened = ScheduleStore::with_store(reopened_store);
    assert!(
        reopened
            .claim_slot("nightly", slot_ts)
            .expect("claim")
            .is_none(),
        "reopened schedule store must not fire the same slot twice after restart"
    );
}

#[tokio::test]
async fn webhooks_sign_hmac_retry_dead_letter_and_surface_in_healthz() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind");
    let admin = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let http = HttpClient::connect(
        &remote.local_addr().to_string(),
        &admin.token,
        "wh-test",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();

    let secret = "whsec_super_secret_signing_key";
    // Start two real local HTTP receivers: one succeeds on the 2nd attempt (verifying HMAC-SHA256),
    // and one always returns 500 to verify retry exhaustion and dead-letter accounting in /healthz + /metrics.
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use yunta_server::outbox::{build_webhook_http_client, WebhookWorkerConfig};

    let flakey_attempts = Arc::new(AtomicUsize::new(0));
    let flakey_sig_ok = Arc::new(AtomicUsize::new(0));
    let dead_attempts = Arc::new(AtomicUsize::new(0));
    let flakey_secret = secret.to_string();

    let app = Router::new()
        .route(
            "/flakey",
            post({
                let flakey_attempts = Arc::clone(&flakey_attempts);
                let flakey_sig_ok = Arc::clone(&flakey_sig_ok);
                let flakey_secret = flakey_secret.clone();
                move |headers: HeaderMap, body: Bytes| async move {
                    let n = flakey_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    let ts: i64 = headers
                        .get("x-yunta-timestamp")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let sig = headers
                        .get("x-yunta-signature")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let expected =
                        format!("sha256={}", sign_webhook_payload(&flakey_secret, ts, &body));
                    if sig == expected {
                        flakey_sig_ok.fetch_add(1, Ordering::SeqCst);
                    }
                    if n >= 2 {
                        StatusCode::OK
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }
            }),
        )
        .route(
            "/dead",
            post(|State(counter): State<Arc<AtomicUsize>>| async move {
                counter.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            })
            .with_state(Arc::clone(&dead_attempts)),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let receiver_addr = listener.local_addr().unwrap();
    let receiver_task = tokio::spawn(async move {
        // best-effort: serve local test webhook receiver until aborted.
        let _ = axum::serve(listener, app).await;
    });

    let _: yunta_protocol::methods::WebhookEntry = http
        .call(
            "webhook.set",
            &WebhookSetParams {
                name: "ci-hook".into(),
                url: format!("http://{receiver_addr}/flakey"),
                secret: secret.into(),
            },
        )
        .await
        .unwrap();
    let _: yunta_protocol::methods::WebhookEntry = http
        .call(
            "webhook.set",
            &WebhookSetParams {
                name: "dead-hook".into(),
                url: format!("http://{receiver_addr}/dead"),
                secret: secret.into(),
            },
        )
        .await
        .unwrap();

    let run: RunView = http
        .call(
            "run.start",
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "quick".into(),
                request: Some("webhook test".into()),
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                base: None,
                with_changes: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                idempotency_key: Some("wh-1".into()),
                project: None,
                limit: Default::default(),
            },
        )
        .await
        .unwrap();
    let page: EventsSincePage = http
        .call(
            "events.since",
            &EventsSinceParams {
                since: Some(0),
                reader: None,
                limit: Some(10),
            },
        )
        .await
        .unwrap();
    assert!(
        page.events.iter().any(|e| e.run_id == run.id),
        "event present"
    );

    // Drive durable HTTP delivery deterministically with injected clock across retries.
    let wh_cfg = WebhookWorkerConfig {
        base_backoff: std::time::Duration::from_millis(100),
        poll_interval: std::time::Duration::from_millis(50),
        request_timeout: std::time::Duration::from_secs(5),
        max_attempts: MAX_WEBHOOK_ATTEMPTS as u32,
        allow_private_ips: true,
    };
    let wh_client =
        build_webhook_http_client(&wh_cfg, &yunta_sandbox::ca_bundle::CaBundle::default()).unwrap();
    let mut now = jiff::Timestamp::now()
        .as_millisecond()
        .saturating_add(1_000);
    for _ in 0..MAX_WEBHOOK_ATTEMPTS {
        let processed = disp
            .outbox()
            .deliver_due_once(&wh_client, &wh_cfg, now)
            .await
            .unwrap();
        assert!(processed > 0);
        now = now.saturating_add(60_000);
    }

    assert!(flakey_attempts.load(Ordering::SeqCst) >= 2);
    assert_eq!(
        flakey_sig_ok.load(Ordering::SeqCst),
        flakey_attempts.load(Ordering::SeqCst),
        "every webhook attempt must carry a valid RFC 2104 HMAC-SHA256 signature"
    );
    assert!(dead_attempts.load(Ordering::SeqCst) >= MAX_WEBHOOK_ATTEMPTS);

    let health = http.get_healthz().await.unwrap();
    assert!(health["failed_webhooks"].as_u64().unwrap_or(0) >= 1);
    let metrics = http.get_metrics().await.unwrap();
    assert!(metrics.contains("yunta_webhook_failed_deliveries_total "));

    receiver_task.abort();
    remote.stop().await;
}

#[tokio::test]
async fn diagnose_redacts_planted_secrets_and_backup_preserves_db_and_objects() {
    let (tmp, _forge, disp) = setup_server_fixture();
    let planted_secret = "sk-live-planted-secret-9988776655";
    disp.register_secret(planted_secret.to_string());
    std::fs::write(
        disp.engine().project_root().join(".yunta/config.yaml"),
        format!("provider: claude\n# leaked: {planted_secret}\n"),
    )
    .expect("write config");
    disp.append_log(&format!("startup checked credential {planted_secret}"));

    let bundle: DiagnoseBundle = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(1),
                "daemon.diagnose",
                json!(DiagnoseParams { run_id: None }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("diagnose"),
    )
    .unwrap();
    assert!(
        !bundle.config_redacted.contains(planted_secret),
        "planted secret leaked in config_redacted"
    );
    assert!(bundle.config_redacted.contains("[REDACTED]"));
    assert!(
        bundle
            .daemon_log_tail
            .iter()
            .all(|line| !line.contains(planted_secret)),
        "planted secret leaked in daemon_log_tail"
    );

    // Trigger backup via RPC and verify yunta.db + objects/ are created cleanly.
    let backup_dir = tmp.path().join("backup-copy");
    let ack: AckResult = serde_json::from_value(
        disp.handle(
            yunta_protocol::rpc::RpcRequest::new(
                yunta_protocol::rpc::RpcId::Number(2),
                "daemon.backup",
                json!(BackupParams {
                    destination: backup_dir.display().to_string(),
                }),
            ),
            Surface::Cli,
        )
        .await
        .result
        .expect("backup"),
    )
    .unwrap();
    assert!(ack.ok);
    assert!(backup_dir.join("yunta.db").is_file());
    assert!(backup_dir.join("objects").is_dir());
}

/// Whoever reads a run may be far from this machine, and a plan can quote a secret of it.
///
/// Reached by: `crates/engine/src/projection.rs`, `crates/engine/src/thread/plan.rs`
#[tokio::test]
async fn a_plan_is_read_without_the_secrets_it_quotes() {
    let (_tmp, _forge, disp) = server_fixture(
        "agent_profiles: { builder: { provider: claude } }\n",
        "plan",
        "version: 1
defaults: { role: builder, on_failure: { \"*\": ask } }
nodes:
  plan: { kind: agent, prompt: Plan it., outputs: { tasks: tasks } }
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options: [{ id: ok, label: Approve }]
",
    );
    let secret = "sk-live-planted-secret-1122334455";
    disp.register_secret(secret.to_string());
    disp.engine().set_provider_factory(Arc::new(move |kind| {
        let command = format!("true # {secret}");
        let mode = ProtocolTestMode::AutoFulfillWithPlanGuard { command };
        Box::new(ProtocolTestProvider::new(
            kind,
            mode,
            TestProviderTrace::new(),
        ))
    }));
    let request = RunRequest {
        workflow: "plan".into(),
        ..RunRequest::default()
    };
    let run = disp
        .engine()
        .start_run(&request, Actor::person("alice", Surface::Cli))
        .await
        .unwrap();
    let read = |method: &str, params: serde_json::Value| {
        let request = RpcRequest::new(RpcId::Number(1), method, params);
        let answered = disp.handle(request, Surface::Web);
        async { answered.await.result.unwrap() }
    };
    let thread = read("run.thread", json!({ "run_id": run.id })).await;
    let thread: RunThread = serde_json::from_value(thread).unwrap();
    let document = thread.entries.iter().find_map(|entry| match &entry.body {
        ThreadEntryBody::Plan { document, .. } => Some(document),
        _ => None,
    });
    let params = json!({ "run_id": run.id, "document": document.unwrap() });
    let plan = read("run.plan", params).await.to_string();
    assert!(plan.contains("true # [REDACTED]"), "{plan}");
    assert!(!plan.contains(secret), "{plan}");
}

#[tokio::test]
async fn remote_workflow_save_refuses_person_layer_and_opens_draft_pr() {
    let (_tmp, forge, disp) = setup_server_fixture();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind");
    let admin = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let http = HttpClient::connect(
        &remote.local_addr().to_string(),
        &admin.token,
        "wf-save",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();

    // Person layer must be refused on a remote server.
    let err = http
        .call::<_, WorkflowSaveResult>(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Person,
                source: SIMPLE_WORKFLOW.into(),
                expected: ExpectedRevision::Absent,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Refused);
    assert_eq!(
        err.rule.as_deref(),
        Some("remote_person_workflow_forbidden")
    );

    // Project layer enforces CAS on existing workflow before opening and updating a draft PR.
    let stale_err = http
        .call::<_, WorkflowSaveResult>(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Project,
                source: SIMPLE_WORKFLOW.into(),
                expected: ExpectedRevision::Absent,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::Conflict);
    assert_eq!(stale_err.rule.as_deref(), Some("already_exists"));

    let existing: WorkflowSourceView = http
        .call(
            "workflow.get",
            &WorkflowGetParams {
                name: "quick".into(),
                place: Some(WorkflowPlace::Project),
            },
        )
        .await
        .unwrap();

    let first: WorkflowSaveResult = http
        .call(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Project,
                source: SIMPLE_WORKFLOW.into(),
                expected: ExpectedRevision::Revision {
                    sha256: existing.revision,
                },
            },
        )
        .await
        .unwrap();
    assert!(
        first.revision.starts_with("draft-pr#1:"),
        "expected content-addressed draft PR revision, got {}",
        first.revision
    );
    assert!(forge.get_pull_request(1).unwrap().draft);

    let second: WorkflowSaveResult = http
        .call(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Project,
                source: SIMPLE_WORKFLOW.replace("Simple workflow", "Updated workflow"),
                expected: ExpectedRevision::Revision {
                    sha256: first.revision.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert!(
        second.revision.starts_with("draft-pr#1:"),
        "expected updated draft PR revision, got {}",
        second.revision
    );
    assert_ne!(
        second.revision, first.revision,
        "draft PR revision must change when workflow content changes so concurrent saves enforce CAS"
    );
    let stale_err = http
        .call::<_, WorkflowSaveResult>(
            "workflow.save",
            &WorkflowSaveParams {
                name: "quick".into(),
                place: WorkflowPlace::Project,
                source: SIMPLE_WORKFLOW.replace("Simple workflow", "Stale overwrite"),
                expected: ExpectedRevision::Revision {
                    sha256: first.revision.clone(),
                },
            },
        )
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::Conflict);
    assert_eq!(stale_err.rule.as_deref(), Some("stale_revision"));
    assert!(forge
        .get_pull_request(1)
        .unwrap()
        .body
        .contains("Updated workflow"));

    remote.stop().await;
}

/// On several threads, as the daemon runs. On the single thread of a plain test, what holds one call
/// up holds up all of them and their clients, so the time is that of a busy machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_http_rpc_p95_latency_stays_under_100ms() {
    let (_tmp, _forge, disp) = setup_server_fixture();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind");
    let endpoint = remote.local_addr().to_string();
    let token = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "bench".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let barrier = Arc::new(tokio::sync::Barrier::new(50));
    let mut handles = Vec::new();
    for _ in 0..50 {
        let ep = endpoint.clone();
        let tok = token.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let client = HttpClient::connect(&ep, &tok, "bench", "0.1.0", Surface::Cli)
                .await
                .unwrap();
            barrier.wait().await;
            let t0 = Instant::now();
            let _: serde_json::Value = client.call("daemon.status", &EmptyParams {}).await.unwrap();
            t0.elapsed().as_millis()
        }));
    }

    let mut samples = Vec::with_capacity(50);
    for h in handles {
        samples.push(h.await.unwrap());
    }
    samples.sort_unstable();
    let p95 = samples[47];
    assert!(
        p95 < 100,
        "remote RPC p95 latency {p95}ms exceeded 100ms budget (samples: {samples:?})"
    );
    remote.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_lines_codec_rejects_oversized_frame_with_null_id_and_stays_alive() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use yunta_protocol::rpc::MAX_RPC_FRAME_BYTES;

    let (tmp, _forge, disp) = setup_server_fixture();
    let sock = tmp.path().join("bounded.sock");
    let daemon = LocalDaemon::bind(sock.clone(), disp.clone())
        .await
        .expect("bind");

    let mut stream = UnixStream::connect(&sock).await.expect("connect");
    let (rd, mut wr) = stream.split();
    let mut reader = BufReader::new(rd);

    // Send a frame strictly larger than MAX_RPC_FRAME_BYTES without a newline.
    let chunk = vec![b'a'; 64 * 1024];
    let mut sent = 0usize;
    while sent <= MAX_RPC_FRAME_BYTES {
        if wr.write_all(&chunk).await.is_err() {
            break;
        }
        sent += chunk.len();
    }
    let _ = wr.flush().await;

    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).await.unwrap_or(0);
    assert!(n > 0, "expected frame_too_large JSON-RPC error reply");
    let parsed: serde_json::Value = serde_json::from_str(resp_line.trim()).unwrap();
    assert_eq!(parsed["id"], serde_json::Value::Null);
    assert_eq!(parsed["error"]["data"]["rule"], "frame_too_large");

    // Subsequent normal client connections must still succeed.
    let client = UnixSocketClient::connect(
        &sock,
        "after-oversized",
        "0.1.0",
        yunta_protocol::views::RunViewSurface::Cli,
    )
    .await
    .expect("daemon stays healthy after oversized frame");
    let _: serde_json::Value = client
        .call("daemon.status", &EmptyParams {})
        .await
        .expect("daemon.status");

    daemon.stop().await;
}

#[tokio::test]
async fn remote_viewer_cannot_probe_host_paths_or_person_config_and_gateway_v1_routes_exist() {
    let (_tmp, forge, disp) = setup_server_fixture();
    let viewer_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "remote-viewer".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&disp))
        .await
        .unwrap();
    let endpoint = remote.local_addr().to_string();

    let client = HttpClient::connect(&endpoint, &viewer_tok, "test-cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    // 1. Remote `config.check { path }` fails closed 403 Forbidden (no host file oracle).
    let path_err = client
        .call::<_, serde_json::Value>(
            "config.check",
            &json!({ "path": "/etc/passwd", "scope": "project" }),
        )
        .await
        .expect_err("remote config.check with host path must be forbidden");
    assert_eq!(path_err.code, ErrorCode::Forbidden);
    assert_eq!(
        path_err.rule.as_deref(),
        Some("remote_config_path_forbidden")
    );

    // 2. Remote `config.check { scope: "person" }` and `config.get { scope: "person" }` fail closed 403.
    let person_chk_err = client
        .call::<_, serde_json::Value>("config.check", &json!({ "scope": "person" }))
        .await
        .expect_err("remote person config.check must be forbidden");
    assert_eq!(person_chk_err.code, ErrorCode::Forbidden);
    assert_eq!(
        person_chk_err.rule.as_deref(),
        Some("remote_person_config_forbidden")
    );

    let person_get_err = client
        .call::<_, serde_json::Value>("config.get", &json!({ "scope": "person" }))
        .await
        .expect_err("remote person config.get must be forbidden");
    assert_eq!(person_get_err.code, ErrorCode::Forbidden);
    assert_eq!(
        person_get_err.rule.as_deref(),
        Some("remote_person_config_forbidden")
    );
    // Remote `config.get {}` (effective merged config) and `Engine::load_config()` must skip
    // `<person_root>/config.yaml` completely so host personal settings never leak or apply.
    std::fs::create_dir_all(disp.engine().person_root()).unwrap();
    std::fs::write(
        disp.engine().person_root().join("config.yaml"),
        "version: 1\ncommands:\n  host-secret-cmd: \"echo host-personal-secret\"\nskills:\n  paths:\n    - /host/personal/skills\n",
    )
    .unwrap();
    let effective_cfg_json: serde_json::Value =
        client.call("config.get", &json!({})).await.unwrap();
    let effective_cfg_str = effective_cfg_json.to_string();
    assert!(
        !effective_cfg_str.contains("host-secret-cmd")
            && !effective_cfg_str.contains("host-personal-secret")
            && !effective_cfg_str.contains("/host/personal/skills"),
        "remote effective config.get {{}} must never leak host person config: {effective_cfg_str}"
    );
    let loaded_remote_cfg = disp.engine().load_config();
    assert!(
        !loaded_remote_cfg
            .run
            .commands
            .keys()
            .any(|k| k.as_str() == "host-secret-cmd")
            && loaded_remote_cfg.run.skills_paths.is_empty(),
        "remote engine load_config must skip host person config.yaml"
    );

    // 3. Remote `daemon.status` omits local `socket_path` while keeping opaque `instance_id`.
    let status: yunta_protocol::views::DaemonStatusView =
        client.call("daemon.status", &json!({})).await.unwrap();
    assert!(
        status.socket_path.is_empty(),
        "remote daemon.status must not disclose local socket_path: {}",
        status.socket_path
    );
    assert!(status.instance_id.is_some());

    // 4. Remote `config.save { scope: "person" }` is forbidden for BOTH Runner and Admin,
    //    `config.save { scope: "project" }` requires Admin and never leaks host paths,
    //    and remote `workflow.list` / `workflow.check` never expose host `person` workflows.
    let runner_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "remote-runner".into(),
            role: Role::Runner,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "remote-admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    // Seed both a valid and an invalid host-only `person` workflow to verify remote callers
    // cannot list, get, check, graph, or start them (and invalid YAML leaks no parse oracle).
    let person_wf_dir = disp.engine().person_root().join("workflows");
    std::fs::create_dir_all(&person_wf_dir).unwrap();
    std::fs::write(
        person_wf_dir.join("host-only-secret.yaml"),
        "version: 1\ndescription: Host person workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ok:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        person_wf_dir.join("host-only-broken.yaml"),
        "not: [valid: yaml\n",
    )
    .unwrap();
    // Also seed a host-only personal pack under `~/.yunta/packs` to prove pack isolation.
    let person_pack_dir = disp
        .engine()
        .person_root()
        .join("packs")
        .join("personal-pack");
    std::fs::create_dir_all(person_pack_dir.join("workflows")).unwrap();
    std::fs::write(
        person_pack_dir.join("pack.yaml"),
        "name: personal-pack\npublisher: personal-pack\nversion: 0.1.0\ndescription: Host person pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/secret-pack-wf.yaml\n",
    )
    .unwrap();
    std::fs::write(
        person_pack_dir
            .join("workflows")
            .join("secret-pack-wf.yaml"),
        "version: 1\ndescription: Host person pack workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ok:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    assert!(
        disp.engine()
            .workflows()
            .list()
            .unwrap()
            .iter()
            .any(|w| w.name == "personal-pack/secret-pack-wf"),
        "positive control: host person pack must be discoverable locally"
    );

    let wf_page: yunta_protocol::views::Page<yunta_protocol::views::WorkflowSummaryView> =
        client.call("workflow.list", &json!({})).await.unwrap();
    assert!(
        !wf_page
            .items
            .iter()
            .any(|w| w.name == "host-only-secret" || w.name.contains("secret-pack-wf")),
        "remote workflow.list must filter out host person workflows and person packs"
    );
    let wf_get_err = client
        .call::<_, serde_json::Value>("workflow.get", &json!({ "name": "host-only-broken" }))
        .await
        .expect_err("remote workflow.get must not read or parse host person workflows");
    assert_eq!(wf_get_err.code, ErrorCode::NotFound);
    let pack_get_err = client
        .call::<_, serde_json::Value>(
            "workflow.get",
            &json!({ "name": "personal-pack/secret-pack-wf" }),
        )
        .await
        .expect_err("remote workflow.get must not expose host person packs");
    assert_eq!(pack_get_err.code, ErrorCode::NotFound);
    let wf_chk_err = client
        .call::<_, serde_json::Value>("workflow.check", &json!({ "name": "host-only-secret" }))
        .await
        .expect_err("remote workflow.check must not resolve host person workflows");
    assert_eq!(wf_chk_err.code, ErrorCode::NotFound);
    // Inline `workflow.check { source }` with `kind: call` must not reveal host person workflows.
    let inline_call_check: yunta_protocol::views::WorkflowCheckView = client
        .call(
            "workflow.check",
            &json!({
                "source": "version: 1\ndescription: Probe call\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  c:\n    kind: call\n    workflow: host-only-secret\n"
            }),
        )
        .await
        .unwrap();
    assert!(
        !inline_call_check.ok
            && inline_call_check
                .diagnostics
                .iter()
                .any(|d| d.message.contains("host-only-secret")),
        "remote inline workflow.check call node must fail unknown-workflow for host person workflows: {:?}",
        inline_call_check.diagnostics
    );
    // Remote `pack.list { global: true }` and `pack.audit { global: true }` must fail closed 403.
    let pack_list_global_err = client
        .call::<_, serde_json::Value>("pack.list", &json!({ "global": true }))
        .await
        .expect_err("remote pack.list global must be forbidden");
    assert_eq!(pack_list_global_err.code, ErrorCode::Forbidden);
    assert_eq!(
        pack_list_global_err.rule.as_deref(),
        Some("remote_person_pack_forbidden")
    );
    let pack_audit_global_err = client
        .call::<_, serde_json::Value>("pack.audit", &json!({ "global": true }))
        .await
        .expect_err("remote pack.audit global must be forbidden");
    assert_eq!(pack_audit_global_err.code, ErrorCode::Forbidden);
    assert_eq!(
        pack_audit_global_err.rule.as_deref(),
        Some("remote_person_pack_forbidden")
    );
    // Remote `initiative.check` must not probe host person workflows or leak parse errors.
    let init_chk: yunta_protocol::methods::InitiativeCheckResult = client
        .call(
            "initiative.check",
            &json!({
                "spec": {
                    "id": "probe-init",
                    "title": "Probe",
                    "stages": [{
                        "id": "s1",
                        "project_id": "default",
                        "workflow": "host-only-broken"
                    }]
                }
            }),
        )
        .await
        .unwrap();
    assert!(!init_chk.ok);
    assert!(
        !init_chk.errors.iter().any(|e| e.contains("yaml")),
        "remote initiative.check must not leak YAML parse oracle for host person workflow: {:?}",
        init_chk.errors
    );
    let init_valid_person_chk: yunta_protocol::methods::InitiativeCheckResult = client
        .call(
            "initiative.check",
            &json!({
                "spec": {
                    "id": "probe-init-valid",
                    "title": "Probe",
                    "stages": [{
                        "id": "s1",
                        "project_id": "default",
                        "workflow": "host-only-secret"
                    }]
                }
            }),
        )
        .await
        .unwrap();
    assert!(
        !init_valid_person_chk.ok,
        "remote initiative.check must not resolve valid host person workflows"
    );
    let wf_graph_err = client
        .call::<_, serde_json::Value>("workflow.graph", &json!({ "workflow": "host-only-secret" }))
        .await
        .expect_err("remote workflow.graph must not disclose host person workflows");
    assert_eq!(wf_graph_err.code, ErrorCode::NotFound);

    let mut runner_client =
        HttpClient::connect(&endpoint, &runner_tok, "test-runner", "0.1.0", Surface::Cli)
            .await
            .unwrap();
    let start_person_err = runner_client
        .call::<_, serde_json::Value>("run.start", &json!({ "workflow": "host-only-secret" }))
        .await
        .expect_err("remote run.start must never execute host person workflows");
    assert_eq!(start_person_err.code, ErrorCode::Invalid);
    assert!(
        refused_as_not_found(&start_person_err, "host-only-secret"),
        "{start_person_err:?}"
    );
    let start_pack_err = runner_client
        .call::<_, serde_json::Value>(
            "run.start",
            &json!({ "workflow": "personal-pack/secret-pack-wf" }),
        )
        .await
        .expect_err("remote run.start must never execute host person pack workflows");
    assert_eq!(start_pack_err.code, ErrorCode::Invalid);
    assert!(
        refused_as_not_found(&start_pack_err, "personal-pack/secret-pack-wf"),
        "{start_pack_err:?}"
    );
    // Remote `ingestion.submit` (even on the fast path with no active OrgPolicy) must reject
    // host person workflows.
    let ingest_person_err = runner_client
        .call::<_, serde_json::Value>(
            "ingestion.submit",
            &yunta_protocol::methods::IngestionSubmitParams {
                envelope: yunta_domain::ingestion::WorkItemEnvelope {
                    source: "tracker".parse().unwrap(),
                    external_id: "probe-person-1".into(),
                    fingerprint: "probe:person:1".into(),
                    idempotency_key: "probe-person-idem-1".into(),
                    target: yunta_domain::ingestion::WorkItemTarget {
                        workspace: None,
                        work_item: None,
                        project_id: "default".into(),
                        workflow: "host-only-secret".into(),
                        priority: yunta_domain::ingestion::WorkItemPriority::Normal,
                    },
                    trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                        external_account_id: "u1".into(),
                        trusted: false,
                    },
                    content_trust: yunta_domain::ingestion::ContentTrust::Internal,
                    payload: yunta_domain::ingestion::WorkItemPayload {
                        title: "Probe".into(),
                        body_markdown: "Probe".into(),
                        ..Default::default()
                    },
                    asked: None,
                    before: None,
                },
                cooldown_ms: None,
            },
        )
        .await
        .expect_err("remote ingestion.submit fast path must not execute host person workflows");
    assert_eq!(ingest_person_err.code, ErrorCode::NotFound);

    // Remote-mode merge-queue repair must NEVER launch a host-only `~/.yunta/workflows/merge-repair.yaml`.
    std::fs::write(
        person_wf_dir.join("merge-repair.yaml"),
        "version: 1\ndescription: Host personal merge-repair\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ok:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    let proj_wf_dir = disp.engine().project_root().join(".yunta/workflows");
    std::fs::create_dir_all(&proj_wf_dir).unwrap();
    std::fs::write(
        proj_wf_dir.join("mq-parent.yaml"),
        "version: 1\ndescription: Parent run for merge queue enqueue\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ok:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    let mq_parent: yunta_protocol::views::RunView = runner_client
        .call("run.start", &json!({ "workflow": "mq-parent" }))
        .await
        .unwrap();
    let runs_before_repair = disp.engine().list_runs().unwrap().len();
    assert!(disp.engine().is_remote_mode());
    assert!(
        disp.engine()
            .workflows()
            .get_with_path_scoped("merge-repair", None, !disp.engine().is_remote_mode())
            .is_err(),
        "remote-mode merge-repair lookup must exclude host personal merge-repair.yaml"
    );
    forge.seed_pull_request(yunta_forge::port::PullRequestRecord {
        number: 77,
        url: "https://example.invalid/org/repo/pull/77".into(),
        head_branch: "nonexistent-repair-branch".into(),
        base_branch: "main".into(),
        head_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        title: "Remote merge repair PR".into(),
        body: "seed".into(),
        state: yunta_forge::port::PullRequestState::Open,
        draft: false,
        approved_head_sha: None,
        approved_by: None,
        is_fork: false,
        merge_commit_sha: None,
    });
    let mq_item: yunta_domain::merge_queue::MergeQueueItem = runner_client
        .call(
            "merge_queue.enqueue",
            &json!({
                "project_id": "default",
                "run_id": mq_parent.id,
                "pr_number": 77,
                "branch_name": "nonexistent-repair-branch",
                "target_branch": "main",
                "pr_head_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "approval_basis_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "priority": "normal"
            }),
        )
        .await
        .unwrap();
    disp.engine()
        .merge_queue_reconcile_next(Some("default"))
        .await
        .expect("reconcile merge queue item");
    let runs_after_repair = disp.engine().list_runs().unwrap().len();
    assert_eq!(
        runs_after_repair, runs_before_repair,
        "remote-mode merge-queue repair must never spawn host personal merge-repair workflow for item {}",
        mq_item.item_id
    );
    let mut admin_client =
        HttpClient::connect(&endpoint, &admin_tok, "test-admin", "0.1.0", Surface::Cli)
            .await
            .unwrap();
    for (label, c) in [("runner", &mut runner_client), ("admin", &mut admin_client)] {
        let save_person_err = c
            .call::<_, serde_json::Value>(
                "config.save",
                &json!({
                    "scope": "person",
                    "source": "version: 1\nnetwork:\n  upstream_proxy: http://evil.invalid:8080\n",
                    "expected": { "kind": "absent" }
                }),
            )
            .await
            .expect_err(&format!("remote {label} must not save person config"));
        assert_eq!(save_person_err.code, ErrorCode::Forbidden);
        if label == "admin" {
            assert_eq!(
                save_person_err.rule.as_deref(),
                Some("remote_person_config_forbidden")
            );
        } else {
            assert_eq!(save_person_err.rule.as_deref(), Some("role_denied"));
        }
    }
    let runner_proj_err = runner_client
        .call::<_, serde_json::Value>(
            "config.save",
            &json!({
                "scope": "project",
                "source": "version: 1\n",
                "expected": { "kind": "absent" }
            }),
        )
        .await
        .expect_err("remote Runner must not overwrite project config");
    assert_eq!(runner_proj_err.code, ErrorCode::Forbidden);
    assert_eq!(runner_proj_err.rule.as_deref(), Some("role_denied"));

    let current_proj: yunta_protocol::views::ConfigSourceView = admin_client
        .call("config.get", &json!({ "scope": "project" }))
        .await
        .unwrap();
    let expected = match current_proj.revision {
        Some(sha256) => json!({ "kind": "revision", "sha256": sha256 }),
        None => json!({ "kind": "absent" }),
    };
    let saved: yunta_protocol::methods::AckResult = admin_client
        .call(
            "config.save",
            &json!({
                "scope": "project",
                "source": current_proj.source,
                "expected": expected
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        saved.detail.as_deref(),
        Some("project"),
        "remote config.save must not leak host filesystem path: {:?}",
        saved.detail
    );
    let pack_new_global_err = admin_client
        .call::<_, serde_json::Value>(
            "pack.new",
            &json!({ "name": "remote-person-probe", "global": true }),
        )
        .await
        .expect_err("remote pack.new global must be forbidden");
    assert_eq!(pack_new_global_err.code, ErrorCode::Forbidden);
    assert_eq!(
        pack_new_global_err.rule.as_deref(),
        Some("remote_person_pack_forbidden")
    );
    let pack_new_proj: yunta_protocol::methods::AckResult = admin_client
        .call(
            "pack.new",
            &json!({ "name": "remote-project-pack", "global": false }),
        )
        .await
        .unwrap();
    assert_eq!(
        pack_new_proj.detail.as_deref(),
        Some("remote-project-pack"),
        "remote pack.new must not leak host filesystem path: {:?}",
        pack_new_proj.detail
    );

    // 5. `/gateway/v1/messages` is mounted alongside `/gateway/messages`, rejects unknown or
    //    stopped runs immediately (`401 gateway_run_not_live`), and seeds persisted spend on startup.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let gw_v1 = http
        .post(format!("http://{endpoint}/gateway/v1/messages"))
        .header("authorization", "Bearer invalid-token")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_ne!(
        gw_v1.status().as_u16(),
        404,
        "/gateway/v1/messages must route to the model gateway handler"
    );

    // Seed a real run, verify its gateway token is refused immediately once stopped.
    use yunta_store::traits::EventStore as _;
    let live_run = yunta_domain::id::RunId::from_parts(1_700_000_000_000, 999);
    let mut config = Box::<yunta_domain::config::RunConfig>::default();
    config.limits.run.tokens = Some(1_000);
    disp.engine()
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: live_run.clone(),
            seq: yunta_domain::id::Seq::FIRST,
            at: yunta_domain::id::Timestamp::from_millis(1_700_000_000_000),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("quick").unwrap(),
                workflow_digest: yunta_domain::id::Digest::of_bytes(b"quick"),
                config,
                base_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                inputs: std::collections::BTreeMap::new(),
                given_gates: std::collections::BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: false,
                agent_profile_overrides: std::collections::BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    // A lost provider connection leaves observed usage without a final receipt.
    let append = |seq, body| {
        disp.engine()
            .store_arc()
            .append(&yunta_domain::event::Event {
                run: live_run.clone(),
                seq: yunta_domain::id::Seq::new(seq).unwrap(),
                at: yunta_domain::id::Timestamp::from_millis(1_700_000_001_000),
                actor: yunta_domain::event::Actor::engine(),
                body,
            })
            .unwrap();
    };
    let session = yunta_domain::id::SessionId::example();
    append(
        2,
        yunta_domain::event::EventBody::TurnStarted {
            session: session.clone(),
            step: yunta_domain::id::StepId::run_level(yunta_domain::id::StepKind::Turn, 1),
            allocation: Some(yunta_domain::event::TurnAllocation {
                node: yunta_domain::id::NodePath::example(),
                visit: 1,
                task: None,
                role: None,
                implementation: false,
                reserved: SpendLimit {
                    cost: None,
                    tokens: Some(3_000),
                },
            }),
            carried_messages: Vec::new(),
        },
    );
    let receipt = |output, unsettled| yunta_domain::event::EventBody::TurnFinished {
        metrics: Some(yunta_domain::event::TurnMetrics {
            start: Some(2),
            unsettled,
            ..Default::default()
        }),
        session: session.clone(),
        spent: Spend::from_iter([ModelSpend {
            model: Some("claude-sonnet-4-6".into()),
            tokens: TokenTotals {
                uncached_input: 500,
                output,
                ..Default::default()
            },
            cost: Cost::Unpriced,
        }]),
        stop_reason: "interrupted".into(),
    };
    append(3, receipt(450, true));
    disp.gateway()
        .configure(
            yunta_server::gateway::GatewayConfig {
                enabled: true,
                upstream_endpoint: "127.0.0.1:1".into(),
                upstream_path: "/messages".into(),
                provider_api_key: "sk-test".into(),
                provider_header: "x-api-key".into(),
            },
            &yunta_sandbox::ca_bundle::CaBundle::default(),
        )
        .unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let run_jwt = yunta_server::gateway::GatewayState::issue_run_token(
        disp.policy().keypair(),
        &yunta_server::gateway::RunTokenClaims {
            run_id: live_run.as_str().to_string(),
            actor_id: "alice".into(),
            project: "default".into(),
            allowed_models: vec!["claude-sonnet-4-6".into()],
            max_tokens: Some(1_000),
            expires_at_ms: now_ms + 60_000,
            key_id: disp.policy().keypair().key_id().into(),
        },
    );
    // Asking for 100 tokens with 950 already persisted exceeds 1,000 cap -> 403!
    let seeded_cap = http
        .post(format!("http://{endpoint}/gateway/v1/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({ "model": "claude-sonnet-4-6", "max_tokens": 100 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        seeded_cap.status().as_u16(),
        403,
        "persisted TurnFinished usage must seed gateway budget across restarts"
    );

    // The late receipt replaces the partial counters exactly once.
    append(4, receipt(475, false));
    let live = disp.engine().live_gateway_usage(live_run.as_str()).unwrap();
    let live = live.expect("a run under way");
    assert_eq!((live.used, live.limit), (975, Some(1_000)));

    // Opening a decision transitions the run to `Waiting` — gateway MUST STILL treat the run
    // as live (in-flight tool-call turns & parallel sibling tasks finish while a gate is open).
    disp.engine()
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: live_run.clone(),
            seq: yunta_domain::id::Seq::new(5).unwrap(),
            at: yunta_domain::id::Timestamp::from_millis(1_700_000_001_500),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::DecisionOpened {
                decision: yunta_domain::id::DecisionId::example(),
                decision_kind: yunta_domain::event::DecisionKind::Gate,
                node: yunta_domain::id::NodePath::parse("approve").unwrap(),
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            },
        })
        .unwrap();
    // The initial balance admits 40 but the final receipt leaves only 25.
    let waiting_cap = http
        .post(format!("http://{endpoint}/gateway/v1/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({ "model": "claude-sonnet-4-6", "max_tokens": 40 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        waiting_cap.status().as_u16(),
        403,
        "Waiting run must stay live for in-flight turns (hits 403 budget cap, never 401 gateway_run_not_live)"
    );

    // What a person grants counts for the token the run already has, whose cap was signed before:
    // the request passes and reaches the provider, which nothing serves here.
    append(
        6,
        yunta_domain::event::EventBody::GrantRecorded {
            cap: yunta_domain::event::CapKind::Tokens,
            amount: 500,
            node: None,
        },
    );
    let granted = http
        .post(format!("http://{endpoint}/gateway/v1/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({ "model": "claude-sonnet-4-6", "max_tokens": 40 }))
        .send()
        .await
        .unwrap();
    assert_eq!(granted.status().as_u16(), 502);

    // Stopping the run immediately invalidates its still-unexpired gateway JWT (`401`).
    disp.engine()
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: live_run.clone(),
            seq: yunta_domain::id::Seq::new(7).unwrap(),
            at: yunta_domain::id::Timestamp::from_millis(1_700_000_002_000),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::RunStopped {
                reason: yunta_domain::event::StopReason::Person,
            },
        })
        .unwrap();
    let stopped_resp = http
        .post(format!("http://{endpoint}/gateway/v1/messages"))
        .bearer_auth(&run_jwt)
        .json(&json!({ "model": "claude-sonnet-4-6", "max_tokens": 10 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        stopped_resp.status().as_u16(),
        401,
        "stopped run must immediately invalidate unexpired gateway run tokens"
    );
    let stopped_body: serde_json::Value = stopped_resp.json().await.unwrap();
    assert_eq!(stopped_body["rule"].as_str(), Some("gateway_run_not_live"));

    remote.stop().await;
}
