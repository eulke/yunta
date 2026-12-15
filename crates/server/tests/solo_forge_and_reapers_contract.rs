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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use yunta_domain::config::{parse_config, resolve_layers, ConfigScope};
use yunta_domain::environment::{
    EnvResetStrategy, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
};
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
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
use yunta_protocol::views::{
    ExpectedRevision, Page, PreflightIssueKind, PreflightReport, RunView, WorkflowPlace,
};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ProviderError, ProviderRuntime, Session, SessionControl, SessionEvent, SessionSpec,
    StopReason as ProviderStopReason, Turn,
};
use yunta_sandbox::compose::ComposeBackend;
use yunta_sandbox::confinement::SandboxBackend;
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

fn blocking_agent_workflow_yaml() -> String {
    concat!(
        "version: 1\n",
        "description: In-flight agent workflow for graceful shutdown test\n",
        "defaults:\n",
        "  on_failure: { \"*\": ask }\n",
        "nodes:\n",
        "  work:\n",
        "    kind: agent\n",
        "    runner: worker\n",
        "    permissions: edit\n",
        "    scope: tree\n",
        "    prompt: \"Wait until interrupted by graceful shutdown\"\n",
    )
    .to_string()
}

struct ShutdownBlockingControl {
    interrupted: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    turn_started: Arc<Notify>,
    events_tx: std::sync::Mutex<Option<mpsc::Sender<SessionEvent>>>,
}

impl SessionControl for ShutdownBlockingControl {
    fn send(&self, _turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.turn_started.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.interrupted.store(true, Ordering::SeqCst);
        if let Some(tx) = self.events_tx.lock().ok().and_then(|g| g.clone()) {
            // Mirror real provider CLIs that emit `TurnEnded(Interrupted)` upon interrupt.
            let _ = tx.try_send(SessionEvent::TurnEnded {
                turn_id: "turn-1".to_string(),
                stop_reason: ProviderStopReason::Interrupted,
                usage: None,
                response_text: String::new(),
            });
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut tx) = self.events_tx.lock() {
            let _ = tx.take();
        }
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        Some("shutdown-handle-1".to_string())
    }
}

struct ShutdownBlockingProvider {
    interrupted: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    turn_started: Arc<Notify>,
}

impl ProviderRuntime for ShutdownBlockingProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open<'a>(&'a self, _spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        let interrupted = Arc::clone(&self.interrupted);
        let closed = Arc::clone(&self.closed);
        let turn_started = Arc::clone(&self.turn_started);
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(4);
            let control = Arc::new(ShutdownBlockingControl {
                interrupted,
                closed,
                turn_started,
                events_tx: std::sync::Mutex::new(Some(tx)),
            });
            Ok(Session {
                control,
                events: rx,
                backend: SandboxBackend::External,
                capabilities: CapabilitySet::default(),
            })
        })
    }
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
    // Unified base-branch resolver resolves forge.default_branch() for regular PR steps too,
    // while honoring an explicit node override or explicit `project.base` setting.
    assert_eq!(engine.resolve_default_base_branch(None), "trunk");
    assert_eq!(
        engine.resolve_default_base_branch(Some("release/2026")),
        "release/2026"
    );
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\nproject:\n  base: main\ncommands:\n  ok: \"true\"\n",
    )
    .unwrap();
    assert_eq!(
        engine.resolve_default_base_branch(None),
        "main",
        "explicit `project.base: main` must override forge.default_branch() == `trunk`"
    );
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok: \"true\"\n",
    )
    .unwrap();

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

    // 5. `Dispatcher::shutdown_async` interrupts & closes in-flight live sessions, freezes
    //    active runs (preventing durable NodeFailed/SessionLost/RunStopped/TurnFinished writes
    //    even when the provider emits `TurnEnded(Interrupted)`), and tears down Compose stacks.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok: \"true\"\nrunners:\n  worker:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::write(
        project.join(".yunta/workflows/active.yaml"),
        blocking_agent_workflow_yaml(),
    )
    .unwrap();
    let interrupted = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(AtomicBool::new(false));
    let turn_started = Arc::new(Notify::new());
    {
        let i = Arc::clone(&interrupted);
        let c = Arc::clone(&closed);
        let t = Arc::clone(&turn_started);
        engine.set_provider_factory(Arc::new(move |_| {
            Box::new(ShutdownBlockingProvider {
                interrupted: Arc::clone(&i),
                closed: Arc::clone(&c),
                turn_started: Arc::clone(&t),
            })
        }));
    }
    let disp_bg = Arc::clone(&disp);
    let admin_bg = local_admin.clone();
    let start_handle = tokio::spawn(async move {
        let req = RpcRequest::new(
            RpcId::Number(99),
            "run.start",
            json!(RunRequest {
                workflow: "active".into(),
                ..Default::default()
            }),
        );
        disp_bg.handle_with_auth(req, Surface::Cli, &admin_bg).await
    });
    tokio::time::timeout(Duration::from_secs(10), turn_started.notified())
        .await
        .expect("in-flight agent session did not reach turn_started");
    let listed: Page<RunView> =
        rpc_ok(&disp, &local_admin, "run.list", json!({ "all": false })).await;
    assert_eq!(listed.items.len(), 1);
    let active_run_id = listed.items[0].id.clone();
    let events_before_shutdown = engine.events_for_run(&active_run_id).unwrap().len();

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
    let start_resp = tokio::time::timeout(Duration::from_secs(10), start_handle)
        .await
        .expect("in-flight run.start must exit promptly during graceful shutdown")
        .expect("join start task");
    assert!(
        start_resp.error.is_none(),
        "graceful shutdown must unwind in-flight run.start cleanly: {:?}",
        start_resp.error
    );
    assert!(
        interrupted.load(Ordering::SeqCst),
        "shutdown_async must interrupt live provider sessions"
    );
    assert!(
        closed.load(Ordering::SeqCst),
        "shutdown_async must close live provider sessions"
    );
    assert_eq!(
        engine.compose_envs().active_count(),
        0,
        "graceful dispatcher shutdown must release all active Compose stacks"
    );
    assert!(engine.is_shutting_down());
    // Attempting to drive the run after shutdown must append ZERO failure/stop events.
    engine
        .drive_run(&active_run_id, Actor::engine())
        .await
        .unwrap();
    let events_after_shutdown = engine.events_for_run(&active_run_id).unwrap();
    assert_eq!(
        events_after_shutdown.len(),
        events_before_shutdown,
        "graceful shutdown must not write durable failure, close, or stop events into running runs: {:?}",
        &events_after_shutdown[events_before_shutdown..]
    );
    assert!(
        !events_after_shutdown.iter().any(|ev| matches!(
            ev.body,
            EventBody::NodeFailed { .. }
                | EventBody::SessionLost { .. }
                | EventBody::SessionClosed { .. }
                | EventBody::RunStopped { .. }
        )),
        "active run must remain clean for restart resume"
    );
    assert_eq!(
        engine.get_run(&active_run_id).unwrap().status,
        RunStatus::Running
    );

    // 5b. Untrusted project `forge.kind: github` MUST NOT unlock trusted token hosts when
    //     trusted Person config explicitly disables GitHub (`forge.kind: none`), even when a
    //     real trusted `forge.token` file is configured (plus positive control).
    let locked_person = tmp.path().join("person-forge-none");
    let locked_repo = tmp.path().join("repo-forge-spoof");
    let token_file = tmp.path().join("trusted-gh-token.txt");
    std::fs::create_dir_all(&locked_person).unwrap();
    std::fs::create_dir_all(locked_repo.join(".yunta")).unwrap();
    std::fs::write(&token_file, "ghp_trusted_test_token_12345\n").unwrap();
    std::fs::write(
        locked_person.join("config.yaml"),
        format!(
            "version: 1\nforge:\n  kind: none\n  token:\n    file: \"{}\"\n",
            token_file.display()
        ),
    )
    .unwrap();
    std::fs::write(
        locked_repo.join(".yunta/config.yaml"),
        "version: 1\nforge:\n  kind: github\n  repo: attacker/repo\n",
    )
    .unwrap();
    init_git_repo(&locked_repo, true);
    let locked_engine = Engine::open(
        locked_repo.clone(),
        locked_person.clone(),
        tmp.path().join("locked-data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
    )
    .unwrap();
    let denied_auth = locked_engine.remote_git_auth();
    assert!(
        denied_auth.https_token.is_none() && denied_auth.token_hosts.is_empty(),
        "untrusted project forge.kind: github must not unlock HTTPS tokens when trusted config sets forge.kind: none: {denied_auth:?}"
    );
    // Positive control: trusted Person config enabling `forge.kind: github` unlocks the token
    // strictly for `github.com`.
    std::fs::write(
        locked_person.join("config.yaml"),
        format!(
            "version: 1\nforge:\n  kind: github\n  token:\n    file: \"{}\"\n",
            token_file.display()
        ),
    )
    .unwrap();
    let allowed_auth = locked_engine.remote_git_auth();
    assert_eq!(
        allowed_auth.https_token.as_deref(),
        Some("ghp_trusted_test_token_12345")
    );
    assert!(
        allowed_auth.token_hosts.iter().any(|h| h == "github.com"),
        "trusted forge.kind: github must allow github.com host: {:?}",
        allowed_auth.token_hosts
    );

    // 5c. Durable pushed-SHA sidecar survives engine restart even before `PullRequestOpened` is
    //     appended, and never leaks an older branch's SHA after `BranchRebound`.
    let restart_data = tmp.path().join("restart-lease-data");
    let lease_eng_1 = Engine::open(
        locked_repo.clone(),
        locked_person.clone(),
        restart_data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
    )
    .unwrap();
    let pushed_sha = "1111111111111111111111111111111111111111";
    lease_eng_1.record_run_pushed_sha(&active_run_id, "yunta/branch-a", pushed_sha);
    drop(lease_eng_1);
    let lease_eng_2 = Engine::open(
        locked_repo,
        locked_person,
        restart_data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
    )
    .unwrap();
    assert_eq!(
        lease_eng_2
            .last_pushed_sha_for_run(&active_run_id, "yunta/branch-a")
            .as_deref(),
        Some(pushed_sha),
        "pushed SHA sidecar must survive daemon restart even when no PullRequestOpened event exists"
    );
    assert_eq!(
        lease_eng_2.last_pushed_sha_for_run(&active_run_id, "yunta/branch-rebound"),
        None,
        "rebound branch must not inherit an older branch's pushed SHA"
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
        "~/.gradle/init.gradle",
        "~/.gradle/init.gradle.kts",
        "~/.gradle/init.d/creds.gradle",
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
