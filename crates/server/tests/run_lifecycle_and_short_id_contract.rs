//! End-to-end contract tests for run lifecycle cleanup (`run.stop`, `run.close`,
//! `run.delete`, `run.prune`), fail-closed `RunRef` suffix resolution, RBAC,
//! immutable retention policy, durable audit, and MCP/CLI parity.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{mpsc, Notify};
use yunta_client::http::HttpClient;
use yunta_domain::config::Config;
use yunta_domain::event::{Actor, Event, EventBody, RunStatus, Surface};
use yunta_domain::id::{Digest, ProjectId, RunId, Seq, SessionId, Timestamp, WorkflowName};
use yunta_domain::launch::SandboxBackend;
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AuditExportPage, AuditExportParams, Method, PolicySaveParams, Role, RunDeleteResult,
    RunPruneResult, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::thread::RunChanges;
use yunta_protocol::views::{Page, RunView, SessionStanding, VoiceMessage, WorkflowGraphView};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    ProviderError, ProviderRuntime, Session, SessionControl, SessionEvent, SessionSpec,
    StopReason as ProviderStopReason, Turn,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_store::traits::{BlobStore as _, EventStore as _, ObjectRefOwner};
use yunta_store::voice::VoiceRecord;

const CONFIG_YAML: &str = r#"commands:
  ok: "printf ok"
agent_profiles:
  builder:
    provider: claude
    model: sonnet
"#;

const QUICK_WORKFLOW: &str = r#"version: 1
description: Finishes in one command node
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: ok
"#;

const GATED_WORKFLOW: &str = r#"version: 1
description: Waits on a human gate
defaults:
  on_failure: { "*": ask }
nodes:
  approve-gate:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
  check:
    kind: command
    run: ok
    after: [approve-gate]
"#;

const AGENT_WORKFLOW: &str = r#"version: 1
description: Runs an agent node for live session stop and close tests
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    role: builder
    permissions: edit
    scope: tree
    prompt: Work on the task
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_fixture() -> (TempDir, PathBuf, Arc<Engine>, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).expect("wf dir");
    std::fs::create_dir_all(&person).expect("person dir");

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@yunta.invalid"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::write(project.join("README.md"), "hello\n").expect("readme");
    std::fs::write(project.join(".yunta/config.yaml"), CONFIG_YAML).expect("config");
    std::fs::write(project.join(".yunta/workflows/quick.yaml"), QUICK_WORKFLOW).expect("quick");
    std::fs::write(project.join(".yunta/workflows/gated.yaml"), GATED_WORKFLOW).expect("gated");
    std::fs::write(project.join(".yunta/workflows/agent.yaml"), AGENT_WORKFLOW).expect("agent");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data.clone(),
            forge,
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
    let dispatcher =
        Arc::new(Dispatcher::new(Arc::clone(&engine), socket_path, "local-admin".into()).unwrap());
    (tmp, project, engine, dispatcher)
}

async fn rpc_raw(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> Result<Value, ProtocolError> {
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            auth,
        )
        .await;
    match (resp.result, resp.error) {
        (Some(v), None) => Ok(v),
        (_, Some(e)) => Err(e.data),
        _ => panic!("malformed rpc response"),
    }
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> T {
    let val = rpc_raw(disp, auth, method, params)
        .await
        .unwrap_or_else(|e| panic!("{method} failed: {e:?}"));
    serde_json::from_value(val).expect("deserialize rpc result")
}

struct BlockingSessionControl {
    interrupted: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    turn_started: Arc<Notify>,
    emit_interrupted_turn_ended: bool,
    events_tx: std::sync::Mutex<Option<mpsc::Sender<SessionEvent>>>,
}

impl SessionControl for BlockingSessionControl {
    fn send(&self, _turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.turn_started.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.interrupted.store(true, Ordering::SeqCst);
        if self.emit_interrupted_turn_ended {
            let tx = self.events_tx.lock().ok().and_then(|g| g.clone());
            if let Some(tx) = tx {
                // Mirror real provider CLIs that emit `TurnEnded(Interrupted)` upon interrupt.
                let _ = tx.try_send(SessionEvent::TurnEnded {
                    turn_id: "turn-1".to_string(),
                    stop_reason: ProviderStopReason::Interrupted,
                    usage: None,
                    response_text: String::new(),
                });
            }
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut tx) = self.events_tx.lock() {
            // Closing the event sender unblocks the session event loop cleanly.
            let _ = tx.take();
        }
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        Some("blocking-handle-1".to_string())
    }
}

struct BlockingProvider {
    interrupted: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    turn_started: Arc<Notify>,
    emit_interrupted_turn_ended: bool,
}

impl ProviderRuntime for BlockingProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open<'a>(&'a self, _spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        let interrupted = Arc::clone(&self.interrupted);
        let closed = Arc::clone(&self.closed);
        let turn_started = Arc::clone(&self.turn_started);
        let emit_interrupted_turn_ended = self.emit_interrupted_turn_ended;
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(4);
            let control = Arc::new(BlockingSessionControl {
                interrupted,
                closed,
                turn_started,
                emit_interrupted_turn_ended,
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

#[tokio::test]
async fn stop_and_close_terminate_live_sessions_preserve_vs_clean_worktree_and_refuse_final() {
    let (_tmp, project, engine, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());

    let interrupted = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(AtomicBool::new(false));
    let turn_started = Arc::new(Notify::new());
    {
        let i = Arc::clone(&interrupted);
        let c = Arc::clone(&closed);
        let t = Arc::clone(&turn_started);
        engine.set_provider_factory(Arc::new(move |_| {
            Box::new(BlockingProvider {
                interrupted: Arc::clone(&i),
                closed: Arc::clone(&c),
                turn_started: Arc::clone(&t),
                emit_interrupted_turn_ended: false,
            })
        }));
    }

    // Spawn an agent run that blocks inside its live provider session.
    let disp_bg = Arc::clone(&disp);
    let admin_bg = admin.clone();
    let start_handle = tokio::spawn(async move {
        let req = RunRequest {
            workspace: None,
            work_item: None,
            workflow: "agent".into(),
            request: Some("Live session task".into()),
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
        };
        rpc_raw(&disp_bg, &admin_bg, "run.start", json!(req)).await
    });

    tokio::time::timeout(Duration::from_secs(10), turn_started.notified())
        .await
        .expect("live session did not reach turn_started");

    // Locate the active run and its worktree/branch while the session is in flight.
    let list: Page<RunView> = rpc_ok(&disp, &admin, "run.list", json!({ "all": false })).await;
    assert_eq!(list.items.len(), 1);
    let run_id = list.items[0].id.clone();

    let worktree_dir = engine
        .workspace()
        .worktrees_root()
        .join(format!("run-{run_id}"));
    // Create a real git worktree & branch bound to the run to verify stop preserves and close removes both.
    let branch_name = format!("yunta/test-{}", run_id.short_id().to_ascii_lowercase());
    let base_sha = engine
        .workspace()
        .git()
        .rev_parse(&project, "HEAD")
        .unwrap();
    let branch_out = std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", &branch_name, &base_sha])
        .output()
        .unwrap();
    assert!(branch_out.status.success());
    engine
        .workspace()
        .git()
        .add_worktree(&project, &worktree_dir, &base_sha)
        .unwrap();
    assert!(worktree_dir.is_dir());
    assert!(engine.workspace().local_branch_exists(&branch_name));
    engine
        .store_arc()
        .append_next_batch(
            &run_id,
            Timestamp::from_millis(1_700_000_000_100),
            vec![(
                Actor::engine(),
                EventBody::BranchBound {
                    branch_name: branch_name.clone(),
                    remote: "origin".into(),
                },
            )],
        )
        .unwrap();

    // Stop the active run: live session must be interrupted and closed, while worktree & branch stay intact.
    let stopped: RunView = rpc_ok(&disp, &admin, "run.stop", json!({ "run_id": run_id })).await;
    assert_eq!(stopped.status, RunStatus::Stopped);
    assert!(
        interrupted.load(Ordering::SeqCst),
        "run.stop must interrupt active live sessions"
    );
    assert!(
        closed.load(Ordering::SeqCst),
        "run.stop must close active live sessions"
    );
    let start_res = tokio::time::timeout(Duration::from_secs(10), start_handle)
        .await
        .expect("background run.start must exit promptly after run.stop")
        .expect("join start task");
    assert!(
        start_res.is_ok(),
        "background start exited cleanly: {start_res:?}"
    );

    assert!(
        worktree_dir.is_dir(),
        "run.stop must preserve the run worktree for resume"
    );
    assert!(
        engine.workspace().local_branch_exists(&branch_name),
        "run.stop must preserve the run local branch for resume"
    );

    // Close the stopped run: status becomes Closed, worktree and local branch are removed,
    // and default active run.list hides it while all:true retains it.
    let closed_view: RunView =
        rpc_ok(&disp, &admin, "run.close", json!({ "run_id": run_id })).await;
    assert_eq!(closed_view.status, RunStatus::Closed);
    assert!(
        !worktree_dir.exists(),
        "run.close must remove the run worktree from disk"
    );
    assert!(
        !engine.workspace().local_branch_exists(&branch_name),
        "run.close must delete the run local branch"
    );

    let active_list: Page<RunView> =
        rpc_ok(&disp, &admin, "run.list", json!({ "all": false })).await;
    assert!(active_list.items.is_empty());
    let all_list: Page<RunView> = rpc_ok(&disp, &admin, "run.list", json!({ "all": true })).await;
    assert_eq!(all_list.items.len(), 1);

    // Refuses stopping or closing an already-final run.
    let stop_err = rpc_raw(&disp, &admin, "run.stop", json!({ "run_id": run_id }))
        .await
        .unwrap_err();
    assert_eq!(stop_err.code, ErrorCode::Refused);
    assert_eq!(stop_err.rule.as_deref(), Some("run_already_final"));

    let close_err = rpc_raw(&disp, &admin, "run.close", json!({ "run_id": run_id }))
        .await
        .unwrap_err();
    assert_eq!(close_err.code, ErrorCode::Refused);
    assert_eq!(close_err.rule.as_deref(), Some("run_already_final"));
}

#[tokio::test]
async fn run_delete_enforces_status_force_rbac_policy_audit_and_cascading_cleanup() {
    let (_tmp, project, engine, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());

    // Start one Waiting run and one Finished run.
    let waiting: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "gated".into(),
            request: Some("Wait for approval".into()),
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
        }),
    )
    .await;
    assert_eq!(waiting.status, RunStatus::Waiting);

    let finished: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "quick".into(),
            request: Some("Finish quickly".into()),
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
        }),
    )
    .await;
    assert_eq!(finished.status, RunStatus::Finished);

    // Attach a unique blob to `finished` and an ingestion-owned blob that must survive deletion.
    let run_blob = engine
        .blobs()
        .put(b"finished-run-only-payload-bytes", 1024 * 1024)
        .unwrap();
    if let yunta_store::backend::BlobBackend::Local(ref lb) = **engine.blobs() {
        lb.set_modified_time(
            &run_blob,
            std::time::SystemTime::now() - std::time::Duration::from_secs(120),
        )
        .unwrap();
    }
    engine
        .store_arc()
        .record_object_ref(ObjectRefOwner::Run, finished.id.as_str(), &run_blob)
        .unwrap();
    let ingest_blob = engine
        .blobs()
        .put(b"shared-ingestion-root-must-survive", 1024 * 1024)
        .unwrap();
    engine
        .store_arc()
        .record_object_ref(ObjectRefOwner::Ingestion, "ing-1", &ingest_blob)
        .unwrap();

    // Active Waiting run cannot be deleted even with force:true.
    let err = rpc_raw(
        &disp,
        &admin,
        "run.delete",
        json!({ "run_id": waiting.id, "force": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Refused);
    assert_eq!(err.rule.as_deref(), Some("run_active"));

    // Stop the waiting run -> requires force:true to delete.
    let stopped: RunView = rpc_ok(&disp, &admin, "run.stop", json!({ "run_id": waiting.id })).await;
    assert_eq!(stopped.status, RunStatus::Stopped);

    let need_force = rpc_raw(
        &disp,
        &admin,
        "run.delete",
        json!({ "run_id": stopped.id, "force": false }),
    )
    .await
    .unwrap_err();
    assert_eq!(need_force.code, ErrorCode::Refused);
    assert_eq!(
        need_force.rule.as_deref(),
        Some("run_stopped_requires_force")
    );

    // Enable immutable run retention policy -> both delete and prune must be refused and audited.
    let immutable_policy = OrgPolicy {
        immutable_run_retention: true,
        ..OrgPolicy::default()
    };
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: immutable_policy,
            ttl_ms: None,
        }),
    )
    .await;

    let pol_del = rpc_raw(
        &disp,
        &admin,
        "run.delete",
        json!({ "run_id": finished.id, "force": false }),
    )
    .await
    .unwrap_err();
    assert_eq!(pol_del.code, ErrorCode::Refused);
    assert_eq!(
        pol_del.rule.as_deref(),
        Some("policy_immutable_run_retention")
    );

    let pol_prune = rpc_raw(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": true, "dry_run": true }),
    )
    .await
    .unwrap_err();
    assert_eq!(pol_prune.code, ErrorCode::Refused);
    assert_eq!(
        pol_prune.rule.as_deref(),
        Some("policy_immutable_run_retention")
    );

    // Disable immutable retention -> test remote RBAC over HTTP (Runner/Approver forbidden, Admin allowed).
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy::default(),
            ttl_ms: None,
        }),
    )
    .await;

    let server = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .expect("bind remote");
    let endpoint = server.local_addr().to_string();

    let runner_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "runner".into(),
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
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let runner_client = HttpClient::connect(&endpoint, &runner_tok, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let runner_del_err = runner_client
        .call_raw("run.delete", json!({ "run_id": finished.id }))
        .await
        .unwrap_err();
    assert_eq!(runner_del_err.code, ErrorCode::Forbidden);
    let runner_prune_err = runner_client
        .call_raw("run.prune", json!({ "dry_run": true }))
        .await
        .unwrap_err();
    assert_eq!(runner_prune_err.code, ErrorCode::Forbidden);

    // Give `stopped` a real dirty worktree & branch to prove `force: true` discards them cleanly.
    let stopped_wt = engine
        .workspace()
        .worktrees_root()
        .join(format!("run-{}", stopped.id));
    let stopped_branch = format!(
        "yunta/stopped-{}",
        stopped.id.short_id().to_ascii_lowercase()
    );
    let base_sha = engine
        .workspace()
        .git()
        .rev_parse(&project, "HEAD")
        .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", &stopped_branch, &base_sha])
        .status()
        .unwrap()
        .success());
    engine
        .workspace()
        .git()
        .add_worktree(&project, &stopped_wt, &base_sha)
        .unwrap();
    std::fs::write(stopped_wt.join("dirty.txt"), "uncommitted").unwrap();
    engine
        .store_arc()
        .append_next_batch(
            &stopped.id,
            Timestamp::from_millis(1_700_000_000_200),
            vec![(
                Actor::engine(),
                EventBody::BranchBound {
                    branch_name: stopped_branch.clone(),
                    remote: "origin".into(),
                },
            )],
        )
        .unwrap();

    // Admin deletes `finished` cleanly (short_id accepted!) and force-deletes `stopped`.
    let admin_client = HttpClient::connect(&endpoint, &admin_tok, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let del_finished: RunDeleteResult = admin_client
        .call("run.delete", &json!({ "run_id": finished.id.short_id() }))
        .await
        .unwrap();
    assert!(del_finished.deleted);
    assert_eq!(del_finished.run_id, finished.id);
    assert!(del_finished.removed_blobs >= 1);
    assert!(del_finished.reclaimed_bytes >= 31);
    assert!(!engine.blobs().exists(&run_blob));
    assert!(
        engine.blobs().exists(&ingest_blob),
        "non-run ingestion blob root must never be deleted by run.delete"
    );

    let del_stopped: RunDeleteResult = admin_client
        .call(
            "run.delete",
            &json!({ "run_id": stopped.id, "force": true }),
        )
        .await
        .unwrap();
    assert!(del_stopped.deleted);
    assert!(!stopped_wt.exists());
    assert!(!engine.workspace().local_branch_exists(&stopped_branch));
    assert_eq!(
        del_stopped.removed_branch.as_deref(),
        Some(stopped_branch.as_str())
    );
    assert_eq!(engine.run_status_counts(), (0, 0));

    let remaining: Page<RunView> = rpc_ok(&disp, &admin, "run.list", json!({ "all": true })).await;
    assert!(remaining.items.is_empty());

    // Durable audit log must contain both the refused policy attempts and successful admin deletions.
    let audit: AuditExportPage = rpc_ok(
        &disp,
        &admin,
        "audit.export",
        json!(AuditExportParams::default()),
    )
    .await;
    assert!(audit.records.iter().any(|r| r.method == "run.delete"
        && !r.allowed
        && r.rule.as_deref() == Some("policy_immutable_run_retention")));
    assert!(audit
        .records
        .iter()
        .any(|r| r.method == "run.delete" && r.allowed));
}

/// A committed deletion invalidates subscribers even when the blob shard refuses cleanup.
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch.rs`
#[cfg(unix)]
#[tokio::test]
async fn deletion_notifies_before_fallible_cleanup() {
    use std::os::unix::fs::PermissionsExt;
    use yunta_protocol::views::SubscriptionEvent;
    for method in ["run.delete", "run.prune"] {
        let (tmp, _, engine, disp) = setup_fixture();
        let admin = AuthContext::local_admin("local-admin".into());
        let run: RunView = rpc_ok(&disp, &admin, "run.start", json!({"workflow":"quick"})).await;
        let blob = engine.blobs().put(b"reclaim me", 1024).unwrap();
        let yunta_store::backend::BlobBackend::Local(local) = &**engine.blobs() else {
            unreachable!()
        };
        local
            .set_modified_time(&blob, std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        engine
            .store_arc()
            .record_object_ref(ObjectRefOwner::Run, run.id.as_str(), &blob)
            .unwrap();
        let shard = tmp.path().join("data/objects").join(&blob.hex()[..2]);
        let original = std::fs::metadata(&shard).unwrap().permissions();
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut rx = disp.subscribe_notifications();
        let args = if method == "run.delete" {
            json!({"run_id":run.id})
        } else {
            json!({"include_finished":true,"dry_run":false})
        };
        let result = rpc_raw(&disp, &admin, method, args).await;
        std::fs::set_permissions(&shard, original).unwrap();
        // Privileged test processes may successfully unlink through a read-only directory.
        if local.size(&blob).is_some() {
            assert!(result.is_err());
        }
        assert!(engine.get_run(&run.id).is_err());
        let mut deletions = 0;
        while let Ok(notif) = rx.try_recv() {
            if matches!(serde_json::from_value::<SubscriptionEvent>(notif.params),
                Ok(SubscriptionEvent::RunDeleted {run_id,..}) if run_id == run.id)
            {
                deletions += 1;
            }
        }
        assert_eq!(
            deletions, 1,
            "{method} loses or duplicates a committed deletion"
        );
    }
}

#[tokio::test]
async fn run_prune_dry_run_matches_execute_and_respects_include_finished() {
    let (_tmp, _project, engine, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());

    let start_wf = |wf: &str| RunRequest {
        workspace: None,
        work_item: None,
        workflow: wf.into(),
        request: Some(format!("run {wf}")),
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
    };

    let waiting: RunView = rpc_ok(&disp, &admin, "run.start", json!(start_wf("gated"))).await;
    let to_stop: RunView = rpc_ok(&disp, &admin, "run.start", json!(start_wf("gated"))).await;
    let stopped: RunView = rpc_ok(&disp, &admin, "run.stop", json!({ "run_id": to_stop.id })).await;
    let to_close: RunView = rpc_ok(&disp, &admin, "run.start", json!(start_wf("gated"))).await;
    let closed: RunView =
        rpc_ok(&disp, &admin, "run.close", json!({ "run_id": to_close.id })).await;
    let finished: RunView = rpc_ok(&disp, &admin, "run.start", json!(start_wf("quick"))).await;

    let closed_blob = engine
        .blobs()
        .put(b"closed-run-exclusive-blob-data", 1024 * 1024)
        .unwrap();
    if let yunta_store::backend::BlobBackend::Local(ref lb) = **engine.blobs() {
        lb.set_modified_time(
            &closed_blob,
            std::time::SystemTime::now() - std::time::Duration::from_secs(120),
        )
        .unwrap();
    }
    engine
        .store_arc()
        .record_object_ref(ObjectRefOwner::Run, closed.id.as_str(), &closed_blob)
        .unwrap();

    // Dry run (default: closed only) must list only `closed` and mutate nothing.
    let preview: RunPruneResult = rpc_ok(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": false, "dry_run": true }),
    )
    .await;
    assert!(preview.dry_run);
    assert_eq!(preview.deleted_runs, vec![closed.id.clone()]);
    assert!(preview.removed_blobs >= 1);
    assert!(preview.reclaimed_bytes >= 30);
    assert!(engine.blobs().exists(&closed_blob));

    // Actual prune (closed only) must match preview and keep waiting, stopped, finished.
    let actual: RunPruneResult = rpc_ok(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": false, "dry_run": false }),
    )
    .await;
    assert!(!actual.dry_run);
    assert_eq!(actual.deleted_runs, preview.deleted_runs);
    assert_eq!(actual.removed_blobs, preview.removed_blobs);
    assert_eq!(actual.reclaimed_bytes, preview.reclaimed_bytes);
    assert!(!engine.blobs().exists(&closed_blob));

    let after_closed_prune: Page<RunView> =
        rpc_ok(&disp, &admin, "run.list", json!({ "all": true })).await;
    let remaining_ids: Vec<RunId> = after_closed_prune
        .items
        .iter()
        .map(|r| r.id.clone())
        .collect();
    assert!(remaining_ids.contains(&waiting.id));
    assert!(remaining_ids.contains(&stopped.id));
    assert!(remaining_ids.contains(&finished.id));
    assert!(!remaining_ids.contains(&closed.id));

    // Prune with include_finished:true deletes `finished` while keeping `waiting` and `stopped`.
    let prune_fin: RunPruneResult = rpc_ok(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": true, "dry_run": false }),
    )
    .await;
    assert_eq!(prune_fin.deleted_runs, vec![finished.id.clone()]);
    assert_eq!(engine.run_status_counts(), (0, 1));
}

#[tokio::test]
async fn run_ref_suffix_resolves_uniquely_and_fails_closed_on_ambiguity() {
    let (_tmp, _project, engine, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());

    // Insert two runs sharing the exact same trailing 6-char suffix (same entropy, different timestamp)
    // and one run with a unique trailing 6-char suffix.
    let run_a = RunId::from_parts(1_700_000_000_001, 777);
    let run_b = RunId::from_parts(1_700_000_000_002, 777);
    let run_u = RunId::from_parts(1_700_000_000_001, 888);
    assert_eq!(run_a.short_id(), run_b.short_id());
    assert_ne!(run_a.short_id(), run_u.short_id());

    let cfg = Arc::new(Config::default());
    let wf_digest = Digest::of_bytes(QUICK_WORKFLOW.as_bytes());
    let make_created = |id: &RunId| Event {
        run: id.clone(),
        seq: Seq::new(1).unwrap(),
        at: Timestamp::from_millis(1_700_000_000_000),
        actor: Actor::person("local-admin", Surface::Cli),
        body: EventBody::RunCreated {
            target: None,
            project: ProjectId::from_origin("test-proj"),
            workflow: WorkflowName::parse("quick").unwrap(),
            workflow_digest: wf_digest.clone(),
            config: Box::new(cfg.run.clone()),
            base_sha: "abc1234".into(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            work_item_fingerprint: None,
            effective_level: Some(0),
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
    };
    engine.store_arc().append(&make_created(&run_a)).unwrap();
    engine.store_arc().append(&make_created(&run_b)).unwrap();
    engine.store_arc().append(&make_created(&run_u)).unwrap();

    // Unique 6-char suffix (even lowercase!) works across run.get, workflow.graph --run, run.close, and run.delete.
    let unique_lower = run_u.short_id().to_ascii_lowercase();
    let got: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": unique_lower })).await;
    assert_eq!(got.id, run_u);

    let graph: WorkflowGraphView = rpc_ok(
        &disp,
        &admin,
        "workflow.graph",
        json!({ "run_id": unique_lower }),
    )
    .await;
    assert_eq!(graph.workflow, "quick");

    // Ambiguous suffix MUST fail closed with ErrorCode::Invalid (`ambiguous_run_id`) listing both full ULIDs.
    let shared_suffix = run_a.short_id().to_string();
    for method in ["run.get", "run.stop", "run.close", "run.delete"] {
        let err = rpc_raw(&disp, &admin, method, json!({ "run_id": shared_suffix }))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid, "{method} must return Invalid");
        assert_eq!(
            err.rule.as_deref(),
            Some("ambiguous_run_id"),
            "{method} must fail closed with ambiguous_run_id"
        );
        let matches: Vec<String> = err
            .data
            .get("matches")
            .and_then(Value::as_array)
            .expect("matches array")
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert_eq!(matches, vec![run_a.as_str(), run_b.as_str()]);
    }

    // Verify neither colliding run was mutated or deleted by the ambiguous calls.
    let still_a: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": run_a })).await;
    let still_b: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": run_b })).await;
    assert_eq!(still_a.status, RunStatus::Running);
    assert_eq!(still_b.status, RunStatus::Running);

    // Everything a person opens to read a run takes the suffix too, from whoever may read it.
    let session = SessionId::example();
    let said = |seq, text: &str| VoiceRecord {
        run: run_u.clone(),
        session: session.clone(),
        first_seq: seq,
        seq,
        at: Timestamp::from_millis(1_700_000_000_000),
        kind: "agent".into(),
        body: json!({ "text": text }).to_string(),
    };
    let kept = [said(1, "Reading the parser."), said(2, "It has no cap.")];
    engine.store_arc().keep_voice(&kept).unwrap();
    let viewer = AuthContext::remote_principal("reader".into(), Role::Viewer, None);
    let voice = |before: Option<String>| json!({ "run_id": unique_lower, "session_id": session, "limit": 1, "before": before });
    let last: Page<VoiceMessage> = rpc_ok(&disp, &viewer, "run.voice", voice(None)).await;
    assert_eq!(last.items[0].text, "It has no cap.");
    let first: Page<VoiceMessage> =
        rpc_ok(&disp, &viewer, "run.voice", voice(last.next_cursor)).await;
    assert_eq!(first.items[0].text, "Reading the parser.");
    assert_eq!(first.next_cursor, None);

    let changes: RunChanges = rpc_ok(
        &disp,
        &viewer,
        "run.changes",
        json!({ "run_id": unique_lower }),
    )
    .await;
    assert_eq!((changes.files, changes.unavailable), (Vec::new(), None));
    let no_plan = json!({ "run_id": unique_lower, "document": wf_digest });
    let err = rpc_raw(&disp, &viewer, "run.plan", no_plan)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // The workflow of this run is nowhere to be read, and the thread names every step with it.
    let read = json!({ "run_id": unique_lower });
    let err = rpc_raw(&disp, &viewer, "run.thread", read)
        .await
        .unwrap_err();
    assert_eq!(err.rule.as_deref(), Some("run_workflow_gone"));
    assert!(
        err.problem.contains("yunta status")
            || err
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("yunta status")),
        "{err}"
    );

    // Close and delete the unique run via its 6-char suffix.
    let closed_u: RunView = rpc_ok(
        &disp,
        &admin,
        "run.close",
        json!({ "run_id": unique_lower }),
    )
    .await;
    assert_eq!(closed_u.status, RunStatus::Closed);
    let del_u: RunDeleteResult = rpc_ok(
        &disp,
        &admin,
        "run.delete",
        json!({ "run_id": unique_lower }),
    )
    .await;
    assert!(del_u.deleted);
    assert_eq!(del_u.run_id, run_u);

    // Unknown suffix returns NotFound; malformed short ref returns Invalid.
    let nf = rpc_raw(&disp, &admin, "run.get", json!({ "run_id": "ZZZZ99" }))
        .await
        .unwrap_err();
    assert_eq!(nf.code, ErrorCode::NotFound);

    let inv = rpc_raw(&disp, &admin, "run.get", json!({ "run_id": "ab" }))
        .await
        .unwrap_err();
    assert_eq!(inv.code, ErrorCode::Invalid);

    // Verify MCP tool names exist for `run_delete` and `run_prune`.
    assert_eq!(Method::RunDelete.mcp_tool_name(), "run_delete");
    assert_eq!(Method::RunPrune.mcp_tool_name(), "run_prune");
}

#[tokio::test]
async fn close_on_live_session_and_stop_with_interrupted_turn_exit_cleanly() {
    // 1. Direct `run.close` on a live running session exits without `RunFinalized` error
    //    and marks all projected sessions inactive.
    {
        let (_tmp, project, engine, disp) = setup_fixture();
        let admin = AuthContext::local_admin("local-admin".to_string());
        let interrupted = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let turn_started = Arc::new(Notify::new());
        {
            let i = Arc::clone(&interrupted);
            let c = Arc::clone(&closed);
            let t = Arc::clone(&turn_started);
            engine.set_provider_factory(Arc::new(move |_| {
                Box::new(BlockingProvider {
                    interrupted: Arc::clone(&i),
                    closed: Arc::clone(&c),
                    turn_started: Arc::clone(&t),
                    emit_interrupted_turn_ended: true,
                })
            }));
        }

        let disp_bg = Arc::clone(&disp);
        let admin_bg = admin.clone();
        let start_handle = tokio::spawn(async move {
            rpc_raw(
                &disp_bg,
                &admin_bg,
                "run.start",
                json!(RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "agent".into(),
                    request: Some("Direct close live session".into()),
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
                }),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(10), turn_started.notified())
            .await
            .expect("live session did not start");

        let list: Page<RunView> = rpc_ok(&disp, &admin, "run.list", json!({ "all": false })).await;
        let run_id = list.items[0].id.clone();

        let wt = engine
            .workspace()
            .worktrees_root()
            .join(format!("run-{run_id}"));
        let branch = format!(
            "yunta/live-close-{}",
            run_id.short_id().to_ascii_lowercase()
        );
        let base_sha = engine
            .workspace()
            .git()
            .rev_parse(&project, "HEAD")
            .unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args(["branch", &branch, &base_sha])
            .status()
            .unwrap()
            .success());
        engine
            .workspace()
            .git()
            .add_worktree(&project, &wt, &base_sha)
            .unwrap();
        engine
            .store_arc()
            .append_next_batch(
                &run_id,
                Timestamp::from_millis(1_700_000_000_110),
                vec![(
                    Actor::engine(),
                    EventBody::BranchBound {
                        branch_name: branch.clone(),
                        remote: "origin".into(),
                    },
                )],
            )
            .unwrap();

        let closed_view: RunView =
            rpc_ok(&disp, &admin, "run.close", json!({ "run_id": run_id })).await;
        assert_eq!(closed_view.status, RunStatus::Closed);
        assert!(
            (closed_view.sessions.iter())
                .all(|s| !s.active && s.standing == SessionStanding::Closed),
            "every session of a closed run is closed: {:?}",
            closed_view.sessions
        );
        assert!(interrupted.load(Ordering::SeqCst));
        assert!(closed.load(Ordering::SeqCst));
        assert!(!wt.exists());
        assert!(!engine.workspace().local_branch_exists(&branch));

        let start_res = tokio::time::timeout(Duration::from_secs(10), start_handle)
            .await
            .expect("background run.start must exit promptly after direct run.close")
            .expect("join start task");
        assert!(
            start_res.is_ok(),
            "background run.start must not fail with RunFinalized after run.close: {start_res:?}"
        );
    }

    // 2. `run.stop` with a driver emitting `TurnEnded(Interrupted)` must exit cleanly
    //    without starting a follow-up turn on the stopped run.
    {
        let (_tmp, _project, engine, disp) = setup_fixture();
        let admin = AuthContext::local_admin("local-admin".to_string());
        let interrupted = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let turn_started = Arc::new(Notify::new());
        {
            let i = Arc::clone(&interrupted);
            let c = Arc::clone(&closed);
            let t = Arc::clone(&turn_started);
            engine.set_provider_factory(Arc::new(move |_| {
                Box::new(BlockingProvider {
                    interrupted: Arc::clone(&i),
                    closed: Arc::clone(&c),
                    turn_started: Arc::clone(&t),
                    emit_interrupted_turn_ended: true,
                })
            }));
        }

        let disp_bg = Arc::clone(&disp);
        let admin_bg = admin.clone();
        let start_handle = tokio::spawn(async move {
            rpc_raw(
                &disp_bg,
                &admin_bg,
                "run.start",
                json!(RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "agent".into(),
                    request: Some("Interrupted turn stop test".into()),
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
                }),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(10), turn_started.notified())
            .await
            .expect("live session did not start");
        let list: Page<RunView> = rpc_ok(&disp, &admin, "run.list", json!({ "all": false })).await;
        let run_id = list.items[0].id.clone();

        let stopped: RunView = rpc_ok(&disp, &admin, "run.stop", json!({ "run_id": run_id })).await;
        assert_eq!(stopped.status, RunStatus::Stopped);

        let start_res = tokio::time::timeout(Duration::from_secs(10), start_handle)
            .await
            .expect("background run.start must exit promptly after run.stop")
            .expect("join start task");
        assert!(
            start_res.is_ok(),
            "background start exited cleanly: {start_res:?}"
        );

        let events = engine.events_for_run(&run_id).unwrap();
        let turns_started = events
            .iter()
            .filter(|ev| matches!(ev.body, EventBody::TurnStarted { .. }))
            .count();
        assert_eq!(
            turns_started, 1,
            "run.stop must not loop into a second turn after TurnEnded(Interrupted)"
        );
    }
}

/// Waits for an approval with a folder of its own.
const REVIEWED_WORKFLOW: &str = r#"version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: ok
  approve:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
    after: [check]
"#;

/// The database of the daemon, with the log of `broken` in a form nobody reads.
fn database_without_the_log_of(tmp: &TempDir, broken: &RunView) -> rusqlite::Connection {
    let database = rusqlite::Connection::open(tmp.path().join("data/yunta.db")).unwrap();
    let break_log = "UPDATE events SET body_json = '{' WHERE run_id = ?1";
    database.execute(break_log, [broken.id.as_str()]).unwrap();
    database
}

/// A list without a run reads as if that run were gone, so a store that does not answer is an
/// error. A log that nobody can read does not take the other runs with it.
/// Reached by: `crates/engine/src/engine.rs`, `crates/server/src/dispatch/access.rs`.
#[tokio::test]
async fn a_list_of_runs_fails_when_the_store_does_not_answer() {
    let (tmp, _, _, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());
    let starts = json!({"workflow": "gated"});
    let broken: RunView = rpc_ok(&disp, &admin, "run.start", starts.clone()).await;
    let reads: RunView = rpc_ok(&disp, &admin, "run.start", starts).await;
    let database = database_without_the_log_of(&tmp, &broken);

    let list = async |of: Value| -> Result<Vec<RunId>, ErrorCode> {
        let page = rpc_raw(&disp, &admin, "run.list", of).await;
        let page: Page<RunView> = serde_json::from_value(page.map_err(|e| e.code)?).unwrap();
        Ok(page.items.into_iter().map(|run| run.id).collect())
    };
    let (all, of_a_project) = (json!({}), json!({"project": "default"}));
    for of in [&all, &of_a_project] {
        assert_eq!(list(of.clone()).await, Ok(vec![reads.id.clone()]), "{of}");
    }

    for (table, of) in [("run_starters", of_a_project), ("events", all)] {
        let hide = format!("ALTER TABLE {table} RENAME TO hidden");
        let show = format!("ALTER TABLE hidden RENAME TO {table}");
        database.execute_batch(&hide).unwrap();
        assert_eq!(list(of.clone()).await, Err(ErrorCode::Internal), "{table}");
        database.execute_batch(&show).unwrap();
        assert_eq!(list(of).await, Ok(vec![reads.id.clone()]), "{table}");
    }
}

/// Reached by: `crates/engine/src/engine.rs`.
#[tokio::test]
async fn gc_leaves_the_folder_of_a_live_run_whose_log_does_not_read() {
    let (tmp, project, engine, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());
    let reviewed = project.join(".yunta/workflows/reviewed.yaml");
    std::fs::write(reviewed, REVIEWED_WORKFLOW).unwrap();
    let starts = json!({"workflow": "reviewed"});
    let run: RunView = rpc_ok(&disp, &admin, "run.start", starts).await;
    let folder = engine.events_for_run(&run.id).unwrap();
    let folder = folder.into_iter().find_map(|event| match event.body {
        EventBody::TreeLeased { tree, .. } => Some(PathBuf::from(tree)),
        _ => None,
    });
    let folder = folder.expect("the run works in a folder");
    let _: RunView = rpc_ok(&disp, &admin, "run.stop", json!({"run_id": run.id})).await;

    database_without_the_log_of(&tmp, &run);
    engine.gc(false).unwrap();
    assert!(folder.join("README.md").is_file());
}

#[tokio::test]
async fn multi_project_prune_and_shared_or_checked_out_branch_protection() {
    let (tmp, primary_repo, engine, disp) = setup_fixture();
    let admin = AuthContext::local_admin("local-admin".to_string());

    // Prepare a secondary registered git repository sharing the same daemon store and GC lock.
    let secondary_repo = tmp.path().join("secondary");
    std::fs::create_dir_all(secondary_repo.join(".yunta/workflows")).unwrap();
    let run_git = |repo: &PathBuf, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&secondary_repo, &["init", "-b", "main"]);
    run_git(
        &secondary_repo,
        &["config", "user.email", "test@yunta.invalid"],
    );
    run_git(&secondary_repo, &["config", "user.name", "Test"]);
    std::fs::write(secondary_repo.join("README.md"), "secondary\n").unwrap();
    std::fs::write(secondary_repo.join(".yunta/config.yaml"), CONFIG_YAML).unwrap();
    std::fs::write(
        secondary_repo.join(".yunta/workflows/quick.yaml"),
        QUICK_WORKFLOW,
    )
    .unwrap();
    run_git(&secondary_repo, &["add", "."]);
    run_git(&secondary_repo, &["commit", "-m", "init secondary"]);

    engine
        .store_arc()
        .upsert_project("secondary", secondary_repo.to_str().unwrap())
        .unwrap();
    let secondary_engine = Arc::new(
        engine
            .for_project_root("secondary", secondary_repo.clone())
            .unwrap(),
    );

    let quick_req = RunRequest {
        workspace: None,
        work_item: None,
        workflow: "quick".into(),
        request: Some("finished run".into()),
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
    };
    let gated_req = RunRequest {
        workspace: None,
        work_item: None,
        workflow: "gated".into(),
        request: Some("gated run".into()),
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
    };

    // 1. Secondary repo finished run with its real engine-created worktree & local branch -> MUST be pruned.
    let sec_run = secondary_engine
        .start_run_for_project(
            &quick_req,
            Some("secondary"),
            Actor::person("local-admin", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(sec_run.status, RunStatus::Finished);
    let sec_branch = sec_run
        .branch
        .clone()
        .expect("secondary run must bind a local branch");
    assert!(secondary_engine
        .workspace()
        .local_branch_exists(&sec_branch));
    let sec_tree_rel = secondary_engine
        .events_for_run(&sec_run.id)
        .unwrap()
        .into_iter()
        .find_map(|ev| match ev.body {
            EventBody::TreeLeased { tree, .. } => Some(tree),
            _ => None,
        })
        .expect("secondary run must lease a worktree");
    let sec_wt = secondary_engine
        .workspace()
        .worktrees_root()
        .join(&sec_tree_rel);
    assert!(
        sec_wt.is_dir(),
        "secondary worktree must exist before prune at {}",
        sec_wt.display()
    );

    let mut scoped = admin.clone();
    scoped.project = Some("default".into());
    for (actor, include_finished, dry_run) in [
        (&scoped, true, true),
        (&admin, false, true),
        (&scoped, true, false),
    ] {
        let excluded: RunPruneResult = rpc_ok(
            &disp,
            actor,
            "run.prune",
            json!({ "include_finished": include_finished, "dry_run": dry_run }),
        )
        .await;
        assert!(excluded.deleted_runs.is_empty());
        assert!(
            excluded.removed_trees.is_empty(),
            "excluded worktree appears in prune results: {:?}",
            excluded.removed_trees
        );
        assert!(sec_wt.is_dir());
    }

    // 2. Primary finished run sharing its branch with a kept `stopped` run -> branch MUST survive.
    let prim_shared_fin: RunView = rpc_ok(&disp, &admin, "run.start", json!(quick_req)).await;
    assert_eq!(prim_shared_fin.status, RunStatus::Finished);
    let shared_branch = prim_shared_fin
        .branch
        .clone()
        .expect("primary finished run must bind a local branch");
    let kept_waiting: RunView = rpc_ok(&disp, &admin, "run.start", json!(gated_req)).await;
    engine
        .store_arc()
        .append_next_batch(
            &kept_waiting.id,
            Timestamp::from_millis(1_700_000_000_310),
            vec![(
                Actor::engine(),
                EventBody::BranchBound {
                    branch_name: shared_branch.clone(),
                    remote: "origin".into(),
                },
            )],
        )
        .unwrap();
    let kept_stopped: RunView = rpc_ok(
        &disp,
        &admin,
        "run.stop",
        json!({ "run_id": kept_waiting.id }),
    )
    .await;

    // 3. Primary finished run whose branch is checked out in a surviving external linked worktree -> MUST survive.
    let prim_checked_out_fin: RunView = rpc_ok(&disp, &admin, "run.start", json!(quick_req)).await;
    assert_eq!(prim_checked_out_fin.status, RunStatus::Finished);
    let linked_branch = prim_checked_out_fin
        .branch
        .clone()
        .expect("primary checked-out run must bind a local branch");
    let checked_out_run_wt = engine
        .events_for_run(&prim_checked_out_fin.id)
        .unwrap()
        .into_iter()
        .find_map(|ev| match ev.body {
            EventBody::TreeLeased { tree, .. } => {
                Some(engine.workspace().worktrees_root().join(tree))
            }
            _ => None,
        })
        .expect("primary checked-out run must lease a worktree");
    if checked_out_run_wt.is_dir() {
        // Detach the run's own worktree so an external surviving worktree can check out the branch.
        run_git(&checked_out_run_wt, &["checkout", "--detach"]);
    }
    let surviving_linked_wt = tmp.path().join("surviving-linked-wt");
    run_git(
        &primary_repo,
        &[
            "worktree",
            "add",
            surviving_linked_wt.to_str().unwrap(),
            &linked_branch,
        ],
    );

    // Dry-run and actual prune must match byte-for-byte, delete secondary worktree/branch,
    // and protect BOTH the shared-with-stopped branch and the surviving-linked-worktree branch.
    let preview: RunPruneResult = rpc_ok(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": true, "dry_run": true }),
    )
    .await;
    assert!(preview.dry_run);
    assert!(preview.deleted_runs.contains(&sec_run.id));
    assert!(preview.deleted_runs.contains(&prim_shared_fin.id));
    assert!(preview.deleted_runs.contains(&prim_checked_out_fin.id));
    assert!(!preview.deleted_runs.contains(&kept_stopped.id));
    assert_eq!(preview.removed_branches, vec![sec_branch.clone()]);

    let actual: RunPruneResult = rpc_ok(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": true, "dry_run": false }),
    )
    .await;
    assert!(!actual.dry_run);
    assert_eq!(actual.deleted_runs, preview.deleted_runs);
    assert_eq!(actual.removed_trees, preview.removed_trees);
    assert_eq!(actual.removed_branches, preview.removed_branches);
    assert_eq!(actual.removed_blobs, preview.removed_blobs);
    assert_eq!(actual.reclaimed_bytes, preview.reclaimed_bytes);

    assert!(!sec_wt.exists(), "secondary repo worktree must be removed");
    assert!(
        !secondary_engine
            .workspace()
            .local_branch_exists(&sec_branch),
        "secondary repo branch must be deleted"
    );
    assert!(
        engine.workspace().local_branch_exists(&shared_branch),
        "branch still referenced by kept stopped run must survive prune"
    );
    assert!(
        engine.workspace().local_branch_exists(&linked_branch),
        "branch checked out in surviving linked worktree must survive prune"
    );
}
