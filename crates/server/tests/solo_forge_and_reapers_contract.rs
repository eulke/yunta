//! End-to-end contract tests covering solo capability gating, lazy `signing.key` deferral,
//! dynamic draft PR default base branch resolution, graceful shutdown Compose/session teardown,
//! unborn repository refusal, and expanded solo toolchain read-allow detection.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use yunta_domain::config::{parse_config, resolve_layers, ConfigScope};
use yunta_domain::environment::{
    EnvResetStrategy, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
};
use yunta_domain::event::{Actor, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::merge_queue::MergeQueueConfig;
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    Capability, InitializeParams, InitializeResult, PolicySaveParams, Role, RunRequest,
    WorkflowSaveParams, WorkflowSaveResult, PROTOCOL_VERSION,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{ExpectedRevision, PreflightIssueKind, PreflightReport, WorkflowPlace};
use yunta_sandbox::compose::ComposeBackend;
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::policy::PolicyManager;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_750_000_000_000))
}

fn init_git_repo(dir: &Path, with_commit: bool) {
    let git = yunta_workspace::git::HermeticGit::new(dir.join(".tmp-git-scratch")).unwrap();
    git.run(dir, &["init", "-b", "main"]).unwrap();
    if with_commit {
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git.commit_all(dir, "initial commit").unwrap();
    }
}

fn minimal_workflow_yaml() -> String {
    "version: 1\ndescription: Minimal check workflow\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  check:\n    kind: command\n    run: ok\n"
        .to_string()
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> T {
    let req = RpcRequest::new(RpcId::Number(1), method, params);
    let resp = disp.handle_with_auth(req, Surface::Cli, auth).await;
    assert!(
        resp.error.is_none(),
        "expected `{method}` ok, got error: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("result")).unwrap()
}

#[tokio::test]
async fn solo_capabilities_lazy_signing_key_dynamic_pr_base_shutdown_reaper_and_unborn_repo() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(project.join(".yunta")).unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok: \"true\"\n",
    )
    .unwrap();
    init_git_repo(&project, true);

    let forge = Arc::new(InMemoryForge::new());
    forge.set_default_branch("trunk");

    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            fixed_clock(),
            true,
        )
        .unwrap(),
    );
    // Use in-memory Compose double so shutdown teardown executes deterministically without Docker.
    engine
        .set_compose_backend(ComposeBackend::InMemory)
        .unwrap();

    // 1. Ephemeral PolicyManager boots cleanly without writing `<data_dir>/signing.key`.
    let key_path = data.join("signing.key");
    let pm = Arc::new(PolicyManager::load_or_ephemeral(&data).unwrap());
    let disp = Arc::new(
        Dispatcher::with_policy_manager(
            Arc::clone(&engine),
            data.join("daemon.sock"),
            "local-dev".into(),
            Arc::clone(&pm),
        )
        .unwrap(),
    );
    assert!(
        !key_path.exists(),
        "solo local daemon must not create signing.key before policy.save"
    );

    let local_admin = AuthContext::local_admin("local-dev".to_string());

    // 2. Pure local solo daemon omits enterprise-only capabilities when unconfigured.
    let init_solo: InitializeResult = rpc_ok(
        &disp,
        &local_admin,
        "initialize",
        json!(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: "cli".into(),
            client_version: "0.1.0".into(),
            surface: Surface::Cli,
            project_root: None,
        }),
    )
    .await;
    assert!(!init_solo.capabilities.contains(&Capability::Remote));
    assert!(!init_solo.capabilities.contains(&Capability::Cluster));
    assert!(!init_solo.capabilities.contains(&Capability::MergeQueue));
    assert!(!init_solo.capabilities.contains(&Capability::Initiatives));
    assert!(init_solo.capabilities.contains(&Capability::Web));
    assert!(init_solo.capabilities.contains(&Capability::Environments));

    // Configuring merge_queue exposes Capability::MergeQueue even on a local daemon.
    engine
        .set_merge_queue_config(MergeQueueConfig {
            max_repairs: 5,
            ..MergeQueueConfig::default()
        })
        .unwrap();
    let init_with_mq: InitializeResult = rpc_ok(
        &disp,
        &local_admin,
        "initialize",
        json!(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: "cli".into(),
            client_version: "0.1.0".into(),
            surface: Surface::Cli,
            project_root: None,
        }),
    )
    .await;
    assert!(init_with_mq.capabilities.contains(&Capability::MergeQueue));
    assert!(!init_with_mq.capabilities.contains(&Capability::Cluster));

    // Enabling remote mode exposes all team/cluster capabilities.
    disp.set_remote_mode(true);
    let init_remote: InitializeResult = rpc_ok(
        &disp,
        &local_admin,
        "initialize",
        json!(InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client_name: "cli".into(),
            client_version: "0.1.0".into(),
            surface: Surface::Cli,
            project_root: None,
        }),
    )
    .await;
    assert!(init_remote.capabilities.contains(&Capability::Remote));
    assert!(init_remote.capabilities.contains(&Capability::Cluster));
    assert!(init_remote.capabilities.contains(&Capability::MergeQueue));
    assert!(init_remote.capabilities.contains(&Capability::Initiatives));

    // 3. Remote `workflow.save` opens a draft PR targeting the resolved default branch (`trunk`),
    //    never hardcoded `"main"`.
    let remote_admin = AuthContext::remote_principal("ops".into(), Role::Admin, None);
    let save_res: WorkflowSaveResult = rpc_ok(
        &disp,
        &remote_admin,
        "workflow.save",
        json!(WorkflowSaveParams {
            name: "solo-check".into(),
            place: WorkflowPlace::Project,
            source: minimal_workflow_yaml(),
            expected: ExpectedRevision::Absent,
        }),
    )
    .await;
    assert_eq!(save_res.revision, "draft-pr#1");
    let opened_pr = forge.get_pull_request(1).unwrap();
    assert!(opened_pr.draft);
    assert_eq!(
        opened_pr.base_branch, "trunk",
        "draft workflow PR must target forge.default_branch() rather than hardcoded main"
    );

    // 4. `policy.save` lazily persists `<data_dir>/signing.key` (`0600`) on first policy write.
    let _: Value = rpc_ok(
        &disp,
        &local_admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                rate_limit_per_minute: Some(60),
                ..OrgPolicy::default()
            },
            ttl_ms: None,
        }),
    )
    .await;
    assert!(
        key_path.is_file(),
        "policy.save must lazily persist signing.key"
    );

    // 5. `Dispatcher::shutdown_async` tears down active Compose environments cleanly.
    let digest = "a".repeat(64);
    let mut services = BTreeMap::new();
    services.insert(
        "redis".to_string(),
        EnvServiceSpec {
            image: format!("ghcr.io/org/redis@sha256:{digest}"),
            port: 6379,
            env: BTreeMap::new(),
            readiness: None,
            resources: EnvServiceResources::default(),
        },
    );
    let env_spec = EnvironmentSpec {
        name: "cache".into(),
        max_total_ttl_secs: 300,
        reset_strategy: EnvResetStrategy::Recreate,
        seed_command: None,
        services,
    };
    engine
        .compose_envs()
        .provision("run-shutdown-test", &env_spec, &["ghcr.io".into()])
        .unwrap();
    assert_eq!(engine.compose_envs().active_count(), 1);
    disp.shutdown_async().await;
    assert_eq!(
        engine.compose_envs().active_count(),
        0,
        "graceful dispatcher shutdown must release all active Compose stacks"
    );

    // 6. Unborn zero-commit git repo fails honestly on both `preflight` and `start_run`.
    let unborn_repo = tmp.path().join("unborn-repo");
    std::fs::create_dir_all(&unborn_repo).unwrap();
    init_git_repo(&unborn_repo, false);
    std::fs::create_dir_all(unborn_repo.join(".yunta/workflows")).unwrap();
    std::fs::write(
        unborn_repo.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        unborn_repo.join(".yunta/workflows/done.yaml"),
        minimal_workflow_yaml(),
    )
    .unwrap();
    let unborn_engine = Engine::open(
        unborn_repo.clone(),
        person.clone(),
        tmp.path().join("unborn-data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
    )
    .unwrap();
    let preflight: PreflightReport = unborn_engine
        .preflight(&RunRequest {
            workflow: "done".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(!preflight.ok);
    assert!(
        preflight
            .issues
            .iter()
            .any(|i| i.kind == PreflightIssueKind::BaseRefInvalid
                && i.message.contains("no commits yet")),
        "preflight must report an actionable unborn-repository diagnostic: {:?}",
        preflight.issues
    );
    let start_err = unborn_engine
        .start_run(
            &RunRequest {
                workflow: "done".into(),
                ..Default::default()
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert_eq!(start_err.code, ErrorCode::Invalid);
    assert_eq!(start_err.rule.as_deref(), Some("unborn_repository"));
    assert!(start_err.fix.contains("no commits yet"));

    // 7. Expanded solo toolchain allowlist accepts new toolchains in project scope while
    //    rejecting Maven and Gradle credential files.
    let ok_yaml = concat!(
        "version: 1\n",
        "permissions:\n",
        "  read:\n",
        "    allow:\n",
        "      - ~/go\n",
        "      - ~/.npm\n",
        "      - ~/.pnpm-store\n",
        "      - ~/.cache/uv\n",
        "      - ~/.cache/pip\n",
        "      - ~/.local/bin\n",
        "      - ~/.m2\n",
        "      - ~/.gradle\n",
        "      - ~/.rbenv\n",
    );
    let parsed_ok = parse_config(ok_yaml, ConfigScope::Project).unwrap();
    let resolved_ok = resolve_layers(&[parsed_ok]);
    assert_eq!(resolved_ok.permissions.read_allow.len(), 9);
    for cred in [
        "~/.m2/settings.xml",
        "~/.m2/settings-security.xml",
        "~/.gradle/gradle.properties",
    ] {
        let bad_yaml = format!("version: 1\npermissions:\n  read:\n    allow:\n      - {cred}\n");
        let parsed_bad = parse_config(&bad_yaml, ConfigScope::Project).unwrap();
        let resolved_bad = resolve_layers(&[parsed_bad]);
        assert!(
            resolved_bad.permissions.read_allow.is_empty(),
            "project read.allow must strip credential file `{cred}` during layer resolution"
        );
    }
}
