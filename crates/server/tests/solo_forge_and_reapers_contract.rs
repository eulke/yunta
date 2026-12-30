//! End-to-end contract tests covering solo capability gating, lazy `signing.key` deferral,
//! Git transport isolation, dynamic draft PR default base branch resolution,
//! graceful shutdown Compose/session teardown,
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
use yunta_domain::event::{Actor, Event, EventBody, RunStatus, Surface};
use yunta_domain::id::{
    BridgeName, Digest, NodePath, OptionId, ProjectId, RunId, Seq, StepId, StepKind, Timestamp,
    WorkflowName,
};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::merge_queue::MergeQueueConfig;
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_environments::ComposeBackend;
use yunta_forge::port::{
    CommitCheckSpec, ForgeError, ForgePort, InMemoryForge, PullRequestRecord, PullRequestSpec,
};
use yunta_forge::program::ProgramForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    Capability, DecisionResolveParams, InitializeParams, InitializeResult, PolicySaveParams, Role,
    RunRequest, WorkflowSaveParams, WorkflowSaveResult, PROTOCOL_VERSION,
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
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::policy::PolicyManager;
use yunta_store::traits::{BlobStore, EventStore};

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_750_000_000_000))
}

fn init_git_repo(dir: &Path, with_commit: bool) {
    let git = yunta_workspace::git::HermeticGit::new(
        dir.join(".tmp-git-scratch"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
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

/// The project cannot redirect Git authentication through a PR connector.
/// Reached by: `crates/engine/src/engine.rs`, `crates/workspace/src/git.rs`, `crates/domain/src/config.rs`
#[test]
fn remote_git_uses_ambient_ssh_with_a_selected_connector() {
    let tmp = tempfile::TempDir::new().unwrap();
    let person = tmp.path().join("person");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nforge: {connector: team}\n",
    )
    .unwrap();
    let project_config = repo.join(".yunta/config.yaml");
    std::fs::write(
        &project_config,
        "version: 1\nforge: {repo: https://git.example/org/app}\n",
    )
    .unwrap();
    init_git_repo(&repo, true);
    let connector = BridgeName::parse("team").unwrap();
    let forge = ProgramForge::new(
        connector.clone(),
        "org/app".into(),
        || panic!("Git transport must not check PR publication"),
        |_| panic!("Git transport must not call the PR connector"),
    );
    let engine = Engine::open(
        repo,
        person,
        tmp.path().join("data"),
        Arc::new(forge),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    assert_eq!(engine.forge().connector(), Some((&connector, "org/app")));
    assert_eq!(
        engine.load_config().run.forge.connector.as_ref(),
        Some(&connector)
    );

    let socket = std::env::var_os("SSH_AUTH_SOCK").filter(|value| !value.is_empty());
    let command = std::env::var("GIT_SSH_COMMAND").ok();
    let command = command
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let check_transport = || {
        let auth = engine.remote_git_auth();
        assert!(auth.https_token.is_none());
        assert!(auth.token_hosts.is_empty());
        assert!(auth.ssh_auth_sock.as_deref().map(Path::as_os_str) == socket.as_deref());
        assert!(auth.git_ssh_command.as_deref() == command);
    };
    check_transport();

    std::fs::write(
        &project_config,
        "version: 1\nforge: {connector: attacker, repo: attacker/repo}\n",
    )
    .unwrap();
    let report = engine.load_config_report();
    assert!(matches!(
        report.project,
        yunta_engine::engine::ConfigLayerLoadState::Invalid { rule, .. }
            if rule == "config_untrusted_forge_connector"
    ));
    assert_eq!(
        report.effective.run.forge.connector.as_ref(),
        Some(&connector)
    );
    check_transport();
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
            yunta_testkit::host::host_paths(tmp.path().join("home")),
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
    assert!(
        save_res.revision.starts_with("draft-pr#1:"),
        "expected content-addressed draft PR revision, got {}",
        save_res.revision
    );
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

    // 5. `Dispatcher::let_go_of_the_runs` interrupts & closes in-flight live sessions, freezes
    //    active runs (preventing durable NodeFailed/SessionLost/RunStopped/TurnFinished writes
    //    even when the provider emits `TurnEnded(Interrupted)`). `tear_down` then ends the
    //    Compose stacks.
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
    disp.let_go_of_the_runs().await;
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
        "a daemon that stops must interrupt live provider sessions"
    );
    assert!(
        closed.load(Ordering::SeqCst),
        "a daemon that stops must close live provider sessions"
    );
    disp.tear_down().await;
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

    // 5b. Durable pushed-SHA sidecar survives engine restart even before `PullRequestOpened` is
    //     appended; event-log fallback respects `BranchRebound`; and `is_commit_authored_by_run`
    //     accepts run-recorded commits while rejecting `base_sha` and foreign commits.
    let lease_person = tmp.path().join("lease-person");
    let lease_repo = tmp.path().join("lease-repo");
    std::fs::create_dir_all(&lease_person).unwrap();
    std::fs::create_dir_all(&lease_repo).unwrap();
    init_git_repo(&lease_repo, true);
    let restart_data = tmp.path().join("restart-lease-data");
    let lease_eng_1 = Engine::open(
        lease_repo.clone(),
        lease_person.clone(),
        restart_data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let base_sha = "0000000000000000000000000000000000000000";
    let authored_sha = "1111111111111111111111111111111111111111";
    let foreign_sha = "2222222222222222222222222222222222222222";
    let lease_run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB1").unwrap();
    let wf_digest = lease_eng_1
        .blobs()
        .put(minimal_workflow_yaml().as_bytes(), 64 * 1024)
        .unwrap();
    let store = lease_eng_1.store_arc();
    store
        .append(&Event {
            run: lease_run_id.clone(),
            seq: Seq::FIRST,
            at: Timestamp::from_millis(1_750_000_000_000),
            actor: Actor::person("dev", Surface::Cli),
            body: EventBody::RunCreated {
                target: None,
                project: ProjectId::from_origin("default"),
                workflow: WorkflowName::parse("check").unwrap(),
                workflow_digest: wf_digest,
                config: Box::new(lease_eng_1.load_config().run),
                base_sha: base_sha.into(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: false,
                runner_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();
    let node_path = NodePath::parse("work").unwrap();
    store
        .append(&Event {
            run: lease_run_id.clone(),
            seq: Seq::new(2).unwrap(),
            at: Timestamp::from_millis(1_750_000_000_001),
            actor: Actor::engine(),
            body: EventBody::BranchBound {
                branch_name: "yunta/branch-a".into(),
                remote: "origin".into(),
            },
        })
        .unwrap();
    store
        .append(&Event {
            run: lease_run_id.clone(),
            seq: Seq::new(3).unwrap(),
            at: Timestamp::from_millis(1_750_000_000_002),
            actor: Actor::engine(),
            body: EventBody::DeliveryJudged {
                step: StepId::derive(&node_path, 1, None, StepKind::Judge, 1),
                commit: base_sha.into(),
                delivery_point: "base-check".into(),
                results: Vec::new(),
                includes_enclosing_invariants: true,
            },
        })
        .unwrap();
    store
        .append(&Event {
            run: lease_run_id.clone(),
            seq: Seq::new(4).unwrap(),
            at: Timestamp::from_millis(1_750_000_000_002),
            actor: Actor::engine(),
            body: EventBody::CommitRecorded {
                sha: authored_sha.into(),
                node: node_path.clone(),
                task: None,
                step: StepId::derive(&node_path, 1, None, StepKind::Commit, 1),
            },
        })
        .unwrap();
    // Sidecar persists across engine restart BEFORE any `PullRequestOpened` event exists.
    lease_eng_1.record_run_pushed_sha(&lease_run_id, "yunta/branch-a", authored_sha);
    drop(lease_eng_1);

    let lease_eng_2 = Engine::open(
        lease_repo.clone(),
        lease_person.clone(),
        restart_data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    assert_eq!(
        lease_eng_2
            .last_pushed_sha_for_run(&lease_run_id, "yunta/branch-a")
            .as_deref(),
        Some(authored_sha),
        "pushed SHA sidecar must survive daemon restart even when no PullRequestOpened event exists"
    );
    assert!(
        lease_eng_2.is_commit_authored_by_run(&lease_run_id, authored_sha),
        "run-recorded CommitRecorded SHA must be recognized as authored by this run"
    );
    assert!(
        !lease_eng_2.is_commit_authored_by_run(&lease_run_id, base_sha),
        "RunCreated.base_sha must NOT count as a commit authored by this run"
    );
    assert!(
        !lease_eng_2.is_commit_authored_by_run(&lease_run_id, foreign_sha),
        "foreign reviewer commit SHA must NEVER satisfy run-authored crash recovery"
    );

    // Event-log fallback without sidecar: resolves on matching bound branch before `BranchRebound`,
    // and returns `None` once `BranchRebound` switches the run to a new branch.
    let sidecar_file = restart_data
        .join("runs")
        .join(lease_run_id.as_str())
        .join("pushed-refs.json");
    std::fs::remove_file(&sidecar_file).unwrap();
    let store2 = lease_eng_2.store_arc();
    store2
        .append(&Event {
            run: lease_run_id.clone(),
            seq: Seq::new(5).unwrap(),
            at: Timestamp::from_millis(1_750_000_000_003),
            actor: Actor::engine(),
            body: EventBody::PullRequestOpened {
                number: 1,
                url: "https://example.invalid/pr/1".into(),
                receipt: Digest::of_bytes(b"receipt"),
                head_branch: "yunta/fix".into(),
                base_branch: "main".into(),
            },
        })
        .unwrap();
    drop(lease_eng_2);

    let lease_eng_3 = Engine::open(
        lease_repo.clone(),
        lease_person.clone(),
        restart_data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    assert_eq!(
        lease_eng_3
            .last_pushed_sha_for_run(&lease_run_id, "yunta/branch-a")
            .as_deref(),
        Some(authored_sha),
        "event-log fallback without sidecar must recover last pushed SHA on the matching bound branch"
    );
    assert!(
        !sidecar_file.exists(),
        "reading last_pushed_sha_for_run from event-log fallback must not write sidecar files to disk"
    );
    // Rebind branch after `PullRequestOpened`: old branch SHA must NOT bleed over.
    lease_eng_3
        .store_arc()
        .append(&Event {
            run: lease_run_id.clone(),
            seq: Seq::new(6).unwrap(),
            at: Timestamp::from_millis(1_750_000_000_004),
            actor: Actor::engine(),
            body: EventBody::BranchRebound {
                old_branch: "yunta/branch-a".into(),
                new_branch: "yunta/branch-rebound".into(),
            },
        })
        .unwrap();
    drop(lease_eng_3);
    let lease_eng_4 = Engine::open(
        lease_repo,
        lease_person,
        restart_data,
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    assert_eq!(
        lease_eng_4.last_pushed_sha_for_run(&lease_run_id, "yunta/branch-rebound"),
        None,
        "event-log fallback must return None after BranchRebound instead of returning old branch SHA"
    );
    assert_eq!(
        lease_eng_4.last_pushed_sha_for_run(&lease_run_id, "yunta/branch-a"),
        None,
        "old branch name after BranchRebound must no longer match event-log fallback"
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
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let preflight: PreflightReport = unborn_engine
        .preflight(&RunRequest {
            workflow: "done".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(!preflight.ok());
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
    assert!(start_err.problem.contains("no commits yet"));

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
        "      - ~/Library/Caches/pip\n",
        "      - ~/Library/pnpm\n",
        "      - ~/.local/bin\n",
        "      - ~/.m2\n",
        "      - ~/.gradle\n",
        "      - ~/.rbenv\n",
    );
    let parsed_ok = parse_config(ok_yaml, ConfigScope::Project).unwrap();
    let resolved_ok = resolve_layers(&[parsed_ok]);
    assert_eq!(resolved_ok.host.read.allow.len(), 11);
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
            resolved_bad.host.read.allow.is_empty(),
            "project read.allow must strip credential file `{cred}` during layer resolution"
        );
    }
}

struct ToggleFailForge {
    inner: InMemoryForge,
    fail_open: AtomicBool,
}

impl ToggleFailForge {
    fn new(fail_open: bool) -> Self {
        Self {
            inner: InMemoryForge::new(),
            fail_open: AtomicBool::new(fail_open),
        }
    }

    fn set_fail_open(&self, fail: bool) {
        self.fail_open.store(fail, Ordering::SeqCst);
    }
}

impl ForgePort for ToggleFailForge {
    fn default_branch(&self) -> Result<String, ForgeError> {
        self.inner.default_branch()
    }

    fn sync_pr_branch(&self, number: u64, target_branch: &str) -> Result<String, ForgeError> {
        self.inner.sync_pr_branch(number, target_branch)
    }

    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, ForgeError> {
        self.inner
            .merge_pull_request_strict(number, expected_head_sha)
    }

    fn open_pull_request(
        &self,
        spec: &PullRequestSpec,
        head_sha: &str,
    ) -> Result<PullRequestRecord, ForgeError> {
        if self.fail_open.load(Ordering::SeqCst) {
            return Err(ForgeError::Transport(
                "simulated forge outage before PR open".into(),
            ));
        }
        self.inner.open_pull_request(spec, head_sha)
    }

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<PullRequestRecord, ForgeError> {
        self.inner
            .update_pull_request(number, title, body, head_sha)
    }

    fn get_pull_request(&self, number: u64) -> Result<PullRequestRecord, ForgeError> {
        self.inner.get_pull_request(number)
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        self.inner.post_comment(number, body)
    }

    fn publish_commit_check(&self, number: u64, spec: &CommitCheckSpec) -> Result<(), ForgeError> {
        self.inner.publish_commit_check(number, spec)
    }
}

struct CommitOnceControl {
    tree: std::path::PathBuf,
    policy: Arc<dyn yunta_providers::port::PolicyBroker>,
    tx: std::sync::Mutex<Option<mpsc::Sender<SessionEvent>>>,
}

impl SessionControl for CommitOnceControl {
    fn send(&self, _turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        let target = self.tree.join("change.txt");
        let _ = std::fs::write(&target, "authored by run\n");
        self.policy.on_file_written(&target);
        if let Some(tx) = self.tx.lock().ok().and_then(|g| g.clone()) {
            let _ = tx.try_send(SessionEvent::TurnEnded {
                turn_id: "turn-1".into(),
                stop_reason: ProviderStopReason::EndTurn,
                usage: None,
                response_text: "done".into(),
            });
        }
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        if let Ok(mut g) = self.tx.lock() {
            let _ = g.take();
        }
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        None
    }
}

struct CommitOnceProvider;

impl ProviderRuntime for CommitOnceProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(4);
            let control = Arc::new(CommitOnceControl {
                tree: spec.tree,
                policy: spec.policy,
                tx: std::sync::Mutex::new(Some(tx)),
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

#[tokio::test]
async fn pr_push_recovers_lease_before_pr_opened_and_refuses_foreign_tip() {
    let tmp = tempfile::TempDir::new().unwrap();
    let bare_remote = tmp.path().join("remote.git");
    let project = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&bare_remote).unwrap();
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git-scratch"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&bare_remote, &["init", "--bare"]).unwrap();
    git.run(&project, &["init", "-b", "main"]).unwrap();
    std::fs::write(project.join("README.md"), "base\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  worker:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/ship.yaml"),
        concat!(
            "version: 1\n",
            "description: Edit and open PR\n",
            "defaults:\n",
            "  on_failure: { \"*\": ask }\n",
            "nodes:\n",
            "  edit:\n",
            "    kind: agent\n",
            "    runner: worker\n",
            "    permissions: edit\n",
            "    scope: tree\n",
            "    prompt: Make a change\n",
            "  pr:\n",
            "    kind: pull_request\n",
            "    after: [edit]\n",
            "    title: Ship change\n",
        ),
    )
    .unwrap();
    git.commit_all(&project, "initial commit").unwrap();
    git.run(
        &project,
        &["remote", "add", "origin", bare_remote.to_str().unwrap()],
    )
    .unwrap();
    git.run(&project, &["push", "-u", "origin", "main"])
        .unwrap();

    let forge = Arc::new(ToggleFailForge::new(true));
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data.clone(),
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_provider_factory(Arc::new(|_| Box::new(CommitOnceProvider)));

    let run_tree_and_branch = |eng: &Engine, rid: &RunId| -> (std::path::PathBuf, String) {
        let events = eng.events_for_run(rid).unwrap();
        let branch = events
            .iter()
            .rev()
            .find_map(|ev| match &ev.body {
                EventBody::BranchRebound { new_branch, .. } => Some(new_branch.clone()),
                EventBody::BranchBound { branch_name, .. } => Some(branch_name.clone()),
                _ => None,
            })
            .expect("bound branch");
        let tree = events
            .iter()
            .rev()
            .find_map(|ev| match &ev.body {
                EventBody::TreeLeased { tree, .. } => Some(std::path::PathBuf::from(tree)),
                _ => None,
            })
            .expect("leased tree path");
        (tree, branch)
    };

    // Case 1: Push succeeds -> forge fails BEFORE `PullRequestOpened` -> worktree commit amended
    //         (non-fast-forward) -> retry succeeds via persisted `pushed-refs.json` lease.
    let run1 = engine
        .start_run(
            &RunRequest {
                workflow: "ship".into(),
                ..Default::default()
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run1.status, RunStatus::Waiting);
    let (tree1, branch1) = run_tree_and_branch(&engine, &run1.id);
    let pushed_c1 = git
        .rev_parse(&bare_remote, &format!("refs/heads/{branch1}"))
        .unwrap();
    assert_eq!(
        engine
            .last_pushed_sha_for_run(&run1.id, &branch1)
            .as_deref(),
        Some(pushed_c1.as_str()),
        "pushed SHA must be recorded before PullRequestOpened"
    );
    // Simulate an engine-recorded rollback + revised judged commit (`rewritten_c1`,
    // non-fast-forward vs `pushed_c1`), PLUS an unjudged extra manual commit sitting at worktree
    // `HEAD` (`unjudged_head`). Retry must push strictly the judged `rewritten_c1` using the
    // persisted `pushed_c1` lease — NEVER pushing the unjudged `unjudged_head`!
    std::fs::write(
        tree1.join("change.txt"),
        "engine-revised judged commit c1\n",
    )
    .unwrap();
    git.run(&tree1, &["add", "change.txt"]).unwrap();
    git.run(&tree1, &["commit", "--amend", "-m", "revised judged c1"])
        .unwrap();
    let rewritten_c1 = git.rev_parse(&tree1, "HEAD").unwrap();
    assert_ne!(rewritten_c1, pushed_c1);
    let edit_node = NodePath::parse("edit").unwrap();
    engine
        .store_arc()
        .append_next_batch(
            &run1.id,
            Timestamp::from_millis(1_750_000_001_000),
            vec![(
                Actor::engine(),
                EventBody::CommitRecorded {
                    sha: rewritten_c1.clone(),
                    node: edit_node.clone(),
                    task: None,
                    step: StepId::derive(&edit_node, 2, None, StepKind::Commit, 1),
                },
            )],
        )
        .unwrap();
    // Plant an unjudged manual commit on top of `rewritten_c1` in the worktree.
    std::fs::write(tree1.join("unjudged.txt"), "must not be pushed\n").unwrap();
    let unjudged_head = git
        .commit_all(&tree1, "unjudged manual commit")
        .unwrap()
        .unwrap();
    assert_ne!(unjudged_head, rewritten_c1);

    forge.set_fail_open(false);
    let open_dec1 = engine
        .fold_run_state(&run1.id)
        .unwrap()
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("failure decision after forge outage");
    let retried1 = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run1.id.clone(),
                decision_id: open_dec1,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(
        retried1.status,
        RunStatus::Finished,
        "retry before PullRequestOpened must recover lease from pushed-refs.json and finish"
    );
    assert_eq!(
        git.rev_parse(&bare_remote, &format!("refs/heads/{branch1}"))
            .unwrap(),
        rewritten_c1,
        "remote branch must hold strictly the judged commit, never the unjudged worktree HEAD"
    );
    assert_eq!(
        engine
            .last_pushed_sha_for_run(&run1.id, &branch1)
            .as_deref(),
        Some(rewritten_c1.as_str()),
        "pushed-refs.json must advance to the newly pushed judged commit SHA"
    );

    // Case 2: Simulated crash right between git push and sidecar persistence (`pushed-refs.json`
    //         deleted) -> `ls-remote` sees run-authored commit -> crash-recovery retries cleanly.
    forge.set_fail_open(true);
    let run2 = engine
        .start_run(
            &RunRequest {
                workflow: "ship".into(),
                ..Default::default()
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run2.status, RunStatus::Waiting);
    let (tree2, branch2) = run_tree_and_branch(&engine, &run2.id);
    let sidecar2 = data
        .join("runs")
        .join(run2.id.as_str())
        .join("pushed-refs.json");
    std::fs::remove_file(&sidecar2).unwrap();
    // Restart an engine instance over the same data_dir so in-memory cache is empty too.
    let engine_restarted = Arc::new(
        Engine::open(
            project.clone(),
            tmp.path().join("person"),
            data.clone(),
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine_restarted.set_provider_factory(Arc::new(|_| Box::new(CommitOnceProvider)));
    std::fs::write(
        tree2.join("change.txt"),
        "engine-revised commit after simulated sidecar crash\n",
    )
    .unwrap();
    git.run(&tree2, &["add", "change.txt"]).unwrap();
    git.run(&tree2, &["commit", "--amend", "-m", "revised judged c2"])
        .unwrap();
    let rewritten_c2 = git.rev_parse(&tree2, "HEAD").unwrap();
    engine_restarted
        .store_arc()
        .append_next_batch(
            &run2.id,
            Timestamp::from_millis(1_750_000_002_000),
            vec![(
                Actor::engine(),
                EventBody::CommitRecorded {
                    sha: rewritten_c2.clone(),
                    node: edit_node.clone(),
                    task: None,
                    step: StepId::derive(&edit_node, 2, None, StepKind::Commit, 1),
                },
            )],
        )
        .unwrap();
    forge.set_fail_open(false);
    let open_dec2 = engine_restarted
        .fold_run_state(&run2.id)
        .unwrap()
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("failure decision on run2");
    let retried2 = engine_restarted
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run2.id.clone(),
                decision_id: open_dec2,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(
        retried2.status,
        RunStatus::Finished,
        "crash-recovery retry must succeed when remote tip is an exact commit authored by this run"
    );
    assert_eq!(
        git.rev_parse(&bare_remote, &format!("refs/heads/{branch2}"))
            .unwrap(),
        rewritten_c2
    );
    assert_eq!(
        engine_restarted
            .last_pushed_sha_for_run(&run2.id, &branch2)
            .as_deref(),
        Some(rewritten_c2.as_str())
    );

    // Case 3: Foreign reviewer commit pushed to remote branch -> retry MUST FAIL CLOSED and
    //         never overwrite the reviewer's commit.
    forge.set_fail_open(true);
    let run3 = engine_restarted
        .start_run(
            &RunRequest {
                workflow: "ship".into(),
                ..Default::default()
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(run3.status, RunStatus::Waiting);
    let (tree3, branch3) = run_tree_and_branch(&engine_restarted, &run3.id);

    // Reviewer clones remote branch and pushes a foreign commit on top.
    let reviewer_clone = tmp.path().join("reviewer-clone");
    git.run(
        tmp.path(),
        &[
            "clone",
            bare_remote.to_str().unwrap(),
            reviewer_clone.to_str().unwrap(),
        ],
    )
    .unwrap();
    git.run(&reviewer_clone, &["checkout", &branch3]).unwrap();
    std::fs::write(reviewer_clone.join("reviewer.txt"), "do not overwrite me\n").unwrap();
    let foreign_sha = git
        .commit_all(&reviewer_clone, "reviewer commit")
        .unwrap()
        .unwrap();
    git.run(&reviewer_clone, &["push", "origin", &branch3])
        .unwrap();

    // Record a revised judged commit on run3 and retry: BOTH pinned lease AND ls-remote check must refuse.
    std::fs::write(tree3.join("change.txt"), "rewritten local commit\n").unwrap();
    git.run(&tree3, &["add", "change.txt"]).unwrap();
    git.run(&tree3, &["commit", "--amend", "-m", "revised judged c3"])
        .unwrap();
    let rewritten_c3 = git.rev_parse(&tree3, "HEAD").unwrap();
    engine_restarted
        .store_arc()
        .append_next_batch(
            &run3.id,
            Timestamp::from_millis(1_750_000_003_000),
            vec![(
                Actor::engine(),
                EventBody::CommitRecorded {
                    sha: rewritten_c3,
                    node: edit_node.clone(),
                    task: None,
                    step: StepId::derive(&edit_node, 2, None, StepKind::Commit, 1),
                },
            )],
        )
        .unwrap();
    forge.set_fail_open(false);
    let open_dec3 = engine_restarted
        .fold_run_state(&run3.id)
        .unwrap()
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("failure decision on run3");
    let retried3 = engine_restarted
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run3.id.clone(),
                decision_id: open_dec3,
                option: OptionId::parse("retry").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
            Actor::person("dev", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(
        retried3.status,
        RunStatus::Waiting,
        "push against foreign reviewer commit must fail closed into a decision, not overwrite"
    );
    assert_eq!(
        git.rev_parse(&bare_remote, &format!("refs/heads/{branch3}"))
            .unwrap(),
        foreign_sha,
        "foreign reviewer commit on remote branch must remain untouched"
    );
}
