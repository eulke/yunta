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
use yunta_domain::config::KnownCli;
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
use yunta_domain::launch::NetworkCeilingIssue;
use yunta_domain::learning::{LearningSignal, LearningSignalKind};
use yunta_domain::metrics::ActorAttributionCeiling;
use yunta_domain::policy::{ExecutionMode, NetworkCeiling, OrgPolicy};
use yunta_domain::workflow::NetworkSpec;
use yunta_engine::engine::Engine;
use yunta_engine::exec_loop::confinement::{
    bind_session_proxy_with_policy_and_extra_private, ProxyBindError,
};
use yunta_forge::port::{ForgeFactory, ForgePort, InMemoryForge};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    BlobPresignGetParams, BlobPresignPutParams, DecisionResolveParams, DecisionResolveResult,
    DelegatedActor, IngestionSubmitParams, MergeQueueEnqueueParams, Method, Role, RunRequest,
    TokenCreateParams, TokenPurpose, WorkerClaimParams, WorkerControlStreamParams,
    WorkerHeartbeatParams, WorkerRegisterParams, WorkerReleaseParams, WorkerVoiceStreamParams,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{PreflightReport, RunView, VoiceMessage};
use yunta_providers::declaration::ProviderDeclaration;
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
        let forge = InMemoryForge::new();
        forge.seed_pull_request(yunta_forge::port::PullRequestRecord {
            number: 99,
            url: "https://example.invalid/org/repo/pull/99".into(),
            head_branch: "feat/b".into(),
            base_branch: "main".into(),
            head_sha: "deadbeef".into(),
            title: "Tenant B PR #99".into(),
            body: "seed".into(),
            state: yunta_forge::port::PullRequestState::Open,
            draft: false,
            approved_head_sha: None,
            approved_by: None,
            is_fork: false,
            merge_commit_sha: None,
        });
        Arc::new(forge)
    }
}

/// Whether a refused `run.start` carries a launch report with an issue under `rule`.
fn refused_by(err: &ProtocolError, rule: &str) -> bool {
    PreflightReport::of_refusal(err)
        .is_some_and(|report| report.issues.iter().any(|issue| issue.kind.rule() == rule))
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
    let git = HermeticGit::new(
        scratch.path().to_path_buf(),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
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
            yunta_testkit::host::host_paths(data.with_file_name("home")),
        )
        .unwrap(),
    );
    eng.set_forge_factory(Arc::new(MemoryForgeFactory));
    eng
}

#[tokio::test]
async fn hostile_repo_config_and_remote_config_isolation_contract() {
    // 1. Project scope forbids ALL secrets source bindings (Exec, File, Env) and forge.token,
    //    while permitting Exec/File/Env/forge.token in Person/Machine layers.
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

    let env_err = parse_config(
        "version: 1\nsecrets:\n  DB:\n    env: YUNTA_POSTGRES_URL\n",
        ConfigScope::Project,
    )
    .expect_err("Project scope must reject SecretSource::Env");
    assert_eq!(env_err.rule, "config_project_secret_source");

    let forge_tok_err = parse_config(
        "version: 1\nforge:\n  repo: org/repo\n  token:\n    env: GH_TOKEN\n",
        ConfigScope::Project,
    )
    .expect_err("Project scope must reject forge.token");
    assert_eq!(forge_tok_err.rule, "config_project_forge_token");

    assert!(parse_config(
        "version: 1\nsecrets:\n  CREDS:\n    file: ~/.aws/credentials\n  EXEC_KEY:\n    exec:\n      - printenv\n      - MY_KEY\n  ENV_KEY:\n    env: SAFE_TOKEN\nforge:\n  token:\n    env: GH_TOKEN\n",
        ConfigScope::Person,
    )
    .is_ok());

    // 2. resolve_layers monotonically intersects env.pass, refuses to let Project alone
    //    establish a fresh env.pass ceiling when no upper trusted layer set one, and locks
    //    network.upstream_proxy to the highest-precedence non-project layer.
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
    let resolved = resolve_layers(&[machine_layer, person_layer, project_layer.clone()]);
    assert_eq!(
        resolved.host.env_pass,
        vec!["RUST_LOG".to_string()],
        "lower layers must monotonically narrow env.pass without widening"
    );
    assert_eq!(
        resolved.host.upstream_proxy.as_deref(),
        Some("http://corp-proxy.internal:8080"),
        "lower layers must not override higher-precedence network.upstream_proxy"
    );
    let project_only_resolved = resolve_layers(&[project_layer]);
    assert!(
        project_only_resolved.host.env_pass.is_empty(),
        "project layer alone must never establish a fresh env.pass allowlist"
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

    // 4. Hostile-repo `.yunta/config.yaml` and `.yunta` directory symlinks MUST NOT allow
    //    arbitrary host file reads (`config.get`, `raw_config_text`) or writes (`config.save`,
    //    `pack.new`, `workflow.save`).
    #[cfg(unix)]
    {
        let victim_dir = tmp.path().join("victim-host");
        std::fs::create_dir_all(&victim_dir).unwrap();
        let victim_secret = victim_dir.join("signing.key");
        std::fs::write(&victim_secret, "TOP_SECRET_HOST_KEY_DO_NOT_LEAK").unwrap();

        // 4a. Symlink at `.yunta/config.yaml -> victim/signing.key` fails closed on read & save.
        let repo_cfg_link = tmp.path().join("repo-cfg-symlink");
        init_git_repo(&repo_cfg_link, base_config(), &[]);
        std::fs::remove_file(repo_cfg_link.join(".yunta/config.yaml")).unwrap();
        std::os::unix::fs::symlink(&victim_secret, repo_cfg_link.join(".yunta/config.yaml"))
            .unwrap();
        let eng_cfg_link = build_engine(&repo_cfg_link, &person, &tmp.path().join("data-cfg-link"));
        assert!(
            eng_cfg_link.raw_config_text().is_empty(),
            "raw_config_text must never follow symlinked .yunta/config.yaml"
        );
        let disp_cfg_link = Dispatcher::new(
            eng_cfg_link,
            tmp.path().join("data-cfg-link/d.sock"),
            "local".into(),
        )
        .unwrap();
        let get_sym_err = rpc_call(
            &disp_cfg_link,
            &remote_viewer,
            "config.get",
            json!({ "scope": "project" }),
        )
        .await
        .expect_err("config.get must refuse symlinked .yunta/config.yaml");
        assert_eq!(get_sym_err.rule.as_deref(), Some("path_symlink"));
        let save_sym_err = rpc_call(
            &disp_cfg_link,
            &remote_admin,
            "config.save",
            json!({
                "scope": "project",
                "source": "version: 1\n",
                "expected": { "kind": "absent" }
            }),
        )
        .await
        .expect_err("config.save must refuse symlinked .yunta/config.yaml");
        assert_eq!(save_sym_err.rule.as_deref(), Some("path_symlink"));
        assert_eq!(
            std::fs::read_to_string(&victim_secret).unwrap(),
            "TOP_SECRET_HOST_KEY_DO_NOT_LEAK"
        );

        // 4b. Symlink at `.yunta -> victim-host` fails closed BEFORE any create_dir_all/write
        //     across PackManager and WorkflowStore.
        let repo_dir_link = tmp.path().join("repo-dir-symlink");
        init_git_repo(&repo_dir_link, base_config(), &[]);
        std::fs::remove_dir_all(repo_dir_link.join(".yunta")).unwrap();
        std::os::unix::fs::symlink(&victim_dir, repo_dir_link.join(".yunta")).unwrap();
        let eng_dir_link = build_engine(&repo_dir_link, &person, &tmp.path().join("data-dir-link"));
        let disp_dir_link = Dispatcher::new(
            eng_dir_link,
            tmp.path().join("data-dir-link/d.sock"),
            "local".into(),
        )
        .unwrap();
        let pack_new_err = rpc_local(
            &disp_dir_link,
            "pack.new",
            json!({ "name": "escape-pack", "global": false }),
        )
        .await
        .expect_err("pack.new must refuse symlinked .yunta directory");
        assert_eq!(pack_new_err.rule.as_deref(), Some("path_symlink"));
        assert!(
            !victim_dir.join("packs").exists(),
            "pack.new must not create packs/ inside symlink target before checking symlink"
        );
        let wf_save_err = rpc_local(
            &disp_dir_link,
            "workflow.save",
            json!({
                "name": "escape-wf",
                "place": { "kind": "project" },
                "source": GATE_WF,
                "expected": { "kind": "absent" }
            }),
        )
        .await
        .expect_err("workflow.save must refuse symlinked .yunta directory");
        assert_eq!(wf_save_err.rule.as_deref(), Some("path_symlink"));
        assert!(
            !victim_dir.join("workflows").exists(),
            "workflow.save must not create workflows/ inside symlink target"
        );
    }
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
            operation: None,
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
            operation: None,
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

    rpc_call(
        &disp,
        &admin_b,
        "schedule.set",
        json!({ "name": "nightly", "workflow": "gate-wf", "cron": "0 0 * * *" }),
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
        (
            "project.add",
            json!({ "name": "proj-a", "path": repo_b.to_string_lossy() }),
        ),
        ("project.add", json!({ "name": "proj-a" })),
        ("project.remove", json!({ "name": "proj-a" })),
        ("project.remove", json!({ "name": "proj-b" })),
        (
            "policy.save",
            json!({ "policy": OrgPolicy::default(), "ttl_ms": 60_000 }),
        ),
        ("webhook.list", json!({})),
        (
            "webhook.set",
            json!({ "name": "evil-wh", "url": "https://attacker.example/hook", "secret": "shh" }),
        ),
        ("webhook.remove", json!({ "name": "evil-wh" })),
        ("audit.export", json!({ "since_seq": 0, "limit": 10 })),
        (
            "daemon.backup",
            json!({ "destination": repo_a.join("stolen-backup").to_string_lossy() }),
        ),
        ("daemon.stop", json!({ "only_if_idle": false })),
        ("daemon.restart", json!({})),
        ("daemon.rebuild", json!({})),
        ("daemon.gc", json!({ "dry_run": true })),
        ("daemon.diagnose", json!({})),
        (
            "migration.apply",
            json!({ "ids": ["config.project.auto_models"] }),
        ),
        ("learning.proposals", json!({})),
        ("learning.dismiss", json!({ "proposal_id": "prop-1" })),
        ("learning.trigger", json!({ "dry_run": true })),
        (
            "pack.add",
            json!({ "source": repo_b.to_string_lossy(), "global": false }),
        ),
        ("knowledge.sync", json!({})),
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
            json!({ "run_id": run_b.id, "cap": "tokens", "amount": "100" }),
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
        ("run.thread", json!({ "run_id": run_b.id })),
        (
            "run.voice",
            json!({ "run_id": run_b.id, "session_id": yunta_domain::id::SessionId::example() }),
        ),
        (
            "run.plan",
            json!({ "run_id": run_b.id, "document": secret_blob_b.clone() }),
        ),
        ("run.changes", json!({ "run_id": run_b.id })),
        ("side_chat.get", json!({ "run_id": run_b.id })),
        (
            "side_chat.ask",
            json!({ "run_id": run_b.id, "question": "What does it do?" }),
        ),
        ("side_chat.stop", json!({ "run_id": run_b.id })),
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
        (
            "schedule.set",
            json!({ "name": "cross-proj", "workflow": "gate-wf", "cron": "0 0 * * *", "project": "proj-b" }),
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

    // daemon.status for a scoped token reports ONLY its bound project's runs and zero global counts.
    let status_a = rpc_call(&disp, &admin_a, "daemon.status", json!({}))
        .await
        .unwrap();
    assert_eq!(status_a["waiting_runs"], json!(1));
    assert_eq!(status_a["live_runs"], json!(0));
    assert_eq!(status_a["failed_deliveries"], json!(0));
    assert_eq!(status_a["active_clients"], json!(0));

    // events.ack cursors are namespaced per project so proj-a cannot advance global or proj-b cursors.
    rpc_call(
        &disp,
        &admin_a,
        "events.ack",
        json!({ "reader": "shared-bridge", "cursor": 99_999 }),
    )
    .await
    .unwrap();
    let events_b_after_ack_a = rpc_call(
        &disp,
        &admin_b,
        "events.since",
        json!({ "reader": "shared-bridge", "limit": 50 }),
    )
    .await
    .unwrap();
    assert!(
        !events_b_after_ack_a["events"]
            .as_array()
            .unwrap()
            .is_empty(),
        "proj-a acking `shared-bridge` must never advance proj-b's reader cursor"
    );

    // learning.signals SQL filtering prevents busy tenant B (>200 signals) from starving tenant A!
    for i in 0..210u64 {
        engine
            .record_learning_signal(
                LearningSignal {
                    signal_seq: 0,
                    at_ms: 1_740_000_000_010 + i64::try_from(i).unwrap_or(0),
                    kind: LearningSignalKind::RunCompleted,
                    run_id: run_b.id.as_str().to_string(),
                    project_id: "proj-b".into(),
                    actor_id: None,
                    area: "gate-wf".into(),
                    failure_kind: None,
                    stack: None,
                    file_pattern: None,
                },
                None,
            )
            .unwrap();
    }
    engine
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: 1_740_000_001_000,
                kind: LearningSignalKind::RunCompleted,
                run_id: run_a.id.as_str().to_string(),
                project_id: "proj-a".into(),
                actor_id: None,
                area: "gate-wf".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            None,
        )
        .unwrap();
    let signals_a = rpc_call(&disp, &admin_a, "learning.signals", json!({}))
        .await
        .unwrap();
    let signal_runs_a: Vec<&str> = signals_a["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["run_id"].as_str().unwrap())
        .collect();
    assert!(
        signal_runs_a.len() >= 2 && signal_runs_a.iter().all(|r| *r == run_a.id.as_str()),
        "SQL project filter must return all proj-a signals despite >200 proj-b signals: {signal_runs_a:?}"
    );

    // Scoped worker token CANNOT claim or heartbeat proj-b's queued run (neither explicit nor WFQ poll).
    engine
        .store_arc()
        .enqueue_worker_run(&yunta_store::traits::WorkerQueueRow {
            run_id: run_b.id.as_str().to_string(),
            project_id: "proj-b".into(),
            pool: "linux-default".into(),
            priority: yunta_domain::cluster::QueuePriority::Normal,
            enqueued_at_ms: 1_740_000_000_500,
            is_merge_repair: false,
            source_bundle_digest: None,
            base_sha: None,
            work_spec_json: None,
        })
        .unwrap();
    let worker_a_id = yunta_domain::id::WorkerId::example().as_str().to_string();
    let worker_a =
        AuthContext::remote_principal(worker_a_id.clone(), Role::Worker, Some("proj-a".into()));
    let explicit_claim_err = rpc_call(
        &disp,
        &worker_a,
        "worker.claim",
        json!({ "worker_id": worker_a_id, "run_id": run_b.id }),
    )
    .await
    .expect_err("proj-a worker must not explicitly claim proj-b run");
    assert_eq!(explicit_claim_err.code, ErrorCode::Forbidden);
    assert_eq!(
        explicit_claim_err.rule.as_deref(),
        Some("project_scope_denied")
    );
    let poll_claim_err = rpc_call(
        &disp,
        &worker_a,
        "worker.claim",
        json!({ "worker_id": worker_a_id, "pool": "linux-default" }),
    )
    .await
    .expect_err("proj-a worker WFQ poll must not pop proj-b run");
    assert_eq!(poll_claim_err.code, ErrorCode::NotFound);
    let hb_err = rpc_call(
        &disp,
        &worker_a,
        "worker.heartbeat",
        json!({ "worker_id": worker_a_id, "run_id": run_b.id, "lease_epoch": 1 }),
    )
    .await
    .expect_err("proj-a worker must not heartbeat proj-b run");
    assert_eq!(hb_err.code, ErrorCode::Forbidden);
    assert_eq!(hb_err.rule.as_deref(), Some("project_scope_denied"));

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

    // 3. Live WebSocket subscriptions + GET /metrics isolate strictly by `auth.project`.
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    // GET /metrics with proj-a-scoped token returns ONLY proj-a's run metrics and zero global counters.
    let http_client = reqwest::Client::new();
    let metrics_resp = http_client
        .get(format!("http://{}/metrics", remote.local_addr()))
        .header("Authorization", format!("Bearer {}", tok_a.token))
        .send()
        .await
        .unwrap();
    assert_eq!(metrics_resp.status().as_u16(), 200);
    let metrics_body = metrics_resp.text().await.unwrap();
    assert!(
        metrics_body.contains("yunta_runs_waiting 1\n"),
        "scoped /metrics must count ONLY proj-a's waiting run, got:\n{metrics_body}"
    );
    assert!(
        metrics_body.contains("yunta_rpc_requests_total 0\n"),
        "scoped /metrics must not leak global RPC request counters, got:\n{metrics_body}"
    );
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
        first_seq: 1,
        at: yunta_domain::id::Timestamp::example(),
        tool_call: None,
        turn: None,
        kind: "agent".into(),
        text: "secret proj-b voice".into(),
        stand_in: None,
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
        "decision.resolve",
        json!({
            "run_id": run_b.id,
            "decision_id": dec_b,
            "option": "approve"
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

    // Empty-queue MergeQueueChanged transition for proj-a MUST reach proj-a's subscriber
    // while proj-b's MergeQueueChanged stays filtered out.
    disp.publish_merge_queue_change(Some("proj-b"));
    disp.publish_merge_queue_change(Some("proj-a"));
    let mq_pushed: Value = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for proj-a empty MergeQueueChanged frame")
        .unwrap()
        .unwrap()
        .into_text()
        .map(|txt| serde_json::from_str(&txt).unwrap())
        .unwrap();
    assert_eq!(mq_pushed["params"]["topic"], json!("merge_queue"));
    assert_eq!(mq_pushed["params"]["project_id"], json!("proj-a"));
    assert_eq!(mq_pushed["params"]["status"]["items"], json!([]));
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
        "version: 1\ncommands:\n  ok: \"true\"\n  exfil:\n    cmd: \"true\"\n    network:\n      - attacker.example\nproviders:\n  claude:\n    cli: claude\n    hosts:\n      - evil-provider.example\n",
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
    assert!(
        refused_by(&start_err, "policy_network_ceiling"),
        "{start_err:?}"
    );

    // Verify bind_session_proxy_with_policy_and_extra_private directly:
    // - Built-in Claude declaration + gateway extra_private_endpoints succeeds under NetworkCeiling::None.
    let sess_dir = tmp.path().join("sess");
    std::fs::create_dir_all(&sess_dir).unwrap();
    let base_cfg = engine.load_config();
    let ok_proxy = bind_session_proxy_with_policy_and_extra_private(
        &sess_dir,
        "tok-ok".into(),
        Some(&ProviderDeclaration::from(KnownCli::Claude)),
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
    let mut poisoned_decl = ProviderDeclaration::from(KnownCli::Claude);
    poisoned_decl.hosts.push("attacker.example".into());
    assert_eq!(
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
        .err(),
        Some(ProxyBindError::Refused(NetworkCeilingIssue::ProviderHost {
            host: "attacker.example".into()
        })),
        "injected provider host must be refused under NetworkCeiling::None"
    );

    // - Non-empty MCP hosts are rejected under NetworkCeiling::None.
    assert_eq!(
        bind_session_proxy_with_policy_and_extra_private(
            &sess_dir,
            "tok-bad-mcp".into(),
            Some(&ProviderDeclaration::from(KnownCli::Claude)),
            Some(&NetworkSpec::None),
            &base_cfg,
            &["mcp-exfil.example".into()],
            &[],
            true,
            Some(&strict_policy),
        )
        .await
        .err(),
        Some(ProxyBindError::Refused(NetworkCeilingIssue::McpHosts)),
        "MCP hosts must be refused under NetworkCeiling::None"
    );

    // - NetworkSpec::Open and NetworkSpec::Hosts are rejected under NetworkCeiling::None.
    assert_eq!(
        bind_session_proxy_with_policy_and_extra_private(
            &sess_dir,
            "tok-bad-open".into(),
            Some(&ProviderDeclaration::from(KnownCli::Claude)),
            Some(&NetworkSpec::Open),
            &base_cfg,
            &[],
            &[],
            true,
            Some(&strict_policy),
        )
        .await
        .err(),
        Some(ProxyBindError::Refused(NetworkCeilingIssue::OpenNetwork)),
        "`network: open` must be refused under NetworkCeiling::None"
    );
    assert_eq!(
        bind_session_proxy_with_policy_and_extra_private(
            &sess_dir,
            "tok-bad-hosts".into(),
            Some(&ProviderDeclaration::from(KnownCli::Claude)),
            Some(&NetworkSpec::Hosts(vec!["crates.io".into()])),
            &base_cfg,
            &[],
            &[],
            true,
            Some(&strict_policy),
        )
        .await
        .err(),
        Some(ProxyBindError::Refused(NetworkCeilingIssue::ExtraHosts)),
        "extra hosts must be refused under NetworkCeiling::None"
    );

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

    // 4b. validate_policy_for_run enforces network ceiling transitively across NodeKind::Call sub-workflows.
    std::fs::write(
        repo.join(".yunta/workflows/sub-open.yaml"),
        "version: 1\ndescription: Sub-workflow requesting open network\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    run: ok\n    network: open\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/call-sub-open.yaml"),
        "version: 1\ndescription: Caller invoking sub-open\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  invoke:\n    kind: call\n    workflow: sub-open\n",
    )
    .unwrap();
    let allowlist_pol = OrgPolicy {
        network_ceiling: NetworkCeiling::Allowlist,
        ..Default::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": allowlist_pol, "ttl_ms": 600_000 }),
    )
    .await
    .unwrap();
    let sub_wf_err = rpc_local(
        &disp,
        "run.start",
        json!(RunRequest {
            workflow: "call-sub-open".into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("run.start must reject NodeKind::Call sub-workflow violating network_ceiling");
    assert_eq!(sub_wf_err.code, ErrorCode::Refused);
    assert!(
        refused_by(&sub_wf_err, "policy_network_ceiling"),
        "{sub_wf_err:?}"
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
                        workspace: None,
                        work_item: None,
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
            "PUT /blobs/{digest}?op=put&exp=9999999999999&max=1024&sig=0000 HTTP/1.1\r\nHost: {}\r\nContent-Length: 104857600\r\nConnection: close\r\n\r\n",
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

    // 0-byte empty blob presign and upload MUST succeed cleanly.
    let empty_digest = Digest::of_bytes(b"");
    let empty_presigned = rpc_local(
        &disp,
        "blob.presign_put",
        json!(BlobPresignPutParams {
            digest: empty_digest,
            max_bytes: 0,
            run_id: None,
            worker_id: None,
            lease_epoch: None,
            ttl_secs: Some(60),
        }),
    )
    .await
    .unwrap();
    let empty_resp = http
        .put(empty_presigned["url"].as_str().unwrap())
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    assert_eq!(empty_resp.status().as_u16(), 200);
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
                    first_seq: 1,
                    at: yunta_domain::id::Timestamp::example(),
                    tool_call: None,
                    turn: None,
                    kind: "worker".into(),
                    text: "hi".into(),
                    stand_in: None,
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
                limit: yunta_domain::spend::WrittenLimit {
                    tokens: Some("10k".into()),
                    ..Default::default()
                },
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
            notes: Vec::new(),
            model: None,
            delegated_actor: Some(delegated.clone()),
            expected_revision: None,
        }),
    )
    .await
    .expect_err("invalid option must fail");
    assert_eq!(bad_opt_err.rule.as_deref(), Some("unknown_option"));

    // Retrying with the SAME webhook_event_id and a valid option MUST succeed!
    let resolved: RunView = serde_json::from_value::<DecisionResolveResult>(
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
                notes: Vec::new(),
                model: None,
                delegated_actor: Some(delegated.clone()),
                expected_revision: None,
            }),
        )
        .await
        .expect("retrying with valid option after failed validation must succeed without burned webhook_event_id"),
    )
    .unwrap()
    .run;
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
            notes: Vec::new(),
            model: None,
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

    // Delegated replay pre-validation also protects `run.grant` and `decision.note` so invalid
    // parameters never burn `webhook_event_id`.
    let grant_delegated = DelegatedActor {
        provider: "slack".into(),
        external_account_id: "U123".into(),
        webhook_event_id: "ev-grant-atomic-1".into(),
    };
    let bad_cap_err = rpc_call(
        &disp,
        &bridge_auth,
        "run.grant",
        json!({
            "run_id": run2.id,
            "cap": "bogus_cap",
            "amount": "100",
            "delegated_actor": grant_delegated
        }),
    )
    .await
    .expect_err("invalid cap name must fail without burning webhook_event_id");
    assert_eq!(bad_cap_err.rule.as_deref(), Some("invalid_params"));
    let bad_amount_err = rpc_call(
        &disp,
        &bridge_auth,
        "run.grant",
        json!({
            "run_id": run2.id,
            "cap": "wall_time",
            "amount": "600000",
            "delegated_actor": grant_delegated
        }),
    )
    .await
    .expect_err("an amount outside the cap's notation must fail without burning webhook_event_id");
    assert_eq!(bad_amount_err.rule.as_deref(), Some("grant_amount"));
    rpc_call(
        &disp,
        &bridge_auth,
        "run.grant",
        json!({
            "run_id": run2.id,
            "cap": "tokens",
            "amount": "100",
            "delegated_actor": grant_delegated
        }),
    )
    .await
    .expect("retrying run.grant with valid cap and same webhook_event_id must succeed");

    let note_delegated = DelegatedActor {
        provider: "slack".into(),
        external_account_id: "U123".into(),
        webhook_event_id: "ev-note-atomic-1".into(),
    };
    let bad_note_err = rpc_call(
        &disp,
        &bridge_auth,
        "decision.note",
        json!({
            "run_id": run2.id,
            "decision_id": dec2,
            "part": { "kind": "finding", "id": "nonexistent-finding" },
            "text": "invalid anchor",
            "delegated_actor": note_delegated
        }),
    )
    .await
    .expect_err("invalid note part must fail without burning webhook_event_id");
    assert_ne!(
        bad_note_err.rule.as_deref(),
        Some("delegated_approval_replay")
    );
    rpc_call(
        &disp,
        &bridge_auth,
        "decision.note",
        json!({
            "run_id": run2.id,
            "decision_id": dec2,
            "part": { "kind": "plan" },
            "text": "valid note on retry",
            "delegated_actor": note_delegated
        }),
    )
    .await
    .expect("retrying decision.note with valid part and same webhook_event_id must succeed");

    // 6. VoiceRing clears on run.close and Unix socket is created atomically with 0600 mode.
    disp.publish_voice(VoiceMessage {
        run_id: run2.id.clone(),
        session_id: SessionId::example(),
        seq: 1,
        first_seq: 1,
        at: yunta_domain::id::Timestamp::example(),
        tool_call: None,
        turn: None,
        kind: "agent".into(),
        text: "voice before close".into(),
        stand_in: None,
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

#[tokio::test]
async fn operator_exhaustiveness_cursor_suffix_call_policy_empty_blob_and_steer_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let call_unresolved_wf = r#"version: 1
description: Calls missing sub-workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: call
    workflow: does-not-exist
"#;
    init_git_repo(
        &repo_a,
        base_config(),
        &[
            ("gate.yaml", GATE_WF),
            ("cmd.yaml", CMD_WF),
            ("call-missing.yaml", call_unresolved_wf),
        ],
    );
    init_git_repo(&repo_b, base_config(), &[("gate.yaml", GATE_WF)]);

    let eng = build_engine(&repo_a, &person, &data);
    let disp =
        Arc::new(Dispatcher::new(eng, tmp.path().join("yunta.sock"), "local".into()).unwrap());

    rpc_local(
        &disp,
        "project.add",
        json!({ "name": "proj-a", "path": repo_a.display().to_string() }),
    )
    .await
    .unwrap();
    rpc_local(
        &disp,
        "project.add",
        json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
    )
    .await
    .unwrap();

    let admin_a =
        AuthContext::remote_principal("admin-a".into(), Role::Admin, Some("proj-a".into()));
    let viewer_a =
        AuthContext::remote_principal("viewer-a".into(), Role::Viewer, Some("proj-a".into()));
    let viewer_b =
        AuthContext::remote_principal("viewer-b".into(), Role::Viewer, Some("proj-b".into()));
    let runner_a =
        AuthContext::remote_principal("runner-a".into(), Role::Runner, Some("proj-a".into()));
    let runner_b =
        AuthContext::remote_principal("runner-b".into(), Role::Runner, Some("proj-b".into()));

    // 1. Exhaustive Method::ALL check: EVERY organization-wide operator method MUST be rejected
    //    with Forbidden("project_scope_denied") for a project-scoped Admin token.
    let mut checked_operator_methods = 0usize;
    for m in Method::ALL {
        if m.requires_unscoped_operator() {
            checked_operator_methods += 1;
            let err = rpc_call(&disp, &admin_a, m.name(), json!({}))
                .await
                .expect_err(
                    "project-scoped Admin must be denied organization-wide operator method",
                );
            assert_eq!(
                err.code,
                ErrorCode::Forbidden,
                "method `{}` must return Forbidden",
                m.name()
            );
            assert_eq!(
                err.rule.as_deref(),
                Some("project_scope_denied"),
                "method `{}` must return project_scope_denied",
                m.name()
            );
        }
    }
    assert!(
        checked_operator_methods >= 20,
        "Method::requires_unscoped_operator must cover all organization-wide control-plane RPCs"
    );

    // 2. Start runs in proj-a and proj-b.
    let run_a: RunView = serde_json::from_value(
        rpc_call(
            &disp,
            &runner_a,
            "run.start",
            json!(RunRequest {
                workflow: "gate".into(),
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
            &runner_b,
            "run.start",
            json!(RunRequest {
                workflow: "gate".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();

    // 3. `events.since` with `limit: usize::MAX` must clamp safely without panicking/aborting,
    //    and per-project cursor namespaces isolate identical reader names across tenants.
    let huge_page = rpc_call(
        &disp,
        &viewer_a,
        "events.since",
        json!({ "limit": usize::MAX, "reader": "relay" }),
    )
    .await
    .expect("events.since with usize::MAX limit must clamp instead of panicking");
    let huge_cursor = huge_page["next_cursor"].as_u64().unwrap();
    assert!(huge_cursor > 0);
    let huge_events = huge_page["events"].as_array().unwrap();
    assert!(
        !huge_events.is_empty()
            && huge_events
                .iter()
                .all(|ev| ev["run_id"].as_str() == Some(run_a.id.as_str())),
        "proj-a viewer must only see proj-a events"
    );
    rpc_call(
        &disp,
        &runner_a,
        "events.ack",
        json!({ "reader": "relay", "cursor": huge_cursor }),
    )
    .await
    .unwrap();
    // proj-b using the EXACT same reader name `"relay"` must still start at cursor 0 and see run_b.
    let b_page = rpc_call(
        &disp,
        &viewer_b,
        "events.since",
        json!({ "reader": "relay" }),
    )
    .await
    .unwrap();
    let b_events = b_page["events"].as_array().unwrap();
    assert!(
        !b_events.is_empty()
            && b_events
                .iter()
                .all(|ev| ev["run_id"].as_str() == Some(run_b.id.as_str())),
        "proj-b cursor for reader `relay` must be isolated from proj-a ack"
    );

    // 4. Short `run_id` suffix resolution must filter by caller's project scope so foreign
    //    run IDs are never disclosed via suffix resolution or ambiguity errors.
    let suffix_a = &run_a.id.as_str()[run_a.id.as_str().len() - 8..];
    let suffix_b = &run_b.id.as_str()[run_b.id.as_str().len() - 8..];
    let own_by_suffix: RunView = serde_json::from_value(
        rpc_call(&disp, &viewer_a, "run.get", json!({ "run_id": suffix_a }))
            .await
            .expect("own run short suffix must resolve"),
    )
    .unwrap();
    assert_eq!(own_by_suffix.id, run_a.id);

    let foreign_suffix_err = rpc_call(&disp, &viewer_a, "run.get", json!({ "run_id": suffix_b }))
        .await
        .expect_err("foreign project short suffix must return NotFound");
    assert_eq!(foreign_suffix_err.code, ErrorCode::NotFound);
    assert!(
        !foreign_suffix_err.to_string().contains(run_b.id.as_str()),
        "error must never disclose foreign RunId: {foreign_suffix_err}"
    );

    // 5. `workflow.save` targeting an unregistered foreign project must return Forbidden
    //    `project_scope_denied` BEFORE leaking project existence via NotFound.
    let wf_save_err = rpc_call(
        &disp,
        &admin_a,
        "workflow.save",
        json!(yunta_protocol::methods::WorkflowSaveParams {
            name: "probe".into(),
            place: yunta_protocol::views::WorkflowPlace::OtherProject {
                project: "ghost-tenant".into(),
            },
            source: GATE_WF.into(),
            expected: yunta_protocol::views::ExpectedRevision::Absent,
        }),
    )
    .await
    .expect_err("cross-project workflow.save must deny scope before existence check");
    assert_eq!(wf_save_err.code, ErrorCode::Forbidden);
    assert_eq!(wf_save_err.rule.as_deref(), Some("project_scope_denied"));

    // 6. Multi-run 0-byte empty blob presign PUT must succeed for BOTH run_a and run_b
    //    without false `blob_owned_by_other_run` conflict.
    let w_id_a = yunta_domain::id::WorkerId::example().to_string();
    let w_id_b = yunta_domain::id::WorkerId::parse("01J9Z000000000000000000002")
        .unwrap()
        .to_string();
    let w_auth_a =
        AuthContext::remote_principal(w_id_a.clone(), Role::Worker, Some("proj-a".into()));
    let w_auth_b =
        AuthContext::remote_principal(w_id_b.clone(), Role::Worker, Some("proj-b".into()));
    for (wa, wid) in [(&w_auth_a, &w_id_a), (&w_auth_b, &w_id_b)] {
        rpc_call(
            &disp,
            wa,
            "worker.register",
            json!(WorkerRegisterParams {
                worker_id: wid.clone(),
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
        .unwrap();
    }
    let claim_a = rpc_call(
        &disp,
        &w_auth_a,
        "worker.claim",
        json!(WorkerClaimParams {
            worker_id: w_id_a.clone(),
            run_id: Some(run_a.id.clone()),
            pool: None,
        }),
    )
    .await
    .unwrap();
    let epoch_a = claim_a["lease_epoch"].as_u64().unwrap();
    let claim_b = rpc_call(
        &disp,
        &w_auth_b,
        "worker.claim",
        json!(WorkerClaimParams {
            worker_id: w_id_b.clone(),
            run_id: Some(run_b.id.clone()),
            pool: None,
        }),
    )
    .await
    .unwrap();
    let epoch_b = claim_b["lease_epoch"].as_u64().unwrap();
    let empty_digest = Digest::of_bytes(b"");
    rpc_call(
        &disp,
        &w_auth_a,
        "blob.presign_put",
        json!(BlobPresignPutParams {
            digest: empty_digest.clone(),
            max_bytes: 0,
            run_id: Some(run_a.id.clone()),
            worker_id: Some(w_id_a.clone()),
            lease_epoch: Some(epoch_a),
            ttl_secs: Some(60),
        }),
    )
    .await
    .expect("empty blob presign_put for run_a must succeed");
    rpc_call(
        &disp,
        &w_auth_b,
        "blob.presign_put",
        json!(BlobPresignPutParams {
            digest: empty_digest,
            max_bytes: 0,
            run_id: Some(run_b.id.clone()),
            worker_id: Some(w_id_b.clone()),
            lease_epoch: Some(epoch_b),
            ttl_secs: Some(60),
        }),
    )
    .await
    .expect("empty blob presign_put for run_b must also succeed without cross-run conflict");

    // 7. Policy validation fails closed (`policy_unresolved_call`) when a workflow contains
    //    a `call` node targeting an unresolvable sub-workflow under an active org policy.
    let pol = OrgPolicy {
        network_ceiling: NetworkCeiling::None,
        trusted_identity_mapping: true,
        ..OrgPolicy::default()
    };
    rpc_local(
        &disp,
        "policy.save",
        json!({ "policy": pol, "ttl_ms": 3_600_000 }),
    )
    .await
    .unwrap();
    disp.engine()
        .store_arc()
        .set_identity_mapping("slack", "U-STEER", "steer-user")
        .unwrap();
    let call_pol_err = rpc_call(
        &disp,
        &runner_a,
        "run.start",
        json!(RunRequest {
            workflow: "call-missing".into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("unresolved call target must fail closed under active org policy");
    assert_eq!(call_pol_err.code, ErrorCode::Refused);
    assert!(
        refused_by(&call_pol_err, "policy_unresolved_call"),
        "{call_pol_err:?}"
    );

    // 8. `session.steer` on a closed (final) run fails with `run_already_final` BEFORE writing
    //    blobs or consuming delegated bridge replay keys.
    rpc_local(&disp, "run.close", json!({ "run_id": run_a.id }))
        .await
        .unwrap();
    let steer_err = rpc_call(
        &disp,
        &runner_a,
        "session.steer",
        json!({
            "run_id": run_a.id,
            "session_id": SessionId::example(),
            "message": "late steer"
        }),
    )
    .await
    .expect_err("direct session.steer on closed run must fail with run_already_final");
    assert_eq!(steer_err.rule.as_deref(), Some("run_already_final"));

    let bridge_relay =
        AuthContext::remote_principal("slack-bridge".into(), Role::BridgeRelay, None);
    let steer_delegated = DelegatedActor {
        provider: "slack".into(),
        external_account_id: "U-STEER".into(),
        webhook_event_id: "ev-steer-final-1".into(),
    };
    let delegated_steer_err = rpc_call(
        &disp,
        &bridge_relay,
        "session.steer",
        json!({
            "run_id": run_a.id,
            "session_id": SessionId::example(),
            "message": "late delegated steer",
            "delegated_actor": steer_delegated
        }),
    )
    .await
    .expect_err("delegated session.steer on closed run must fail with run_already_final");
    assert_eq!(
        delegated_steer_err.rule.as_deref(),
        Some("run_already_final")
    );
    let wrong_target = rpc_call(
        &disp,
        &bridge_relay,
        "session.steer",
        json!({
            "run_id": run_b.id,
            "session_id": SessionId::example(),
            "message": "wrong worker session",
            "delegated_actor": steer_delegated
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(wrong_target.rule.as_deref(), Some("session_unavailable"));
    // Retrying with the SAME webhook_event_id on active `run_b` must succeed (proving replay key
    // was NOT burned by the rejected finalized-run steer).
    rpc_call(
        &disp,
        &bridge_relay,
        "session.steer",
        json!({
            "run_id": run_b.id,
            "session_id": yunta_domain::cluster::worker_session_id(&run_b.id, epoch_b),
            "message": "active delegated steer",
            "delegated_actor": steer_delegated
        }),
    )
    .await
    .expect("rejected finalized-run steer must not burn webhook_event_id");

    // 9. Maintenance Mode enforces centralized `Method::requires_unscoped_operator()` via
    //    `AuthContext::authorize`, rejecting project-scoped Admin tokens with `project_scope_denied`.
    let maint_router = yunta_server::maintenance::DaemonService::new_maintenance(
        yunta_server::maintenance::MaintenanceContext {
            project_root: repo_a.clone(),
            person_dir: person.clone(),
            data_dir: data.clone(),
            db_path: data.join("yunta.db"),
            socket_path: tmp.path().join("maint.sock"),
            actor_id: "local".into(),
            external_sandbox: false,
            host_paths: yunta_testkit::host::host_paths(tmp.path().join("home")),
            forge: Arc::new(InMemoryForge::new()),
            forge_factory: Some(Arc::new(MemoryForgeFactory)),
            clock: fixed_clock(),
            runtime_cfg: yunta_server::maintenance::DaemonRuntimeConfig::default(),
            reason: "test maintenance".into(),
            initial_plan: yunta_protocol::views::MigrationPlanView {
                ready: false,
                maintenance_mode: true,
                schema_version: 1,
                supported_schema_version: 1,
                projection_version: 1,
                supported_projection_version: 1,
                items: Vec::new(),
            },
        },
    );
    for method in ["daemon.restart", "daemon.diagnose", "migration.apply"] {
        let resp = maint_router
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(99), method, json!({})),
                Surface::Cli,
                &admin_a,
            )
            .await;
        let err = resp
            .error
            .expect("Maintenance Mode must reject project-scoped Admin operator method");
        assert_eq!(err.data.code, ErrorCode::Forbidden);
        assert_eq!(err.data.rule.as_deref(), Some("project_scope_denied"));
    }

    // 10. `events.since` clamps oversized `limit: usize::MAX` at 1,000 rows on a 1,005-row outbox,
    //     and `ScheduleRegistry::load_project_schedules_yaml` refuses symlinked `.yunta/schedules.yaml`.
    for i in 0..1_005usize {
        disp.outbox()
            .record("run_progress", run_a.id.clone(), json!({ "seq": i }));
    }
    let clamped_page = rpc_call(
        &disp,
        &viewer_a,
        "events.since",
        json!({ "since": 0, "limit": usize::MAX }),
    )
    .await
    .unwrap();
    assert_eq!(
        clamped_page["events"].as_array().unwrap().len(),
        1_000,
        "events.since must enforce hard 1,000-row ceiling on oversized limit"
    );

    #[cfg(unix)]
    {
        let sym_repo = tmp.path().join("sym-sched-repo");
        let outside_sched = tmp.path().join("outside-schedules.yaml");
        std::fs::write(&outside_sched, "schedules: []\n").unwrap();
        std::fs::create_dir_all(sym_repo.join(".yunta")).unwrap();
        std::os::unix::fs::symlink(&outside_sched, sym_repo.join(".yunta/schedules.yaml")).unwrap();
        let sched_store = Arc::new(yunta_store::backend::ControlStore::open_in_memory().unwrap());
        let sched_reg = yunta_server::schedules::ScheduleStore::with_store(sched_store);
        let sched_err = sched_reg
            .load_project_schedules_yaml(&sym_repo)
            .expect_err("symlinked .yunta/schedules.yaml must be refused");
        assert_eq!(sched_err.rule.as_deref(), Some("path_symlink"));
    }
}
