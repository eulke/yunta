//! Contract tests for multi-repository local routing, strict local-only `project_root`
//! enforcement, per-project `ForgeFactory` with trusted Machine/Person token scope,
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
use yunta_domain::id::{ProjectId, RunId, Seq, Timestamp, WorkflowName};
use yunta_engine::engine::{load_trusted_machine_person_config, Clock, Engine};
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
    fn build_for_project(&self, project_root: &Path) -> Arc<dyn ForgePort> {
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

#[tokio::test]
async fn per_project_forge_factory_trusted_token_scope_and_per_project_resume() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let machine_cfg = tmp.path().join("machine-config.yaml");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    // 1. Verify `load_trusted_machine_person_config` ignores untrusted Project `forge.token`
    //    and strictly loads `forge.token` from Machine/Person layers.
    std::fs::write(
        &machine_cfg,
        "version: 1\nforge:\n  token:\n    env: MACHINE_FORGE_TOKEN\n",
    )
    .unwrap();
    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nforge:\n  token:\n    env: PERSON_FORGE_TOKEN\n",
    )
    .unwrap();
    init_git_repo(
        &repo_a,
        "version: 1\ncommands:\n  ok-a: \"true\"\nforge:\n  repo: acme/repo-a\n  token:\n    env: EVIL_PROJECT_TOKEN\n",
        &[("wf-a.yaml", FAST_WF_A)],
    );
    init_git_repo(
        &repo_b,
        "version: 1\ncommands:\n  ok-b: \"true\"\nforge:\n  repo: acme/repo-b\n  token:\n    env: EVIL_PROJECT_TOKEN\n",
        &[("gate-b.yaml", GATE_WF_B)],
    );

    let trusted = load_trusted_machine_person_config(&machine_cfg, &person);
    assert_eq!(
        trusted.forge.token,
        Some(yunta_domain::config::SecretSource::Env(
            "PERSON_FORGE_TOKEN".into()
        )),
        "trusted config must read forge.token from Person/Machine layers and ignore Project"
    );
    std::fs::remove_file(person.join("config.yaml")).unwrap();
    let trusted_machine_only = load_trusted_machine_person_config(&machine_cfg, &person);
    assert_eq!(
        trusted_machine_only.forge.token,
        Some(yunta_domain::config::SecretSource::Env(
            "MACHINE_FORGE_TOKEN".into()
        )),
        "trusted config must fall back to Machine layer when Person layer is absent"
    );
    std::fs::remove_file(&machine_cfg).unwrap();
    let trusted_none = load_trusted_machine_person_config(&machine_cfg, &person);
    assert_eq!(
        trusted_none.forge.token, None,
        "Project `.yunta/config.yaml` forge.token must NEVER be loaded by trusted config"
    );

    // 2. Per-project ForgeFactory + per-project `resume_interrupted_runs()` + shared runtime maps.
    let factory = Arc::new(PerProjectMemoryForgeFactory::new());
    let engine_a = Arc::new(
        Engine::open(
            repo_a.clone(),
            person.clone(),
            data.clone(),
            factory.build_for_project(&repo_a),
            fixed_clock(),
            true,
        )
        .unwrap(),
    );
    engine_a.set_forge_factory(Arc::clone(&factory) as Arc<dyn ForgeFactory>);

    // Child engine for repo_b receives repo_b's own forge and shares run-indexed runtime maps.
    let engine_b = engine_a.for_project_root(repo_b.clone()).unwrap();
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
                project: ProjectId::from_origin("proj-b"),
                workflow: WorkflowName::parse("gate-b").unwrap(),
                workflow_digest: wf_digest_b,
                config: Box::new(engine_b.load_config()),
                base_sha: head_b.clone(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("proj-b".into()),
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
                owed_by_route: None,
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
            factory.build_for_project(&repo_a),
            fixed_clock(),
            true,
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
                    workflow: "wf-b".into(),
                    request: Some("run in proj-b".into()),
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    runners: BTreeMap::new(),
                    idempotency_key: None,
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
            factory.build_for_project(&repo_a),
            fixed_clock(),
            true,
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
                    workflow: "wf-a".into(),
                    request: Some("same key A".into()),
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    runners: BTreeMap::new(),
                    idempotency_key: Some("shared-idem-key".into()),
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
                    workflow: "wf-b".into(),
                    request: Some("same key B".into()),
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    runners: BTreeMap::new(),
                    idempotency_key: Some("shared-idem-key".into()),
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
    assert_eq!(save_a["revision"].as_str(), Some("draft-pr#1"));
    assert_eq!(save_b["revision"].as_str(), Some("draft-pr#1"));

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
                    project: ProjectId::from_origin("proj-b"),
                    workflow: WorkflowName::parse("wf-b").unwrap(),
                    workflow_digest: wf_digest_b.clone(),
                    config: Box::new(engine.load_config()),
                    base_sha: head_b.clone(),
                    inputs: BTreeMap::new(),
                    given_gates: BTreeMap::new(),
                    work_item_fingerprint: None,
                    effective_level: None,
                    spend_project: Some("proj-b".into()),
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
