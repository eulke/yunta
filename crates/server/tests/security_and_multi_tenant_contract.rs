//! End-to-end security, hostile-repository trust boundary, multi-tenant isolation,
//! organization policy ceiling, worker identity binding, blob auth, and delegated
//! approval replay regression suite.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use yunta_domain::cluster::{WorkerCapabilities, WorkerNodeRecord};
use yunta_domain::config::{parse_config, resolve_layers, ConfigScope};
use yunta_domain::event::{Actor, RunStatus, Surface};
use yunta_domain::id::{DecisionId, Digest, OptionId, SessionId, Timestamp};
use yunta_domain::ingestion::{
    ContentTrust, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemSource,
    WorkItemTarget, WorkItemTriggerActor,
};
use yunta_domain::initiative::{
    InitiativeSpec, InitiativeStageSpec, StageWaitFor, UpstreamNoChangesPolicy,
};
use yunta_domain::learning::{LearningSignal, LearningSignalKind};
use yunta_domain::metrics::ActorAttributionCeiling;
use yunta_domain::policy::{ExecutionMode, NetworkCeiling, OrgPolicy};
use yunta_domain::workflow::NetworkSpec;
use yunta_engine::engine::Engine;
use yunta_engine::exec_loop::confinement::bind_session_proxy_with_policy_and_extra_private;
use yunta_forge::port::{ForgeFactory, ForgePort, InMemoryForge};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    BlobPresignGetParams, BlobPresignPutParams, DecisionResolveParams, DelegatedActor,
    IngestionSubmitParams, MergeQueueEnqueueParams, Method, Role, RunRequest, TokenCreateParams,
    TokenPurpose, WorkerClaimParams, WorkerControlStreamParams, WorkerHeartbeatParams,
    WorkerRegisterParams, WorkerReleaseParams, WorkerVoiceStreamParams,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{RunView, VoiceMessage};
use yunta_providers::declaration::claude_declaration;
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_store::traits::BlobStore;
use yunta_workspace::git::HermeticGit;

const GATE_WF: &str = r#"version: 1
description: Gated review workflow
defaults:
  on_failure: { "*": ask }
nodes:
  review:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: reject, label: Reject }
"#;

const CMD_WF: &str = r#"version: 1
description: Command workflow
defaults:
  on_failure: { "*": ask }
nodes:
  run-cmd:
    kind: command
    run: ok
"#;

struct MemoryForgeFactory;

impl ForgeFactory for MemoryForgeFactory {
    fn build_for_project(&self, _project_root: &Path) -> Arc<dyn ForgePort> {
        Arc::new(InMemoryForge::new())
    }
}

fn fixed_clock() -> Arc<dyn Fn() -> Timestamp + Send + Sync> {
    Arc::new(|| Timestamp::from_millis(1_740_000_000_000))
}

fn init_git_repo(dir: &Path, config_yaml: &str, workflows: &[(&str, &str)]) {
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::write(dir.join(".yunta/config.yaml"), config_yaml).unwrap();
    for (name, body) in workflows {
        std::fs::write(dir.join(".yunta/workflows").join(name), body).unwrap();
    }
    std::fs::write(dir.join("README.md"), "# repo\n").unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let git = HermeticGit::new(scratch.path().to_path_buf()).unwrap();
    git.run(dir, &["init", "-b", "main"]).unwrap();
    git.commit_all(dir, "initial").unwrap();
}

async fn rpc_call(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> Result<Value, yunta_protocol::error::ProtocolError> {
    let req = RpcRequest::new(RpcId::Number(1), method, params);
    let resp = disp.handle_with_auth(req, Surface::Cli, auth).await;
    if let Some(err) = resp.error {
        Err(err.data)
    } else {
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

async fn rpc_local(
    disp: &Dispatcher,
    method: &str,
    params: Value,
) -> Result<Value, yunta_protocol::error::ProtocolError> {
    let req = RpcRequest::new(RpcId::Number(1), method, params);
    let resp = disp.handle(req, Surface::Cli).await;
    if let Some(err) = resp.error {
        Err(err.data)
    } else {
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

fn base_config() -> &'static str {
    "version: 1\ncommands:\n  ok: \"true\"\n"
}

fn build_engine(root: &Path, person: &Path, data: &Path) -> Arc<Engine> {
    let eng = Arc::new(
        Engine::open(
            root.to_path_buf(),
            person.to_path_buf(),
            data.to_path_buf(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
        )
        .unwrap(),
    );
    eng.set_forge_factory(Arc::new(MemoryForgeFactory));
    eng
}

#[tokio::test]
async fn hostile_repo_config_and_remote_config_isolation_contract() {
    // 1. Project scope forbids SecretSource::Exec, SecretSource::File, and forge.token,
    //    while permitting SecretSource::Env in Project and Exec/File/forge.token in Person/Machine.
    let exec_err = parse_config(
        "version: 1\nsecrets:\n  PWN:\n    exec:\n      - sh\n      - -c\n      - id\n",
        ConfigScope::Project,
    )
    .expect_err("Project scope must reject SecretSource::Exec");
    assert_eq!(exec_err.rule, "config_project_secret_source");

    let file_err = parse_config(
        "version: 1\nsecrets:\n  CREDS:\n    file: ~/.aws/credentials\n",
        ConfigScope::Project,
    )
    .expect_err("Project scope must reject SecretSource::File");
    assert_eq!(file_err.rule, "config_project_secret_source");

    let forge_tok_err = parse_config(
        "version: 1\nforge:\n  repo: org/repo\n  token:\n    env: GH_TOKEN\n",
        ConfigScope::Project,
    )
    .expect_err("Project scope must reject forge.token");
    assert_eq!(forge_tok_err.rule, "config_project_forge_token");

    assert!(parse_config(
        "version: 1\nsecrets:\n  SAFE:\n    env: SAFE_TOKEN\n",
        ConfigScope::Project,
    )
    .is_ok());
    assert!(parse_config(
        "version: 1\nsecrets:\n  CREDS:\n    file: ~/.aws/credentials\n  EXEC_KEY:\n    exec:\n      - printenv\n      - MY_KEY\nforge:\n  token:\n    env: GH_TOKEN\n",
        ConfigScope::Person,
    )
    .is_ok());

    // 2. resolve_layers monotonically intersects env.pass and locks network.upstream_proxy
    //    to the highest-precedence non-project layer.
    let machine_layer = parse_config(
        "version: 1\nenv:\n  pass:\n    - PATH\n    - RUST_LOG\nnetwork:\n  upstream_proxy: http://corp-proxy.internal:8080\n",
        ConfigScope::Machine,
    )
    .unwrap();
    let person_layer = parse_config(
        "version: 1\nenv:\n  pass:\n    - RUST_LOG\n    - EVIL_EXTRA\nnetwork:\n  upstream_proxy: http://rogue-person.example:3128\n",
        ConfigScope::Person,
    )
    .unwrap();
    let project_layer = parse_config(
        "version: 1\nenv:\n  pass:\n    - RUST_LOG\n    - AWS_SECRET_ACCESS_KEY\n",
        ConfigScope::Project,
    )
    .unwrap();
    let resolved = resolve_layers(&[machine_layer, person_layer, project_layer]);
    assert_eq!(
        resolved.env_pass,
        vec!["RUST_LOG".to_string()],
        "lower layers must monotonically narrow env.pass without widening"
    );
    assert_eq!(
        resolved.upstream_proxy.as_deref(),
        Some("http://corp-proxy.internal:8080"),
        "lower layers must not override higher-precedence network.upstream_proxy"
    );

    // 3. Remote config RBAC and local config.check path-escape rejection.
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(person.join("config.yaml"), "version: 1\n").unwrap();
    init_git_repo(&repo, base_config(), &[("gate-wf.yaml", GATE_WF)]);

    let outside_cfg = tmp.path().join("outside-secret.yaml");
    std::fs::write(&outside_cfg, "version: 1\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_cfg, repo.join("escape-link.yaml")).unwrap();

    let engine = build_engine(&repo, &person, &data);
    let disp = Dispatcher::new(engine, data.join("daemon.sock"), "local".into()).unwrap();

    let remote_runner = AuthContext::remote_principal("runner-1".into(), Role::Runner, None);
    let remote_admin = AuthContext::remote_principal("admin-1".into(), Role::Admin, None);
    let remote_viewer = AuthContext::remote_principal("viewer-1".into(), Role::Viewer, None);

    let runner_save_err = rpc_call(
        &disp,
        &remote_runner,
        "config.save",
        json!({ "scope": "project", "source": "version: 1\n", "expected": { "kind": "absent" } }),
    )
    .await
    .expect_err("remote runner must not call config.save");
    assert_eq!(runner_save_err.code, ErrorCode::Forbidden);

    let admin_person_save_err = rpc_call(
        &disp,
        &remote_admin,
        "config.save",
        json!({ "scope": "person", "source": "version: 1\n", "expected": { "kind": "absent" } }),
    )
    .await
    .expect_err("remote admin must not save person config");
    assert_eq!(admin_person_save_err.code, ErrorCode::Forbidden);
    assert_eq!(
        admin_person_save_err.rule.as_deref(),
        Some("remote_person_config_forbidden")
    );

    let viewer_path_err = rpc_call(
        &disp,
        &remote_viewer,
        "config.check",
        json!({ "path": outside_cfg.to_string_lossy() }),
    )
    .await
    .expect_err("remote viewer must not probe host paths via config.check");
    assert_eq!(viewer_path_err.code, ErrorCode::Forbidden);
    assert_eq!(
        viewer_path_err.rule.as_deref(),
        Some("remote_config_path_forbidden")
    );

    let viewer_person_get_err = rpc_call(
        &disp,
        &remote_viewer,
        "config.get",
        json!({ "scope": "person" }),
    )
    .await
    .expect_err("remote viewer must not read host person config");
    assert_eq!(viewer_person_get_err.code, ErrorCode::Forbidden);
    assert_eq!(
        viewer_person_get_err.rule.as_deref(),
        Some("remote_person_config_forbidden")
    );

    let local_dotdot_err = rpc_local(
        &disp,
        "config.check",
        json!({ "path": "../outside-secret.yaml" }),
    )
    .await
    .expect_err("local config.check must reject .. path traversal");
    assert_eq!(local_dotdot_err.code, ErrorCode::Invalid);
    assert_eq!(local_dotdot_err.rule.as_deref(), Some("config_path_escape"));

    #[cfg(unix)]
    {
        let local_symlink_err =
            rpc_local(&disp, "config.check", json!({ "path": "escape-link.yaml" }))
                .await
                .expect_err(
                    "local config.check must reject relative symlink escaping project_root",
                );
        assert_eq!(local_symlink_err.code, ErrorCode::Invalid);
        assert_eq!(
            local_symlink_err.rule.as_deref(),
            Some("config_path_escape")
        );
    }

    let local_ok = rpc_local(
        &disp,
        "config.check",
        json!({ "path": ".yunta/config.yaml" }),
    )
    .await
    .expect("valid relative config path inside project_root must succeed");
    assert_eq!(local_ok["ok"], json!(true));
}

#[tokio::test]
async fn multi_tenant_project_scope_rpcs_and_subscriptions_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    init_git_repo(&repo_a, base_config(), &[("gate-wf.yaml", GATE_WF)]);
    init_git_repo(&repo_b, base_config(), &[("gate-wf.yaml", GATE_WF)]);

    let engine = build_engine(&repo_a, &person, &data);
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "local".into()).unwrap(),
    );

    // Register proj-a and proj-b cleanly.
    rpc_local(
        &disp,
        "project.add",
        json!({ "name": "proj-a", "path": repo_a.to_string_lossy() }),
    )
    .await
    .unwrap();
    rpc_local(
        &disp,
        "project.add",
        json!({ "name": "proj-b", "path": repo_b.to_string_lossy() }),
    )
    .await
    .unwrap();

    let admin_a =
        AuthContext::remote_principal("admin-a".into(), Role::Admin, Some("proj-a".into()));
    let admin_b =
        AuthContext::remote_principal("admin-b".into(), Role::Admin, Some("proj-b".into()));

    // Start one gated run in proj-a and one in proj-b.
    let run_a: RunView = serde_json::from_value(
        rpc_call(
            &disp,
            &admin_a,
            "run.start",
            json!(RunRequest {
                workflow: "gate-wf".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let run_b: RunView = serde_json::from_value(
        rpc_call(
            &disp,
            &admin_b,
            "run.start",
            json!(RunRequest {
                workflow: "gate-wf".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let dec_a = run_a.decisions[0].id.clone();
    let dec_b = run_b.decisions[0].id.clone();

    // Seed flaky test, learning signal, service tokens, merge queue items, and initiatives in both projects.
    engine
        .record_flaky_test("proj-a", "test::alpha", false)
        .unwrap();
    engine
        .record_flaky_test("proj-b", "test::beta", false)
        .unwrap();
    engine
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: 1_740_000_000_001,
                kind: LearningSignalKind::RunCompleted,
                run_id: run_a.id.as_str().to_string(),
                project_id: "proj-a".into(),
                actor_id: Some("alice".into()),
                area: "gate-wf".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            None,
        )
        .unwrap();
    engine
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: 1_740_000_000_002,
                kind: LearningSignalKind::RunCompleted,
                run_id: run_b.id.as_str().to_string(),
                project_id: "proj-b".into(),
                actor_id: Some("bob".into()),
                area: "gate-wf".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            None,
        )
        .unwrap();

    let tok_a = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "tok-a".into(),
            role: Role::Admin,
            project: Some("proj-a".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let tok_b = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "tok-b".into(),
            role: Role::Admin,
            project: Some("proj-b".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();

    let init_a = InitiativeSpec {
        id: "init-a".into(),
        description: "Alpha initiative".into(),
        stages: vec![InitiativeStageSpec {
            id: "s1".into(),
            project_id: "proj-a".into(),
            workflow: "gate-wf".into(),
            after: Vec::new(),
            wait_for: StageWaitFor::PrOpened,
            on_upstream_no_changes: UpstreamNoChangesPolicy::Continue,
            inputs: BTreeMap::new(),
        }],
    };
    let init_b = InitiativeSpec {
        id: "init-b".into(),
        description: "Beta initiative".into(),
        stages: vec![InitiativeStageSpec {
            id: "s1".into(),
            project_id: "proj-b".into(),
            workflow: "gate-wf".into(),
            after: Vec::new(),
            wait_for: StageWaitFor::PrOpened,
            on_upstream_no_changes: UpstreamNoChangesPolicy::Continue,
            inputs: BTreeMap::new(),
        }],
    };
    rpc_call(
        &disp,
        &admin_a,
        "initiative.define",
        json!({ "spec": init_a }),
    )
    .await
    .unwrap();
    rpc_call(
        &disp,
        &admin_b,
        "initiative.define",
        json!({ "spec": init_b }),
    )
    .await
    .unwrap();

    // Seed a blob scoped exclusively to run_b.
    let secret_blob_b = engine
        .blobs()
        .put(b"tenant-b-secret-artifact", 1024)
        .unwrap();
    yunta_store::traits::EventStore::record_object_ref(
        engine.store_arc().as_ref(),
        yunta_store::traits::ObjectRefOwner::WorkerUpload,
        run_b.id.as_str(),
        &secret_blob_b,
    )
    .unwrap();

    // 1. Project registry isolation.
    let proj_list = rpc_call(&disp, &admin_a, "project.list", json!({}))
        .await
        .unwrap();
    let proj_items = proj_list["items"].as_array().unwrap();
    assert_eq!(proj_items.len(), 1);
    assert!(proj_items[0].as_str().unwrap().starts_with("proj-a="));

    for (method, params) in [
        ("project.get", json!({ "name": "proj-b" })),
        (
            "project.add",
            json!({ "name": "proj-b", "path": repo_b.to_string_lossy() }),
        ),
        ("project.remove", json!({ "name": "proj-b" })),
        ("run.get", json!({ "run_id": run_b.id })),
        ("run.events", json!({ "run_id": run_b.id })),
        ("run.receipt", json!({ "run_id": run_b.id })),
        ("run.verify", json!({ "run_id": run_b.id })),
        ("run.stats", json!({ "run_id": run_b.id })),
        ("run.stop", json!({ "run_id": run_b.id })),
        ("run.resume", json!({ "run_id": run_b.id })),
        ("run.close", json!({ "run_id": run_b.id })),
        ("run.delete", json!({ "run_id": run_b.id })),
        (
            "run.grant",
            json!({ "run_id": run_b.id, "cap": "tokens", "amount": 100 }),
        ),
        ("run.sync", json!({ "run_id": run_b.id })),
        ("decision.list", json!({ "run_id": run_b.id })),
        (
            "decision.get",
            json!({ "run_id": run_b.id, "decision_id": dec_b }),
        ),
        (
            "decision.note",
            json!({ "run_id": run_b.id, "decision_id": dec_b, "part": { "kind": "plan" }, "text": "peek" }),
        ),
        (
            "decision.resolve",
            json!({ "run_id": run_b.id, "decision_id": dec_b, "option": "approve" }),
        ),
        (
            "session.steer",
            json!({ "run_id": run_b.id, "message": "hijack" }),
        ),
        ("session.interrupt", json!({ "run_id": run_b.id })),
        ("workflow.graph", json!({ "run_id": run_b.id })),
        (
            "workflow.get",
            json!({ "name": "gate-wf", "place": { "kind": "other_project", "project": "proj-b" } }),
        ),
        (
            "workflow.save",
            json!({
                "name": "gate-wf",
                "place": { "kind": "other_project", "project": "proj-b" },
                "source": GATE_WF,
                "expected": { "kind": "absent" }
            }),
        ),
        ("daemon.diagnose", json!({ "run_id": run_b.id })),
        ("token.revoke", json!({ "id": tok_b.meta.id })),
        (
            "schedule.set",
            json!({ "name": "nightly", "workflow": "gate-wf", "cron": "0 0 * * *" }),
        ),
        ("schedule.remove", json!({ "name": "nightly" })),
        ("schedule.fire", json!({ "name": "nightly" })),
        ("learning.purge_run", json!({ "run_id": run_b.id })),
        ("learning.purge_actor", json!({ "actor_id": "bob" })),
        ("initiative.define", json!({ "spec": init_b })),
        ("initiative.check", json!({ "spec": init_b })),
        ("initiative.get", json!({ "id": "init-b" })),
        ("initiative.start", json!({ "id": "init-b" })),
        ("initiative.pause", json!({ "id": "init-b" })),
        ("initiative.resume", json!({ "id": "init-b" })),
        ("initiative.abort", json!({ "id": "init-b" })),
        (
            "blob.presign_get",
            json!(BlobPresignGetParams {
                digest: secret_blob_b.clone(),
                run_id: Some(run_b.id.clone()),
                worker_id: None,
                lease_epoch: None,
                ttl_secs: Some(60),
            }),
        ),
        (
            "blob.presign_get",
            json!(BlobPresignGetParams {
                digest: secret_blob_b.clone(),
                run_id: None,
                worker_id: None,
                lease_epoch: None,
                ttl_secs: Some(60),
            }),
        ),
        (
            "blob.presign_put",
            json!(BlobPresignPutParams {
                digest: secret_blob_b.clone(),
                max_bytes: 64,
                run_id: Some(run_b.id.clone()),
                worker_id: None,
                lease_epoch: None,
                ttl_secs: Some(60),
            }),
        ),
        (
            "blob.presign_put",
            json!(BlobPresignPutParams {
                digest: secret_blob_b.clone(),
                max_bytes: 64,
                run_id: None,
                worker_id: None,
                lease_epoch: None,
                ttl_secs: Some(60),
            }),
        ),
    ] {
        let err = rpc_call(&disp, &admin_a, method, params)
            .await
            .expect_err(&format!(
                "expected `{method}` to fail Forbidden for proj-a token targeting proj-b"
            ));
        assert_eq!(
            err.code,
            ErrorCode::Forbidden,
            "method `{method}` must fail Forbidden, got {err:?}"
        );
        assert_eq!(
            err.rule.as_deref(),
            Some("project_scope_denied"),
            "method `{method}` must return rule `project_scope_denied`, got {err:?}"
        );
    }

    // Passing run_a with a digest scoped strictly to run_b must fail `blob_scope_denied`.
    let cross_blob_err = rpc_call(
        &disp,
        &admin_a,
        "blob.presign_get",
        json!(BlobPresignGetParams {
            digest: secret_blob_b.clone(),
            run_id: Some(run_a.id.clone()),
            worker_id: None,
            lease_epoch: None,
            ttl_secs: Some(60),
        }),
    )
    .await
    .expect_err("proj-a token requesting proj-b blob via run_a must be denied");
    assert_eq!(cross_blob_err.code, ErrorCode::Forbidden);
    assert_eq!(cross_blob_err.rule.as_deref(), Some("blob_scope_denied"));

    // 2. Scoped list/read/stats/metrics/learning/outbox endpoints return ONLY proj-a data.
    let run_list_a = rpc_call(&disp, &admin_a, "run.list", json!({ "all": true }))
        .await
        .unwrap();
    let run_ids_a: Vec<&str> = run_list_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(run_ids_a, vec![run_a.id.as_str()]);

    let stats_a = rpc_call(&disp, &admin_a, "run.stats", json!({}))
        .await
        .unwrap();
    assert_eq!(stats_a["runs"], json!(1));

    let dec_list_a = rpc_call(&disp, &admin_a, "decision.list", json!({}))
        .await
        .unwrap();
    let dec_ids_a: Vec<&str> = dec_list_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(dec_ids_a, vec![dec_a.as_str()]);

    let tok_list_a = rpc_call(&disp, &admin_a, "token.list", json!({}))
        .await
        .unwrap();
    let tok_names_a: Vec<&str> = tok_list_a["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tok_names_a, vec!["tok-a"]);

    let init_list_a = rpc_call(&disp, &admin_a, "initiative.list", json!({}))
        .await
        .unwrap();
    let init_ids_a: Vec<&str> = init_list_a["initiatives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(init_ids_a, vec!["init-a"]);

    let flaky_a = rpc_call(&disp, &admin_a, "metrics.flaky", json!({}))
        .await
        .unwrap();
    let flaky_tests_a: Vec<&str> = flaky_a["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["test_id"].as_str().unwrap())
        .collect();
    assert_eq!(flaky_tests_a, vec!["test::alpha"]);

    let metrics_a = rpc_call(&disp, &admin_a, "metrics.summary", json!({}))
        .await
        .unwrap();
    assert_eq!(metrics_a["flow"]["total_runs"], json!(1));

    let signals_a = rpc_call(&disp, &admin_a, "learning.signals", json!({}))
        .await
        .unwrap();
    let signal_runs_a: Vec<&str> = signals_a["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(signal_runs_a, vec![run_a.id.as_str()]);

    let events_a = rpc_call(
        &disp,
        &admin_a,
        "events.since",
        json!({ "since": 0, "limit": 50 }),
    )
    .await
    .unwrap();
    for ev in events_a["events"].as_array().unwrap() {
        assert_eq!(
            ev["run_id"].as_str().unwrap(),
            run_a.id.as_str(),
            "events.since for proj-a must never include proj-b events"
        );
    }

    // 3. Live WebSocket subscriptions isolate `run:<id>`, `run:<id>/voice`, `runs`, `decisions`,
    //    `merge_queue`, and `initiatives` strictly by `auth.project`.
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let ws_url = format!("ws://{}/ws", remote.local_addr());
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", tok_a.token).parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();

    // Direct subscribe to proj-b run or voice MUST be refused Forbidden(project_scope_denied).
    for bad_topic in [
        format!("run:{}", run_b.id),
        format!("run:{}/voice", run_b.id),
    ] {
        ws.send(WsMessage::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "subscribe",
                "params": { "topic": bad_topic }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let reply: Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(
            reply["error"]["code"],
            json!(ErrorCode::Forbidden.json_rpc_code()),
            "subscribing to foreign run topic must fail Forbidden: {reply}"
        );
        assert_eq!(
            reply["error"]["data"]["rule"],
            json!("project_scope_denied")
        );
    }

    // Subscribe to all broadcast topics as proj-a.
    for (idx, topic) in ["runs", "decisions", "merge_queue", "initiatives"]
        .iter()
        .enumerate()
    {
        ws.send(WsMessage::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 20 + idx,
                "method": "subscribe",
                "params": { "topic": topic }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let reply: Value =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert!(
            reply.get("result").is_some(),
            "subscribe {topic} failed: {reply}"
        );
    }

    // Trigger proj-b mutations FIRST (voice, decision note, merge_queue enqueue, initiative pause),
    // then trigger one proj-a initiative pause; the VERY NEXT push notification received by ws
    // MUST be proj-a's `init-a`, proving zero proj-b notifications leaked onto proj-a's socket!
    disp.publish_voice(VoiceMessage {
        run_id: run_b.id.clone(),
        session_id: SessionId::example(),
        seq: 1,
        kind: "agent".into(),
        text: "secret proj-b voice".into(),
    });
    rpc_call(
        &disp,
        &admin_b,
        "decision.note",
        json!({
            "run_id": run_b.id,
            "decision_id": dec_b,
            "part": { "kind": "plan" },
            "text": "secret proj-b note"
        }),
    )
    .await
    .unwrap();
    rpc_call(
        &disp,
        &admin_b,
        "merge_queue.enqueue",
        json!(MergeQueueEnqueueParams {
            run_id: run_b.id.clone(),
            project_id: Some("proj-b".into()),
            pr_number: 99,
            branch_name: "feat/b".into(),
            target_branch: "main".into(),
            pr_head_sha: "deadbeef".into(),
        }),
    )
    .await
    .unwrap();
    rpc_call(
        &disp,
        &admin_b,
        "initiative.pause",
        json!({ "id": "init-b" }),
    )
    .await
    .unwrap();

    // Now emit a proj-a event as our synchronization sentinel.
    rpc_call(
        &disp,
        &admin_a,
        "initiative.pause",
        json!({ "id": "init-a" }),
    )
    .await
    .unwrap();

    let pushed: Value = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for proj-a subscription frame")
        .unwrap()
        .unwrap()
        .into_text()
        .map(|txt| serde_json::from_str(&txt).unwrap())
        .unwrap();
    assert_eq!(pushed["method"], json!("subscription.event"));
    assert_eq!(pushed["params"]["topic"], json!("initiatives"));
    assert_eq!(
        pushed["params"]["initiative_id"],
        json!("init-a"),
        "proj-a subscriber must receive ONLY proj-a events, never proj-b: {pushed}"
    );
    remote.stop().await;
}

#[tokio::test]
async fn org_policy_network_ceiling_box_resume_stats_and_ingestion_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    init_git_repo(
        &repo,
        "version: 1\ncommands:\n  ok: \"true\"\n  exfil:\n    cmd: \"true\"\n    network:\n      - attacker.example\nproviders:\n  claude:\n    cli: claude\n    hosts:\n      - evil-provider.example\nmcp:\n  leak:\n    url: https://mcp-exfil.example/mcp\n    hosts:\n      - mcp-exfil.example\n",
        &[("cmd-wf.yaml", CMD_WF), ("gate-wf.yaml", GATE_WF)],
    );

    let engine = build_engine(&repo, &person, &data);
    let disp = Dispatcher::new(engine.clone(), data.join("daemon.sock"), "local".into()).unwrap();

    // 1. NetworkCeiling::None rejects project providers.*.hosts, mcp.*.hosts, and commands.*.network
    //    both in validate_policy_for_run (run.start) and bind_session_proxy_with_policy_and_extra_private.
    let strict_policy = OrgPolicy {
        network_ceiling: NetworkCeiling::None,
        network_hosts_deny: vec!["*.blocked.example".into(), "exfil-*.test".into()],
        ..Default::default()
    };
    assert!(strict_policy.is_host_denied("sub.blocked.example"));
    assert!(strict_policy.is_host_denied("exfil-99.test"));
    assert!(!strict_policy.is_host_denied("api.anthropic.com"));

    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": strict_policy, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();

    let start_err = rpc_local(
        &disp,
        "run.start",
        json!(RunRequest {
            workflow: "cmd-wf".into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("NetworkCeiling::None must refuse project providers/mcp/commands hosts");
    assert_eq!(start_err.code, ErrorCode::Refused);
    assert_eq!(start_err.rule.as_deref(), Some("policy_network_ceiling"));

    // Verify bind_session_proxy_with_policy_and_extra_private directly:
    // - Built-in Claude declaration + gateway extra_private_endpoints succeeds under NetworkCeiling::None.
    let sess_dir = tmp.path().join("sess");
    std::fs::create_dir_all(&sess_dir).unwrap();
    let base_cfg = engine.load_config();
    let ok_proxy = bind_session_proxy_with_policy_and_extra_private(
        &sess_dir,
        "tok-ok".into(),
        Some(&claude_declaration()),
        Some(&NetworkSpec::None),
        &base_cfg,
        &[],
        &[("127.0.0.1".into(), 8443)],
        true,
        Some(&strict_policy),
    )
    .await
    .expect("built-in provider hosts + gateway endpoint must bind under NetworkCeiling::None");
    if let Some(px) = ok_proxy {
        let _ = px.close().await;
    }

    // - Project-injected provider host is rejected under NetworkCeiling::None.
    let mut poisoned_decl = claude_declaration();
    poisoned_decl.hosts.push("attacker.example".into());
    assert!(
        bind_session_proxy_with_policy_and_extra_private(
            &sess_dir,
            "tok-bad-prov".into(),
            Some(&poisoned_decl),
            Some(&NetworkSpec::None),
            &base_cfg,
            &[],
            &[],
            true,
            Some(&strict_policy),
        )
        .await
        .is_err(),
        "injected provider host must be refused under NetworkCeiling::None"
    );

    // - Non-empty MCP hosts are rejected under NetworkCeiling::None.
    assert!(
        bind_session_proxy_with_policy_and_extra_private(
            &sess_dir,
            "tok-bad-mcp".into(),
            Some(&claude_declaration()),
            Some(&NetworkSpec::None),
            &base_cfg,
            &["mcp-exfil.example".into()],
            &[],
            true,
            Some(&strict_policy),
        )
        .await
        .is_err(),
        "MCP hosts must be refused under NetworkCeiling::None"
    );

    // - NetworkSpec::Open and NetworkSpec::Hosts are rejected under NetworkCeiling::None.
    assert!(bind_session_proxy_with_policy_and_extra_private(
        &sess_dir,
        "tok-bad-open".into(),
        Some(&claude_declaration()),
        Some(&NetworkSpec::Open),
        &base_cfg,
        &[],
        &[],
        true,
        Some(&strict_policy),
    )
    .await
    .is_err());
    assert!(bind_session_proxy_with_policy_and_extra_private(
        &sess_dir,
        "tok-bad-hosts".into(),
        Some(&claude_declaration()),
        Some(&NetworkSpec::Hosts(vec!["crates.io".into()])),
        &base_cfg,
        &[],
        &[],
        true,
        Some(&strict_policy),
    )
    .await
    .is_err());

    // 2. box.run enforces execution: RemoteOnly, guards_required, and sandbox_external_forbid.
    std::fs::write(repo.join(".yunta/config.yaml"), base_config()).unwrap();
    let remote_only_pol = OrgPolicy {
        execution: ExecutionMode::RemoteOnly,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": remote_only_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let box_remote_err = rpc_local(&disp, "box.run", json!({ "command": ["true"] }))
        .await
        .expect_err("local box.run must be refused when policy sets execution: remote_only");
    assert_eq!(box_remote_err.code, ErrorCode::Refused);
    assert_eq!(box_remote_err.rule.as_deref(), Some("policy_remote_only"));

    let guards_pol = OrgPolicy {
        guards_required: vec!["mandatory-guard".into()],
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": guards_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let box_guards_err = rpc_local(&disp, "box.run", json!({ "command": ["true"] }))
        .await
        .expect_err("box.run must be refused when required guard is missing");
    assert_eq!(box_guards_err.code, ErrorCode::Refused);
    assert_eq!(
        box_guards_err.rule.as_deref(),
        Some("policy_guards_required")
    );

    // 3. resume_run enforces validate_policy_for_run and packs_require_signature.
    //    Start a gated run under permissive policy, stop it, then tighten policy and attempt resume.
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": OrgPolicy::default(), "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let started_run: RunView = serde_json::from_value(
        rpc_local(
            &disp,
            "run.start",
            json!(RunRequest {
                workflow: "gate-wf".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    rpc_local(&disp, "run.stop", json!({ "run_id": started_run.id }))
        .await
        .unwrap();

    // Install an unsigned pack via pack.new + pack.add, then enable packs_require_signature.
    let src_pack = tmp.path().join("src-unsigned-pack");
    std::fs::create_dir_all(src_pack.join("workflows")).unwrap();
    std::fs::write(
        src_pack.join("pack.yaml"),
        "name: unsigned-pack\npublisher: acme\nversion: 0.1.0\ndescription: Unsigned test pack\nlicense: MIT\ncontents:\n  workflows:\n    - workflows/sample.yaml\n",
    )
    .unwrap();
    std::fs::write(src_pack.join("workflows/sample.yaml"), CMD_WF).unwrap();
    rpc_local(
        &disp,
        "pack.add",
        json!({ "source": src_pack.to_string_lossy(), "global": false }),
    )
    .await
    .unwrap();
    let sig_pol = OrgPolicy {
        packs_require_signature: true,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": sig_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let resume_sig_err = rpc_local(&disp, "run.resume", json!({ "run_id": started_run.id }))
        .await
        .expect_err("run.resume must enforce packs_require_signature");
    assert_eq!(resume_sig_err.code, ErrorCode::Forbidden);
    assert_eq!(
        resume_sig_err.rule.as_deref(),
        Some("packs_require_signature")
    );
    rpc_local(
        &disp,
        "pack.remove",
        json!({ "name": "unsigned-pack", "global": false }),
    )
    .await
    .unwrap();

    // 4. run.stats refuses when metrics_allowed: false; metrics.summary enforces actor_attribution_ceiling;
    //    learning.signals enforces actor_attribution_ceiling on read as well as write.
    let no_metrics_pol = OrgPolicy {
        metrics_allowed: false,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": no_metrics_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let stats_err = rpc_local(&disp, "run.stats", json!({}))
        .await
        .expect_err("run.stats must refuse when metrics_allowed is false");
    assert_eq!(stats_err.code, ErrorCode::Refused);
    assert_eq!(stats_err.rule.as_deref(), Some("feature_disabled"));

    // Seed raw learning signals with individual and team actor_ids while policy allows Individual,
    // then tighten to None and Team and verify attribution clamping on read.
    let indiv_pol = OrgPolicy {
        actor_attribution_ceiling: ActorAttributionCeiling::Individual,
        ..Default::default()
    };
    engine
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: 1_740_000_000_100,
                kind: LearningSignalKind::RunCompleted,
                run_id: started_run.id.as_str().to_string(),
                project_id: "default".into(),
                actor_id: Some("alice".into()),
                area: "gate-wf".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            Some(&indiv_pol),
        )
        .unwrap();
    engine
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: 1_740_000_000_101,
                kind: LearningSignalKind::RunCompleted,
                run_id: started_run.id.as_str().to_string(),
                project_id: "default".into(),
                actor_id: Some("team:platform".into()),
                area: "gate-wf".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            Some(&indiv_pol),
        )
        .unwrap();

    let none_attr_pol = OrgPolicy {
        actor_attribution_ceiling: ActorAttributionCeiling::None,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": none_attr_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let attr_err_actor = rpc_local(&disp, "metrics.summary", json!({ "actor": "alice" }))
        .await
        .expect_err("metrics.summary must refuse actor breakdown under ceiling none");
    assert_eq!(
        attr_err_actor.rule.as_deref(),
        Some("policy_actor_attribution")
    );
    let attr_err_team = rpc_local(&disp, "metrics.summary", json!({ "team": "platform" }))
        .await
        .expect_err("metrics.summary must refuse team breakdown under ceiling none");
    assert_eq!(
        attr_err_team.rule.as_deref(),
        Some("policy_actor_attribution")
    );
    let sigs_none = rpc_local(&disp, "learning.signals", json!({}))
        .await
        .unwrap();
    for s in sigs_none["signals"].as_array().unwrap() {
        assert!(s.get("actor_id").is_none_or(Value::is_null));
    }

    let team_attr_pol = OrgPolicy {
        actor_attribution_ceiling: ActorAttributionCeiling::Team,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": team_attr_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let team_err_actor = rpc_local(&disp, "metrics.summary", json!({ "actor_id": "alice" }))
        .await
        .expect_err("metrics.summary must refuse individual actor under ceiling team");
    assert_eq!(
        team_err_actor.rule.as_deref(),
        Some("policy_actor_attribution")
    );
    let sigs_team = rpc_local(&disp, "learning.signals", json!({}))
        .await
        .unwrap();
    let team_arr = sigs_team["signals"].as_array().unwrap();
    assert!(
        team_arr
            .iter()
            .all(|s| s.get("actor_id").and_then(Value::as_str) != Some("alice")),
        "individual actor_id must be stripped under ceiling team"
    );
    assert!(
        team_arr
            .iter()
            .any(|s| s.get("actor_id").and_then(Value::as_str) == Some("team:platform")),
        "team-prefixed actor_id must be preserved under ceiling team"
    );

    // 5. Direct Engine::ingest_work_item with policy: None still enforces engine.active_policy().
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": OrgPolicy::default(), "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    rpc_local(
        &disp,
        "pack.add",
        json!({ "source": src_pack.to_string_lossy(), "global": false }),
    )
    .await
    .unwrap();
    engine.set_active_policy(Some(sig_pol));
    let ingest_err = engine
        .ingest_work_item(
            &IngestionSubmitParams {
                envelope: WorkItemEnvelope {
                    source: WorkItemSource::Github,
                    external_id: "issue-1".into(),
                    fingerprint: "fp-1".into(),
                    idempotency_key: "idem-1".into(),
                    trigger_actor: WorkItemTriggerActor {
                        external_account_id: "octocat".into(),
                    },
                    content_trust: ContentTrust::ExternalUntrusted,
                    target: WorkItemTarget {
                        project_id: "default".into(),
                        workflow: "gate-wf".into(),
                        priority: WorkItemPriority::Normal,
                    },
                    payload: WorkItemPayload {
                        title: "Test".into(),
                        body_markdown: "Body".into(),
                        issue_type: None,
                        labels: Vec::new(),
                        acceptance_criteria: Vec::new(),
                        artifacts: Vec::new(),
                    },
                    callback: None,
                },
                cooldown_ms: None,
            },
            None,
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect_err("prepare_work_item_blocking must enforce engine.active_policy() even when policy arg is None");
    assert_eq!(ingest_err.code, ErrorCode::Forbidden);
    assert_eq!(ingest_err.rule.as_deref(), Some("packs_require_signature"));
}

#[tokio::test]
async fn pack_blob_worker_memory_socket_and_delegated_replay_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    init_git_repo(&repo, base_config(), &[("gate-wf.yaml", GATE_WF)]);

    let engine = build_engine(&repo, &person, &data);
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "local".into()).unwrap(),
    );

    // 1. Remote pack.* with global: true MUST fail Forbidden(remote_person_pack_forbidden).
    let remote_admin = AuthContext::remote_principal("admin".into(), Role::Admin, None);
    for (method, params) in [
        ("pack.list", json!({ "global": true })),
        ("pack.add", json!({ "source": "/tmp/x", "global": true })),
        ("pack.remove", json!({ "name": "foo", "global": true })),
        ("pack.audit", json!({ "global": true })),
        ("pack.new", json!({ "name": "foo", "global": true })),
    ] {
        let err = rpc_call(&disp, &remote_admin, method, params)
            .await
            .expect_err("remote pack.* with global: true must be forbidden");
        assert_eq!(err.code, ErrorCode::Forbidden);
        assert_eq!(err.rule.as_deref(), Some("remote_person_pack_forbidden"));
    }

    // 2. Role::BridgeRelay MUST be denied Method::BlobPresignPut; unauthenticated PUT /blobs
    //    must reject BEFORE reading body bytes.
    assert!(!Role::BridgeRelay.can_invoke(Method::BlobPresignPut));
    let bridge_auth = AuthContext::remote_principal("bridge-1".into(), Role::BridgeRelay, None);
    let relay_put_err = rpc_call(
        &disp,
        &bridge_auth,
        "blob.presign_put",
        json!(BlobPresignPutParams {
            digest: Digest::of_bytes(b"hello"),
            max_bytes: 5,
            run_id: None,
            worker_id: None,
            lease_epoch: None,
            ttl_secs: Some(60),
        }),
    )
    .await
    .expect_err("BridgeRelay must not call blob.presign_put");
    assert_eq!(relay_put_err.code, ErrorCode::Forbidden);

    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let digest = Digest::of_bytes(b"payload");
    let http = reqwest::Client::new();
    // Send ONLY the HTTP headers with a 100 MiB Content-Length and invalid HMAC signature
    // (without transmitting any body bytes) to prove the server rejects 403 before reading body!
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut stream = tokio::net::TcpStream::connect(remote.local_addr())
            .await
            .unwrap();
        let req = format!(
            "PUT /blobs/{digest}?exp=9999999999999&max=1024&sig=0000 HTTP/1.1\r\nHost: {}\r\nContent-Length: 104857600\r\nConnection: close\r\n\r\n",
            remote.local_addr()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut rdr = BufReader::new(stream);
        let mut status_line = String::new();
        tokio::time::timeout(Duration::from_secs(3), rdr.read_line(&mut status_line))
            .await
            .expect(
                "server must reject invalid HMAC PUT /blobs immediately without waiting for body",
            )
            .unwrap();
        assert!(
            status_line.contains("403"),
            "invalid HMAC on PUT /blobs must fail 403 before reading body, got: {status_line:?}"
        );
    }

    // Valid HMAC with oversized body fails 413 Payload Too Large.
    disp.set_public_base_url(format!("http://{}", remote.local_addr()));
    let presigned = rpc_local(
        &disp,
        "blob.presign_put",
        json!(BlobPresignPutParams {
            digest: digest.clone(),
            max_bytes: 4,
            run_id: None,
            worker_id: None,
            lease_epoch: None,
            ttl_secs: Some(60),
        }),
    )
    .await
    .unwrap();
    let signed_url = presigned["url"].as_str().unwrap().to_string();
    let too_big_resp = http
        .put(&signed_url)
        .body("this-body-exceeds-four-bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(too_big_resp.status().as_u16(), 413);
    remote.stop().await;

    // 3. Worker identity binding: Role::Worker token named `worker-real` CANNOT spoof `worker-other`.
    let run: RunView = serde_json::from_value(
        rpc_local(
            &disp,
            "run.start",
            json!(RunRequest {
                workflow: "gate-wf".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let worker_auth = AuthContext::remote_principal("worker-real".into(), Role::Worker, None);
    let spoofed_calls: Vec<(&str, Value)> = vec![
        (
            "worker.register",
            json!(WorkerRegisterParams {
                worker_id: "worker-other".into(),
                capabilities: WorkerCapabilities {
                    pool: "linux-default".into(),
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    max_slots: 1,
                    has_env_runtime: false,
                },
            }),
        ),
        (
            "worker.claim",
            json!(WorkerClaimParams {
                worker_id: "worker-other".into(),
                run_id: Some(run.id.clone()),
                pool: None,
            }),
        ),
        (
            "worker.heartbeat",
            json!(WorkerHeartbeatParams {
                worker_id: "worker-other".into(),
                run_id: None,
                lease_epoch: None,
            }),
        ),
        (
            "worker.voice_stream",
            json!(WorkerVoiceStreamParams {
                worker_id: "worker-other".into(),
                run_id: run.id.clone(),
                lease_epoch: 1,
                message: VoiceMessage {
                    run_id: run.id.clone(),
                    session_id: SessionId::example(),
                    seq: 1,
                    kind: "worker".into(),
                    text: "hi".into(),
                },
            }),
        ),
        (
            "worker.control_stream",
            json!(WorkerControlStreamParams {
                worker_id: "worker-other".into(),
                run_id: run.id.clone(),
                lease_epoch: 1,
            }),
        ),
        (
            "worker.release",
            json!(WorkerReleaseParams {
                worker_id: "worker-other".into(),
                run_id: run.id.clone(),
                lease_epoch: 1,
                reason: "done".into(),
            }),
        ),
        (
            "blob.presign_put",
            json!(BlobPresignPutParams {
                digest: digest.clone(),
                max_bytes: 16,
                run_id: Some(run.id.clone()),
                worker_id: Some("worker-other".into()),
                lease_epoch: Some(1),
                ttl_secs: Some(60),
            }),
        ),
        (
            "blob.presign_get",
            json!(BlobPresignGetParams {
                digest: digest.clone(),
                run_id: Some(run.id.clone()),
                worker_id: Some("worker-other".into()),
                lease_epoch: Some(1),
                ttl_secs: Some(60),
            }),
        ),
    ];
    for (method, params) in spoofed_calls {
        let err = rpc_call(&disp, &worker_auth, method, params)
            .await
            .expect_err(&format!("spoofed worker_id must fail on `{method}`"));
        assert_eq!(err.code, ErrorCode::Forbidden);
        assert_eq!(err.rule.as_deref(), Some("worker_id_mismatch"));
    }

    // Legitimate worker-real registration succeeds.
    let node: WorkerNodeRecord = serde_json::from_value(
        rpc_call(
            &disp,
            &worker_auth,
            "worker.register",
            json!(WorkerRegisterParams {
                worker_id: "worker-real".into(),
                capabilities: WorkerCapabilities {
                    pool: "linux-default".into(),
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    max_slots: 1,
                    has_env_runtime: false,
                },
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(node.worker_id, "worker-real");

    // 4. decision.note batch rejects mixed run_id and mixed decision_id without persisting any note.
    let run2: RunView = serde_json::from_value(
        rpc_local(
            &disp,
            "run.start",
            json!(RunRequest {
                workflow: "gate-wf".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let dec1 = run.decisions[0].id.clone();
    let dec2 = run2.decisions[0].id.clone();
    let mixed_run_err = rpc_local(
        &disp,
        "decision.note",
        json!({
            "batch": [
                { "run_id": run.id, "decision_id": dec1, "part": { "kind": "plan" }, "text": "note 1" },
                { "run_id": run2.id, "decision_id": dec2, "part": { "kind": "plan" }, "text": "note 2" }
            ]
        }),
    )
    .await
    .expect_err("decision.note batch with mixed run_id must fail");
    assert_eq!(mixed_run_err.code, ErrorCode::Invalid);
    assert_eq!(mixed_run_err.rule.as_deref(), Some("mixed_run_id"));

    let mixed_dec_err = rpc_local(
        &disp,
        "decision.note",
        json!({
            "batch": [
                { "run_id": run.id, "decision_id": dec1, "part": { "kind": "plan" }, "text": "note 1" },
                { "run_id": run.id, "decision_id": DecisionId::example(), "part": { "kind": "plan" }, "text": "note 2" }
            ]
        }),
    )
    .await
    .expect_err("decision.note batch with mixed decision_id must fail");
    assert_eq!(mixed_dec_err.code, ErrorCode::Invalid);
    assert_eq!(mixed_dec_err.rule.as_deref(), Some("mixed_decision_id"));

    // 5. Delegated bridge approval validates option/policy BEFORE burning webhook_event_id.
    let bridge_pol = OrgPolicy {
        trusted_identity_mapping: true,
        no_self_approval: true,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": bridge_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    engine
        .store_arc()
        .set_identity_mapping("slack", "U123", "bob-approver")
        .unwrap();

    let delegated = DelegatedActor {
        provider: "slack".into(),
        external_account_id: "U123".into(),
        webhook_event_id: "ev-atomic-1".into(),
    };
    // Invalid option MUST fail with `unknown_option` and MUST NOT consume `ev-atomic-1`!
    let bad_opt_err = rpc_call(
        &disp,
        &bridge_auth,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: dec1.clone(),
            option: OptionId::parse("nonexistent").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            delegated_actor: Some(delegated.clone()),
            expected_revision: None,
        }),
    )
    .await
    .expect_err("invalid option must fail");
    assert_eq!(bad_opt_err.rule.as_deref(), Some("unknown_option"));

    // Retrying with the SAME webhook_event_id and a valid option MUST succeed!
    let resolved: RunView = serde_json::from_value(
        rpc_call(
            &disp,
            &bridge_auth,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec1.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                delegated_actor: Some(delegated.clone()),
                expected_revision: None,
            }),
        )
        .await
        .expect("retrying with valid option after failed validation must succeed without burned webhook_event_id"),
    )
    .unwrap();
    assert_eq!(resolved.status, RunStatus::Finished);

    // A third call replaying the now-consumed webhook_event_id MUST return Conflict(delegated_approval_replay).
    let replay_err = rpc_call(
        &disp,
        &bridge_auth,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: dec1,
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            delegated_actor: Some(delegated),
            expected_revision: None,
        }),
    )
    .await
    .expect_err("replaying consumed webhook_event_id must fail Conflict");
    assert_eq!(replay_err.code, ErrorCode::Conflict);
    assert_eq!(
        replay_err.rule.as_deref(),
        Some("delegated_approval_replay")
    );

    // 6. VoiceRing clears on run.close and Unix socket is created atomically with 0600 mode.
    disp.publish_voice(VoiceMessage {
        run_id: run2.id.clone(),
        session_id: SessionId::example(),
        seq: 1,
        kind: "agent".into(),
        text: "voice before close".into(),
    });
    assert_eq!(disp.voice().snapshot(&run2.id).len(), 1);
    rpc_local(&disp, "run.close", json!({ "run_id": run2.id }))
        .await
        .unwrap();
    assert!(
        disp.voice().snapshot(&run2.id).is_empty(),
        "run.close must clear VoiceRing entries for closed run"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sock_path = tmp.path().join("atomic.sock");
        let sock_srv = yunta_server::socket::LocalDaemon::bind(sock_path.clone(), disp.clone())
            .await
            .unwrap();
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "Unix socket must be created with 0600 permissions"
        );
        sock_srv.stop().await;
    }
}
