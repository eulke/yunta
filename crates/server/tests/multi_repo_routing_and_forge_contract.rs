//! Contract tests for multi-repository local routing, strict local-only `project_root`
//! enforcement, trusted connector selection, per-project `ForgeFactory`,
//! shared runtime state, fail-closed project/run routing with deleted-repo historical
//! reads, per-project `resume_interrupted_runs`, and paginated `run.events`.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_client::core::ClientCore;
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::{Actor, Event, EventBody, RunStatus, Surface};
use yunta_domain::id::{BridgeName, ProjectId, RunId, Seq, Timestamp, WorkflowName};
use yunta_engine::engine::{load_trusted_layers, Clock, Engine};
use yunta_forge::port::{CommitCheckSpec, ForgeFactory, ForgePort, InMemoryForge, PullRequestSpec};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    InitializeParams, Method, Role, RunEventsParams, RunRequest, TokenCreateParams, TokenPurpose,
    PROTOCOL_VERSION,
};
use yunta_protocol::rpc::{parse_frame, RpcId, RpcRequest};
use yunta_protocol::views::{Page, RunView};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::maintenance::{DaemonRuntimeConfig, DaemonService, MaintenanceContext};
use yunta_server::socket::LocalDaemon;
use yunta_store::traits::{BlobStore, EventStore};
use yunta_testkit::parity::until;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn init_git_repo(dir: &Path, config_yaml: &str, workflows: &[(&str, &str)]) {
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::write(dir.join(".yunta/config.yaml"), config_yaml).unwrap();
    for (name, body) in workflows {
        std::fs::write(dir.join(".yunta/workflows").join(name), body).unwrap();
    }
    std::fs::write(dir.join("README.md"), "repo\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
}

fn git_origin(root: &Path, url: &str) {
    let git = yunta_workspace::git::HermeticGit::new(
        root.join(".git/scratch"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(root, &["remote", "add", "origin", url]).unwrap();
}

/// Test `ForgeFactory` returning an isolated [`InMemoryForge`] per canonicalized project root.
struct PerProjectMemoryForgeFactory {
    forges: Mutex<BTreeMap<PathBuf, Arc<InMemoryForge>>>,
}

impl PerProjectMemoryForgeFactory {
    fn new() -> Self {
        Self {
            forges: Mutex::new(BTreeMap::new()),
        }
    }

    fn forge_for(&self, root: &Path) -> Arc<InMemoryForge> {
        let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut map = self.forges.lock().unwrap();
        Arc::clone(
            map.entry(canon)
                .or_insert_with(|| Arc::new(InMemoryForge::new())),
        )
    }
}

impl ForgeFactory for PerProjectMemoryForgeFactory {
    fn build_for_project(&self, _: &str, project_root: &Path) -> Arc<dyn ForgePort> {
        self.forge_for(project_root)
    }
}

const FAST_WF_A: &str = r#"version: 1
description: Repo A fast workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step-a:
    kind: command
    run: ok-a
"#;

const FAST_WF_B: &str = r#"version: 1
description: Repo B fast workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step-b:
    kind: command
    run: ok-b
"#;

const GATE_WF_B: &str = r#"version: 1
description: Repo B gated workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step-b:
    kind: command
    run: ok-b
  approve-b:
    kind: gate
    after: [step-b]
    ask: always
    options:
      - { id: ship, label: Ship }
"#;

#[tokio::test]
async fn initialize_project_root_is_local_unix_only_and_backwards_compatible() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    init_git_repo(
        &repo_a,
        "version: 1\ncommands:\n  ok-a: \"true\"\n",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    init_git_repo(
        &repo_b,
        "version: 1\ncommands:\n  ok-b: \"true\"\n",
        &[("wf-b.yaml", FAST_WF_B)],
    );

    // 1. Frame backwards-compatibility: omitting `project_root` never emits the key on the wire,
    //    and unknown top-level envelope keys remain rejected with `invalid_frame`.
    let mut core = ClientCore::new("old-cli", "0.1.0", Surface::Cli);
    let init_req = core.build_initialize().unwrap();
    assert!(
        init_req.params.get("project_root").is_none(),
        "default InitializeParams must omit project_root for older daemon compatibility"
    );
    let bad_envelope = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "daemon.status",
        "params": {},
        "project_root": repo_b.display().to_string(),
    });
    let err = parse_frame(bad_envelope.to_string().as_bytes()).unwrap_err();
    assert_eq!(err.rule.as_deref(), Some("invalid_frame"));

    // 2. Start Ready daemon rooted at repo_a + HTTP/WS RemoteServer.
    let engine = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "alice".into()).unwrap());
    let service = DaemonService::ready(Arc::clone(&disp));
    let remote = RemoteServer::bind_service("127.0.0.1:0".parse().unwrap(), Arc::clone(&service))
        .await
        .unwrap();
    let admin = AuthContext::local_admin("alice".to_string());
    let tok_resp = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "token.create",
                serde_json::to_value(TokenCreateParams {
                    name: "remote-admin".into(),
                    role: Role::Admin,
                    project: None,
                    expires_at_ms: None,
                    purpose: TokenPurpose::Service,
                })
                .unwrap(),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    let tok_val = tok_resp.result.unwrap();
    let tok_secret = tok_val["token"].as_str().unwrap().to_string();

    // 3. Remote HTTP `/rpc` MUST reject `InitializeParams.project_root` with `Forbidden`.
    let http_client = reqwest::Client::new();
    let rpc_url = format!("http://{}/rpc", remote.local_addr());
    let init_body = RpcRequest::new(
        RpcId::Number(2),
        "initialize",
        serde_json::to_value(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: "remote-cli".into(),
            client_version: "0.1.0".into(),
            surface: Surface::Cli,
            project_root: Some(repo_b.display().to_string()),
        })
        .unwrap(),
    );
    let http_res: Value = http_client
        .post(&rpc_url)
        .bearer_auth(&tok_secret)
        .json(&init_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        http_res["error"]["data"]["code"].as_str(),
        Some("forbidden")
    );
    assert_eq!(
        http_res["error"]["data"]["rule"].as_str(),
        Some("remote_project_root_forbidden")
    );

    // 4. Remote WebSocket `/ws` MUST also reject `InitializeParams.project_root` with `Forbidden`.
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message;
    let ws_url = format!("ws://{}/ws", remote.local_addr());
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req.headers_mut().insert(
        "Authorization",
        format!("Bearer {tok_secret}").parse().unwrap(),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    ws_stream
        .send(Message::Text(
            serde_json::to_string(&init_body).unwrap().into(),
        ))
        .await
        .unwrap();
    let ws_reply = ws_stream.next().await.unwrap().unwrap();
    let ws_json: Value = serde_json::from_str(ws_reply.to_text().unwrap()).unwrap();
    assert_eq!(ws_json["error"]["data"]["code"].as_str(), Some("forbidden"));
    assert_eq!(
        ws_json["error"]["data"]["rule"].as_str(),
        Some("remote_project_root_forbidden")
    );
    drop(ws_stream);
    remote.stop().await;

    // 5. Maintenance Mode MUST also reject remote `InitializeParams.project_root`.
    let maint_service = DaemonService::new_maintenance(MaintenanceContext {
        project_root: repo_a.clone(),
        person_dir: person.clone(),
        data_dir: data.clone(),
        db_path: data.join("yunta.db"),
        socket_path: sock.clone(),
        actor_id: "alice".into(),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("home")),
        forge: Arc::new(InMemoryForge::new()),
        forge_factory: None,
        clock: fixed_clock(),
        runtime_cfg: DaemonRuntimeConfig::default(),
        reason: "maintenance test".into(),
        initial_plan: yunta_protocol::views::MigrationPlanView {
            ready: false,
            maintenance_mode: true,
            schema_version: 7,
            supported_schema_version: 7,
            projection_version: 1,
            supported_projection_version: 1,
            items: Vec::new(),
        },
    });
    let remote_auth = AuthContext::remote_principal("remote-admin".into(), Role::Admin, None);
    let maint_resp = maint_service
        .handle_with_auth(init_body.clone(), Surface::Web, &remote_auth)
        .await;
    let maint_err = maint_resp
        .error
        .expect("maintenance must reject remote project_root")
        .data;
    assert_eq!(maint_err.code, ErrorCode::Forbidden);
    assert_eq!(
        maint_err.rule.as_deref(),
        Some("remote_project_root_forbidden")
    );

    // 6. Local Unix socket with `project_root = repo_b` routes `workflow.list` to repo_b!
    let daemon = LocalDaemon::bind(sock.clone(), Arc::clone(&disp))
        .await
        .unwrap();
    let client_b = UnixSocketClient::connect_with_project_root(
        &sock,
        "cli",
        "0.1.0",
        Surface::Cli,
        Some(&repo_b),
    )
    .await
    .unwrap();
    let wfs_b: Value = client_b
        .call_raw(Method::WorkflowList.name(), json!({}))
        .await
        .unwrap();
    let names_b: Vec<&str> = wfs_b["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(names_b.contains(&"wf-b"), "expected wf-b, got {names_b:?}");
    assert!(
        !names_b.contains(&"wf-a"),
        "repo_b connection must not list repo_a workflows: {names_b:?}"
    );
    drop(client_b);
    daemon.stop().await;
}

/// A daemon that excludes person settings still respects the organization selection.
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/config.rs`
#[test]
fn trusted_connector_selection_respects_layer_precedence_and_person_scope() {
    let tmp = TempDir::new().unwrap();
    let person = tmp.path().join("person");
    let machine = tmp.path().join("machine-config.yaml");
    let data = tmp.path().join("data");
    let organization = data.join("org-config.yaml");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(&organization, "version: 1\n").unwrap();
    let selected = || {
        load_trusted_layers(&machine, &data, Some(&person))
            .run
            .forge
            .connector
    };
    assert_eq!(selected(), None);

    std::fs::write(&machine, "version: 1\nforge: {connector: machine}\n").unwrap();
    assert_eq!(selected(), Some(BridgeName::parse("machine").unwrap()));
    std::fs::write(&organization, "version: 1\nforge: {connector: team}\n").unwrap();
    assert_eq!(selected(), Some(BridgeName::parse("team").unwrap()));
    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nforge: {connector: personal}\n",
    )
    .unwrap();
    assert_eq!(selected(), Some(BridgeName::parse("personal").unwrap()));
    assert_eq!(
        load_trusted_layers(&machine, &data, None)
            .run
            .forge
            .connector,
        Some(BridgeName::parse("team").unwrap()),
        "a daemon without a person uses the organization connector"
    );
}

/// The daemon routes PR operations and recovery to the repository that owns the run.
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/maintenance.rs`
#[tokio::test]
async fn per_project_forge_factory_and_per_project_resume() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    init_git_repo(
        &repo_a,
        "version: 1\ncommands:\n  ok-a: \"true\"\n",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    init_git_repo(
        &repo_b,
        "version: 1\ncommands:\n  ok-b: \"true\"\n",
        &[("gate-b.yaml", GATE_WF_B)],
    );
    git_origin(&repo_a, "https://git.example/acme/repo-a.git");
    git_origin(&repo_b, "git@git.example:acme/repo-b.git");

    let factory = Arc::new(PerProjectMemoryForgeFactory::new());
    let engine_a = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            data.clone(),
            factory.build_for_project("default", &repo_a),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine_a.set_forge_factory(Arc::clone(&factory) as Arc<dyn ForgeFactory>);

    // Child engine for repo_b receives repo_b's own forge and shares run-indexed runtime maps.
    let engine_b = engine_a.for_project_root("repo-b", repo_b.clone()).unwrap();
    for (engine, name) in [(engine_a.as_ref(), "repo-a"), (&engine_b, "repo-b")] {
        assert_eq!(
            engine.cached_repository_origin(&engine.load_config().run.forge),
            Some((
                ProjectId::from_origin(&format!("git.example/acme/{name}")),
                format!("acme/{name}"),
            )),
        );
    }
    let pr_b = engine_b
        .forge()
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/feat-b".into(),
                base_branch: "main".into(),
                title: "Repo B PR".into(),
                body: "body".into(),
                draft: true,
            },
            "abc1234",
        )
        .unwrap();
    engine_b
        .forge()
        .publish_commit_check(
            pr_b.number,
            &CommitCheckSpec {
                sha: "abc1234".into(),
                context: "yunta/verify-b".into(),
                state: "success".into(),
                description: "repo-b check".into(),
                workflow_digest: "sha256:aaa".into(),
                receipt_digest: "sha256:bbb".into(),
            },
        )
        .unwrap();
    assert!(
        factory
            .forge_for(&repo_a)
            .checks_for(pr_b.number)
            .is_empty(),
        "repo-b forge actions must never bleed into repo-a forge"
    );
    assert_eq!(
        factory.forge_for(&repo_b).checks_for(pr_b.number).len(),
        1,
        "repo-b forge must receive repo-b check"
    );

    // Register repo-b and seed an interrupted `Running` run belonging to repo-b with an
    // in-flight `NodeStarted` event to verify mid-node recovery across daemon restart.
    let disp1 =
        Arc::new(Dispatcher::new(Arc::clone(&engine_a), sock.clone(), "alice".into()).unwrap());
    let admin = AuthContext::local_admin("alice".to_string());
    let _ = disp1
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "project.add",
                json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();

    let wf_src_b = std::fs::read_to_string(repo_b.join(".yunta/workflows/gate-b.yaml")).unwrap();
    let wf_digest_b = engine_a
        .blobs()
        .put(wf_src_b.as_bytes(), 64 * 1024)
        .unwrap();
    let head_b = String::from_utf8(
        Command::new("git")
            .current_dir(&repo_b)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let interrupted_b = RunId::example();
    engine_a
        .store_arc()
        .append(&Event {
            run: interrupted_b.clone(),
            seq: Seq::FIRST,
            at: Timestamp::from_millis(1_760_000_000_000),
            actor: Actor::person("alice", Surface::Cli),
            body: EventBody::RunCreated {
                target: None,
                project: ProjectId::from_origin("proj-b"),
                workflow: WorkflowName::parse("gate-b").unwrap(),
                workflow_digest: wf_digest_b,
                config: Box::new(engine_b.load_config().run),
                base_sha: head_b.clone(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("proj-b".into()),
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    engine_a
        .store_arc()
        .append(&Event {
            run: interrupted_b.clone(),
            seq: Seq::new(2).unwrap(),
            at: Timestamp::from_millis(1_760_000_000_001),
            actor: Actor::engine(),
            body: EventBody::NodeStarted {
                node: yunta_domain::id::NodePath::from_node(
                    &yunta_domain::id::NodeId::parse("step-b").unwrap(),
                ),
                visit: 1,
                base_commit: head_b.clone(),
                reads: Vec::new(),
                run_changed_digest: None,
            },
        })
        .unwrap();
    drop(disp1);
    drop(engine_b);
    drop(engine_a);

    // Reopen a brand new Engine + Dispatcher rooted at repo_a (simulating daemon restart!).
    let engine_restarted = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            data.clone(),
            factory.build_for_project("default", &repo_a),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine_restarted.set_forge_factory(Arc::clone(&factory) as Arc<dyn ForgeFactory>);
    let disp2 = Arc::new(
        Dispatcher::new(Arc::clone(&engine_restarted), sock.clone(), "alice".into()).unwrap(),
    );

    let resumed = disp2.resume_interrupted_runs().await;
    assert!(
        resumed.contains(&interrupted_b),
        "restart must resume proj-b run on proj-b's engine (where ok_b exists, unlike repo-a)"
    );
    let view = disp2.engine().get_run(&interrupted_b).unwrap();
    assert_eq!(
        view.status,
        RunStatus::Waiting,
        "proj-b run must execute ok_b on repo-b engine and park at approve_b gate"
    );
}

#[tokio::test]
async fn fail_closed_project_and_run_routing_preserves_deleted_repo_history_and_paginates_events() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    init_git_repo(
        &repo_a,
        "version: 1\ncommands:\n  ok-a: \"true\"\n",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    init_git_repo(
        &repo_b,
        "version: 1\ncommands:\n  ok-b: \"true\"\n",
        &[("wf-b.yaml", FAST_WF_B)],
    );

    let engine = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "alice".into()).unwrap());
    let admin = AuthContext::local_admin("alice".to_string());

    // 1. Unknown non-default project MUST fail closed with NotFound (never fall back to default engine).
    let ghost_auth =
        AuthContext::remote_principal("bot".into(), Role::Admin, Some("ghost-project".into()));
    let ghost_resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), "workflow.list", json!({})),
            Surface::Cli,
            &ghost_auth,
        )
        .await;
    let ghost_err = ghost_resp
        .error
        .expect("unknown project must fail closed")
        .data;
    assert_eq!(ghost_err.code, ErrorCode::NotFound);

    // 2. Register repo_b as `proj-b` and run `wf-b` to completion.
    disp.handle_with_auth(
        RpcRequest::new(
            RpcId::Number(2),
            "project.add",
            json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
        ),
        Surface::Cli,
        &admin,
    )
    .await
    .result
    .unwrap();
    let proj_b_auth =
        AuthContext::remote_principal("bot-b".into(), Role::Admin, Some("proj-b".into()));
    let run_b: RunView = serde_json::from_value(
        disp.handle_with_auth(
            RpcRequest::new(
                RpcId::Number(3),
                "run.start",
                serde_json::to_value(RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "wf-b".into(),
                    request: Some("run in proj-b".into()),
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: BTreeMap::new(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                    limit: Default::default(),
                })
                .unwrap(),
            ),
            Surface::Cli,
            &proj_b_auth,
        )
        .await
        .result
        .unwrap(),
    )
    .unwrap();
    assert_eq!(run_b.status, RunStatus::Finished);

    // 3. Test `run.events` pagination: unbounded when `limit` omitted, exact `next_cursor` when `limit` set.
    let full_page: Page<Event> = serde_json::from_value(
        disp.handle_with_auth(
            RpcRequest::new(
                RpcId::Number(4),
                "run.events",
                serde_json::to_value(RunEventsParams {
                    run_id: run_b.id.clone(),
                    cursor: None,
                    limit: None,
                })
                .unwrap(),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap(),
    )
    .unwrap();
    assert!(
        full_page.items.len() >= 4,
        "expected >= 4 events in completed run, got {}",
        full_page.items.len()
    );
    assert_eq!(
        full_page.next_cursor, None,
        "unbounded run.events (limit: None) must return all items with next_cursor: None"
    );

    let mut reconstructed = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page: Page<Event> = serde_json::from_value(
            disp.handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(5),
                    "run.events",
                    serde_json::to_value(RunEventsParams {
                        run_id: run_b.id.clone(),
                        cursor: cursor.clone(),
                        limit: Some(2),
                    })
                    .unwrap(),
                ),
                Surface::Cli,
                &admin,
            )
            .await
            .result
            .unwrap(),
        )
        .unwrap();
        assert!(page.items.len() <= 2);
        reconstructed.extend(page.items);
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    let full_seqs: Vec<u64> = full_page.items.iter().map(|e| e.seq.get()).collect();
    let paged_seqs: Vec<u64> = reconstructed.iter().map(|e| e.seq.get()).collect();
    assert_eq!(
        paged_seqs, full_seqs,
        "paginated run.events must reconstruct exact event sequence with zero gaps or duplicates"
    );

    // Negative edge cases for `run.events`: limit == 0 and non-integer cursor fail cleanly.
    let bad_limit = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(50),
                "run.events",
                json!({ "run_id": run_b.id, "limit": 0 }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("limit: 0 must fail")
        .data;
    assert_eq!(bad_limit.code, ErrorCode::Invalid);
    assert_eq!(bad_limit.rule.as_deref(), Some("invalid_limit"));

    let bad_cursor = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(51),
                "run.events",
                json!({ "run_id": run_b.id, "cursor": "not-a-seq", "limit": 2 }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("non-numeric cursor must fail")
        .data;
    assert_eq!(bad_cursor.code, ErrorCode::Invalid);
    assert_eq!(bad_cursor.rule.as_deref(), Some("invalid_cursor"));

    // 4. Delete repo_b from disk: active repo/workspace operations (`workflow.list`, `run.sync`)
    //    fail closed (`NotFound`), while store-backed historical reads and cleanup (`run.get`,
    //    `run.events`, `run.receipt`, `run.verify`, `run.delete`) still succeed!
    std::fs::remove_dir_all(&repo_b).unwrap();

    let missing_wf = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(6), "workflow.list", json!({})),
            Surface::Cli,
            &proj_b_auth,
        )
        .await
        .error
        .expect("missing project root must fail closed on workflow.list")
        .data;
    assert_eq!(missing_wf.code, ErrorCode::NotFound);

    let missing_sync = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(7), "run.sync", json!({ "run_id": run_b.id })),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("missing project root must fail closed on active run.sync")
        .data;
    assert_eq!(missing_sync.code, ErrorCode::NotFound);

    // Historical store-backed reads still succeed!
    let get_after_del = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(70), "run.get", json!({ "run_id": run_b.id })),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        get_after_del.error.is_none(),
        "run.get must still succeed after repo directory is removed: {:?}",
        get_after_del.error
    );
    let verify_after_del = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(71),
                "run.verify",
                json!({ "run_id": run_b.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        verify_after_del.error.is_none(),
        "run.verify must still succeed after repo directory is removed: {:?}",
        verify_after_del.error
    );
    let ev_after_del = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(8),
                "run.events",
                json!({ "run_id": run_b.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        ev_after_del.error.is_none(),
        "run.events must still succeed after repo directory is removed: {:?}",
        ev_after_del.error
    );
    let receipt_after_del = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(9),
                "run.receipt",
                json!({ "run_id": run_b.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        receipt_after_del.error.is_none(),
        "run.receipt must still succeed after repo directory is removed: {:?}",
        receipt_after_del.error
    );
    let delete_after_del = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(10),
                "run.delete",
                json!({ "run_id": run_b.id, "force": true }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        delete_after_del.error.is_none(),
        "run.delete must still succeed after repo directory is removed: {:?}",
        delete_after_del.error
    );
}

#[tokio::test]
async fn multi_repo_isolation_guards_idempotency_branches_draft_prs_unregistered_dirs_and_merge_queue(
) {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let scratch = tmp.path().join("unregistered-scratch");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    init_git_repo(
        &repo_a,
        "version: 1\ncommands:\n  ok-a: \"true\"\n",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    init_git_repo(
        &repo_b,
        "version: 1\ncommands:\n  ok-b: \"true\"\n",
        &[("wf-b.yaml", FAST_WF_B), ("gate-b.yaml", GATE_WF_B)],
    );

    // Create a local branch `yunta/shared-branch` in repo-a that MUST survive orphaned cleanup of repo-b!
    let mk_branch = Command::new("git")
        .current_dir(&repo_a)
        .args(["branch", "yunta/shared-branch"])
        .status()
        .unwrap();
    assert!(mk_branch.success(), "create shared branch in repo-a");

    let factory = Arc::new(PerProjectMemoryForgeFactory::new());
    let engine = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            data.clone(),
            factory.build_for_project("default", &repo_a),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_forge_factory(Arc::clone(&factory) as Arc<dyn ForgeFactory>);
    let disp =
        Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "alice".into()).unwrap());
    let admin = AuthContext::local_admin("alice".to_string());

    // Register proj-a and proj-b.
    for (name, root) in [("proj-a", &repo_a), ("proj-b", &repo_b)] {
        disp.handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "project.add",
                json!({ "name": name, "path": root.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    }

    // 1. Idempotency key isolation across projects: same key in proj-a and proj-b creates TWO runs.
    let auth_a = AuthContext::remote_principal("bot-a".into(), Role::Admin, Some("proj-a".into()));
    let auth_b = AuthContext::remote_principal("bot-b".into(), Role::Admin, Some("proj-b".into()));
    let run_a: RunView = serde_json::from_value(
        disp.handle_with_auth(
            RpcRequest::new(
                RpcId::Number(2),
                "run.start",
                serde_json::to_value(RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "wf-a".into(),
                    request: Some("same key A".into()),
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: BTreeMap::new(),
                    models: Vec::new(),
                    idempotency_key: Some("shared-idem-key".into()),
                    project: None,
                    limit: Default::default(),
                })
                .unwrap(),
            ),
            Surface::Cli,
            &auth_a,
        )
        .await
        .result
        .unwrap(),
    )
    .unwrap();
    let run_b: RunView = serde_json::from_value(
        disp.handle_with_auth(
            RpcRequest::new(
                RpcId::Number(3),
                "run.start",
                serde_json::to_value(RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "wf-b".into(),
                    request: Some("same key B".into()),
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: BTreeMap::new(),
                    models: Vec::new(),
                    idempotency_key: Some("shared-idem-key".into()),
                    project: None,
                    limit: Default::default(),
                })
                .unwrap(),
            ),
            Surface::Cli,
            &auth_b,
        )
        .await
        .result
        .unwrap(),
    )
    .unwrap();
    assert_ne!(
        run_a.id, run_b.id,
        "idempotency keys must be strictly isolated per project"
    );
    assert_eq!(run_b.workflow, "wf-b");

    // 2. Remote `workflow.save` (`WorkflowPlace::Project`) opens isolated draft PRs per project.
    let save_a: Value = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(4),
                "workflow.save",
                json!({
                    "name": "ship",
                    "place": { "kind": "project" },
                    "source": FAST_WF_A,
                    "expected": { "kind": "absent" },
                }),
            ),
            Surface::Web,
            &auth_a,
        )
        .await
        .result
        .unwrap();
    let save_b: Value = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(5),
                "workflow.save",
                json!({
                    "name": "ship",
                    "place": { "kind": "project" },
                    "source": FAST_WF_B,
                    "expected": { "kind": "absent" },
                }),
            ),
            Surface::Web,
            &auth_b,
        )
        .await
        .result
        .unwrap();
    assert!(save_a["revision"]
        .as_str()
        .is_some_and(|r| r.starts_with("draft-pr#1:")));
    assert!(save_b["revision"]
        .as_str()
        .is_some_and(|r| r.starts_with("draft-pr#1:")));

    // 3. Local Unix socket with unregistered non-git directory refuses project-scoped RPCs
    //    and rejects relative `project_root` paths!
    assert_eq!(
        disp.validate_local_project_root("./relative-dir")
            .unwrap_err()
            .rule
            .as_deref(),
        Some("invalid_project_root")
    );
    let daemon = LocalDaemon::bind(sock.clone(), Arc::clone(&disp))
        .await
        .unwrap();
    let scratch_client = UnixSocketClient::connect_with_project_root(
        &sock,
        "cli",
        "0.1.0",
        Surface::Cli,
        Some(&scratch),
    )
    .await
    .unwrap();
    let wf_err = scratch_client
        .call_raw(Method::WorkflowList.name(), json!({}))
        .await
        .unwrap_err();
    assert_eq!(wf_err.code, ErrorCode::Refused);
    assert_eq!(wf_err.rule.as_deref(), Some("unregistered_project_root"));

    let save_proj_err = scratch_client
        .call_raw(
            Method::ConfigSave.name(),
            json!({
                "scope": "project",
                "source": "version: 1\n",
                "expected": { "kind": "absent" },
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(save_proj_err.code, ErrorCode::Refused);
    assert_eq!(
        save_proj_err.rule.as_deref(),
        Some("unregistered_project_root")
    );
    // Person-scoped config save and daemon status still succeed from an unregistered directory!
    scratch_client
        .call_raw(Method::DaemonStatus.name(), json!({}))
        .await
        .unwrap();
    scratch_client
        .call_raw(
            Method::ConfigSave.name(),
            json!({
                "scope": "person",
                "source": "version: 1\n",
                "expected": { "kind": "absent" },
            }),
        )
        .await
        .unwrap();
    drop(scratch_client);
    daemon.stop().await;

    // 4. Orphaned repo-b run close/delete/prune MUST NOT delete `yunta/shared-branch` in repo-a!
    let head_b = String::from_utf8(
        Command::new("git")
            .current_dir(&repo_b)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let wf_digest_b = engine.blobs().put(FAST_WF_B.as_bytes(), 64 * 1024).unwrap();
    let orphan_close_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA1").unwrap();
    let orphan_prune_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA2").unwrap();
    for rid in [&orphan_close_id, &orphan_prune_id] {
        engine
            .store_arc()
            .append(&Event {
                run: rid.clone(),
                seq: Seq::FIRST,
                at: Timestamp::from_millis(1_760_000_000_000),
                actor: Actor::person("alice", Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::from_origin("proj-b"),
                    workflow: WorkflowName::parse("wf-b").unwrap(),
                    workflow_digest: wf_digest_b.clone(),
                    config: Box::new(engine.load_config().run),
                    base_sha: head_b.clone(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: Some("proj-b".into()),
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();
        engine
            .store_arc()
            .append(&Event {
                run: rid.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(1_760_000_000_001),
                actor: Actor::engine(),
                body: EventBody::BranchBound {
                    branch_name: "yunta/shared-branch".into(),
                    remote: "origin".into(),
                },
            })
            .unwrap();
    }

    // Delete repo_b from disk, then close + delete `orphan_close_id` and close + prune `orphan_prune_id`.
    std::fs::remove_dir_all(&repo_b).unwrap();

    disp.handle_with_auth(
        RpcRequest::new(
            RpcId::Number(10),
            "run.close",
            json!({ "run_id": orphan_close_id }),
        ),
        Surface::Cli,
        &admin,
    )
    .await
    .result
    .unwrap();
    disp.handle_with_auth(
        RpcRequest::new(
            RpcId::Number(11),
            "run.delete",
            json!({ "run_id": orphan_close_id, "force": true }),
        ),
        Surface::Cli,
        &admin,
    )
    .await
    .result
    .unwrap();
    disp.handle_with_auth(
        RpcRequest::new(
            RpcId::Number(12),
            "run.close",
            json!({ "run_id": orphan_prune_id }),
        ),
        Surface::Cli,
        &admin,
    )
    .await
    .result
    .unwrap();
    disp.handle_with_auth(
        RpcRequest::new(
            RpcId::Number(13),
            "run.prune",
            json!({ "include_finished": false, "dry_run": false }),
        ),
        Surface::Cli,
        &admin,
    )
    .await
    .result
    .unwrap();

    // `yunta/shared-branch` MUST STILL EXIST in repo-a!
    let branch_check = Command::new("git")
        .current_dir(&repo_a)
        .args(["rev-parse", "--verify", "refs/heads/yunta/shared-branch"])
        .status()
        .unwrap();
    assert!(
        branch_check.success(),
        "orphaned repo-b run close/delete/prune must NEVER delete repo-a's local branch"
    );

    // 5. Merge queue head-of-line: deleted `proj-b` queued ahead of healthy `proj-a` must not stall `proj-a`!
    let pr_a = factory
        .forge_for(&repo_a)
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/shared-branch".into(),
                base_branch: "main".into(),
                title: "Healthy A".into(),
                body: "body".into(),
                draft: false,
            },
            "abc1234",
        )
        .unwrap();
    factory
        .forge_for(&repo_a)
        .set_state(pr_a.number, yunta_forge::port::PullRequestState::Approved)
        .unwrap();
    let now = 1_760_000_000_000i64;
    engine
        .store_arc()
        .upsert_merge_queue_item(&yunta_domain::merge_queue::MergeQueueItem {
            item_id: "mq-orphaned-b".into(),
            project_id: "proj-b".into(),
            pr_number: 99,
            run_id: run_b.id.to_string(),
            branch_name: "feat-b".into(),
            target_branch: "main".into(),
            pr_head_sha: "deadbeef".into(),
            parent_receipt: yunta_domain::id::Digest::of_bytes(b"receipt-b"),
            rejudgment_receipt: None,
            state: yunta_domain::merge_queue::MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: now,
        })
        .unwrap();
    engine
        .store_arc()
        .upsert_merge_queue_item(&yunta_domain::merge_queue::MergeQueueItem {
            item_id: "mq-healthy-a".into(),
            project_id: "proj-a".into(),
            pr_number: pr_a.number,
            run_id: run_a.id.to_string(),
            branch_name: "yunta/shared-branch".into(),
            target_branch: "main".into(),
            pr_head_sha: "abc1234".into(),
            parent_receipt: yunta_domain::id::Digest::of_bytes(b"receipt-a"),
            rejudgment_receipt: None,
            state: yunta_domain::merge_queue::MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: now + 1,
        })
        .unwrap();
    let ticked = disp.tick_merge_queue_once().await;
    assert_eq!(
        ticked.as_ref().map(|item| item.item_id.as_str()),
        Some("mq-healthy-a"),
        "merge queue tick must skip deleted proj-b and reconcile healthy proj-a"
    );

    // 6. Person/project `.yunta` collision guard: when `project_root/.yunta == person_root`,
    //    person-only keys (`network.upstream_proxy`) are never re-parsed as invalid project config,
    //    and `config.save(scope = project)` is refused with `unsafe_project_root`.
    let home_dir = tmp.path().join("fake-home");
    let home_person = home_dir.join(".yunta");
    let home_data = home_person.join("data");
    std::fs::create_dir_all(&home_data).unwrap();
    std::fs::write(
        home_person.join("config.yaml"),
        "version: 1\nnetwork:\n  upstream_proxy: http://proxy.corp.internal:8080\n",
    )
    .unwrap();
    let home_engine = Arc::new(
        Engine::open(
            home_dir.clone(),
            home_person.clone(),
            home_data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let report = home_engine.load_config_report_scoped(true);
    assert!(
        report.invalid_layers().is_empty(),
        "person config with upstream_proxy must not be re-parsed as invalid project config: {:?}",
        report.invalid_layers()
    );
    assert!(matches!(
        report.project,
        yunta_engine::engine::ConfigLayerLoadState::Absent
    ));
    let home_disp = Arc::new(
        Dispatcher::new(home_engine, tmp.path().join("home.sock"), "alice".into()).unwrap(),
    );
    let collide_err = home_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(20),
                "config.save",
                json!({
                    "scope": "project",
                    "source": "version: 1\n",
                    "expected": { "kind": "absent" },
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("project config save colliding with person dir must be refused")
        .data;
    assert_eq!(collide_err.code, ErrorCode::Refused);
    assert_eq!(collide_err.rule.as_deref(), Some("unsafe_project_root"));
}

#[tokio::test]
async fn daemon_respawn_dotfiles_home_ingestion_and_preflight_isolation_contract() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("alpha-repo");
    let repo_b = tmp.path().join("beta-repo");
    let repo_fresh = tmp.path().join("fresh-repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let cfg_a = "version: 1\ncommands:\n  ok-a: \"true\"\n";
    let cfg_b = "version: 1\ncommands:\n  ok-b: \"true\"\n";
    init_git_repo(&repo_a, cfg_a, &[("wf-a.yaml", FAST_WF_A)]);
    init_git_repo(&repo_b, cfg_b, &[("wf-b.yaml", FAST_WF_B)]);
    init_git_repo(&repo_fresh, cfg_a, &[("wf-a.yaml", FAST_WF_A)]);

    let head_a = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo_a)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let factory = Arc::new(PerProjectMemoryForgeFactory::new());
    let admin = AuthContext::local_admin("alice".to_string());

    // 1. Daemon #1 starts in `repo_a`. A local client bound to `repo_a` starts a run.
    //    Even though `repo_a` is daemon #1's own startup root, it must be registered under a
    //    stable slug (NOT `"default"`) so respawning daemon #2 from `repo_b` still routes
    //    `repo_a`'s runs and branch cleanup strictly to `repo_a`.
    let branch_name = "yunta/respawn-branch";
    {
        let eng1 = Arc::new(
            Engine::open(
                repo_a.clone(),
                person.clone(),
                data.clone(),
                factory.build_for_project("default", &repo_a),
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap(),
        );
        eng1.set_forge_factory(Arc::clone(&factory) as Arc<dyn ForgeFactory>);
        let disp1 = Arc::new(
            Dispatcher::new(
                Arc::clone(&eng1),
                tmp.path().join("d1.sock"),
                "alice".into(),
            )
            .unwrap(),
        );
        let ctx_a = disp1
            .validate_local_project_root(&repo_a.display().to_string())
            .unwrap();
        let start_res = disp1
            .handle_with_local_context(
                RpcRequest::new(
                    RpcId::Number(1),
                    "run.start",
                    json!({ "workflow": "wf-a", "inputs": {} }),
                ),
                Surface::Cli,
                &admin,
                Some(&ctx_a),
                true,
            )
            .await;
        assert!(
            start_res.error.is_none(),
            "run.start failed: {:?}",
            start_res.error
        );
        let run_a: RunView = serde_json::from_value(start_res.result.unwrap()).unwrap();

        let evs_a = eng1.store_arc().events_for_run(&run_a.id).unwrap();
        let spend_proj_a = evs_a.iter().find_map(|ev| match &ev.body {
            EventBody::RunCreated { spend_project, .. } => spend_project.clone(),
            _ => None,
        });
        assert_eq!(
            spend_proj_a.as_deref(),
            Some("alpha-repo"),
            "startup repo run must register under its stable slug, never `default`"
        );

        // Append a mid-node `RunCreated` + `NodeStarted` on a fresh synthetic run owned by
        // `alpha-repo`, plus create a same-named branch in BOTH `repo_a` and `repo_b`.
        for repo in [&repo_a, &repo_b] {
            let st = Command::new("git")
                .args(["branch", branch_name])
                .current_dir(repo)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success());
        }
        let interrupted_id = RunId::from_parts(1_760_000_000_000, 0xA101);
        let snap = eng1.blobs().put(FAST_WF_A.as_bytes(), 1024 * 1024).unwrap();
        eng1.store_arc()
            .append(&Event {
                run: interrupted_id.clone(),
                seq: Seq::FIRST,
                at: Timestamp::from_millis(1_760_000_000_000),
                actor: Actor::person("alice", Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::from_origin("alpha-repo"),
                    workflow: WorkflowName::parse("wf-a").unwrap(),
                    workflow_digest: snap.clone(),
                    config: Box::new(eng1.load_config().run),
                    base_sha: head_a.clone(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: Some("alpha-repo".into()),
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();
        eng1.store_arc()
            .append(&Event {
                run: interrupted_id.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(1_760_000_000_001),
                actor: Actor::engine(),
                body: EventBody::NodeStarted {
                    node: yunta_domain::id::NodePath::from_node(
                        &yunta_domain::id::NodeId::parse("step-a").unwrap(),
                    ),
                    visit: 1,
                    base_commit: head_a.clone(),
                    reads: Vec::new(),
                    run_changed_digest: None,
                },
            })
            .unwrap();
        eng1.store_arc()
            .record_run_starter(
                interrupted_id.as_str(),
                "alice",
                "alpha-repo",
                1_760_000_000_000,
            )
            .unwrap();

        // Drop daemon #1 and respawn daemon #2 with `repo_b` as its default root!
        drop(disp1);
        drop(eng1);

        let eng2 = Arc::new(
            Engine::open(
                repo_b.clone(),
                person.clone(),
                data.clone(),
                factory.build_for_project("default", &repo_b),
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap(),
        );
        eng2.set_forge_factory(Arc::clone(&factory) as Arc<dyn ForgeFactory>);
        let disp2 = Arc::new(
            Dispatcher::new(
                Arc::clone(&eng2),
                tmp.path().join("d2.sock"),
                "alice".into(),
            )
            .unwrap(),
        );

        let resumed = disp2.resume_interrupted_runs().await;
        assert!(
            resumed.contains(&interrupted_id),
            "daemon #2 rooted at repo_b must resume repo_a's run"
        );
        let after_resume = eng2.get_run(&interrupted_id).unwrap();
        assert_eq!(
            after_resume.status,
            RunStatus::Finished,
            "repo_a's interrupted run must finish on repo_a's engine (`ok-a` exists only in repo_a)"
        );

        // Close an active run owned by `alpha-repo` on daemon #2: `repo_b`'s same-named branch
        // must stay untouched while `repo_a`'s branch is cleaned up.
        let close_id = RunId::from_parts(1_760_000_000_100, 0xA102);
        let snap2 = eng2.blobs().put(FAST_WF_A.as_bytes(), 1024 * 1024).unwrap();
        eng2.store_arc()
            .append(&Event {
                run: close_id.clone(),
                seq: Seq::FIRST,
                at: Timestamp::from_millis(1_760_000_000_100),
                actor: Actor::person("alice", Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::from_origin("alpha-repo"),
                    workflow: WorkflowName::parse("wf-a").unwrap(),
                    workflow_digest: snap2,
                    config: Box::new(eng2.load_config().run),
                    base_sha: head_a.clone(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: Some("alpha-repo".into()),
                    ask_always: false,
                    agent_profile_overrides: BTreeMap::new(),
                    models: Default::default(),
                    merge_repair_item_id: None,
                    workflow_pack: None,
                    workflow_pack_digest: None,
                    project_config_blob: None,
                    remote_caller: false,
                },
            })
            .unwrap();
        eng2.store_arc()
            .append(&Event {
                run: close_id.clone(),
                seq: Seq::new(2).unwrap(),
                at: Timestamp::from_millis(1_760_000_000_101),
                actor: Actor::engine(),
                body: EventBody::BranchBound {
                    branch_name: branch_name.into(),
                    remote: "origin".into(),
                },
            })
            .unwrap();
        eng2.store_arc()
            .record_run_starter(close_id.as_str(), "alice", "alpha-repo", 1_760_000_000_100)
            .unwrap();
        let close_res = disp2
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(2), "run.close", json!({ "run_id": close_id })),
                Surface::Cli,
                &admin,
            )
            .await;
        assert!(
            close_res.error.is_none(),
            "run.close failed: {:?}",
            close_res.error
        );

        let repo_b_branch = Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                &format!("refs/heads/{branch_name}"),
            ])
            .current_dir(&repo_b)
            .output()
            .unwrap();
        assert!(
            repo_b_branch.status.success(),
            "closing repo_a's run after respawn in repo_b must NEVER delete repo_b's branch"
        );
        let repo_a_branch = Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                &format!("refs/heads/{branch_name}"),
            ])
            .current_dir(&repo_a)
            .output()
            .unwrap();
        assert!(
            !repo_a_branch.status.success(),
            "closing repo_a's run must delete repo_a's own branch"
        );

        // 2. `ingestion.submit` from an unregistered non-git directory must refuse with
        //    `unregistered_project_root`, and after `project.add` on the same connection it must
        //    route to the newly registered project instead of `"default"`.
        let scratch = tmp.path().join("scratch-non-git");
        std::fs::create_dir_all(scratch.join(".yunta/workflows")).unwrap();
        std::fs::write(scratch.join(".yunta/config.yaml"), cfg_a).unwrap();
        std::fs::write(scratch.join(".yunta/workflows/wf-a.yaml"), FAST_WF_A).unwrap();
        let scratch_ctx = disp2
            .validate_local_project_root(&scratch.display().to_string())
            .unwrap();
        let ingest_params = serde_json::to_value(yunta_protocol::methods::IngestionSubmitParams {
            envelope: yunta_domain::ingestion::WorkItemEnvelope {
                source: "tracker".parse().unwrap(),
                external_id: "acme/scratch#1".into(),
                fingerprint: "tracker:acme/scratch#1".into(),
                idempotency_key: "scratch-unreg-1".into(),
                target: yunta_domain::ingestion::WorkItemTarget {
                    workspace: None,
                    work_item: None,
                    project_id: "default".into(),
                    workflow: "wf-a".into(),
                    priority: yunta_domain::ingestion::WorkItemPriority::Normal,
                },
                trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                    external_account_id: "alice".into(),
                    trusted: false,
                },
                content_trust: yunta_domain::ingestion::ContentTrust::Internal,
                payload: yunta_domain::ingestion::WorkItemPayload {
                    title: "Unregistered dir test".into(),
                    body_markdown: "Verify fail-closed routing".into(),
                    labels: Vec::new(),
                    facts: Default::default(),
                    artifacts: Vec::new(),
                },
                asked: None,
                before: None,
            },
            cooldown_ms: None,
        })
        .unwrap();
        let ingest_err = disp2
            .handle_with_local_context(
                RpcRequest::new(RpcId::Number(3), "ingestion.submit", ingest_params.clone()),
                Surface::Cli,
                &admin,
                Some(&scratch_ctx),
                true,
            )
            .await
            .error
            .expect("ingestion.submit from unregistered non-git dir must refuse")
            .data;
        assert_eq!(ingest_err.code, ErrorCode::Refused);
        assert_eq!(
            ingest_err.rule.as_deref(),
            Some("unregistered_project_root")
        );

        // Initialize git in `scratch` and register it via `project.add` while keeping the original
        // `LocalProjectContext::Unregistered` handshake handle to prove post-handshake routing.
        init_git_repo(&scratch, cfg_a, &[("wf-a.yaml", FAST_WF_A)]);

        let add_scratch = disp2
            .handle_with_local_context(
                RpcRequest::new(
                    RpcId::Number(4),
                    "project.add",
                    json!({ "name": "scratch-proj" }),
                ),
                Surface::Cli,
                &admin,
                Some(&scratch_ctx),
                true,
            )
            .await;
        assert!(
            add_scratch.error.is_none(),
            "project.add failed: {:?}",
            add_scratch.error
        );

        let ingest_ok = disp2
            .handle_with_local_context(
                RpcRequest::new(RpcId::Number(5), "ingestion.submit", ingest_params),
                Surface::Cli,
                &admin,
                Some(&scratch_ctx),
                true,
            )
            .await;
        assert!(
            ingest_ok.error.is_none(),
            "ingestion.submit after project.add on same connection must route: {:?}",
            ingest_ok.error
        );
        let ingest_run_id = RunId::parse(
            ingest_ok
                .result
                .as_ref()
                .and_then(|v| v["runs"][0]["run_id"].as_str())
                .expect("ingestion.submit must return run_id"),
        )
        .unwrap();
        let ingest_evs = eng2.store_arc().events_for_run(&ingest_run_id).unwrap();
        let ingest_spend_proj = ingest_evs.iter().find_map(|ev| match &ev.body {
            EventBody::RunCreated { spend_project, .. } => spend_project.clone(),
            _ => None,
        });
        assert_eq!(
            ingest_spend_proj.as_deref(),
            Some("scratch-proj"),
            "ingestion.submit must bind the run to the registered project"
        );

        // 3. `run.preflight` on a brand-new unregistered git repo must check policy/spend against
        //    the predicted slug (matching `run.start`), NOT against `"default"`.
        let save_pol = disp2
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(6),
                    "policy.save",
                    json!(yunta_protocol::methods::PolicySaveParams {
                        policy: yunta_domain::policy::OrgPolicy {
                            per_day: yunta_domain::spend::SpendLimit {
                                cost: yunta_domain::spend::Usd::from_dollars(1.0),
                                tokens: Some(1_000_000),
                            },
                            ..Default::default()
                        },
                        ttl_ms: Some(3_600_000),
                    }),
                ),
                Surface::Cli,
                &admin,
            )
            .await;
        assert!(
            save_pol.error.is_none(),
            "policy.save failed: {:?}",
            save_pol.error
        );
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        disp2
            .policy()
            .record_spend(
                "default",
                &yunta_domain::spend::Used {
                    cost: yunta_domain::spend::Usd::from_dollars(2.5).unwrap(),
                    tokens: 2_500_000,
                    unpriced_tokens: 0,
                },
                now_ms,
            )
            .unwrap();

        let fresh_ctx = disp2
            .validate_local_project_root(&repo_fresh.display().to_string())
            .unwrap();
        let preflight_res = disp2
            .handle_with_local_context(
                RpcRequest::new(
                    RpcId::Number(7),
                    "run.preflight",
                    json!({ "workflow": "wf-a" }),
                ),
                Surface::Cli,
                &admin,
                Some(&fresh_ctx),
                true,
            )
            .await;
        assert!(
            preflight_res.error.is_none(),
            "run.preflight error: {:?}",
            preflight_res.error
        );
        assert_eq!(
            preflight_res
                .result
                .as_ref()
                .and_then(|v| v.get("ok"))
                .and_then(Value::as_bool),
            Some(true),
            "fresh repo preflight must not be blocked by the limit `default` reached: {:?}",
            preflight_res.result
        );
    }

    let dotfiles_home = tmp.path().join("dotfiles-home");
    let dotfiles_person = dotfiles_home.join(".yunta");
    let dotfiles_data = tmp.path().join("dotfiles-data");
    std::fs::create_dir_all(&dotfiles_person).unwrap();
    std::fs::create_dir_all(&dotfiles_data).unwrap();
    let personal_cfg = "version: 1\nsecrets:\n  API_KEY: {env: PERSONAL_SECRET_TOKEN}\n";
    init_git_repo(&dotfiles_home, personal_cfg, &[]);

    let dot_eng = Arc::new(
        Engine::open(
            repo_a.clone(),
            dotfiles_person.clone(),
            dotfiles_data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let dot_disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&dot_eng),
            tmp.path().join("dot.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    let dot_ctx = dot_disp
        .validate_local_project_root(&dotfiles_home.display().to_string())
        .unwrap();
    let init_err = dot_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(8),
                "project.init",
                json!({ "force": true, "dry_run": false }),
            ),
            Surface::Cli,
            &admin,
            Some(&dot_ctx),
            true,
        )
        .await
        .error
        .expect("project.init on $HOME/.git dotfiles repo must be refused")
        .data;
    assert_eq!(init_err.code, ErrorCode::Refused);
    assert_eq!(init_err.rule.as_deref(), Some("unsafe_project_root"));
    assert_eq!(
        std::fs::read_to_string(dotfiles_person.join("config.yaml")).unwrap(),
        personal_cfg,
        "personal config.yaml must remain untouched after refused project.init"
    );
    let dot_projects = dot_eng.store_arc().list_projects().unwrap();
    assert!(
        dot_projects
            .iter()
            .all(|(id, path)| id == "default" && Path::new(path) != dotfiles_home),
        "refused project.init must not auto-register dotfiles home directory: {dot_projects:?}"
    );

    // Project-scoped config, workflow, pack, and project registration operations on the
    // `$HOME/.git` dotfiles root must ALL refuse with `unsafe_project_root`, while person-scoped
    // reads continue working cleanly and `raw_config_text` never treats `~/.yunta/config.yaml`
    // as project config.
    let cfg_get_err = dot_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(9),
                "config.get",
                json!({ "scope": "project" }),
            ),
            Surface::Cli,
            &admin,
            Some(&dot_ctx),
            true,
        )
        .await
        .error
        .expect("config.get(scope=project) on colliding dotfiles home must refuse")
        .data;
    assert_eq!(cfg_get_err.code, ErrorCode::Refused);
    assert_eq!(cfg_get_err.rule.as_deref(), Some("unsafe_project_root"));
    assert!(!serde_json::to_string(&cfg_get_err)
        .unwrap()
        .contains("PERSONAL_SECRET_TOKEN"));

    let wf_save_err = dot_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(10),
                "workflow.save",
                json!({
                    "name": "accidental-personal",
                    "place": { "kind": "project" },
                    "source": FAST_WF_A,
                    "expected": { "kind": "absent" },
                }),
            ),
            Surface::Cli,
            &admin,
            Some(&dot_ctx),
            true,
        )
        .await
        .error
        .expect("workflow.save(place=project) on dotfiles home must refuse")
        .data;
    assert_eq!(wf_save_err.code, ErrorCode::Refused);
    assert_eq!(wf_save_err.rule.as_deref(), Some("unsafe_project_root"));
    assert!(
        !dotfiles_person
            .join("workflows/accidental-personal.yaml")
            .exists(),
        "refused workflow.save must not write into personal workflows directory"
    );

    let pack_add_err = dot_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(11),
                "pack.add",
                json!({ "source": tmp.path().join("dummy-pack").display().to_string(), "global": false }),
            ),
            Surface::Cli,
            &admin,
            Some(&dot_ctx),
            true,
        )
        .await
        .error
        .expect("pack.add(global=false) on dotfiles home must refuse")
        .data;
    assert_eq!(pack_add_err.code, ErrorCode::Refused);
    assert_eq!(pack_add_err.rule.as_deref(), Some("unsafe_project_root"));

    let proj_add_err = dot_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(12),
                "project.add",
                json!({ "name": "dotfiles", "path": dotfiles_home.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
            Some(&dot_ctx),
            true,
        )
        .await
        .error
        .expect("project.add on colliding dotfiles home must refuse")
        .data;
    assert_eq!(proj_add_err.code, ErrorCode::Refused);
    assert_eq!(proj_add_err.rule.as_deref(), Some("unsafe_project_root"));

    let person_cfg_get = dot_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(13),
                "config.get",
                json!({ "scope": "person" }),
            ),
            Surface::Cli,
            &admin,
            Some(&dot_ctx),
            true,
        )
        .await;
    assert!(
        person_cfg_get.error.is_none(),
        "person-scoped config.get must still work from dotfiles home: {:?}",
        person_cfg_get.error
    );

    let colliding_direct_eng = Engine::open(
        dotfiles_home.clone(),
        dotfiles_person.clone(),
        tmp.path().join("dotfiles-direct-data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    assert!(
        colliding_direct_eng.raw_config_text().is_empty(),
        "raw_config_text must return empty when project_root/.yunta collides with person_root"
    );

    // 5. `ingestion.submit` enforces `auth.project` scope (unregistered scoped token fails closed
    //    with `not_found`, cross-project target fails with `forbidden`/`project_scope_denied`)
    //    and routes explicit non-default targets cleanly even when the daemon's default workspace
    //    directory is uninitialized (e.g. `launchd`/`systemd`/Finder fallback).
    let uninit_default = tmp.path().join("default-workspace");
    let uninit_data = tmp.path().join("uninit-data");
    std::fs::create_dir_all(&uninit_default).unwrap();
    std::fs::create_dir_all(&uninit_data).unwrap();
    let uninit_eng = Arc::new(
        Engine::open(
            uninit_default,
            person.clone(),
            uninit_data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let uninit_disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&uninit_eng),
            tmp.path().join("uninit.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    for (name, root) in [("proj-a", &repo_a), ("proj-b", &repo_b)] {
        uninit_disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(20),
                    "project.add",
                    json!({ "name": name, "path": root.display().to_string() }),
                ),
                Surface::Cli,
                &admin,
            )
            .await
            .result
            .unwrap();
    }

    let make_ingest = |target_proj: &str, wf: &str, id: u64| {
        serde_json::to_value(yunta_protocol::methods::IngestionSubmitParams {
            envelope: yunta_domain::ingestion::WorkItemEnvelope {
                source: "tracker".parse().unwrap(),
                external_id: format!("acme/app#{id}"),
                fingerprint: format!("tracker:acme/app#{id}"),
                idempotency_key: format!("scope-test-{id}"),
                target: yunta_domain::ingestion::WorkItemTarget {
                    workspace: None,
                    work_item: None,
                    project_id: target_proj.into(),
                    workflow: wf.into(),
                    priority: yunta_domain::ingestion::WorkItemPriority::Normal,
                },
                trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                    external_account_id: "alice".into(),
                    trusted: false,
                },
                content_trust: yunta_domain::ingestion::ContentTrust::Internal,
                payload: yunta_domain::ingestion::WorkItemPayload {
                    title: format!("Issue #{id}"),
                    body_markdown: "Verify ingestion scope and routing".into(),
                    labels: Vec::new(),
                    facts: Default::default(),
                    artifacts: Vec::new(),
                },
                asked: None,
                before: None,
            },
            cooldown_ms: None,
        })
        .unwrap()
    };

    // 5a. Token scoped to unregistered project `ghost` fails closed with `NotFound`.
    let ghost_auth =
        AuthContext::remote_principal("bot-ghost".into(), Role::Runner, Some("ghost".into()));
    let ghost_ingest_err = uninit_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(21),
                "ingestion.submit",
                make_ingest("default", "wf-b", 101),
            ),
            Surface::Bridge,
            &ghost_auth,
        )
        .await
        .error
        .expect("ingestion.submit with unregistered project-scoped token must fail closed")
        .data;
    assert_eq!(ghost_ingest_err.code, ErrorCode::NotFound);

    // 5b. Token scoped to `proj-b` targeting `proj-a` fails with `Forbidden` (`project_scope_denied`).
    let scoped_b_auth =
        AuthContext::remote_principal("bot-b".into(), Role::Runner, Some("proj-b".into()));
    let cross_ingest_err = uninit_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(22),
                "ingestion.submit",
                make_ingest("proj-a", "wf-a", 102),
            ),
            Surface::Bridge,
            &scoped_b_auth,
        )
        .await
        .error
        .expect("project-scoped token targeting another project must be forbidden")
        .data;
    assert_eq!(cross_ingest_err.code, ErrorCode::Forbidden);
    assert_eq!(
        cross_ingest_err.rule.as_deref(),
        Some("project_scope_denied")
    );

    // 5c. Token scoped to `proj-b` with default target routes into `proj-b` even though default
    //     workspace is uninitialized!
    let scoped_b_ok = uninit_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(23),
                "ingestion.submit",
                make_ingest("default", "wf-b", 103),
            ),
            Surface::Bridge,
            &scoped_b_auth,
        )
        .await;
    assert!(
        scoped_b_ok.error.is_none(),
        "scoped proj-b ingestion must succeed on uninitialized default workspace: {:?}",
        scoped_b_ok.error
    );

    // 5d. Unscoped explicit target `ghost` on uninitialized default workspace returns `NotFound`
    //     (never masked by `project_not_initialized`), and explicit target `proj-b` succeeds.
    let explicit_ghost_err = uninit_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(24),
                "ingestion.submit",
                make_ingest("ghost", "wf-b", 104),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("explicit unregistered target must fail with NotFound")
        .data;
    assert_eq!(explicit_ghost_err.code, ErrorCode::NotFound);

    let explicit_b_ok = uninit_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(25),
                "ingestion.submit",
                make_ingest("proj-b", "wf-b", 105),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        explicit_b_ok.error.is_none(),
        "explicit proj-b ingestion must succeed on uninitialized default workspace: {:?}",
        explicit_b_ok.error
    );

    // 6. Updating startup-repo config via `config.save` refreshes the startup engine's forge for
    //    both `run.start` and subsequent `engine_for_run` operations (`run.sync`), and cross-project
    //    ingestion routing rules override non-empty default envelope workflows.
    struct FreshPerBuildForgeFactory {
        built: Mutex<Vec<Arc<InMemoryForge>>>,
    }
    impl ForgeFactory for FreshPerBuildForgeFactory {
        fn build_for_project(&self, _: &str, _project_root: &Path) -> Arc<dyn ForgePort> {
            let f = Arc::new(InMemoryForge::new());
            self.built.lock().unwrap().push(Arc::clone(&f));
            f
        }
    }

    let refresh_repo = tmp.path().join("refresh-repo");
    let refresh_data = tmp.path().join("refresh-data");
    std::fs::create_dir_all(&refresh_data).unwrap();
    init_git_repo(&refresh_repo, cfg_a, &[("wf-a.yaml", FAST_WF_A)]);

    let refresh_factory = Arc::new(FreshPerBuildForgeFactory {
        built: Mutex::new(Vec::new()),
    });
    let initial_forge = refresh_factory.build_for_project("default", &refresh_repo);
    let refresh_eng = Arc::new(
        Engine::open(
            refresh_repo.clone(),
            person.clone(),
            refresh_data,
            initial_forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    refresh_eng.set_forge_factory(Arc::clone(&refresh_factory) as Arc<dyn ForgeFactory>);
    let refresh_disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&refresh_eng),
            tmp.path().join("refresh.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    refresh_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(30),
                "project.add",
                json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();

    // Start a `"default"` run before saving updated project config.
    let pre_run: RunView = serde_json::from_value(
        refresh_disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(31),
                    "run.start",
                    json!({ "workflow": "wf-a", "inputs": {} }),
                ),
                Surface::Cli,
                &admin,
            )
            .await
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(refresh_factory.built.lock().unwrap().len(), 1);

    // Save project config adding an ingestion route that overrides a non-empty incoming workflow
    // (`"triage"` -> `"wf-b"` on `"proj-b"`).
    let updated_cfg = "\
version: 1
commands:
  ok-a: \"true\"
server:
  ingestion:
    routing:
      - match:
          labels: [hotfix]
        project_id: proj-b
        workflow: wf-b
        priority: urgent
";
    let cur_cfg = refresh_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(320),
                "config.get",
                json!({ "scope": "project" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let cur_rev = cur_cfg["revision"].as_str().unwrap().to_string();
    let save_cfg = refresh_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(32),
                "config.save",
                json!({
                    "scope": "project",
                    "source": updated_cfg,
                    "expected": { "kind": "revision", "sha256": cur_rev }
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        save_cfg.error.is_none(),
        "config.save failed: {:?}",
        save_cfg.error
    );

    // `run.sync` goes through `engine_for_run` for `"default"` and MUST observe the refreshed
    // peer engine built via `ForgeFactory` (incrementing build count from 1 -> 2).
    let sync_res = refresh_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(33),
                "run.sync",
                json!({ "run_id": pre_run.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        sync_res.error.is_none(),
        "run.sync after config.save failed: {:?}",
        sync_res.error
    );
    assert_eq!(
        refresh_factory.built.lock().unwrap().len(),
        2,
        "engine_for_run must rebuild and use the refreshed default engine after config.save"
    );

    // Cross-project `ingestion.submit` with non-empty default workflow `"triage"` + label `hotfix`
    // must route to `proj-b` AND override workflow to `"wf-b"`.
    let route_override_params =
        serde_json::to_value(yunta_protocol::methods::IngestionSubmitParams {
            envelope: yunta_domain::ingestion::WorkItemEnvelope {
                source: "tracker".parse().unwrap(),
                external_id: "acme/app#777".into(),
                fingerprint: "tracker:acme/app#777".into(),
                idempotency_key: "route-override-777".into(),
                target: yunta_domain::ingestion::WorkItemTarget {
                    workspace: None,
                    work_item: None,
                    project_id: "default".into(),
                    workflow: "triage".into(),
                    priority: yunta_domain::ingestion::WorkItemPriority::Normal,
                },
                trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                    external_account_id: "alice".into(),
                    trusted: false,
                },
                content_trust: yunta_domain::ingestion::ContentTrust::Internal,
                payload: yunta_domain::ingestion::WorkItemPayload {
                    title: "Hotfix override".into(),
                    body_markdown: "Verify routing rule overrides non-empty workflow".into(),
                    labels: vec!["hotfix".into()],
                    facts: Default::default(),
                    artifacts: Vec::new(),
                },
                asked: None,
                before: None,
            },
            cooldown_ms: None,
        })
        .unwrap();
    let route_res = refresh_disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(34), "ingestion.submit", route_override_params),
            Surface::Bridge,
            &admin,
        )
        .await;
    assert!(
        route_res.error.is_none(),
        "cross-project route with workflow override must succeed: {:?}",
        route_res.error
    );
    let routed_run_id = RunId::parse(
        route_res
            .result
            .as_ref()
            .and_then(|v| v["runs"][0]["run_id"].as_str())
            .expect("ingestion.submit must return run_id"),
    )
    .unwrap();
    let routed_run = || refresh_eng.get_run(&routed_run_id).unwrap();
    assert_eq!(routed_run().workflow, "wf-b");
    until("the routed run ending", || {
        routed_run().status == RunStatus::Finished
    })
    .await;

    // 7. `merge_queue.evict` posts its eviction comment strictly to the item's owning project
    //    forge (never `repo_a`'s startup forge), and orphaned deleted-repo items evict store-only
    //    without touching `repo_a`'s forge.
    let evict_factory = Arc::new(PerProjectMemoryForgeFactory::new());
    let evict_data = tmp.path().join("evict-data");
    std::fs::create_dir_all(&evict_data).unwrap();
    let evict_eng = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            evict_data,
            evict_factory.build_for_project("default", &repo_a),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    evict_eng.set_forge_factory(Arc::clone(&evict_factory) as Arc<dyn ForgeFactory>);
    let evict_disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&evict_eng),
            tmp.path().join("evict.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(40),
                "project.add",
                json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();

    let forge_a = evict_factory.forge_for(&repo_a);
    let forge_b = evict_factory.forge_for(&repo_b);
    let pr_a = forge_a
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat-a".into(),
                base_branch: "main".into(),
                title: "PR #1 in repo-a".into(),
                body: "body".into(),
                draft: false,
            },
            "evict-pr-a",
        )
        .unwrap();
    let pr_b = forge_b
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat-b".into(),
                base_branch: "main".into(),
                title: "PR #1 in repo-b".into(),
                body: "body".into(),
                draft: false,
            },
            "evict-pr-b",
        )
        .unwrap();
    assert_eq!(pr_a.number, 1);
    assert_eq!(pr_b.number, 1);

    let now_evict = 1_760_000_000_500_i64;
    evict_eng
        .store_arc()
        .upsert_merge_queue_item(&yunta_domain::merge_queue::MergeQueueItem {
            item_id: "mq-evict-b".into(),
            project_id: "proj-b".into(),
            pr_number: pr_b.number,
            run_id: routed_run_id.to_string(),
            branch_name: "feat-b".into(),
            target_branch: "main".into(),
            pr_head_sha: "deadbeef".into(),
            parent_receipt: yunta_domain::id::Digest::of_bytes(b"receipt-evict-b"),
            rejudgment_receipt: None,
            state: yunta_domain::merge_queue::MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: now_evict,
        })
        .unwrap();
    evict_eng
        .store_arc()
        .upsert_merge_queue_item(&yunta_domain::merge_queue::MergeQueueItem {
            item_id: "mq-evict-orphan".into(),
            project_id: "missing-project".into(),
            pr_number: pr_a.number,
            run_id: routed_run_id.to_string(),
            branch_name: "feat-orphan".into(),
            target_branch: "main".into(),
            pr_head_sha: "cafebabe".into(),
            parent_receipt: yunta_domain::id::Digest::of_bytes(b"receipt-evict-orphan"),
            rejudgment_receipt: None,
            state: yunta_domain::merge_queue::MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: now_evict + 1,
        })
        .unwrap();

    let evict_b_res = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(41),
                "merge_queue.evict",
                json!({ "item_id": "mq-evict-b", "reason": "stale PR in proj-b" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        evict_b_res.error.is_none(),
        "merge_queue.evict for proj-b failed: {:?}",
        evict_b_res.error
    );
    assert_eq!(
        forge_b.comments_for(pr_b.number).len(),
        1,
        "evicting proj-b item must post comment on proj-b forge"
    );
    assert!(
        forge_a.comments_for(pr_a.number).is_empty(),
        "evicting proj-b item must NEVER post comment on repo-a startup forge"
    );

    let evict_orphan_res = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(42),
                "merge_queue.evict",
                json!({ "item_id": "mq-evict-orphan", "reason": "repo gone" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        evict_orphan_res.error.is_none(),
        "orphaned merge_queue.evict must still succeed store-only: {:?}",
        evict_orphan_res.error
    );
    assert!(
        forge_a.comments_for(pr_a.number).is_empty(),
        "orphaned merge_queue.evict must NEVER post comment on repo-a startup forge"
    );
    let evicted_orphan = evict_eng
        .store_arc()
        .get_merge_queue_item("mq-evict-orphan")
        .unwrap()
        .expect("evicted orphan item must remain persisted");
    assert_eq!(
        evicted_orphan.state,
        yunta_domain::merge_queue::MergeQueueItemState::Evicted
    );

    // 7b. `merge_queue.enqueue` with `project_id: None` inherits the run's owning project (`proj-b`),
    //     enforces `auth.project` scope against cross-project targets, and fails closed (`NotFound`)
    //     on unregistered explicit `project_id`.
    let proj_b_admin =
        AuthContext::remote_principal("admin-b".into(), Role::Admin, Some("proj-b".into()));
    let proj_b_run: RunView = serde_json::from_value(
        evict_disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(47),
                    "run.start",
                    json!({ "workflow": "wf-b", "inputs": {} }),
                ),
                Surface::Cli,
                &proj_b_admin,
            )
            .await
            .result
            .unwrap(),
    )
    .unwrap();
    let enqueued_b: yunta_domain::merge_queue::MergeQueueItem = serde_json::from_value(
        evict_disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(48),
                    "merge_queue.enqueue",
                    json!({
                        "pr_number": pr_b.number,
                        "run_id": proj_b_run.id,
                        "branch_name": pr_b.head_branch,
                        "target_branch": pr_b.base_branch,
                        "pr_head_sha": "beefcafe"
                    }),
                ),
                Surface::Cli,
                &admin,
            )
            .await
            .result
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        enqueued_b.project_id, "proj-b",
        "merge_queue.enqueue with project_id=None must inherit run's owning project"
    );
    let cross_enqueue_err = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(49),
                "merge_queue.enqueue",
                json!({
                    "project_id": "default",
                    "pr_number": pr_a.number,
                    "run_id": proj_b_run.id,
                    "branch_name": "feat-cross",
                    "target_branch": "main",
                    "pr_head_sha": "11112222"
                }),
            ),
            Surface::Cli,
            &proj_b_admin,
        )
        .await
        .error
        .expect("project-scoped token must not enqueue into another project")
        .data;
    assert_eq!(cross_enqueue_err.code, ErrorCode::Forbidden);
    assert_eq!(
        cross_enqueue_err.rule.as_deref(),
        Some("project_scope_denied")
    );
    let ghost_enqueue_err = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(50),
                "merge_queue.enqueue",
                json!({
                    "project_id": "ghost-proj",
                    "pr_number": 99,
                    "run_id": proj_b_run.id,
                    "branch_name": "feat-ghost",
                    "target_branch": "main",
                    "pr_head_sha": "33334444"
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("explicit unregistered project_id on merge_queue.enqueue must fail closed")
        .data;
    assert_eq!(ghost_enqueue_err.code, ErrorCode::NotFound);

    // 7c. Remote project-scoped Admin `config.save(scope = "project")` writes strictly to its own
    //     registered project (`repo_b/.yunta/config.yaml`) without touching `repo_a`.
    let repo_a_cfg_before = std::fs::read_to_string(repo_a.join(".yunta/config.yaml")).unwrap();
    let cur_b_cfg = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(51),
                "config.get",
                json!({ "scope": "project" }),
            ),
            Surface::Web,
            &proj_b_admin,
        )
        .await
        .result
        .unwrap();
    let cur_b_rev = cur_b_cfg["revision"].as_str().unwrap().to_string();
    let new_b_cfg = "version: 1\ncommands:\n  ok-b: \"true\"\n  extra-b: \"true\"\n";
    let save_b_res = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(52),
                "config.save",
                json!({
                    "scope": "project",
                    "source": new_b_cfg,
                    "expected": { "kind": "revision", "sha256": cur_b_rev }
                }),
            ),
            Surface::Web,
            &proj_b_admin,
        )
        .await;
    assert!(
        save_b_res.error.is_none(),
        "remote project-scoped Admin config.save must succeed on its own project: {:?}",
        save_b_res.error
    );
    assert_eq!(
        std::fs::read_to_string(repo_b.join(".yunta/config.yaml")).unwrap(),
        new_b_cfg,
        "remote project-scoped Admin config.save must update proj-b config"
    );
    assert_eq!(
        std::fs::read_to_string(repo_a.join(".yunta/config.yaml")).unwrap(),
        repo_a_cfg_before,
        "remote project-scoped Admin config.save must never touch repo-a startup config"
    );

    // 8. `learning.trigger` refuses unregistered non-git directories with
    //    `unregistered_project_root` instead of mutating the startup repo, and removing a
    //    registered non-git project via `project.remove` prevents a long-lived `Bound` context
    //    from silently re-registering or mutating it.
    let non_git_proj = tmp.path().join("ephemeral-non-git");
    std::fs::create_dir_all(non_git_proj.join(".yunta")).unwrap();
    std::fs::write(non_git_proj.join(".yunta/config.yaml"), cfg_a).unwrap();
    let unreg_ctx = evict_disp
        .validate_local_project_root(&non_git_proj.display().to_string())
        .unwrap();
    let learn_unreg_err = evict_disp
        .handle_with_local_context(
            RpcRequest::new(RpcId::Number(43), "learning.trigger", json!({})),
            Surface::Cli,
            &admin,
            Some(&unreg_ctx),
            true,
        )
        .await
        .error
        .expect("learning.trigger from unregistered non-git dir must refuse")
        .data;
    assert_eq!(learn_unreg_err.code, ErrorCode::Refused);
    assert_eq!(
        learn_unreg_err.rule.as_deref(),
        Some("unregistered_project_root")
    );

    // Register `non_git_proj` -> handshake binds `LocalProjectContext::Bound` -> `project.remove`
    // -> subsequent project-scoped calls on that SAME `Bound` context must refuse and NOT re-register.
    evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(44),
                "project.add",
                json!({ "name": "ephemeral", "path": non_git_proj.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let bound_non_git_ctx = evict_disp
        .validate_local_project_root(&non_git_proj.display().to_string())
        .unwrap();
    evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(45),
                "project.remove",
                json!({ "name": "ephemeral" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let post_remove_err = evict_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(46),
                "run.start",
                json!({ "workflow": "wf-a", "inputs": {} }),
            ),
            Surface::Cli,
            &admin,
            Some(&bound_non_git_ctx),
            true,
        )
        .await
        .error
        .expect("removed non-git Bound context must refuse instead of re-registering")
        .data;
    assert_eq!(post_remove_err.code, ErrorCode::Refused);
    assert_eq!(
        post_remove_err.rule.as_deref(),
        Some("unregistered_project_root")
    );
    assert!(
        evict_eng
            .store_arc()
            .get_project("ephemeral")
            .unwrap()
            .is_none(),
        "removed non-git project must remain absent after refused run.start"
    );

    // Put a real starter pinned model (`claude-sonnet-4-6`, listed in PRIOR_STARTER_PINNED_MODELS)
    // in `repo_a`'s config: verify a positive control bound to `repo_a` proposes
    // `config.project.auto_models`, while the removed non-git `Bound` context does NOT.
    std::fs::write(
        repo_a.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok-a: \"true\"\nagent_profiles:\n  claude:\n    model: claude-sonnet-4-6\n",
    )
    .unwrap();
    let repo_a_ctx = evict_disp
        .validate_local_project_root(&repo_a.display().to_string())
        .unwrap();
    let has_auto_model_item = |resp: &yunta_protocol::rpc::RpcResponse| {
        resp.result
            .as_ref()
            .and_then(|v| v.get("items"))
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("id").and_then(Value::as_str) == Some("config.project.auto_models")
                })
            })
    };
    let pos_plan = evict_disp
        .handle_with_local_context(
            RpcRequest::new(RpcId::Number(530), "migration.plan", json!({})),
            Surface::Cli,
            &admin,
            Some(&repo_a_ctx),
            true,
        )
        .await;
    assert!(
        pos_plan.error.is_none() && has_auto_model_item(&pos_plan),
        "positive control bound to repo_a must propose config.project.auto_models: {:?}",
        pos_plan.result
    );
    let mig_plan = evict_disp
        .handle_with_local_context(
            RpcRequest::new(RpcId::Number(53), "migration.plan", json!({})),
            Surface::Cli,
            &admin,
            Some(&bound_non_git_ctx),
            true,
        )
        .await;
    assert!(
        mig_plan.error.is_none(),
        "migration.plan failed: {:?}",
        mig_plan.error
    );
    assert!(
        !has_auto_model_item(&mig_plan),
        "removed non-git Bound context must not propose project config migrations targeting startup repo: {:?}",
        mig_plan.result
    );

    // 9. Cross-project authorization (`auth.project`) across `merge_queue.status/pause/resume/
    //    evict/verify`, `merge_queue.enqueue` run-project mismatch, and `knowledge.resolve/search/get`.
    evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(54),
                "project.add",
                json!({ "name": "proj-a", "path": repo_a.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let proj_a_runner =
        AuthContext::remote_principal("runner-a".into(), Role::Runner, Some("proj-a".into()));
    let proj_a_viewer =
        AuthContext::remote_principal("viewer-a".into(), Role::Viewer, Some("proj-a".into()));

    // Restore `repo_a`'s valid test config after section 8's migration probe.
    std::fs::write(repo_a.join(".yunta/config.yaml"), cfg_a).unwrap();

    // 9a. `merge_queue.status` with scoped `proj-a` token rejects explicit `proj-b` AND filters
    //     omitted `project_id: None` strictly to `proj-a` (returning `proj-a`'s own item while
    //     never leaking `proj-b` items).
    let proj_a_run: RunView = serde_json::from_value(
        evict_disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(544),
                    "run.start",
                    json!({ "workflow": "wf-a", "inputs": {} }),
                ),
                Surface::Cli,
                &proj_a_runner,
            )
            .await
            .result
            .unwrap(),
    )
    .unwrap();
    evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(545),
                "merge_queue.enqueue",
                json!({
                    "project_id": "proj-a",
                    "pr_number": pr_a.number,
                    "run_id": proj_a_run.id.to_string(),
                    "branch_name": pr_a.head_branch,
                    "target_branch": pr_a.base_branch,
                    "pr_head_sha": "aaaabbbb"
                }),
            ),
            Surface::Cli,
            &proj_a_runner,
        )
        .await
        .result
        .unwrap();
    let mq_status_cross = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(55),
                "merge_queue.status",
                json!({ "project_id": "proj-b" }),
            ),
            Surface::Cli,
            &proj_a_viewer,
        )
        .await
        .error
        .expect("proj-a viewer must not query proj-b merge queue status")
        .data;
    assert_eq!(mq_status_cross.code, ErrorCode::Forbidden);
    assert_eq!(
        mq_status_cross.rule.as_deref(),
        Some("project_scope_denied")
    );

    let mq_status_omitted = evict_disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(56), "merge_queue.status", json!({})),
            Surface::Cli,
            &proj_a_viewer,
        )
        .await;
    assert!(mq_status_omitted.error.is_none());
    let omitted_items = mq_status_omitted
        .result
        .as_ref()
        .and_then(|v| v.get("items"))
        .and_then(Value::as_array)
        .expect("merge_queue.status must return items array");
    assert!(
        !omitted_items.is_empty()
            && omitted_items
                .iter()
                .all(|it| it.get("project_id").and_then(Value::as_str) == Some("proj-a")),
        "omitted project_id for proj-a token must return proj-a items and never leak proj-b: {omitted_items:?}"
    );

    // 9b. `merge_queue.pause`, `resume`, `evict`, and `verify` reject `proj-a` token on `proj-b` item,
    //     and `proj-b`'s forge receives zero extra eviction comments.
    let comments_before = forge_b.comments_for(pr_b.number).len();
    for (rpc_id, method, payload) in [
        (
            57,
            "merge_queue.pause",
            json!({ "item_id": enqueued_b.item_id }),
        ),
        (
            58,
            "merge_queue.resume",
            json!({ "item_id": enqueued_b.item_id }),
        ),
        (
            59,
            "merge_queue.evict",
            json!({ "item_id": enqueued_b.item_id, "reason": "cross-project attack" }),
        ),
        (
            60,
            "merge_queue.verify",
            json!({ "item_id": enqueued_b.item_id }),
        ),
    ] {
        let err = evict_disp
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(rpc_id), method, payload),
                Surface::Cli,
                &proj_a_runner,
            )
            .await
            .error
            .unwrap_or_else(|| panic!("{method} must reject cross-project token"))
            .data;
        assert_eq!(err.code, ErrorCode::Forbidden, "{method}");
        assert_eq!(
            err.rule.as_deref(),
            Some("project_scope_denied"),
            "{method}"
        );
    }
    assert_eq!(
        forge_b.comments_for(pr_b.number).len(),
        comments_before,
        "rejected cross-project merge_queue.evict must never post comments on proj-b forge"
    );

    // 9c. Unscoped `merge_queue.enqueue` rejects mismatched explicit `project_id` vs owning run.
    let mismatch_enqueue = evict_disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(61),
                "merge_queue.enqueue",
                json!({
                    "project_id": "proj-a",
                    "pr_number": pr_b.number,
                    "run_id": proj_b_run.id,
                    "branch_name": "feat-mismatch",
                    "target_branch": "main",
                    "pr_head_sha": "55556666"
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .error
        .expect("enqueue with mismatched explicit project_id and run project must fail")
        .data;
    assert_eq!(mismatch_enqueue.code, ErrorCode::Invalid);
    assert_eq!(
        mismatch_enqueue.rule.as_deref(),
        Some("run_project_mismatch")
    );

    // 9d. `knowledge.resolve`, `knowledge.search`, and `knowledge.get` reject spoofed cross-project
    //     `project_id` from a `proj-a`-scoped Viewer token.
    for (rpc_id, method, payload) in [
        (
            62,
            "knowledge.resolve",
            json!({ "project_id": "proj-b", "globs": ["**/*.md"] }),
        ),
        (
            63,
            "knowledge.search",
            json!({ "project_id": "proj-b", "query": "secret" }),
        ),
        (
            64,
            "knowledge.get",
            json!({ "project_id": "proj-b", "source_id": "docs", "path": "README.md" }),
        ),
    ] {
        let err = evict_disp
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(rpc_id), method, payload),
                Surface::Cli,
                &proj_a_viewer,
            )
            .await
            .error
            .unwrap_or_else(|| panic!("{method} must reject spoofed project_id"))
            .data;
        assert_eq!(err.code, ErrorCode::Forbidden, "{method}");
        assert_eq!(
            err.rule.as_deref(),
            Some("project_scope_denied"),
            "{method}"
        );
    }

    // 10. `adoption.status`, `adoption.promote`, `deployment.status`, `metrics.*`, and
    //     cross-project `ingestion.submit` (`input_map` preservation without target re-routing).
    let adopt_local = evict_disp
        .handle_with_local_context(
            RpcRequest::new(
                RpcId::Number(65),
                "adoption.status",
                json!({ "pack_ref": "project/wf-a" }),
            ),
            Surface::Cli,
            &admin,
            Some(&repo_a_ctx),
            true,
        )
        .await;
    assert!(
        adopt_local.error.is_none(),
        "local adoption.status failed: {:?}",
        adopt_local.error
    );
    assert_eq!(
        adopt_local
            .result
            .as_ref()
            .and_then(|v| v.get("project_id"))
            .and_then(Value::as_str),
        Some("proj-a"),
        "local adoption.status must resolve to the bound repo's registered slug"
    );

    let proj_a_admin =
        AuthContext::remote_principal("admin-a".into(), Role::Admin, Some("proj-a".into()));
    let proj_a_deployer =
        AuthContext::remote_principal("deploy-a".into(), Role::Deployer, Some("proj-a".into()));
    for (rpc_id, method, payload, caller) in [
        (
            66,
            "adoption.status",
            json!({ "project_id": "proj-b", "pack_ref": "project/wf-b" }),
            &proj_a_viewer,
        ),
        (
            67,
            "adoption.promote",
            json!({ "project_id": "proj-b", "pack_ref": "project/wf-b", "target_level": 1 }),
            &proj_a_admin,
        ),
        (
            68,
            "deployment.status",
            json!({
                "project_id": "proj-b",
                "environment": "prod",
                "merge_sha": "deadbeef",
                "outcome": "rolled_back"
            }),
            &proj_a_deployer,
        ),
    ] {
        let err = evict_disp
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(rpc_id), method, payload),
                Surface::Cli,
                caller,
            )
            .await
            .error
            .unwrap_or_else(|| panic!("{method} must reject cross-project token"))
            .data;
        assert_eq!(err.code, ErrorCode::Forbidden, "{method}");
        assert_eq!(
            err.rule.as_deref(),
            Some("project_scope_denied"),
            "{method}"
        );
    }

    // 10b. Per-project `metrics.enabled: false` in `repo_b` opts out `proj-b` without affecting `proj-a`.
    std::fs::write(
        repo_b.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok-b: \"true\"\nmetrics:\n  enabled: false\n",
    )
    .unwrap();
    let proj_b_viewer =
        AuthContext::remote_principal("viewer-b".into(), Role::Viewer, Some("proj-b".into()));
    let metrics_b_err = evict_disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(69), "metrics.summary", json!({})),
            Surface::Cli,
            &proj_b_viewer,
        )
        .await
        .error
        .expect("proj-b with metrics.enabled=false must refuse metrics.summary")
        .data;
    assert_eq!(metrics_b_err.code, ErrorCode::Refused);
    assert_eq!(metrics_b_err.rule.as_deref(), Some("feature_disabled"));
    let metrics_a_ok = evict_disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(70), "metrics.summary", json!({})),
            Surface::Cli,
            &proj_a_viewer,
        )
        .await;
    assert!(
        metrics_a_ok.error.is_none(),
        "proj-a metrics.summary must stay enabled when only proj-b opts out: {:?}",
        metrics_a_ok.error
    );

    // 10c. Cross-project `ingestion.submit` preserves `rule.input_map` and does NOT re-evaluate
    //      `target_engine`'s routing rules (even when `target_engine` has a competing catch-all rule).
    let wf_b_with_input = "\
version: 1
description: Repo B workflow with mapped input
inputs:
  ticket-ref:
    type: text
defaults:
  on_failure: { \"*\": ask }
nodes:
  step-b:
    kind: command
    run: ok-b
";
    std::fs::write(repo_b.join(".yunta/workflows/wf-b.yaml"), wf_b_with_input).unwrap();
    std::fs::write(
        repo_b.join(".yunta/config.yaml"),
        "\
version: 1
commands:
  ok-b: \"true\"
server:
  ingestion:
    routing:
      - match:
          source: tracker
        project_id: proj-a
        workflow: nonexistent-hijack
        priority: low
",
    )
    .unwrap();
    std::fs::write(
        refresh_repo.join(".yunta/config.yaml"),
        "\
version: 1
commands:
  ok-a: \"true\"
server:
  ingestion:
    routing:
      - match:
          labels: [mapped]
        project_id: proj-b
        workflow: wf-b
        priority: high
        input_map:
          ticket-ref: external_id
",
    )
    .unwrap();
    let mapped_params = serde_json::to_value(yunta_protocol::methods::IngestionSubmitParams {
        envelope: yunta_domain::ingestion::WorkItemEnvelope {
            source: "tracker".parse().unwrap(),
            external_id: "acme/app#888".into(),
            fingerprint: "tracker:acme/app#888".into(),
            idempotency_key: "route-mapped-888".into(),
            target: yunta_domain::ingestion::WorkItemTarget {
                workspace: None,
                work_item: None,
                project_id: "default".into(),
                workflow: "triage".into(),
                priority: yunta_domain::ingestion::WorkItemPriority::Normal,
            },
            trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                external_account_id: "alice".into(),
                trusted: false,
            },
            content_trust: yunta_domain::ingestion::ContentTrust::Internal,
            payload: yunta_domain::ingestion::WorkItemPayload {
                title: "Mapped input test".into(),
                body_markdown: "Verify single-pass cross-project route".into(),
                labels: vec!["mapped".into()],
                facts: Default::default(),
                artifacts: Vec::new(),
            },
            asked: None,
            before: None,
        },
        cooldown_ms: None,
    })
    .unwrap();
    let mapped_res = refresh_disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(71), "ingestion.submit", mapped_params),
            Surface::Bridge,
            &admin,
        )
        .await;
    assert!(
        mapped_res.error.is_none(),
        "cross-project route must not be hijacked by target_engine's catch-all rule: {:?}",
        mapped_res.error
    );
    let mapped_run_id = RunId::parse(
        mapped_res
            .result
            .as_ref()
            .and_then(|v| v["runs"][0]["run_id"].as_str())
            .expect("ingestion.submit must return run_id"),
    )
    .unwrap();
    let mapped_evs = refresh_eng
        .store_arc()
        .events_for_run(&mapped_run_id)
        .unwrap();
    let (mapped_spend_proj, mapped_inputs) = mapped_evs
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::RunCreated {
                spend_project,
                inputs,
                ..
            } => Some((spend_project.clone(), inputs.clone())),
            _ => None,
        })
        .expect("RunCreated event must exist");
    assert_eq!(mapped_spend_proj.as_deref(), Some("proj-b"));
    assert_eq!(
        mapped_inputs.get("ticket-ref").map(String::as_str),
        Some("acme/app#888"),
        "rule.input_map must survive cross-project forwarding: {mapped_inputs:?}"
    );

    // 10d. Fast-path `ingestion.submit` (single-project SQLite dispatcher with no non-default
    //      projects registered yet) MUST still fail closed with `NotFound` when a routing rule
    //      resolves to an unregistered non-default project.
    let single_repo = tmp.path().join("single-proj-repo");
    let single_data = tmp.path().join("single-proj-data");
    std::fs::create_dir_all(&single_data).unwrap();
    init_git_repo(
        &single_repo,
        "\
version: 1
commands:
  ok-a: \"true\"
server:
  ingestion:
    routing:
      - match:
          labels: [unregistered-target]
        project_id: ghost-payments
        workflow: wf-a
",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    let single_eng = Arc::new(
        Engine::open(
            single_repo,
            person.clone(),
            single_data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let single_disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&single_eng),
            tmp.path().join("single.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    let fast_path_unreg = serde_json::to_value(yunta_protocol::methods::IngestionSubmitParams {
        envelope: yunta_domain::ingestion::WorkItemEnvelope {
            source: "tracker".parse().unwrap(),
            external_id: "acme/app#999".into(),
            fingerprint: "tracker:acme/app#999".into(),
            idempotency_key: "fast-path-unreg-999".into(),
            target: yunta_domain::ingestion::WorkItemTarget {
                workspace: None,
                work_item: None,
                project_id: "default".into(),
                workflow: "wf-a".into(),
                priority: yunta_domain::ingestion::WorkItemPriority::Normal,
            },
            trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                external_account_id: "alice".into(),
                trusted: false,
            },
            content_trust: yunta_domain::ingestion::ContentTrust::Internal,
            payload: yunta_domain::ingestion::WorkItemPayload {
                title: "Fast-path unregistered target".into(),
                body_markdown: "Verify fail-closed routing on single-project fast path".into(),
                labels: vec!["unregistered-target".into()],
                facts: Default::default(),
                artifacts: Vec::new(),
            },
            asked: None,
            before: None,
        },
        cooldown_ms: None,
    })
    .unwrap();
    let fast_path_err = single_disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(72), "ingestion.submit", fast_path_unreg),
            Surface::Bridge,
            &admin,
        )
        .await
        .error
        .expect("fast-path routing rule targeting unregistered project must fail closed")
        .data;
    assert_eq!(fast_path_err.code, ErrorCode::NotFound);
}

/// A Git URL stays outside configuration and history. Only its repository
/// identity reaches a run and the delivery view.
/// Reached by: `crates/engine/src/target.rs`, `crates/server/src/dispatch/delivery.rs`
#[tokio::test]
async fn git_origin_is_redacted_across_settings_run_start_ingestion_and_historical_events() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo-private-url");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nnetwork:\n  upstream_proxy: http://proxy-user:PROXY_PASS_FIXTURE@proxy.corp.invalid:8080\n",
    )
    .unwrap();
    init_git_repo(
        &repo,
        "\
version: 1
commands:
  ok-a: \"true\"
",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    git_origin(
        &repo,
        "https://example.invalid/team/review.git?hint=PRIVATE_FIXTURE",
    );

    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(Dispatcher::new(Arc::clone(&engine), sock, "alice".into()).unwrap());
    let local_admin = AuthContext::local_admin("alice".to_string());
    let remote_admin = AuthContext::remote_principal("qa-admin".to_string(), Role::Admin, None);
    let expected_repo_id = ProjectId::from_origin("example.invalid/team/review");

    for (auth, is_remote) in [(&local_admin, false), (&remote_admin, true)] {
        let cfg_val = disp
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(1), "config.get", json!({})),
                if is_remote {
                    Surface::Web
                } else {
                    Surface::Cli
                },
                auth,
            )
            .await
            .result
            .expect("config.get must succeed");
        let encoded = serde_json::to_string(&cfg_val).unwrap();
        assert!(
            !encoded.contains("PRIVATE_FIXTURE"),
            "config.get (remote={is_remote}) leaked query marker: {encoded}"
        );
        assert!(
            !encoded.contains("PROXY_PASS_FIXTURE"),
            "config.get (remote={is_remote}) leaked proxy password: {encoded}"
        );
        assert!(cfg_val["forge"].get("repo").is_none());
        assert_eq!(cfg_val["forge"]["remote"].as_str(), Some("origin"));
        if is_remote {
            assert!(
                !encoded.contains("proxy.corp.invalid"),
                "remote config.get must exclude person-layer host settings: {encoded}"
            );
        }
    }

    let delivery = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(1),
                "connector.delivery",
                json!({"project":"default"}),
            ),
            Surface::Web,
            &local_admin,
        )
        .await
        .result
        .unwrap();
    assert_eq!(delivery["repository"], "team/review");
    assert!(!delivery.to_string().contains("PRIVATE_FIXTURE"));
    let start_val = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(2), "run.start", json!({ "workflow": "wf-a" })),
            Surface::Cli,
            &local_admin,
        )
        .await
        .result
        .expect("run.start must succeed");
    let start_encoded = serde_json::to_string(&start_val).unwrap();
    assert!(
        !start_encoded.contains("PRIVATE_FIXTURE"),
        "run.start leaked query marker: {start_encoded}"
    );
    assert!(
        !start_encoded.contains("PROXY_PASS_FIXTURE"),
        "run.start leaked host proxy credential: {start_encoded}"
    );
    let started_run: RunView = serde_json::from_value(start_val).unwrap();
    let started_target = started_run
        .target
        .as_ref()
        .expect("run.start must record run target");
    assert_eq!(started_target.repository.as_deref(), Some("team/review"));
    assert_eq!(started_target.repository_id, expected_repo_id);

    for (auth, is_remote) in [(&local_admin, false), (&remote_admin, true)] {
        let ev_val = disp
            .handle_with_auth(
                RpcRequest::new(
                    RpcId::Number(3),
                    "run.events",
                    serde_json::to_value(RunEventsParams {
                        run_id: started_run.id.clone(),
                        cursor: None,
                        limit: None,
                    })
                    .unwrap(),
                ),
                if is_remote {
                    Surface::Web
                } else {
                    Surface::Cli
                },
                auth,
            )
            .await
            .result
            .expect("run.events must succeed");
        let ev_encoded = serde_json::to_string(&ev_val).unwrap();
        assert!(
            !ev_encoded.contains("PRIVATE_FIXTURE"),
            "run.events (remote={is_remote}) leaked query marker: {ev_encoded}"
        );
        assert!(
            !ev_encoded.contains("proxy.corp.invalid"),
            "run.events (remote={is_remote}) must exclude host config details: {ev_encoded}"
        );
        let page: Page<Event> = serde_json::from_value(ev_val).unwrap();
        let EventBody::RunCreated {
            project,
            target,
            config,
            ..
        } = &page.items[0].body
        else {
            panic!("first event must be RunCreated");
        };
        assert_eq!(*project, expected_repo_id);
        assert_eq!(
            target.as_deref().and_then(|t| t.repository.as_deref()),
            Some("team/review")
        );
        assert_eq!(config.forge.remote, "origin");
    }

    let ingest_params = serde_json::to_value(yunta_protocol::methods::IngestionSubmitParams {
        envelope: yunta_domain::ingestion::WorkItemEnvelope {
            source: "tracker".parse().unwrap(),
            external_id: "team/review#42".into(),
            fingerprint: "tracker:team/review#42".into(),
            idempotency_key: "ingest-redact-42".into(),
            target: yunta_domain::ingestion::WorkItemTarget {
                workspace: None,
                work_item: None,
                project_id: "default".into(),
                workflow: "wf-a".into(),
                priority: yunta_domain::ingestion::WorkItemPriority::Normal,
            },
            trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor {
                external_account_id: "alice".into(),
                trusted: false,
            },
            content_trust: yunta_domain::ingestion::ContentTrust::Internal,
            payload: yunta_domain::ingestion::WorkItemPayload {
                title: "Verify ingestion redaction".into(),
                body_markdown: "Ensure RunCreated config redacts query markers".into(),
                labels: Vec::new(),
                facts: Default::default(),
                artifacts: Vec::new(),
            },
            asked: None,
            before: None,
        },
        cooldown_ms: None,
    })
    .unwrap();
    let ingest_val = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(4), "ingestion.submit", ingest_params),
            Surface::Bridge,
            &local_admin,
        )
        .await
        .result
        .expect("ingestion.submit must succeed");
    let ingest_run_id = RunId::parse(
        ingest_val["runs"][0]["run_id"]
            .as_str()
            .expect("ingestion.submit must return run_id"),
    )
    .unwrap();
    let ingest_evs = engine.store_arc().events_for_run(&ingest_run_id).unwrap();
    let ingest_encoded = serde_json::to_string(&ingest_evs).unwrap();
    assert!(
        !ingest_encoded.contains("PRIVATE_FIXTURE"),
        "stored ingestion RunCreated leaked query marker: {ingest_encoded}"
    );
    let EventBody::RunCreated {
        project,
        target,
        config,
        ..
    } = &ingest_evs[0].body
    else {
        panic!("first ingestion event must be RunCreated");
    };
    assert_eq!(*project, expected_repo_id);
    assert_eq!(
        target.as_deref().and_then(|t| t.repository.as_deref()),
        Some("team/review")
    );
    assert_eq!(config.forge.remote, "origin");

    let historical_run_id = RunId::from_parts(1_760_000_000_200, 0xA201);
    let mut historical_cfg = yunta_domain::config::RunConfig::default();
    historical_cfg.forge.remote = "/private/host/remote".to_string();
    engine
        .store_arc()
        .append(&Event {
            run: historical_run_id.clone(),
            seq: Seq::FIRST,
            at: Timestamp::from_millis(1_760_000_000_000),
            actor: Actor::engine(),
            body: EventBody::RunCreated {
                project: expected_repo_id.clone(),
                target: None,
                workflow: WorkflowName::parse("wf-a").unwrap(),
                workflow_digest: yunta_domain::id::Digest::example(),
                config: Box::new(historical_cfg),
                base_sha: "0000000000000000000000000000000000000000".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("default".to_string()),
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    let hist_ev_val = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(5),
                "run.events",
                serde_json::to_value(RunEventsParams {
                    run_id: historical_run_id,
                    cursor: None,
                    limit: None,
                })
                .unwrap(),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await
        .result
        .expect("remote run.events on historical run must succeed");
    let hist_encoded = serde_json::to_string(&hist_ev_val).unwrap();
    assert!(
        !hist_encoded.contains("PRIVATE_FIXTURE"),
        "remote run.events leaked historical query marker: {hist_encoded}"
    );
    assert!(
        !hist_encoded.contains("/private/host/remote"),
        "remote run.events leaked historical unsafe remote: {hist_encoded}"
    );
    let hist_page: Page<Event> = serde_json::from_value(hist_ev_val).unwrap();
    let EventBody::RunCreated { config, .. } = &hist_page.items[0].body else {
        panic!("historical event must be RunCreated");
    };
    assert_eq!(config.forge.remote, "<redacted>");
}

/// Two repositories can both have a PR #1. A workflow edit belongs to the
/// project, owner, program and repository that opened its draft.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/forge/src/program.rs`
#[tokio::test]
async fn a_remote_workflow_draft_stays_with_its_connector_and_repository() {
    use yunta_forge::program::ProgramForge;
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("checkout");
    init_git_repo(&repo, "version: 1\ncommands:\n  ok-a: \"true\"\n", &[]);
    let mirror = tmp.path().join("mirror.git");
    let git = yunta_workspace::git::HermeticGit::new(
        repo.join(".git/scratch"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&repo, &["init", "--bare", mirror.to_str().unwrap()])
        .unwrap();
    git_origin(&repo, mirror.to_str().unwrap());
    let backend = InMemoryForge::new();
    let open =
        |name: &str, host: &str, repository: &str, owner: Option<&str>, service: InMemoryForge| {
            let program = ProgramForge::new(
                BridgeName::parse(name).unwrap(),
                repository.into(),
                || Ok(()),
                move |call| Ok(call.execute(&service)),
            )
            .with_organization(owner.map(str::to_owned))
            .with_repository_id(ProjectId::from_origin(&format!("{host}/{repository}")));
            let engine = Engine::open(
                repo.clone(),
                tmp.path().join("person"),
                tmp.path().join("data"),
                Arc::new(program),
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap();
            Dispatcher::new(
                Arc::new(engine),
                tmp.path().join("daemon.sock"),
                "alice".into(),
            )
            .unwrap()
        };
    let auth = AuthContext::remote_principal("alice".into(), Role::Admin, None);
    let get = || RpcRequest::new(RpcId::Number(1), "workflow.get", json!({"name": "ship"}));
    let save = |expected: Value| {
        RpcRequest::new(
            RpcId::Number(2),
            "workflow.save",
            json!({
                "name": "ship", "place": {"kind": "project"},
                "source": FAST_WF_A, "expected": expected
            }),
        )
    };
    let first = open(
        "forest",
        "a.test",
        "acme/shop",
        Some("north"),
        backend.clone(),
    );
    let saved = first
        .handle_with_auth(save(json!({"kind": "absent"})), Surface::Web, &auth)
        .await;
    let revision = saved
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("opens draft: {:?}", saved.error))["revision"]
        .clone();
    drop(first);
    for (name, host, repo, owner) in [
        ("meadow", "a.test", "acme/shop", Some("north")),
        ("forest", "b.test", "acme/shop", Some("north")),
        ("forest", "a.test", "acme/other", Some("north")),
        ("forest", "a.test", "acme/shop", Some("south")),
        ("forest", "a.test", "acme/shop", None),
    ] {
        let alternate = InMemoryForge::new();
        let other = open(name, host, repo, owner, alternate.clone());
        let read = other.handle_with_auth(get(), Surface::Web, &auth).await;
        assert_eq!(
            read.error.expect("no draft here").data.code,
            ErrorCode::NotFound
        );
        assert_eq!(alternate.get_pull_request_calls(1), 0);
        let created = other
            .handle_with_auth(save(json!({"kind": "absent"})), Surface::Web, &auth)
            .await;
        assert_ne!(created.result.unwrap()["revision"], revision);
        assert_ne!(
            backend.get_pull_request(1).unwrap().head_branch,
            alternate.get_pull_request(1).unwrap().head_branch
        );
        let stale = save(json!({"kind": "revision", "sha256": revision}));
        let write = other.handle_with_auth(stale, Surface::Web, &auth).await;
        assert_eq!(
            write.error.expect("unknown revision").data.rule.as_deref(),
            Some("stale_revision")
        );
    }
    let original = open(
        "forest",
        "a.test",
        "acme/shop",
        Some("north"),
        backend.clone(),
    );
    let read = original.handle_with_auth(get(), Surface::Web, &auth).await;
    assert_eq!(read.result.unwrap()["revision"], revision);
}
