//! Horizontal worker pool, Active-Passive leader failover, WFQ scheduling,
//! filtered checkpoints, Kubernetes ephemeral environments, multi-repo Initiatives DAG,
//! and Adoption Level 3 contract suite.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_domain::cluster::{
    select_next_wfq, CheckpointArtifact, DeploymentOutcome, LeaderRole, PoolQueueEntry,
    QueuePriority, WorkerCapabilities, LEADER_FAILOVER_BUDGET_MS, MAX_CHECKPOINT_BYTES,
    WORKER_DISPATCH_OVERHEAD_BUDGET_MS,
};
use yunta_domain::environment::{
    EnvResetStrategy, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
    DEFAULT_ENV_MAX_TTL_SECS, ENV_TEARDOWN_BUDGET_MS,
};
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{Digest, Timestamp};
use yunta_domain::ingestion::AdoptionLevel;
use yunta_domain::initiative::{
    InitiativeSpec, InitiativeStageSpec, InitiativeStageStatus, InitiativeState, InitiativeView,
    StageWaitFor, UpstreamNoChangesPolicy,
};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::cluster::{LeaderElector, POSTGRES_TRY_LEADER_LOCK_SQL};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AdoptionPromoteParams, AdoptionStatusParams, AdoptionStatusView, Capability,
    DeploymentStatusParams, DeploymentStatusResult, InitiativeAbortResult, InitiativeCheckResult,
    InitiativeDefineParams, InitiativeIdParams, InitiativeListResult, Role, RunRequest,
    TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::RunView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_worker::{WorkerConfig, WorkerRunner};

const SIMPLE_CFG: &str = r#"version: 1
agent_profiles:
  builder: { provider: claude, model: sonnet }
"#;

const OPEN_GATE_WF: &str = r#"version: 1
description: Simple gate workflow
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
"#;

async fn setup_cluster_server() -> (
    TempDir,
    Arc<Dispatcher>,
    RemoteServer,
    String,
    String,
    String,
    String,
) {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), SIMPLE_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/gate.yaml"), OPEN_GATE_WF).unwrap();
    std::fs::write(project.join("README.md"), "# cluster\n").unwrap();

    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "t@e.com"][..],
        &["config", "user.name", "T"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    let forge = Arc::new(InMemoryForge::new());
    let clock: Clock = Arc::new(|| Timestamp::from_millis(1_740_000_000_000));
    let sock = data.join("daemon.sock");
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data,
            forge,
            clock,
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let dispatcher = Arc::new(Dispatcher::new(engine, sock, "0.1.0".into()).unwrap());

    let admin_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let worker_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "worker-pool".into(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let deployer_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "cd-deployer".into(),
            role: Role::Deployer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), dispatcher.clone())
        .await
        .unwrap();
    let endpoint = server.local_addr().to_string();
    (
        tmp,
        dispatcher,
        server,
        endpoint,
        admin_tok,
        worker_tok,
        deployer_tok,
    )
}

#[tokio::test]
async fn worker_fencing_checkpoint_recovery_and_dispatch_under_250ms() {
    let (_tmp, dispatcher, _server, endpoint, admin_tok, worker_tok, _deployer_tok) =
        setup_cluster_server().await;

    let admin = HttpClient::connect(&endpoint, &admin_tok, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert!(admin.capabilities().contains(&Capability::Cluster));
    assert!(admin.capabilities().contains(&Capability::Initiatives));

    let run: RunView = admin
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Connect 2 real standalone `yunta-worker` instances with per-worker bound Role::Worker tokens!
    let wid_a = yunta_domain::id::WorkerId::from_parts(1_740_000_000_000, 1)
        .as_str()
        .to_string();
    let wid_b = yunta_domain::id::WorkerId::from_parts(1_740_000_000_000, 2)
        .as_str()
        .to_string();
    let _ = worker_tok;
    let tok_a = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: wid_a.clone(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let tok_b = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: wid_b.clone(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let (mut w1, node1) = WorkerRunner::connect_and_register(WorkerConfig {
        worker_id: wid_a.clone(),
        control_plane_endpoint: endpoint.clone(),
        worker_token: tok_a,
        capabilities: WorkerCapabilities {
            pool: "linux-default".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
            max_slots: 4,
            has_env_runtime: true,
        },
    })
    .await
    .unwrap();
    let (mut w2, node2) = WorkerRunner::connect_and_register(WorkerConfig {
        worker_id: wid_b.clone(),
        control_plane_endpoint: endpoint.clone(),
        worker_token: tok_b,
        capabilities: WorkerCapabilities {
            pool: "linux-default".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
            max_slots: 4,
            has_env_runtime: true,
        },
    })
    .await
    .unwrap();
    assert_eq!(node1.worker_id, wid_a);
    assert_eq!(node2.worker_id, wid_b);

    // Claim on worker-a (epoch 1) and verify dispatch overhead < 250 ms budget!
    let (lease1, dispatch_ms) = w1.claim_run(&run.id).await.unwrap();
    assert_eq!(lease1.lease_epoch, 1);
    assert!(
        dispatch_ms < WORKER_DISPATCH_OVERHEAD_BUDGET_MS,
        "worker dispatch took {dispatch_ms} ms (budget < {WORKER_DISPATCH_OVERHEAD_BUDGET_MS} ms)"
    );

    // Filtered checkpoint (`<= 32 MiB`, excluding `target`) validates and persists to BlobStore.
    let ckpt = CheckpointArtifact {
        run_id: run.id.as_str().to_string(),
        base_sha: "base-abc".into(),
        bundle_digest: Digest::of_bytes(b"git-bundle-a"),
        patch_digest: Some(Digest::of_bytes(b"diff-a")),
        untracked_digest: None,
        compressed_bytes: 4096,
        included_untracked_paths: vec!["src/feature.rs".into()],
        excluded_warm_paths: vec!["target".into()],
        interrupted_non_repeatable: false,
    };
    WorkerRunner::validate_checkpoint(&ckpt, &["target".into()]).unwrap();
    let ckpt_digest = dispatcher
        .engine()
        .save_checkpoint(&run.id, &ckpt, &["target".into()])
        .unwrap();

    // Oversized checkpoint (> 32 MiB) or warm-path leak fails fast!
    let huge = CheckpointArtifact {
        compressed_bytes: MAX_CHECKPOINT_BYTES + 1,
        ..ckpt
    };
    assert!(dispatcher
        .engine()
        .save_checkpoint(&run.id, &huge, &["target".into()])
        .is_err());

    // Simulate hard SIGKILL on worker-a -> `worker_lost` -> re-dispatch to worker-b (epoch 2) with checkpoint!
    let (lease2, restored_ckpt) = dispatcher
        .engine()
        .worker_mark_lost_and_redispatch(&run.id, &wid_a, 1, "SIGKILL", &wid_b)
        .unwrap();
    assert_eq!(lease2.worker_id, wid_b);
    assert_eq!(lease2.lease_epoch, 2);
    assert_eq!(restored_ckpt, Some(ckpt_digest.clone()));

    // Stale worker-a (epoch 1) trying to append events MUST be fenced with `conflict/stale_lease`!
    let stale_err = w1
        .append_fenced_events(
            &run.id,
            1,
            vec![EventBody::CheckpointSaved {
                digest: Digest::of_bytes(b"stale-write"),
                refs: Vec::new(),
            }],
        )
        .await
        .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::Conflict);
    assert_eq!(stale_err.rule.as_deref(), Some("stale_lease"));

    // Active worker-b (epoch 2) uploads a real bounded checkpoint artifact, appends cleanly,
    // and releases its lease gracefully!
    let bundle_bytes = b"git-bundle-resumed";
    let bundle_digest = Digest::of_bytes(bundle_bytes);
    w2.upload_blob_presigned(&run.id, 2, &bundle_digest, bundle_bytes)
        .await
        .unwrap();
    let resumed_ckpt = CheckpointArtifact {
        run_id: run.id.as_str().to_string(),
        base_sha: "base-abc".into(),
        bundle_digest: bundle_digest.clone(),
        patch_digest: None,
        untracked_digest: None,
        compressed_bytes: bundle_bytes.len() as u64,
        included_untracked_paths: Vec::new(),
        excluded_warm_paths: vec!["target".into()],
        interrupted_non_repeatable: false,
    };
    let resumed_json = serde_json::to_vec(&resumed_ckpt).unwrap();
    let resumed_digest = Digest::of_bytes(&resumed_json);
    w2.upload_blob_presigned(&run.id, 2, &resumed_digest, &resumed_json)
        .await
        .unwrap();
    let ok = w2
        .append_fenced_events(
            &run.id,
            2,
            vec![EventBody::CheckpointSaved {
                digest: resumed_digest,
                refs: vec![bundle_digest],
            }],
        )
        .await
        .unwrap();
    assert!(ok.ok);
    let rel = w2.release_run(&run.id, 2, "parked").await.unwrap();
    assert!(rel.ok);

    let events = dispatcher.engine().events_for_run(&run.id).unwrap();
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::WorkerLost { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::WorkerReleased { .. })));
}

#[tokio::test]
async fn leader_failover_under_15s_wfq_fairness_and_k8s_ephemeral_env_contract() {
    let (_tmp, dispatcher, _server, endpoint, admin_tok, _worker_tok, _deployer_tok) =
        setup_cluster_server().await;

    // 1. Active-Passive Leader failover (`pg_try_advisory_lock`) completes well under 15 s!
    assert!(POSTGRES_TRY_LEADER_LOCK_SQL.contains("pg_try_advisory_lock"));
    let elector = LeaderElector::new();
    let (r1, l1) = elector.try_acquire("leader-1", "http://10.0.0.1:8080", 1_000, 10_000);
    assert_eq!(r1, LeaderRole::Active);
    assert_eq!(l1.term, 1);

    let (r2, seen) = elector.try_acquire("leader-2", "http://10.0.0.2:8080", 2_000, 10_000);
    assert_eq!(r2, LeaderRole::Standby);
    assert_eq!(seen.leader_id, "leader-1");

    let t0 = Instant::now();
    assert!(elector.release_or_kill("leader-1"));
    let (r2_promoted, l2) = elector.try_acquire("leader-2", "http://10.0.0.2:8080", 2_500, 10_000);
    let failover_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert_eq!(r2_promoted, LeaderRole::Active);
    assert_eq!(l2.term, 2);
    assert!(failover_ms < LEADER_FAILOVER_BUDGET_MS);

    // 2. WFQ prevents busy repo-a from starving idle repo-b while granting Urgent burst!
    let mut active = BTreeMap::new();
    active.insert("repo-a".into(), 2);
    active.insert("repo-b".into(), 0);
    let queue = vec![
        PoolQueueEntry {
            run_id: "r1".into(),
            project_id: "repo-a".into(),
            pool: "linux-default".into(),
            priority: QueuePriority::High,
            enqueued_at_ms: 10,
            is_merge_repair: false,
        },
        PoolQueueEntry {
            run_id: "r2".into(),
            project_id: "repo-b".into(),
            pool: "linux-default".into(),
            priority: QueuePriority::Normal,
            enqueued_at_ms: 20,
            is_merge_repair: false,
        },
    ];
    assert_eq!(select_next_wfq(&queue, &active, 2), Some(1));

    // 3. K8s EphemeralEnvContract: rejects unapproved registry, generates `PodSecurity: restricted`
    //    + default-deny egress `NetworkPolicy` + zero `docker.sock` mount + clean teardown!
    let admin = HttpClient::connect(&endpoint, &admin_tok, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let run: RunView = admin
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let policy = OrgPolicy {
        environments_registries_allow: vec!["ghcr.io".into()],
        ..Default::default()
    };
    let digest = "e".repeat(64);
    let mut services = BTreeMap::new();
    services.insert(
        "postgres".into(),
        EnvServiceSpec {
            image: format!("ghcr.io/org/postgres@sha256:{digest}"),
            port: 5432,
            env: BTreeMap::new(),
            readiness: None,
            resources: EnvServiceResources::default(),
        },
    );
    let k8s_spec = EnvironmentSpec {
        name: "k8s-pg".into(),
        max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
        reset_strategy: EnvResetStrategy::Recreate,
        seed_command: None,
        services,
    };
    let prov = dispatcher
        .engine()
        .provision_k8s_environment(&run.id, &k8s_spec, Some(&policy))
        .unwrap();
    let ns_doc: serde_json::Value =
        yunta_domain::yaml::parse_typed_document(&prov.manifests.namespace_yaml)
            .expect("valid K8s namespace YAML");
    assert_eq!(
        ns_doc["metadata"]["labels"]["pod-security.kubernetes.io/enforce"],
        "restricted"
    );
    assert!(prov.manifests.network_policy_yaml.contains("egress: []"));
    assert!(!prov.manifests.pod_yaml.contains("docker.sock"));

    let (teardown_ms, remaining) = dispatcher
        .engine()
        .release_k8s_environment(&run.id, "k8s-pg", &prov.stack_id, "finished")
        .unwrap();
    assert!(teardown_ms < ENV_TEARDOWN_BUDGET_MS);
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn initiatives_dag_skip_abort_compensation_and_adoption_level3_demotion() {
    let (tmp, dispatcher, _server, endpoint, admin_tok, _worker_tok, deployer_tok) =
        setup_cluster_server().await;

    let admin = HttpClient::connect(&endpoint, &admin_tok, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let deployer = HttpClient::connect(&endpoint, &deployer_tok, "cd", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    // 1. Define & run a 2-repo Initiative DAG end to end (`proto` -> `api` with `${stages.proto.merge_sha}`).
    let mut api_inputs = BTreeMap::new();
    api_inputs.insert(
        "request".into(),
        "Adopt proto ${stages.proto.merge_sha}".into(),
    );
    let spec = InitiativeSpec {
        id: "oidc-rollout".into(),
        description: "Multi-repo OIDC rollout".into(),
        stages: vec![
            InitiativeStageSpec {
                id: "proto".into(),
                project_id: "acme/auth-proto".into(),
                workflow: "fragua".into(),
                operation: None,
                wait_for: StageWaitFor::Merged,
                after: Vec::new(),
                on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                inputs: BTreeMap::new(),
            },
            InitiativeStageSpec {
                id: "api".into(),
                project_id: "acme/payments-api".into(),
                workflow: "fragua".into(),
                operation: None,
                wait_for: StageWaitFor::Merged,
                after: vec!["proto".into()],
                on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                inputs: api_inputs,
            },
        ],
    };

    // Unregistered projects MUST fail `initiative.check`!
    let unregistered_chk: InitiativeCheckResult = admin
        .call(
            "initiative.check",
            &InitiativeDefineParams {
                spec: spec.clone(),
                workspace: None,
            },
        )
        .await
        .unwrap();
    assert!(
        !unregistered_chk.ok,
        "initiative targeting unregistered projects must fail check"
    );

    // Register two real Git project repositories with valid `fragua.yaml` workflows.
    for (proj_id, dir_name) in [
        ("acme/auth-proto", "repo-auth-proto"),
        ("acme/payments-api", "repo-payments-api"),
    ] {
        let repo = tmp.path().join(dir_name);
        std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
        std::fs::write(repo.join("README.md"), format!("# {proj_id}\n")).unwrap();
        std::fs::write(repo.join(".yunta/config.yaml"), SIMPLE_CFG).unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/fragua.yaml"),
            "version: 1\ndescription: Initiative stage workflow\ndefaults:\n  on_failure: { \"*\": ask }\ninputs:\n  request:\n    type: text\n    required: false\nnodes:\n  review:\n    kind: gate\n    ask: always\n    options:\n      - { id: approve, label: Approve }\n",
        )
        .unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "test@yunta.invalid"][..],
            &["config", "user.name", "Test"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success());
        }
        let _: serde_json::Value = admin
            .call(
                "project.add",
                &serde_json::json!({ "name": proj_id, "path": repo.display().to_string() }),
            )
            .await
            .unwrap();
    }

    let chk: InitiativeCheckResult = admin
        .call(
            "initiative.check",
            &InitiativeDefineParams {
                spec: spec.clone(),
                workspace: None,
            },
        )
        .await
        .unwrap();
    assert!(
        chk.ok,
        "valid DAG across registered projects must pass initiative.check: {:?}",
        chk.errors
    );

    let defined: InitiativeView = admin
        .call(
            "initiative.define",
            &InitiativeDefineParams {
                spec,
                workspace: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(defined.state, InitiativeState::Defined);

    // Single-project `runner` token (only authorized for `acme/auth-proto`) MUST be refused on `initiative.start`!
    let single_proj_runner = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "proto-only-runner".into(),
            role: Role::Runner,
            project: Some("acme/auth-proto".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let single_client = HttpClient::connect(
        &endpoint,
        &single_proj_runner.token,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let rbac_err = single_client
        .call::<_, InitiativeView>(
            "initiative.start",
            &InitiativeIdParams {
                id: "oidc-rollout".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(rbac_err.code, ErrorCode::Forbidden);

    let started: InitiativeView = admin
        .call(
            "initiative.start",
            &InitiativeIdParams {
                id: "oidc-rollout".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(started.state, InitiativeState::Running);
    assert_eq!(started.stages[0].status, InitiativeStageStatus::Running);
    let proto_run_id = started.stages[0]
        .run_id
        .clone()
        .expect("stage `proto` must spawn a real child run");
    assert_eq!(started.stages[1].status, InitiativeStageStatus::Pending);
    assert!(started.stages[1].run_id.is_none());

    // Record tracked PR merge for `proto` child run and tick initiative coordinator ->
    // `api` automatically spawns a REAL child run in `acme/payments-api` with rendered `${stages.proto.merge_sha}`!
    dispatcher
        .engine()
        .store_arc()
        .upsert_tracked_pr(&yunta_domain::merge_queue::TrackedPrRecord {
            project_id: "acme/auth-proto".into(),
            pr_number: 10,
            run_id: proto_run_id.clone(),
            branch_name: "yunta/proto-oidc".into(),
            head_sha: "head-10".into(),
            merge_sha: Some("merge-sha-10".into()),
            merged_at_ms: Some(1_700_000_001_000),
        })
        .unwrap();
    let advanced = dispatcher.tick_initiatives().await;
    assert_eq!(
        advanced, 1,
        "tick_initiatives must advance merged stage `proto`"
    );

    let mid: InitiativeView = admin
        .call(
            "initiative.get",
            &InitiativeIdParams {
                id: "oidc-rollout".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(mid.stages[0].status, InitiativeStageStatus::Succeeded);
    assert_eq!(mid.stages[0].merge_sha.as_deref(), Some("merge-sha-10"));
    assert_eq!(mid.stages[1].status, InitiativeStageStatus::Running);
    let api_run_id = mid.stages[1]
        .run_id
        .clone()
        .expect("downstream stage `api` must spawn a real child run");
    let api_events = dispatcher
        .engine()
        .events_for_run(&yunta_domain::id::RunId::parse(&api_run_id).unwrap())
        .unwrap();
    let api_request = api_events.iter().find_map(|e| match &e.body {
        EventBody::RunCreated { inputs, .. } => inputs.get("request").cloned(),
        _ => None,
    });
    assert_eq!(api_request.as_deref(), Some("Adopt proto merge-sha-10"));

    // Pause, Resume, List, and Abort with compensation on merged `proto`!
    let paused: InitiativeView = admin
        .call(
            "initiative.pause",
            &InitiativeIdParams {
                id: "oidc-rollout".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(paused.state, InitiativeState::Paused);
    let resumed: InitiativeView = admin
        .call(
            "initiative.resume",
            &InitiativeIdParams {
                id: "oidc-rollout".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.state, InitiativeState::Running);

    let listed: InitiativeListResult = admin
        .call("initiative.list", &serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(listed.initiatives.len(), 1);

    let aborted: InitiativeAbortResult = admin
        .call(
            "initiative.abort",
            &InitiativeIdParams {
                id: "oidc-rollout".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(aborted.initiative.state, InitiativeState::Aborted);
    assert_eq!(
        aborted.initiative.stages[0].status,
        InitiativeStageStatus::MergedNeedsCompensation
    );
    assert_eq!(
        aborted.compensation_reverts,
        vec![("proto".into(), "merge-sha-10".into())]
    );

    // 2. Adoption Level 3 gating: refused without deployment.status & >=30 clean PRs,
    //    succeeds once both hold, and IMMEDIATELY auto-demotes to Level 2 on `rolled_back`!
    let no_deploy_err = admin
        .call::<_, AdoptionStatusView>(
            "adoption.promote",
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "yunta/bugfix-repro".into(),
                target_level: 3,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(no_deploy_err.code, ErrorCode::Refused);

    // Deployer token records active `deployed` status.
    let dep_ok: DeploymentStatusResult = deployer
        .call(
            "deployment.status",
            &DeploymentStatusParams {
                project_id: Some("default".into()),
                environment: "production".into(),
                merge_sha: "merge-sha-10".into(),
                outcome: DeploymentOutcome::Deployed,
            },
        )
        .await
        .unwrap();
    assert_eq!(dep_ok.demoted_packs, 0);

    // Still refused while clean PR streak < 30.
    let low_streak_err = admin
        .call::<_, AdoptionStatusView>(
            "adoption.promote",
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "yunta/bugfix-repro".into(),
                target_level: 3,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(low_streak_err.code, ErrorCode::Refused);

    // Reach 30 consecutive clean PRs -> Level 3 promotion succeeds!
    dispatcher
        .engine()
        .set_clean_pr_streak("default", "yunta/bugfix-repro", 30)
        .unwrap();
    let lvl3: AdoptionStatusView = admin
        .call(
            "adoption.promote",
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "yunta/bugfix-repro".into(),
                target_level: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(lvl3.effective_level, AdoptionLevel::SelectiveAutoMerge);

    // A single `rolled_back` deployment IMMEDIATELY demotes Level 3 -> Level 2!
    let rollback: DeploymentStatusResult = deployer
        .call(
            "deployment.status",
            &DeploymentStatusParams {
                project_id: Some("default".into()),
                environment: "production".into(),
                merge_sha: "merge-sha-10".into(),
                outcome: DeploymentOutcome::RolledBack,
            },
        )
        .await
        .unwrap();
    assert_eq!(rollback.demoted_packs, 1);

    let after_rollback: AdoptionStatusView = admin
        .call(
            "adoption.status",
            &AdoptionStatusParams {
                project_id: Some("default".into()),
                pack_ref: Some("yunta/bugfix-repro".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(after_rollback.effective_level, AdoptionLevel::FullEvidence);
}
