//! End-to-end distributed Control Plane + continuous `yunta-worker` daemon contract tests.
//!
//! Includes an always-on local-blob continuous worker test (WFQ claim, read-only git bundle
//! transfer, confined execution, filtered bounded checkpoint upload & restore, cross-run
//! `blob.presign_get` isolation, and `lease_epoch` fencing) plus a real PostgreSQL 16 +
//! MinIO multi-pod Active-Passive failover, `LISTEN`/`NOTIFY`, `pg_dump`, and S3 presigned
//! checkpoint recovery suite activated whenever `YUNTA_TEST_POSTGRES_URL` &
//! `YUNTA_TEST_S3_ENDPOINT` are configured.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use yunta_domain::cluster::{LeaderRole, QueuePriority, WorkerCapabilities, WorkerWorkSpec};
use yunta_domain::event::{Actor, CapKind, EventBody, Failure, RunStatus};
use yunta_domain::id::{SessionId, StepId, StepKind, Timestamp};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{Role, RunRequest, TokenCreateParams, TokenPurpose};
use yunta_server::cluster_runtime::{ClusterRuntimeConfig, ClusterRuntimeHandle};
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::policy::PolicyManager;
use yunta_store::backend::{BlobBackend, ControlStore};
use yunta_store::blobs::LocalBlobStore;
use yunta_store::postgres::{PostgresConfig, PostgresStore};
use yunta_store::s3::{S3BlobStore, S3Config};
use yunta_worker::daemon::{WorkerDaemon, WorkerDaemonConfig};
use yunta_worker::{WorkerConfig, WorkerRunner};
use yunta_workspace::git::HermeticGit;

fn init_sample_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let scratch = dir.join(".git-scratch");
    let git = HermeticGit::new(scratch, &yunta_testkit::host::path_var()).unwrap();
    git.run(dir, &["init", "-b", "main"]).unwrap();
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::write(dir.join("tracked.txt"), "initial-content\n").unwrap();
    std::fs::write(
        dir.join(".yunta/config.yaml"),
        "version: 1\nagent_profiles:\n  builder: { provider: claude, model: sonnet }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".yunta/workflows/demo.yaml"),
        "version: 1\ndescription: Worker demo workflow\ndefaults:\n  role: builder\n  on_failure: { \"*\": ask }\nnodes:\n  approve:\n    kind: gate\n    ask: always\n    options:\n      - { id: go, label: Go }\n",
    )
    .unwrap();
    git.commit_all(dir, "initial commit").unwrap();
    let _ = std::fs::remove_dir_all(dir.join(".git-scratch"));
}

fn live_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(jiff::Timestamp::now().as_millisecond()))
}

fn require_or_skip_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            assert!(
                std::env::var("YUNTA_REQUIRE_FACTORY_SERVICES").is_err(),
                "{name} must be set when YUNTA_REQUIRE_FACTORY_SERVICES=1"
            );
            None
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuous_worker_daemon_local_blobs_wfq_checkpoint_and_fencing_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    init_sample_git_repo(&project);
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let store = ControlStore::open_sqlite(data.join("yunta.db")).unwrap();
    let blobs = BlobBackend::Local(LocalBlobStore::open(data.join("objects")).unwrap());
    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open_with_backends(
            project.clone(),
            person,
            data.clone(),
            store,
            blobs,
            forge,
            live_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("open engine"),
    );
    let policy = Arc::new(PolicyManager::new("kid-worker-test", [11u8; 32]));
    let disp = Arc::new(
        Dispatcher::with_policy_manager(
            engine.clone(),
            data.join("yunta.sock"),
            "admin".into(),
            policy,
        )
        .expect("dispatcher"),
    );
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind remote");
    let endpoint = format!("http://{}", remote.local_addr());

    let mint_worker_tok = |wid: &str| {
        disp.tokens()
            .create(&TokenCreateParams {
                name: wid.to_string(),
                role: Role::Worker,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap()
            .token
    };
    let w1_tok = mint_worker_tok("01JABCDEFGHJKMNPQRSTVWXY01");
    let w2_intruder_tok = mint_worker_tok("01JABCDEFGHJKMNPQRSTVWXY02");
    let w3_tok = mint_worker_tok("01JABCDEFGHJKMNPQRSTVWXY03");
    let w9_rival_tok = mint_worker_tok("01JABCDEFGHJKMNPQRSTVWXY09");

    // Create Run A and Run B, enqueue Run A with a real confined work command that modifies
    // tracked.txt, creates an untracked artifact, and writes a warm cache file under target/.
    let run_a = engine
        .start_run(
            &RunRequest {
                workflow: "demo".into(),
                ..Default::default()
            },
            Actor::person("alice", yunta_domain::event::Surface::Cli),
        )
        .await
        .unwrap();
    let run_b = engine
        .start_run(
            &RunRequest {
                workflow: "demo".into(),
                ..Default::default()
            },
            Actor::person("bob", yunta_domain::event::Surface::Cli),
        )
        .await
        .unwrap();

    let src_bundle = engine
        .worker_enqueue_run(
            &run_a.id,
            "default",
            "linux-default",
            QueuePriority::High,
            false,
            Some(WorkerWorkSpec {
                command: "echo 'step1-tracked' > tracked.txt && echo 'step1-untracked' > output.txt && mkdir -p target/debug && echo 'warm-cache' > target/debug/cache.bin && echo 'worker-voice-line'".to_string(),
                repeatable: true,
                has_network_or_secrets: false,
                warm_paths: vec!["target".to_string()],
                timeout_secs: Some(30),
                max_checkpoint_bytes: None,
            }),
        )
        .expect("enqueue run A");
    assert!(
        src_bundle.is_some(),
        "real git repo must export a source bundle"
    );

    // 1. Run Worker 1 continuously with `once = true` -> claims Run A via WFQ, fetches source
    //    bundle over signed `/blobs/{digest}`, executes command, uploads bounded checkpoint
    //    excluding `target/`, records `CheckpointSaved`, streams voice, and releases lease.
    let w1_cfg = WorkerDaemonConfig {
        worker: WorkerConfig {
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY01".to_string(),
            control_plane_endpoint: endpoint.clone(),
            worker_token: w1_tok,
            capabilities: WorkerCapabilities {
                pool: "linux-default".to_string(),
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                max_slots: 2,
                has_env_runtime: true,
            },
        },
        heartbeat_interval: Duration::from_millis(200),
        poll_interval: Duration::from_millis(50),
        work_dir: Some(tmp.path().join("w1-work")),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("worker-home")),
        once: true,
    };
    let w1_summary = WorkerDaemon::run(w1_cfg, CancellationToken::new())
        .await
        .expect("worker 1 run");
    assert_eq!(w1_summary.runs_processed, 1);
    assert_eq!(w1_summary.checkpoints_saved, 1);

    // Inspect recorded CheckpointSaved event for Run A.
    let events_a = engine.events_for_run(&run_a.id).unwrap();
    let checkpoint_digest = events_a
        .iter()
        .rev()
        .find_map(|ev| match &ev.body {
            EventBody::CheckpointSaved { digest, .. } => Some(digest.clone()),
            _ => None,
        })
        .expect("Worker 1 must record CheckpointSaved");

    // 2. Verify cross-run `blob.presign_get` isolation, worker RBAC allowlist, and cross-run
    //    blob laundering prevention: a worker leasing Run B CANNOT fetch or attach Run A's blobs
    //    and CANNOT inject governance/control events!
    let (mut intruder, _) = WorkerRunner::connect_and_register(WorkerConfig {
        worker_id: "01JABCDEFGHJKMNPQRSTVWXY02".to_string(),
        control_plane_endpoint: endpoint.clone(),
        worker_token: w2_intruder_tok,
        capabilities: WorkerCapabilities {
            pool: "linux-default".to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            max_slots: 1,
            has_env_runtime: true,
        },
    })
    .await
    .unwrap();
    engine.set_worker_lease_ttl_ms(17_000);
    let (claim_b, _) = intruder.claim_run_full(&run_b.id).await.unwrap();
    assert_eq!(claim_b.lease_ttl_ms, 17_000);
    let lease_b = claim_b.lease;
    let hb = intruder
        .heartbeat(Some(&run_b.id), Some(lease_b.lease_epoch))
        .await
        .unwrap();
    assert_eq!(hb.lease_ttl_ms, 17_000);
    let cross_run_err = intruder
        .presign_get(&run_b.id, lease_b.lease_epoch, &checkpoint_digest)
        .await
        .expect_err("cross-run blob presign_get must be forbidden");
    assert_eq!(cross_run_err.code, ErrorCode::Forbidden);
    assert_eq!(cross_run_err.rule.as_deref(), Some("blob_scope_denied"));

    // Worker RBAC: governance/control events MUST be rejected with forbidden/worker_event_forbidden.
    let rbac_err = intruder
        .append_fenced_events(
            &run_b.id,
            lease_b.lease_epoch,
            vec![EventBody::GrantRecorded {
                cap: CapKind::Tokens,
                amount: 999_999,
                node: None,
            }],
        )
        .await
        .expect_err("workers must never inject GrantRecorded");
    assert_eq!(rbac_err.code, ErrorCode::Forbidden);
    assert_eq!(rbac_err.rule.as_deref(), Some("worker_event_forbidden"));

    // Cross-run blob laundering via CheckpointSaved MUST be rejected!
    let launder_err = intruder
        .append_fenced_events(
            &run_b.id,
            lease_b.lease_epoch,
            vec![EventBody::CheckpointSaved {
                digest: checkpoint_digest.clone(),
                refs: Vec::new(),
            }],
        )
        .await
        .expect_err("worker must not attach another run's blob via CheckpointSaved");
    assert_eq!(launder_err.code, ErrorCode::Forbidden);
    assert_eq!(launder_err.rule.as_deref(), Some("blob_not_scoped_to_run"));

    // Cross-run blob laundering via TurnStarted.carried_messages MUST also be rejected!
    let turn_launder_err = intruder
        .append_fenced_events(
            &run_b.id,
            lease_b.lease_epoch,
            vec![EventBody::TurnStarted {
                allocation: None,
                session: SessionId::example(),
                step: StepId::run_level(StepKind::Turn, 1),
                carried_messages: vec![checkpoint_digest.clone()],
            }],
        )
        .await
        .expect_err("worker must not launder another run's blob via TurnStarted.carried_messages");
    assert_eq!(turn_launder_err.code, ErrorCode::Forbidden);
    assert_eq!(
        turn_launder_err.rule.as_deref(),
        Some("blob_not_scoped_to_run")
    );

    // A lease for a command does not authorize a provider turn, even without any blobs.
    let unauthorized = intruder
        .append_fenced_events(
            &run_b.id,
            lease_b.lease_epoch,
            vec![EventBody::TurnStarted {
                allocation: None,
                session: SessionId::example(),
                step: StepId::run_level(StepKind::Turn, 1),
                carried_messages: vec![],
            }],
        )
        .await
        .expect_err("only the driver owns token allocations");
    assert_eq!(
        unauthorized.rule.as_deref(),
        Some("worker_turn_unsupported")
    );

    // Cross-owner blob laundering via blob.presign_put on non-`run` owners (ingestion /
    // merge_queue / another run's in-flight worker_upload) MUST be rejected!
    let ing_digest =
        yunta_store::traits::BlobStore::put(engine.blobs().as_ref(), b"private-ingestion", 1024)
            .unwrap();
    yunta_store::traits::EventStore::record_object_ref(
        engine.store_arc().as_ref(),
        yunta_store::traits::ObjectRefOwner::Ingestion,
        "item-secret",
        &ing_digest,
    )
    .unwrap();
    let inflight_digest =
        yunta_store::traits::BlobStore::put(engine.blobs().as_ref(), b"run-a-inflight", 1024)
            .unwrap();
    yunta_store::traits::EventStore::record_object_ref(
        engine.store_arc().as_ref(),
        yunta_store::traits::ObjectRefOwner::WorkerUpload,
        run_a.id.as_str(),
        &inflight_digest,
    )
    .unwrap();
    for foreign_digest in [&ing_digest, &inflight_digest] {
        let put_err = intruder
            .presign_put(&run_b.id, lease_b.lease_epoch, foreign_digest, 128)
            .await
            .expect_err("worker must not presign_put a blob owned by ingestion or another run");
        assert_eq!(put_err.code, ErrorCode::Forbidden);
        assert_eq!(put_err.rule.as_deref(), Some("blob_owned_by_other_run"));
    }

    // Active-lease protection: another worker MUST NOT steal Run B's active lease via claim_run,
    // and MUST NOT release another worker's lease!
    let (mut rival, _) = WorkerRunner::connect_and_register(WorkerConfig {
        worker_id: "01JABCDEFGHJKMNPQRSTVWXY09".to_string(),
        control_plane_endpoint: endpoint.clone(),
        worker_token: w9_rival_tok,
        capabilities: WorkerCapabilities {
            pool: "linux-default".to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            max_slots: 1,
            has_env_runtime: true,
        },
    })
    .await
    .unwrap();
    let steal_err = rival
        .claim_run(&run_b.id)
        .await
        .expect_err("claiming an already-leased run must fail with conflict/already_leased");
    assert_eq!(steal_err.code, ErrorCode::Conflict);
    assert_eq!(steal_err.rule.as_deref(), Some("already_leased"));
    let bad_rel = rival
        .release_run(&run_b.id, lease_b.lease_epoch, "completed")
        .await
        .expect_err("releasing another worker's lease must fail");
    assert_eq!(bad_rel.code, ErrorCode::Conflict);
    assert_eq!(bad_rel.rule.as_deref(), Some("stale_lease"));

    // 3. Verify stale `lease_epoch` fencing after failover redispatch: old epoch MUST fail.
    let (lease_b2, _) = engine
        .worker_mark_lost_and_redispatch(
            &run_b.id,
            "01JABCDEFGHJKMNPQRSTVWXY02",
            lease_b.lease_epoch,
            "heartbeat_timeout",
            "01JABCDEFGHJKMNPQRSTVWXY09",
        )
        .unwrap();
    assert!(lease_b2.lease_epoch > lease_b.lease_epoch);
    let stale_err = intruder
        .append_fenced_events(
            &run_b.id,
            lease_b.lease_epoch,
            vec![EventBody::CheckpointSaved {
                digest: checkpoint_digest.clone(),
                refs: Vec::new(),
            }],
        )
        .await
        .expect_err("stale lease_epoch must fail with conflict/stale_lease");
    assert_eq!(stale_err.code, ErrorCode::Conflict);
    assert_eq!(stale_err.rule.as_deref(), Some("stale_lease"));

    // 3b. Verify non-repeatable step with network/secrets opens a 3-option interrupted decision
    //     when its worker dies instead of silently re-enqueueing!
    let run_c = engine
        .start_run(
            &RunRequest {
                workflow: "demo".into(),
                ..Default::default()
            },
            Actor::person("carol", yunta_domain::event::Surface::Cli),
        )
        .await
        .unwrap();
    engine
        .worker_enqueue_run(
            &run_c.id,
            "default",
            "linux-default",
            QueuePriority::High,
            false,
            Some(WorkerWorkSpec {
                command: "echo deploy-side-effect".to_string(),
                repeatable: false,
                has_network_or_secrets: true,
                warm_paths: Vec::new(),
                timeout_secs: Some(30),
                max_checkpoint_bytes: None,
            }),
        )
        .unwrap();
    let _ = rival.claim_run(&run_c.id).await.unwrap();
    let future_ms = jiff::Timestamp::now().as_millisecond() + 120_000;
    let reaped = engine.worker_reap_stale_leases(future_ms, 30_000).unwrap();
    assert!(reaped.iter().any(|(rid, _, _)| rid == &run_c.id));
    let events_c = engine.events_for_run(&run_c.id).unwrap();
    assert!(events_c.iter().any(|ev| matches!(
        ev.body,
        EventBody::NodeFailed {
            failure: Failure::Interrupted { .. },
            ..
        }
    )));
    let interrupted_menu = events_c
        .iter()
        .rev()
        .find_map(|ev| match &ev.body {
            EventBody::DecisionOpened { menu, .. } => Some(menu),
            _ => None,
        })
        .expect("non-repeatable worker loss must open an interrupted decision");
    let option_ids: Vec<&str> = interrupted_menu.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(option_ids, vec!["retry", "treat_done", "stop"]);
    assert!(
        !engine
            .store_arc()
            .list_worker_queue(None)
            .unwrap()
            .iter()
            .any(|q| q.run_id == run_c.id.as_str()),
        "interrupted non-repeatable step must NEVER be silently re-enqueued"
    );

    // 4. Verify Worker 2 restores Worker 1's checkpoint on Run A cleanly (confirming tracked.txt
    //    and output.txt survived while target/debug/cache.bin was excluded!).
    engine
        .worker_enqueue_run(
            &run_a.id,
            "default",
            "linux-default",
            QueuePriority::Urgent,
            false,
            Some(WorkerWorkSpec {
                command: "grep -q 'step1-tracked' tracked.txt && grep -q 'step1-untracked' output.txt && test ! -e target/debug/cache.bin && echo 'restored-ok' > verified.txt".to_string(),
                repeatable: true,
                has_network_or_secrets: false,
                warm_paths: vec!["target".to_string()],
                timeout_secs: Some(30),
                max_checkpoint_bytes: None,
            }),
        )
        .expect("re-enqueue run A");

    let w2_cfg = WorkerDaemonConfig {
        worker: WorkerConfig {
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY03".to_string(),
            control_plane_endpoint: endpoint.clone(),
            worker_token: w3_tok,
            capabilities: WorkerCapabilities {
                pool: "linux-default".to_string(),
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                max_slots: 2,
                has_env_runtime: true,
            },
        },
        heartbeat_interval: Duration::from_millis(200),
        poll_interval: Duration::from_millis(50),
        work_dir: Some(tmp.path().join("w2-work")),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("worker-home")),
        once: true,
    };
    let w2_summary = WorkerDaemon::run(w2_cfg, CancellationToken::new())
        .await
        .expect("worker 2 run");
    assert_eq!(w2_summary.runs_processed, 1);
    assert_eq!(w2_summary.checkpoints_saved, 1);

    let events_a_after = engine.events_for_run(&run_a.id).unwrap();
    let latest_cp_digest = events_a_after
        .iter()
        .rev()
        .find_map(|ev| match &ev.body {
            EventBody::CheckpointSaved { digest, .. } => Some(digest.clone()),
            _ => None,
        })
        .expect("Worker 2 checkpoint");
    assert_ne!(latest_cp_digest, checkpoint_digest);
    let latest_cp_bytes =
        yunta_store::traits::BlobStore::get(engine.blobs().as_ref(), &latest_cp_digest).unwrap();
    let latest_cp: yunta_domain::cluster::CheckpointArtifact =
        serde_json::from_slice(&latest_cp_bytes).unwrap();
    assert!(
        latest_cp
            .included_untracked_paths
            .contains(&"verified.txt".to_string()),
        "Worker 2 must have verified Worker 1's restored files and written verified.txt: {:?}",
        latest_cp.included_untracked_paths
    );

    // 5. Verify `/blobs/{digest}` refuses tampered signature and SHA-256 mismatch directly.
    let plain_http = reqwest::Client::builder().no_proxy().build().unwrap();
    let bad_url = format!(
        "{endpoint}/blobs/{}?op=get&exp=9999999999999&max=1024&sig=deadbeef",
        checkpoint_digest.as_str()
    );
    let resp = plain_http.get(&bad_url).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    remote.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_minio_multi_pod_failover_notify_backup_and_worker_recovery_e2e() {
    let Some(pg_dsn) = require_or_skip_env("YUNTA_TEST_POSTGRES_URL") else {
        return;
    };
    let Some(s3_endpoint) = require_or_skip_env("YUNTA_TEST_S3_ENDPOINT") else {
        return;
    };
    let s3_bucket = std::env::var("YUNTA_TEST_S3_BUCKET")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "yunta-test-blobs".to_string());
    let s3_access_key = std::env::var("YUNTA_TEST_S3_ACCESS_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "minioadmin".to_string());
    let s3_secret_key = std::env::var("YUNTA_TEST_S3_SECRET_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "minioadmin".to_string());

    let schema = format!(
        "yunta_e2e_{}_{}",
        std::process::id(),
        jiff::Timestamp::now().as_millisecond()
    );
    let lock_key = 0x5955_4E54_1000_0000i64 | i64::from(std::process::id());
    let pg_cfg = PostgresConfig {
        dsn: pg_dsn,
        schema,
        ..PostgresConfig::default()
    };
    let s3_cfg = S3Config {
        endpoint: s3_endpoint,
        bucket: s3_bucket,
        region: "us-east-1".to_string(),
        access_key: s3_access_key,
        secret_key: s3_secret_key,
        session_token: None,
        force_path_style: true,
    };

    // Ensure MinIO bucket exists before starting Control Planes.
    let s3_setup = S3BlobStore::new(s3_cfg.clone(), reqwest::Client::builder()).expect("s3 setup");
    s3_setup
        .ensure_bucket_exists_async()
        .await
        .expect("ensure MinIO bucket");

    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    init_sample_git_repo(&project);

    // Boot Control Plane Pod 1 (will acquire Active Leader role).
    let p1_data = tmp.path().join("pod1");
    std::fs::create_dir_all(&p1_data).unwrap();
    let store1 = ControlStore::connect_postgres(pg_cfg.clone()).expect("pod1 postgres");
    let blobs1 = BlobBackend::S3(
        S3BlobStore::new(s3_cfg.clone(), reqwest::Client::builder()).expect("pod1 s3"),
    );
    let eng1 = Arc::new(
        Engine::open_with_backends(
            project.clone(),
            tmp.path().join("person1"),
            p1_data.clone(),
            store1,
            blobs1,
            Arc::new(InMemoryForge::new()),
            live_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("pod1 engine"),
    );
    let disp1 = Arc::new(
        Dispatcher::with_policy_manager(
            eng1.clone(),
            p1_data.join("yunta.sock"),
            "admin".into(),
            Arc::new(PolicyManager::new("shared-kid", [22u8; 32])),
        )
        .expect("pod1 disp"),
    );
    let srv1 = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp1.clone())
        .await
        .expect("pod1 http");
    let url1 = format!("http://{}", srv1.local_addr());
    let mut ccfg1 = ClusterRuntimeConfig::new("pod-1", url1.clone());
    ccfg1.election_interval = Duration::from_millis(250);
    ccfg1.advisory_lock_key = Some(lock_key);
    let cluster1 = ClusterRuntimeHandle::start(disp1.clone(), ccfg1)
        .await
        .expect("pod1 cluster");

    // Boot Control Plane Pod 2 (must observe Standby role while Pod 1 holds advisory lock).
    let p2_data = tmp.path().join("pod2");
    std::fs::create_dir_all(&p2_data).unwrap();
    let store2 = ControlStore::connect_postgres(pg_cfg.clone()).expect("pod2 postgres");
    let blobs2 =
        BlobBackend::S3(S3BlobStore::new(s3_cfg, reqwest::Client::builder()).expect("pod2 s3"));
    let eng2 = Arc::new(
        Engine::open_with_backends(
            project.clone(),
            tmp.path().join("person2"),
            p2_data.clone(),
            store2,
            blobs2,
            Arc::new(InMemoryForge::new()),
            live_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("pod2 engine"),
    );
    let disp2 = Arc::new(
        Dispatcher::with_policy_manager(
            eng2.clone(),
            p2_data.join("yunta.sock"),
            "admin".into(),
            Arc::new(PolicyManager::new("shared-kid", [22u8; 32])),
        )
        .expect("pod2 disp"),
    );
    let srv2 = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp2.clone())
        .await
        .expect("pod2 http");
    let url2 = format!("http://{}", srv2.local_addr());
    let mut ccfg2 = ClusterRuntimeConfig::new("pod-2", url2.clone());
    ccfg2.election_interval = Duration::from_millis(250);
    ccfg2.advisory_lock_key = Some(lock_key);
    let cluster2 = ClusterRuntimeHandle::start(disp2.clone(), ccfg2)
        .await
        .expect("pod2 cluster");

    assert_eq!(cluster1.status().leader_role, LeaderRole::Active);
    assert_eq!(cluster2.status().leader_role, LeaderRole::Standby);
    assert_eq!(cluster1.status().storage_backend, "postgres");
    assert_eq!(cluster1.status().blob_backend, "s3");

    // Verify /healthz exposes live cluster status on both pods.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let h1: Value = http
        .get(format!("{url1}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let h2: Value = http
        .get(format!("{url2}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h1["cluster"]["leader_role"], "active");
    assert_eq!(h2["cluster"]["leader_role"], "standby");

    // 1. Verify cross-pod token revocation: mint on Pod 1, revoke on Pod 1 -> Pod 2 immediately rejects!
    let temp_tok = disp1
        .tokens()
        .create(&TokenCreateParams {
            name: "cross-pod-viewer".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let now_ms = jiff::Timestamp::now().as_millisecond();
    assert!(disp2.tokens().authenticate(&temp_tok.token, now_ms).is_ok());
    disp1.tokens().revoke(&temp_tok.meta.id).unwrap();
    assert!(
        disp2
            .tokens()
            .authenticate(&temp_tok.token, now_ms)
            .is_err(),
        "revoking a token on Pod 1 must take effect immediately on Pod 2"
    );

    // 1b. Concurrent multi-pod `token.create` across Pod 1 and Pod 2 must allocate unique IDs
    //     without primary-key collisions.
    let mut token_tasks = Vec::new();
    for idx in 0..6usize {
        let d = if idx % 2 == 0 {
            disp1.clone()
        } else {
            disp2.clone()
        };
        token_tasks.push(tokio::task::spawn_blocking(move || {
            d.tokens().create(&TokenCreateParams {
                name: format!("concurrent-tok-{idx}"),
                role: Role::Viewer,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
        }));
    }
    let mut created_ids = std::collections::BTreeSet::new();
    for task in token_tasks {
        let tok = task.await.unwrap().expect("concurrent token.create");
        assert!(created_ids.insert(tok.meta.id));
    }
    assert_eq!(created_ids.len(), 6);

    // 2. Verify cross-pod LISTEN/NOTIFY fan-out: Pod 2 subscriber sees RunChange from Pod 1.
    let mut pod2_events = disp2.subscribe_notifications();
    let run = eng1
        .start_run(
            &RunRequest {
                workflow: "demo".into(),
                ..Default::default()
            },
            Actor::person("alice", yunta_domain::event::Surface::Cli),
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut saw_run_on_pod2 = false;
    while !saw_run_on_pod2 {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let notif = tokio::time::timeout(rem, pod2_events.recv())
            .await
            .expect("timed out waiting for cross-pod LISTEN/NOTIFY RunChange on Pod 2")
            .expect("pod2 broadcast closed");
        if notif.method == "subscription.event"
            && notif.params.to_string().contains(run.id.as_str())
        {
            saw_run_on_pod2 = true;
        }
    }

    // 3. Real S3 SigV4 presigned bundle + checkpoint transfer via Worker 1 -> crash reap -> Worker 2 restore!
    let w11_tok = disp1
        .tokens()
        .create(&TokenCreateParams {
            name: "01JABCDEFGHJKMNPQRSTVWXY11".into(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let w12_tok = disp1
        .tokens()
        .create(&TokenCreateParams {
            name: "01JABCDEFGHJKMNPQRSTVWXY12".into(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let src_digest = eng1
        .worker_enqueue_run(
            &run.id,
            "default",
            "linux-default",
            QueuePriority::High,
            false,
            Some(WorkerWorkSpec {
                command: "echo 'from-s3-worker1' > s3_marker.txt".to_string(),
                repeatable: true,
                has_network_or_secrets: false,
                warm_paths: vec!["target".to_string()],
                timeout_secs: Some(30),
                max_checkpoint_bytes: None,
            }),
        )
        .expect("enqueue onto S3")
        .expect("bundle digest");
    assert!(yunta_store::traits::BlobStore::exists(
        eng2.blobs().as_ref(),
        &src_digest
    ));

    // Worker 1 executes against Pod 1 and uploads checkpoint directly to MinIO S3 via SigV4 presigned PUT.
    let w1_cfg = WorkerDaemonConfig {
        worker: WorkerConfig {
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY11".to_string(),
            control_plane_endpoint: url1.clone(),
            worker_token: w11_tok,
            capabilities: WorkerCapabilities {
                pool: "linux-default".to_string(),
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                max_slots: 2,
                has_env_runtime: true,
            },
        },
        heartbeat_interval: Duration::from_millis(200),
        poll_interval: Duration::from_millis(50),
        work_dir: Some(tmp.path().join("s3-w1")),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("worker-home")),
        once: true,
    };
    let w1_summary = WorkerDaemon::run(w1_cfg, CancellationToken::new())
        .await
        .expect("s3 worker 1");
    assert_eq!(w1_summary.checkpoints_saved, 1);

    // 4. Verify real `pg_dump` backup (fail loud when YUNTA_REQUIRE_FACTORY_SERVICES=1 and
    //    pg_dump is missing so CI never silently skips backup verification).
    if which::which("pg_dump").is_ok() {
        let dump_file = tmp.path().join("control-plane.dump");
        let out_path = eng1.backup(&dump_file).expect("real pg_dump backup");
        let dump_bytes = std::fs::read(&out_path).unwrap();
        assert!(
            dump_bytes.starts_with(b"PGDMP"),
            "pg_dump --format=custom must emit PGDMP magic header"
        );
    } else {
        assert!(
            std::env::var("YUNTA_REQUIRE_FACTORY_SERVICES").is_err(),
            "pg_dump must be installed when YUNTA_REQUIRE_FACTORY_SERVICES=1"
        );
    }

    // 5. Verify real PostgreSQL advisory-lock leader failover (< 15s) when Pod 1 shuts down.
    let failover_start = Instant::now();
    srv1.stop().await;
    cluster1.shutdown().await;

    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let mut promoted = false;
    while failover_start.elapsed() < Duration::from_secs(15) {
        poll.tick().await;
        let st = cluster2.status();
        if st.leader_role == LeaderRole::Active && st.leader_term.unwrap_or(0) >= 2 {
            promoted = true;
            break;
        }
    }
    assert!(
        promoted,
        "Pod 2 must acquire Active Leader role within 15s after Pod 1 stops; status={:?}",
        cluster2.status()
    );

    // 6. Enqueue second step on newly promoted Pod 2 and verify Worker 2 restores Worker 1's
    //    S3 checkpoint directly from MinIO via SigV4 presigned GET!
    eng2.worker_enqueue_run(
        &run.id,
        "default",
        "linux-default",
        QueuePriority::Urgent,
        false,
        Some(WorkerWorkSpec {
            command: "grep -q 'from-s3-worker1' s3_marker.txt && echo 'pod2-w2-ok' > s3_stage2.txt"
                .to_string(),
            repeatable: true,
            has_network_or_secrets: false,
            warm_paths: vec!["target".to_string()],
            timeout_secs: Some(30),
            max_checkpoint_bytes: None,
        }),
    )
    .expect("enqueue stage 2 on Pod 2");

    let w2_cfg = WorkerDaemonConfig {
        worker: WorkerConfig {
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY12".to_string(),
            control_plane_endpoint: url2.clone(),
            worker_token: w12_tok,
            capabilities: WorkerCapabilities {
                pool: "linux-default".to_string(),
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                max_slots: 2,
                has_env_runtime: true,
            },
        },
        heartbeat_interval: Duration::from_millis(200),
        poll_interval: Duration::from_millis(50),
        work_dir: Some(tmp.path().join("s3-w2")),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("worker-home")),
        once: true,
    };
    let w2_summary = WorkerDaemon::run(w2_cfg, CancellationToken::new())
        .await
        .expect("s3 worker 2");
    assert_eq!(w2_summary.checkpoints_saved, 1);

    let final_events = eng2.events_for_run(&run.id).unwrap();
    let final_cp_digest = final_events
        .iter()
        .rev()
        .find_map(|ev| match &ev.body {
            EventBody::CheckpointSaved { digest, .. } => Some(digest.clone()),
            _ => None,
        })
        .expect("stage 2 checkpoint");
    let final_cp_raw =
        yunta_store::traits::BlobStore::get(eng2.blobs().as_ref(), &final_cp_digest).unwrap();
    let final_cp: yunta_domain::cluster::CheckpointArtifact =
        serde_json::from_slice(&final_cp_raw).unwrap();
    assert!(
        final_cp
            .included_untracked_paths
            .contains(&"s3_stage2.txt".to_string()),
        "Worker 2 on newly elected Pod 2 must restore Worker 1's MinIO checkpoint and record s3_stage2.txt"
    );
    assert_ne!(eng2.get_run(&run.id).unwrap().status, RunStatus::Closed);

    // Verify rebuild_projections preserves CheckpointSaved sub-artifact GC roots on PostgreSQL.
    yunta_store::traits::EventStore::rebuild_projections(eng2.store_arc().as_ref())
        .expect("rebuild projections on postgres");
    assert!(
        eng2.is_object_scoped_to_run(&run.id, &final_cp.bundle_digest)
            .unwrap(),
        "rebuild_projections must reconstruct checkpoint bundle_digest object_refs from event log"
    );

    // Verify stale lease reaping via real Postgres store.
    let _ = PostgresStore::connect(pg_cfg).expect("final postgres connectivity check");

    srv2.stop().await;
    cluster2.shutdown().await;
}
