//! End-to-end contract suite verifying fail-closed unwired configuration and
//! workflow features, isolated voice broadcast channels with explicit lag resync,
//! `RunDeleted` tenant-scoped notifications, durable SQLite Migration 9 state
//! (`opened_places`, `web_sessions`, `workflow_draft_prs`, per-lease heartbeats),
//! storage hardening, remote multi-repo project parameters, interactive browser
//! OIDC login, HTTP REST rate limiting, bundled official packs, typed inputs,
//! gate approvers/expiry, organization policy enforcement, merge-queue reapproval
//! and repair watching, worker release/reaping, and config/edit invariants.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest as Sha2Digest, Sha256};
use tempfile::TempDir;
use yunta_client::credentials::{
    clear_credential, load_credential, save_credential, StoredCredential,
};
use yunta_domain::config::{parse_config, resolve_layers, ConfigScope};
use yunta_domain::document::{PacksLock, Part};
use yunta_domain::edit::{apply_edit, WorkflowEdit};
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::{AgentName, OptionId, PackRef, RunId, SessionId, Timestamp};
use yunta_domain::learning::{LearningSignal, LearningSignalKind};
use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueItemState};
use yunta_domain::naming::NamingContext;
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_domain::spend::{Cost, Measure, ModelSpend, Spend, SpendLimit, TokenTotals, Usd};
use yunta_domain::workflow::parse_workflow;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    BoxRunParams, ConfigSaveParams, DecisionListParams, DecisionMarkOpenedParams,
    DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, GrantAmount,
    MergeQueueEnqueueParams, MetricsSummaryParams, PackParams, ProjectParams, Role, RunListParams,
    RunPruneResult, RunRequest, RunResumeParams, ScheduleCatchup, ScheduleEntry,
    ScheduleListParams, ScheduleOverlap, ScheduleSetParams, TokenCreateParams, TokenPurpose,
    WorkerClaimParams, WorkerRegisterParams, WorkerReleaseParams, WorkflowCheckParams,
    WorkflowGetParams, WorkflowListParams, WorkflowSaveParams, WorkflowSaveResult,
    WorkspacePreviewParams,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    DecisionSummaryView, ExpectedRevision, Page, RunView, SubscriptionEvent, VoiceMessage,
    WorkflowPlace, WorkflowSourceView,
};
use yunta_server::auth::{AuthContext, WebSessionStore};
use yunta_server::cluster_runtime::normalize_advertised_internal_url;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::maintenance::SharedDaemonState;
use yunta_server::oidc::{JwkKey, OidcConfig, OidcVerifier};
use yunta_server::policy::PolicyManager;
use yunta_server::socket::LocalDaemon;
use yunta_store::backend::BlobBackend;
use yunta_store::traits::BlobStore;
use yunta_testkit::parity::until;
use yunta_workspace::git::HermeticGit;

/// Fixed epoch timestamp in milliseconds for deterministic test clocks.
const FIXED_NOW_MS: i64 = 1_765_000_000_000;

/// Number of high-volume voice frames flooded to prove channel isolation exceeds capacity.
const VOICE_FLOOD_COUNT: usize = 350;

/// Number of state notifications flooded to intentionally overflow the state broadcast ring.
const STATE_FLOOD_COUNT: usize = 320;

/// Maximum bytes in a sample blob payload stored for mtime and GC grace verification.
const MAX_TEST_BLOB_BYTES: u64 = 65_536;

/// Age in seconds applied to an expired blob so GC removes it cleanly.
const EXPIRED_BLOB_AGE_SECS: u64 = 180;

/// Seconds per minute for advancing deterministic clocks in expiry and rate-limit checks.
const SECS_PER_MINUTE: i64 = 60;

/// Milliseconds per second for deterministic timestamp arithmetic.
const MS_PER_SEC: i64 = 1_000;

/// Web session inactivity timeout in milliseconds for restart persistence tests.
const WEB_SESSION_IDLE_MS: i64 = 300_000;

/// Fixed 32-byte Ed25519 seed for deterministic policy manager construction in tests.
const TEST_POLICY_SEED: [u8; 32] = [7u8; 32];

fn fixed_clock_at(ms: i64) -> Clock {
    Arc::new(move || Timestamp::from_millis(ms))
}

fn init_git_repo(dir: &Path, config_yaml: &str, workflows: &[(&str, &str)]) {
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::write(dir.join("README.md"), "# repo\n").unwrap();
    std::fs::write(dir.join(".yunta/config.yaml"), config_yaml).unwrap();
    for (name, body) in workflows {
        std::fs::write(
            dir.join(".yunta/workflows").join(format!("{name}.yaml")),
            body,
        )
        .unwrap();
    }
    let scratch = TempDir::new().unwrap();
    let git = HermeticGit::new(
        scratch.path().to_path_buf(),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(dir, &["init", "-b", "main"]).unwrap();
    git.commit_all(dir, "init").unwrap();
}

/// Runs the round that starts the repair of `item` and the next one, which puts what the repair
/// delivered on its pull request, and answers with the item as that left it.
async fn repaired_by_the_next_round(engine: &Arc<Engine>, item: &str) -> MergeQueueItem {
    let started = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("a round that takes the item");
    assert_eq!(started.item_id, item);
    assert_eq!(started.state, MergeQueueItemState::Repairing);
    engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap();
    engine
        .store_arc()
        .get_merge_queue_item(item)
        .unwrap()
        .expect("the item it repaired")
}

/// The answer to one call, made on a task of its own as a connection of the daemon makes it: these
/// tests are long functions, and the stack of a debug build has no room for one of them under the
/// dispatcher.
async fn rpc_call(
    disp: &Arc<Dispatcher>,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> Result<Value, yunta_protocol::error::ProtocolError> {
    let req = RpcRequest::new(RpcId::Number(1), method, params);
    let (disp, auth) = (disp.clone(), auth.clone());
    let resp = tokio::spawn(async move { disp.handle_with_auth(req, Surface::Cli, &auth).await })
        .await
        .unwrap();
    if let Some(err) = resp.error {
        Err(err.data)
    } else {
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    disp: &Arc<Dispatcher>,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> T {
    let val = rpc_call(disp, auth, method, params)
        .await
        .unwrap_or_else(|e| panic!("RPC `{method}` failed: {e:?}"));
    serde_json::from_value(val).unwrap_or_else(|e| panic!("RPC `{method}` decode failed: {e}"))
}

const BASE_CONFIG: &str = r#"version: 1
commands:
  ok: { cmd: "true" }
  echo-hi: { cmd: "echo hi" }
agent_profiles:
  builder: { provider: claude }
  reviewer: { provider: codex }
"#;

const SIMPLE_CMD_WF: &str = r#"version: 1
description: Simple command workflow
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: ok
"#;

const GATED_WF: &str = r#"version: 1
description: Simple gated workflow
nodes:
  review:
    kind: gate
    ask: always
    message: Approve change?
    options:
      - { id: approve, label: Approve }
      - { id: reject, label: Reject }
"#;

// ---------------------------------------------------------------------------
// 1. Fail-closed unwired features and prompt template validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fail_closed_unwired_features_and_prompt_templates_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let call_wf = r#"version: 1
description: Unsupported call node
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: simple
"#;
    let bad_prompt_file_wf = r#"version: 1
description: Prompt file with invalid template variable
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    role: builder
    permissions: read
    prompt: { file: "prompts/bad.md" }
  review:
    kind: gate
    after: [work]
    shows: [findings]
    message: Done?
    options:
      - { id: accept, label: Accept }
"#;
    let good_prompt_file_wf = r#"version: 1
description: Prompt file with valid template variable
defaults:
  on_failure: { "*": ask }
inputs:
  request: { type: text, request: true }
nodes:
  work:
    kind: agent
    role: builder
    permissions: read
    prompt: { file: "prompts/good.md" }
  review:
    kind: gate
    after: [work]
    shows: [findings]
    message: Done?
    options:
      - { id: accept, label: Accept }
"#;
    let bad_dag_order_file_wf = r#"version: 1
description: Prompt file references node output without DAG edge
defaults:
  on_failure: { "*": ask }
nodes:
  producer:
    kind: command
    run: ok
  consumer:
    kind: agent
    role: builder
    permissions: read
    prompt: { file: "prompts/dag-order.md" }
  review:
    kind: gate
    after: [consumer]
    shows: [findings]
    message: Done?
    options:
      - { id: accept, label: Accept }
"#;
    let bad_pr_title_wf = r#"version: 1
description: PR title with unknown template variable
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    run: ok
  ship:
    kind: pull_request
    after: [step]
    title: "Fix ${inputs.nonexistent}"
"#;
    let bad_pr_order_wf = r#"version: 1
description: PR title references node output without DAG dependency
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    run: ok
  ship:
    kind: pull_request
    title: "Ship ${step.output}"
"#;
    let opt_template_wf = r#"version: 1
description: Optional template variable renders empty cleanly
defaults:
  on_failure: { "*": ask }
inputs:
  request: { type: text, request: true }
nodes:
  work:
    kind: agent
    role: builder
    permissions: read
    prompt: "Req=${inputs.request} Optional=${work_item.title?}"
  review:
    kind: gate
    after: [work]
    shows: [findings]
    message: Done?
    options:
      - { id: accept, label: Accept }
"#;

    init_git_repo(
        &repo,
        BASE_CONFIG,
        &[
            ("simple", SIMPLE_CMD_WF),
            ("caller", call_wf),
            ("bad-prompt-file", bad_prompt_file_wf),
            ("good-prompt-file", good_prompt_file_wf),
            ("bad-dag-order-file", bad_dag_order_file_wf),
            ("bad-pr-title", bad_pr_title_wf),
            ("bad-pr-order", bad_pr_order_wf),
            ("opt-template", opt_template_wf),
        ],
    );
    std::fs::create_dir_all(repo.join(".yunta/prompts")).unwrap();
    std::fs::write(
        repo.join(".yunta/prompts/bad.md"),
        "Broken template ${inputs.does_not_exist}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/prompts/good.md"),
        "Valid template ${inputs.request}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/prompts/dag-order.md"),
        "Reads ${producer.output} without after edge\n",
    )
    .unwrap();
    let scratch = TempDir::new().unwrap();
    let git = HermeticGit::new(
        scratch.path().to_path_buf(),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.commit_all(&repo, "add prompt files").unwrap();

    // 1. Unwired configuration features fail closed in `parse_config`.
    let invalid_configs: &[(&str, &str)] = &[
        ("hooks", "version: 1\nhooks:\n  before:\n    - ok\n"),
        (
            "mcp",
            "version: 1\nmcp:\n  tools:\n    command: [echo, hi]\n",
        ),
        (
            "knowledge.sources",
            "version: 1\nknowledge:\n  sources:\n    docs:\n      kind: local\n",
        ),
        ("packs", "version: 1\npacks: {}\n"),
        ("client", "version: 1\nclient: {}\n"),
        ("daemon", "version: 1\ndaemon: {}\n"),
        ("retention", "version: 1\nretention: {}\n"),
        ("learning", "version: 1\nlearning: {}\n"),
        ("flaky", "version: 1\nflaky: {}\n"),
        (
            "project.attributes",
            "version: 1\nproject:\n  attributes:\n    tier: core\n",
        ),
        (
            "server.unknown",
            "version: 1\nserver:\n  listen: 127.0.0.1:9999\n",
        ),
        (
            "server.ingestion.unknown",
            "version: 1\nserver:\n  ingestion:\n    unknown_key: true\n",
        ),
    ];
    for (label, raw) in invalid_configs {
        let err = parse_config(raw, ConfigScope::Person)
            .expect_err(&format!("config `{label}` must fail closed"));
        assert!(
            !err.message.is_empty(),
            "config `{label}` must emit a diagnostic message"
        );
    }

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person,
            data,
            forge,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(scratch.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(engine, tmp.path().join("daemon.sock"), "alice".into()).unwrap());
    let admin = AuthContext::local_admin("alice".into());

    // 2. Valid `kind: call` passes `workflow.check` and runs end-to-end, while unknown call targets still fail closed.
    let call_check: yunta_protocol::views::WorkflowCheckView =
        rpc_ok(&disp, &admin, "workflow.check", json!({ "name": "caller" })).await;
    assert!(
        call_check.ok,
        "valid kind: call must pass workflow.check, got {:?}",
        call_check.diagnostics
    );

    let call_run: yunta_protocol::views::RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "caller".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(call_run.workflow.as_str(), "caller");

    let missing_call_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({
            "source": "version: 1\ndescription: Bad caller\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  c:\n    kind: call\n    workflow: nonexistent-sub\n"
        }),
    )
    .await;
    assert!(!missing_call_check.ok);
    assert!(
        missing_call_check
            .diagnostics
            .iter()
            .any(|d| d.message.contains("unknown called workflow")),
        "expected unknown called workflow diagnostic, got {:?}",
        missing_call_check.diagnostics
    );

    // 3. Prompt file `${...}`, DAG ordering, and PR title `${...}` templates are checked statically.
    let bad_file_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "bad-prompt-file" }),
    )
    .await;
    assert!(!bad_file_check.ok);
    assert!(
        bad_file_check
            .diagnostics
            .iter()
            .any(|d| d.message.contains("does_not_exist")),
        "prompt file failure must point specifically to unknown input `does_not_exist`, got {:?}",
        bad_file_check.diagnostics
    );

    let good_file_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "good-prompt-file" }),
    )
    .await;
    assert!(
        good_file_check.ok,
        "valid prompt file positive control must pass check: {:?}",
        good_file_check.diagnostics
    );

    let bad_dag_file_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "bad-dag-order-file" }),
    )
    .await;
    assert!(!bad_dag_file_check.ok);
    assert!(
        bad_dag_file_check
            .diagnostics
            .iter()
            .any(|d| d.message.contains("producer")),
        "prompt file referencing unordered node output must fail DAG check, got {:?}",
        bad_dag_file_check.diagnostics
    );

    let bad_pr_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "bad-pr-title" }),
    )
    .await;
    assert!(!bad_pr_check.ok);
    assert!(
        bad_pr_check
            .diagnostics
            .iter()
            .any(|d| d.message.contains("nonexistent")),
        "pull_request title failure must point specifically to `nonexistent`, got {:?}",
        bad_pr_check.diagnostics
    );

    let bad_pr_order_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "bad-pr-order" }),
    )
    .await;
    assert!(!bad_pr_order_check.ok);
    assert!(
        bad_pr_order_check
            .diagnostics
            .iter()
            .any(|d| d.message.contains("step")),
        "pull_request title referencing unordered node output must fail DAG check, got {:?}",
        bad_pr_order_check.diagnostics
    );

    // Positive control: optional `?` template variable passes static check cleanly.
    let opt_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "opt-template" }),
    )
    .await;
    assert!(
        opt_check.ok,
        "optional template variable must pass check: {:?}",
        opt_check.diagnostics
    );
}

// ---------------------------------------------------------------------------
// 2. Voice broadcast isolation, lag resync, tenant-scoped RunDeleted & topics
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_isolation_resync_run_deleted_and_topics_contract() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    init_git_repo(&repo_a, BASE_CONFIG, &[("simple", SIMPLE_CMD_WF)]);
    init_git_repo(&repo_b, BASE_CONFIG, &[("simple", SIMPLE_CMD_WF)]);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo_a.clone(),
            person,
            data,
            forge,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let shared = Arc::new(SharedDaemonState::new());
    let policy = Arc::new(PolicyManager::new("test-key", TEST_POLICY_SEED));
    let disp = Arc::new(
        Dispatcher::with_policy_manager_and_shared_state(
            Arc::clone(&engine),
            tmp.path().join("daemon.sock"),
            "alice".into(),
            policy,
            Arc::clone(&shared),
        )
        .unwrap(),
    );
    let admin = AuthContext::local_admin("alice".into());

    // Register proj-a and proj-b.
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "project.add",
        json!(ProjectParams {
            name: Some("proj-a".into()),
            path: Some(repo_a.to_string_lossy().to_string()),
            force: false,
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "project.add",
        json!(ProjectParams {
            name: Some("proj-b".into()),
            path: Some(repo_b.to_string_lossy().to_string()),
            force: false,
        }),
    )
    .await;

    // 1. Voice flood on `voice_tx` must NOT drop state events on `events_tx`.
    let mut state_rx = shared.subscribe_notifications();
    let mut voice_rx = shared.subscribe_voice();
    let run_a: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "simple".into(),
            project: Some("proj-a".into()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(run_a.status, RunStatus::Finished);

    for i in 0..VOICE_FLOOD_COUNT {
        let seq = u64::try_from(i + 1).unwrap_or(1);
        disp.publish_voice(VoiceMessage {
            run_id: run_a.id.clone(),
            session_id: SessionId::example(),
            seq,
            first_seq: seq,
            at: yunta_domain::id::Timestamp::example(),
            tool_call: None,
            turn: None,
            kind: "say".into(),
            text: format!("voice line {i}"),
            stand_in: None,
        });
    }

    let run_b: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "simple".into(),
            project: Some("proj-b".into()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(run_b.status, RunStatus::Finished);

    // State receiver must drain cleanly without RecvError::Lagged and contain run_b.
    let mut saw_run_b = false;
    while let Ok(notif) = state_rx.try_recv() {
        if let Ok(SubscriptionEvent::RunChanged { change, .. }) =
            serde_json::from_value::<SubscriptionEvent>(notif.params)
        {
            if change.run_id == run_b.id {
                saw_run_b = true;
            }
        }
    }
    assert!(
        saw_run_b,
        "state broadcast channel must retain RunChanged despite voice flood"
    );
    assert!(
        matches!(
            voice_rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
        ),
        "voice receiver must lag independently on voice_tx without disturbing events_tx"
    );

    // 2. Phantom `"workers"` subscription topic must be rejected with `unknown_topic`.
    let auth_a = AuthContext::remote_principal("tok-a".into(), Role::Admin, Some("proj-a".into()));
    let workers_err = rpc_call(&disp, &auth_a, "subscribe", json!({ "topic": "workers" }))
        .await
        .expect_err("phantom `workers` topic must be refused");
    assert_eq!(workers_err.rule.as_deref(), Some("unknown_topic"));

    // 3. `run.delete` emits `RunDeleted`, filtered strictly by project scope.
    let mut del_rx = shared.subscribe_notifications();
    let _: Value = rpc_ok(&disp, &admin, "run.delete", json!({ "run_id": run_b.id })).await;

    let mut deleted_notif = None;
    while let Ok(notif) = del_rx.try_recv() {
        if let Ok(SubscriptionEvent::RunDeleted { ref run_id, .. }) =
            serde_json::from_value::<SubscriptionEvent>(notif.params.clone())
        {
            if run_id == &run_b.id {
                deleted_notif = Some(notif);
            }
        }
    }
    let deleted_notif = deleted_notif.expect("run.delete must broadcast RunDeleted");
    let auth_b = AuthContext::remote_principal("tok-b".into(), Role::Admin, Some("proj-b".into()));
    let runs_sub: HashSet<String> = HashSet::from(["runs".to_string()]);
    assert!(
        disp.filter_notification_for_auth(&auth_a, &runs_sub, deleted_notif.clone())
            .is_none(),
        "proj-a token must NOT receive RunDeleted for proj-b"
    );
    assert!(
        disp.filter_notification_for_auth(&auth_b, &runs_sub, deleted_notif.clone())
            .is_some(),
        "proj-b token must receive RunDeleted for proj-b"
    );
    assert!(
        disp.filter_notification_for_auth(&admin, &runs_sub, deleted_notif)
            .is_some(),
        "unscoped admin must receive RunDeleted"
    );

    // 4. `run.prune` (non-dry-run) broadcasts `RunDeleted` for pruned runs.
    let mut prune_rx = shared.subscribe_notifications();
    let prune_res: RunPruneResult = rpc_ok(
        &disp,
        &admin,
        "run.prune",
        json!({ "include_finished": true, "dry_run": false }),
    )
    .await;
    assert!(prune_res.deleted_runs.contains(&run_a.id));
    let mut saw_pruned = false;
    while let Ok(notif) = prune_rx.try_recv() {
        if let Ok(SubscriptionEvent::RunDeleted {
            run_id, project_id, ..
        }) = serde_json::from_value::<SubscriptionEvent>(notif.params)
        {
            if run_id == run_a.id {
                assert_eq!(project_id.as_deref(), Some("proj-a"));
                saw_pruned = true;
            }
        }
    }
    assert!(saw_pruned, "live run.prune must broadcast RunDeleted");

    // 5. Flooding `events_tx` causes a subscribed Unix socket client to receive `ResyncRequired`.
    let sock_path = tmp.path().join("lag-test.sock");
    let local_daemon = LocalDaemon::bind(sock_path.clone(), Arc::clone(&disp))
        .await
        .unwrap();
    let stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read_half);
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
            "client_name": "lag-probe",
            "client_version": "0.1.0",
            "surface": "cli",
            "project_root": repo_a.to_string_lossy()
        }
    });
    write_half
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains("\"result\""), "initialize failed: {line}");

    let sub_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "subscribe",
        "params": { "topic": "runs" }
    });
    write_half
        .write_all(format!("{sub_req}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.contains("\"result\""), "subscribe failed: {line}");

    // Flood `events_tx` past SHARED_BROADCAST_CAPACITY (256) so subscriber lags cleanly.
    for _ in 0..STATE_FLOOD_COUNT {
        disp.publish_merge_queue_change(Some("proj-a"));
    }

    let mut saw_resync = false;
    for _ in 0..40 {
        line.clear();
        let read_res =
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await;
        let Ok(Ok(n)) = read_res else {
            break;
        };
        if n == 0 {
            break;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            if v.get("params")
                .and_then(|p| p.get("kind"))
                .and_then(Value::as_str)
                == Some("resync_required")
            {
                saw_resync = true;
                break;
            }
        }
    }
    assert!(
        saw_resync,
        "lagged socket subscriber must receive explicit `resync_required` event"
    );
    local_daemon.stop().await;
}

// ---------------------------------------------------------------------------
// 3. Durable Migration 9 state, WebSessionStore, blob GC & storage hardening
// ---------------------------------------------------------------------------

#[tokio::test]
async fn migration_9_durable_opened_places_web_sessions_and_storage_hardening_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    init_git_repo(&repo, BASE_CONFIG, &[("gated", GATED_WF)]);

    // 1. `decision.mark_opened` persists across restart and unites local surfaces while isolating remote principals.
    let run_id;
    let dec_id;
    {
        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                repo.clone(),
                person.clone(),
                data.clone(),
                forge,
                fixed_clock_at(FIXED_NOW_MS),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap(),
        );
        let disp =
            Arc::new(Dispatcher::new(engine, tmp.path().join("s1.sock"), "alice".into()).unwrap());
        let local_cli = AuthContext::local_admin("alice".into());
        let local_web = AuthContext::local_admin("web-open".into());
        let remote_bob = AuthContext::remote_principal("bob".into(), Role::Approver, None);

        let run: RunView = rpc_ok(
            &disp,
            &local_cli,
            "run.start",
            json!(RunRequest {
                workflow: "gated".into(),
                ..Default::default()
            }),
        )
        .await;
        run_id = run.id.clone();
        let decs: Page<DecisionSummaryView> = rpc_ok(
            &disp,
            &local_cli,
            "decision.list",
            json!(DecisionListParams {
                run_id: Some(run_id.clone()),
                open_only: true,
                project: None,
            }),
        )
        .await;
        dec_id = decs.items[0].id.clone();

        let db = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        db.execute_batch("CREATE TRIGGER reject_place BEFORE INSERT ON opened_places BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
        let failed = rpc_call(
            &disp,
            &local_cli,
            "decision.mark_opened",
            json!({"run_id":run_id, "decision_id":dec_id, "place":"changes"}),
        )
        .await;
        db.execute_batch("DROP TRIGGER reject_place").unwrap();
        assert!(
            failed.is_err(),
            "an explicit write must report persistence failure"
        );

        let _: Value = rpc_ok(
            &disp,
            &local_cli,
            "decision.mark_opened",
            json!(DecisionMarkOpenedParams {
                run_id: run_id.clone(),
                decision_id: dec_id.clone(),
                place: "changes".into(),
            }),
        )
        .await;
        // Local Web actor shares canonical local actor key with Local CLI.
        let local_places = disp
            .opened_places_for_actor(&disp.canonical_actor_key(&local_web), &dec_id, None)
            .unwrap();
        assert!(
            local_places.contains("changes"),
            "local web and local CLI must share canonical opened_places: {local_places:?}"
        );
        // Remote principal stays isolated.
        let bob_places = disp
            .opened_places_for_actor(&disp.canonical_actor_key(&remote_bob), &dec_id, None)
            .unwrap();
        assert!(
            bob_places.is_empty(),
            "remote principal must not inherit local opened_places"
        );
    }

    // Reopen fresh Engine + Dispatcher and confirm `opened_places` survived restart.
    let forge2 = Arc::new(InMemoryForge::new());
    let engine2 = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            forge2,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp2 = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine2),
            tmp.path().join("s2.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    let local_cli = AuthContext::local_admin("alice".into());
    let after_restart = disp2
        .opened_places_for_actor(&disp2.canonical_actor_key(&local_cli), &dec_id, None)
        .unwrap();
    assert!(
        after_restart.contains("changes"),
        "opened_places must persist across daemon restart"
    );

    // 2. Maintenance-safe `WebSessionStore` flushes live cookie on `attach_store` and survives restart.
    let web_store = WebSessionStore::new(WEB_SESSION_IDLE_MS);
    let maint_cookie = web_store
        .create_session(AuthContext::local_admin("web-maint".into()), FIXED_NOW_MS)
        .unwrap();
    let revoked = web_store
        .create_session(AuthContext::local_admin("revoked".into()), FIXED_NOW_MS)
        .unwrap();
    let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
    conn.execute_batch("CREATE TRIGGER fail_flush BEFORE INSERT ON web_sessions WHEN (SELECT count(*) FROM web_sessions)>0 BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
    assert!(web_store.attach_store(engine2.store_arc()).is_err());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM web_sessions", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    web_store
        .authenticate_session_id(&maint_cookie, FIXED_NOW_MS)
        .unwrap();
    web_store.revoke_session_id(&revoked).unwrap();
    conn.execute_batch("DROP TRIGGER fail_flush").unwrap();
    // Attach ControlStore (simulating Maintenance -> Ready transition).
    web_store.attach_store(engine2.store_arc()).unwrap();
    let (_, authed) = web_store
        .authenticate_session_id(&maint_cookie, FIXED_NOW_MS + 1000)
        .expect("maintenance cookie must remain valid after store attach");
    assert_eq!(authed.actor_id, "web-maint");

    // A brand-new `WebSessionStore` attached to the same ControlStore authenticates the persisted cookie.
    let restarted_web_store = WebSessionStore::new(WEB_SESSION_IDLE_MS);
    restarted_web_store
        .attach_store(engine2.store_arc())
        .unwrap();
    assert!(restarted_web_store
        .authenticate_session_id(&revoked, FIXED_NOW_MS)
        .is_err());
    let (_, authed_after_restart) = restarted_web_store
        .authenticate_session_id_for_listener(&maint_cookie, FIXED_NOW_MS + 2000, false)
        .expect("persisted local web session cookie must survive daemon restart");
    assert_eq!(authed_after_restart.actor_id, "web-maint");

    // Cross-listener isolation: local loopback cookie (`remote: false`) must be refused on Remote listener,
    // and remote OIDC/gate cookie (`remote: true`) must be refused on LocalWeb listener.
    let remote_replay_err = restarted_web_store
        .authenticate_session_id_for_listener(&maint_cookie, FIXED_NOW_MS + 2500, true)
        .expect_err("local web cookie must never authenticate on remote listener");
    assert_eq!(
        remote_replay_err.rule.as_deref(),
        Some("session_listener_mismatch")
    );
    let remote_cookie = restarted_web_store
        .create_session(
            AuthContext::remote_principal("remote-viewer".into(), Role::Viewer, None),
            FIXED_NOW_MS + 3000,
        )
        .unwrap();
    let local_replay_err = restarted_web_store
        .authenticate_session_id_for_listener(&remote_cookie, FIXED_NOW_MS + 3500, false)
        .expect_err("remote web cookie must never authenticate on local loopback listener");
    assert_eq!(
        local_replay_err.rule.as_deref(),
        Some("session_listener_mismatch")
    );

    // Sliding expiry extension + stale-pod protection:
    // Refresh on `restarted_web_store` at +250s (within 300s timeout) -> must stay valid at +400s
    // AND stale local cache on `web_store` must NOT delete the active durable row!
    let _ = restarted_web_store
        .authenticate_session_id_for_listener(
            &maint_cookie,
            FIXED_NOW_MS + WEB_SESSION_IDLE_MS - 50_000,
            false,
        )
        .expect("session refresh before idle expiry must succeed");
    let (_, extended_via_stale_pod) = web_store
        .authenticate_session_id_for_listener(
            &maint_cookie,
            FIXED_NOW_MS + WEB_SESSION_IDLE_MS + 100_000,
            false,
        )
        .expect("stale pod must reload peer-refreshed sliding session instead of deleting it");
    assert_eq!(extended_via_stale_pod.actor_id, "web-maint");

    // Multi-pod logout revocation: revoking on `web_store` invalidates `restarted_web_store`'s RAM cache immediately.
    let _ = web_store
        .revoke_session_id(&maint_cookie)
        .expect("revoke_session_id must succeed against live store");
    let revoked_err = restarted_web_store
        .authenticate_session_id_for_listener(
            &maint_cookie,
            FIXED_NOW_MS + WEB_SESSION_IDLE_MS + 101_000,
            false,
        )
        .expect_err("revocation on peer pod must immediately reject cached session");
    assert_eq!(revoked_err.rule.as_deref(), Some("session_expired"));

    // 3. `LocalBlobStore::put` dedup refreshes mtime & unconditional GC grace protects fresh blobs.
    let fresh_digest = engine2
        .blobs()
        .put(b"brand-new-unreferenced-blob-payload", MAX_TEST_BLOB_BYTES)
        .unwrap();
    if let BlobBackend::Local(ref lb) = **engine2.blobs() {
        let old_time = SystemTime::now() - Duration::from_secs(EXPIRED_BLOB_AGE_SECS);
        lb.set_modified_time(&fresh_digest, old_time).unwrap();
        let age_before = lb.modified_age(&fresh_digest).unwrap();
        assert!(age_before >= Duration::from_secs(EXPIRED_BLOB_AGE_SECS - 5));

        // Deduplicated put refreshes mtime back to recent.
        let dedup = lb
            .put(b"brand-new-unreferenced-blob-payload", MAX_TEST_BLOB_BYTES)
            .unwrap();
        assert_eq!(dedup, fresh_digest);
        let age_after = lb.modified_age(&fresh_digest).unwrap();
        assert!(
            age_after < Duration::from_secs(10),
            "dedup put must refresh blob mtime, got age {age_after:?}"
        );
    }
    // Zero running runs exist (run is Waiting), yet GC grace must still protect the fresh blob!
    let gc_fresh = engine2.gc(false).unwrap();
    assert!(
        !gc_fresh.removed_blobs.contains(&fresh_digest),
        "GC grace must protect newly written unreferenced blobs even with 0 active running runs"
    );
    assert!(engine2.blobs().exists(&fresh_digest));

    // Backdating past grace allows GC to reclaim it cleanly.
    if let BlobBackend::Local(ref lb) = **engine2.blobs() {
        lb.set_modified_time(
            &fresh_digest,
            SystemTime::now() - Duration::from_secs(EXPIRED_BLOB_AGE_SECS),
        )
        .unwrap();
    }
    let gc_aged = engine2.gc(false).unwrap();
    assert!(gc_aged.removed_blobs.contains(&fresh_digest));
    assert!(!engine2.blobs().exists(&fresh_digest));

    // 4. `PacksLock` tolerates unknown extension fields cleanly.
    let lock_json = r#"{
        "version": 1,
        "future_top_field": true,
        "packs": {
            "yunta/starter": {
                "origin": { "kind": "local", "path": "./packs/starter" },
                "version": "1.0.0",
                "content_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "accepted": {},
                "future_pack_field": "ignored"
            }
        }
    }"#;
    let parsed_lock: PacksLock =
        serde_json::from_str(lock_json).expect("PacksLock must tolerate unknown future fields");
    assert!(parsed_lock
        .packs
        .contains_key(&PackRef::parse("yunta/starter").unwrap()));

    // 5. `credentials.json` preserves unknown server entries and fails closed on corrupt JSON.
    let creds_path = tmp.path().join("credentials.json");
    std::fs::write(
        &creds_path,
        r#"{"servers":{"https://other.example":{"token":"keep-me","issuer":"https://idp.other","client_id":"cid","updated_at_ms":100,"extra_field":42}}}"#,
    )
    .unwrap();
    save_credential(
        &creds_path,
        "https://alpha.example",
        StoredCredential {
            token: "tok-alpha".into(),
            issuer: "https://idp.alpha".into(),
            client_id: "cid-alpha".into(),
            expires_at_ms: None,
            updated_at_ms: FIXED_NOW_MS,
        },
    )
    .unwrap();
    let raw_after = std::fs::read_to_string(&creds_path).unwrap();
    assert!(
        raw_after.contains("\"extra_field\": 42") || raw_after.contains("\"extra_field\":42"),
        "saving one server credential must preserve unknown fields on other servers: {raw_after}"
    );
    assert_eq!(
        load_credential(&creds_path, "https://other.example", FIXED_NOW_MS)
            .unwrap()
            .token,
        "keep-me"
    );
    clear_credential(&creds_path, "https://alpha.example").unwrap();
    assert_eq!(
        load_credential(&creds_path, "https://other.example", FIXED_NOW_MS)
            .unwrap()
            .token,
        "keep-me"
    );

    // Corrupt JSON must fail closed without overwriting the file!
    let corrupt_path = tmp.path().join("corrupt-creds.json");
    std::fs::write(&corrupt_path, "{ not valid json").unwrap();
    let corrupt_err = save_credential(
        &corrupt_path,
        "https://alpha.example",
        StoredCredential {
            token: "t".into(),
            issuer: "https://idp.alpha".into(),
            client_id: "cid".into(),
            expires_at_ms: None,
            updated_at_ms: FIXED_NOW_MS,
        },
    )
    .expect_err("corrupt credentials.json must fail closed");
    assert!(!corrupt_err.to_string().is_empty());
    assert_eq!(
        std::fs::read_to_string(&corrupt_path).unwrap(),
        "{ not valid json"
    );

    // 6. `config.save` preserves `0644` on project `.yunta/config.yaml` and uses `0600` on person config.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let proj_cfg_path = repo.join(".yunta/config.yaml");
        std::fs::set_permissions(&proj_cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let proj_bytes = std::fs::read(&proj_cfg_path).unwrap();
        let proj_sha = yunta_engine::engine::Engine::digest_hex(&proj_bytes);
        let _: Value = rpc_ok(
            &disp2,
            &local_cli,
            "config.save",
            json!(ConfigSaveParams {
                scope: "project".into(),
                source: BASE_CONFIG.into(),
                expected: ExpectedRevision::Revision { sha256: proj_sha },
                project: None,
            }),
        )
        .await;
        let proj_mode = std::fs::metadata(&proj_cfg_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            proj_mode, 0o644,
            "project .yunta/config.yaml must preserve 0644 permissions, got {proj_mode:o}"
        );

        let _: Value = rpc_ok(
            &disp2,
            &local_cli,
            "config.save",
            json!(ConfigSaveParams {
                scope: "person".into(),
                source: "version: 1\n".into(),
                expected: ExpectedRevision::Absent,
                project: None,
            }),
        )
        .await;
        let person_mode = std::fs::metadata(person.join("config.yaml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            person_mode, 0o600,
            "person config.yaml must enforce 0600 permissions, got {person_mode:o}"
        );
    }

    // 7. Tolerant DB row decoding + untyped JSON PII purge on future-schema rows.
    engine2
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: FIXED_NOW_MS,
                kind: LearningSignalKind::RunCompleted,
                run_id: run_id.as_str().to_string(),
                project_id: "default".into(),
                actor_id: Some("alice".into()),
                area: "gated".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            None,
        )
        .unwrap();
    // Inject a future-schema row into `learning_events` and a corrupt row into `merge_queue_items`.
    {
        let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        conn.execute(
            "INSERT INTO learning_events (at_ms, kind, body_json)
             VALUES (?1, 'future_signal_kind', ?2)",
            rusqlite::params![
                FIXED_NOW_MS + 1,
                json!({
                    "kind": "future_unknown_variant",
                    "run_id": run_id.as_str(),
                    "actor_id": "carol-pii"
                })
                .to_string()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO merge_queue_items (item_id, project_id, pr_number, state, updated_at_ms, body_json)
             VALUES ('corrupt-item-1', 'default', 999, 'future_state', ?1, '{not-json}')",
            [FIXED_NOW_MS],
        )
        .unwrap();
    }
    // Listing must skip corrupt or unknown rows cleanly instead of failing.
    let signals = engine2
        .store_arc()
        .list_learning_signals(0, 50)
        .expect("list_learning_signals must tolerate unknown/corrupt rows");
    assert_eq!(signals.len(), 1);
    let mq_items = engine2
        .store_arc()
        .list_merge_queue_items(None)
        .expect("list_merge_queue_items must tolerate corrupt rows");
    assert!(mq_items.is_empty());

    // Untyped JSON PII purge must still remove the future-schema row matching `carol-pii`!
    let purged_actor = engine2.learning_purge_actor("carol-pii").unwrap();
    assert_eq!(
        purged_actor, 1,
        "purge_learning_by_actor must delete untyped future-schema PII rows"
    );
}

// ---------------------------------------------------------------------------
// 4. Multi-repo remote RPC params, OIDC browser login & REST rate limiting
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockIdpState {
    issuer: String,
    jwks: Vec<JwkKey>,
    issued_jwt: String,
    expected_code: String,
    expected_challenge: Arc<Mutex<Option<String>>>,
}

fn sign_ed25519_jwt(kp: &Ed25519KeyPair, kid: &str, claims: &Value) -> String {
    let hdr = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&json!({ "alg": "EdDSA", "typ": "JWT", "kid": kid })).unwrap());
    let pay = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
    let signing_input = format!("{hdr}.{pay}");
    let sig = kp.sign(signing_input.as_bytes());
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
}

/// Rate-limited HTTP calls carry the delay the policy applies to the next request.
/// Reached by: `crates/server/src/http.rs`, `crates/server/src/policy.rs`
#[tokio::test]
async fn multi_repo_rpc_params_oidc_browser_login_and_rest_rate_limit_contract() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    init_git_repo(&repo_a, BASE_CONFIG, &[("wf-a", SIMPLE_CMD_WF)]);
    init_git_repo(&repo_b, BASE_CONFIG, &[("wf-b", SIMPLE_CMD_WF)]);

    // 1. `normalize_advertised_internal_url` rewrites unspecified bind addresses.
    assert_eq!(
        normalize_advertised_internal_url("http://0.0.0.0:8443"),
        "http://127.0.0.1:8443"
    );
    assert_eq!(
        normalize_advertised_internal_url("https://[::]:8443"),
        "https://[::1]:8443"
    );
    assert_eq!(
        normalize_advertised_internal_url("https://yunta.internal:8443"),
        "https://yunta.internal:8443"
    );

    // 2. Setup remote daemon with mock OIDC IdP and two registered projects.
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let ed_kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let jwk: JwkKey = serde_json::from_value(json!({
        "kty": "OKP",
        "kid": "ed-1",
        "use": "sig",
        "alg": "EdDSA",
        "crv": "Ed25519",
        "x": URL_SAFE_NO_PAD.encode(ed_kp.public_key().as_ref()),
    }))
    .unwrap();

    let idp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let idp_addr = idp_listener.local_addr().unwrap();
    let issuer = format!("http://{idp_addr}");
    let exp_secs = (jiff::Timestamp::now().as_millisecond() / MS_PER_SEC) + 3600;
    let id_jwt = sign_ed25519_jwt(
        &ed_kp,
        "ed-1",
        &json!({
            "iss": issuer,
            "aud": "yunta-web-client",
            "sub": "dana@acme.dev",
            "exp": exp_secs,
            "groups": ["eng-approvers"],
        }),
    );
    let idp_state = MockIdpState {
        issuer: issuer.clone(),
        jwks: vec![jwk],
        issued_jwt: id_jwt.clone(),
        expected_code: "browser-code-99".into(),
        expected_challenge: Arc::new(Mutex::new(None)),
    };
    let idp_app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(|State(st): State<MockIdpState>| async move {
                Json(json!({
                    "issuer": st.issuer,
                    "jwks_uri": format!("{}/jwks.json", st.issuer),
                    "authorization_endpoint": format!("{}/authorize", st.issuer),
                    "token_endpoint": format!("{}/token", st.issuer),
                }))
            }),
        )
        .route(
            "/jwks.json",
            get(|State(st): State<MockIdpState>| async move { Json(json!({ "keys": st.jwks })) }),
        )
        .route(
            "/authorize",
            get(
                |State(st): State<MockIdpState>, Query(q): Query<BTreeMap<String, String>>| async move {
                    if let Some(ch) = q.get("code_challenge") {
                        *st.expected_challenge.lock().unwrap() = Some(ch.clone());
                    }
                    let redirect = q.get("redirect_uri").cloned().unwrap_or_default();
                    let state_param = q.get("state").cloned().unwrap_or_default();
                    let loc = format!("{redirect}?code={}&state={state_param}", st.expected_code);
                    (StatusCode::FOUND, [(axum::http::header::LOCATION, loc)])
                },
            ),
        )
        .route(
            "/token",
            post(|State(st): State<MockIdpState>, body: String| async move {
                let mut params = BTreeMap::new();
                for pair in body.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        params.insert(k.to_string(), v.to_string());
                    }
                }
                let verifier = params.get("code_verifier").cloned().unwrap_or_default();
                let actual_ch = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                let expected_ch = st.expected_challenge.lock().unwrap().clone();
                if expected_ch.as_deref() != Some(actual_ch.as_str()) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "pkce_mismatch" })),
                    )
                        .into_response();
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "access_token": st.issued_jwt,
                        "id_token": st.issued_jwt,
                        "token_type": "Bearer",
                        "expires_in": 3600,
                    })),
                )
                    .into_response()
            }),
        )
        .with_state(idp_state);
    let idp_handle = tokio::spawn(async move {
        // best-effort: serve mock IdP until aborted at end of test.
        let _ = axum::serve(idp_listener, idp_app).await;
    });

    let mut oidc_cfg = OidcConfig::new(&issuer, "https://api.yunta.example");
    oidc_cfg.client_id = Some("yunta-web-client".into());
    oidc_cfg
        .role_map
        .insert("eng-approvers".into(), Role::Approver);
    let verifier = Arc::new(
        OidcVerifier::new(oidc_cfg, &yunta_sandbox::ca_bundle::CaBundle::default()).unwrap(),
    );
    // Distinct `client_id` vs API `audience`: the browser `id_token` (aud = `yunta-web-client`)
    // must be rejected as an API bearer token while succeeding in the `/auth/callback` flow below.
    let id_token_as_bearer_err = verifier
        .verify_bearer(&id_jwt, jiff::Timestamp::now().as_millisecond())
        .await
        .expect_err("browser id_token with aud=client_id must be rejected as API bearer token");
    assert_eq!(
        id_token_as_bearer_err.rule.as_deref(),
        Some("invalid_audience")
    );

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo_a.clone(),
            person,
            data,
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(engine, tmp.path().join("remote.sock"), "admin".into()).unwrap());
    disp.set_oidc_verifier(verifier);

    let remote_srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let base_url = format!("http://{}", remote_srv.local_addr());

    let unscoped_admin = AuthContext::remote_principal("ops".into(), Role::Admin, None);
    let scoped_a =
        AuthContext::remote_principal("adm-a".into(), Role::Admin, Some("proj-a".into()));

    let _: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "project.add",
        json!(ProjectParams {
            name: Some("proj-a".into()),
            path: Some(repo_a.to_string_lossy().to_string()),
            force: false,
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "project.add",
        json!(ProjectParams {
            name: Some("proj-b".into()),
            path: Some(repo_b.to_string_lossy().to_string()),
            force: false,
        }),
    )
    .await;

    // 3. Remote `project` param selects proj-b workflows, runs, schedules, packs; cross-tenant denied.
    let wf_list_b: Page<yunta_protocol::views::WorkflowSummaryView> = rpc_ok(
        &disp,
        &unscoped_admin,
        "workflow.list",
        json!(WorkflowListParams {
            project: Some("proj-b".into()),
        }),
    )
    .await;
    assert!(wf_list_b.items.iter().any(|w| w.name == "wf-b"));
    assert!(!wf_list_b.items.iter().any(|w| w.name == "wf-a"));

    let cross_wf_err = rpc_call(
        &disp,
        &scoped_a,
        "workflow.list",
        json!(WorkflowListParams {
            project: Some("proj-b".into()),
        }),
    )
    .await
    .expect_err("proj-a token cannot list proj-b workflows");
    assert_eq!(cross_wf_err.rule.as_deref(), Some("project_scope_denied"));

    // 4. `workflow.check` rejects unknown `profile` strictly.
    let bad_prof_err = rpc_call(
        &disp,
        &unscoped_admin,
        "workflow.check",
        json!(WorkflowCheckParams {
            name: Some("wf-b".into()),
            source: None,
            profile: Some("nonexistent-profile".into()),
            project: Some("proj-b".into()),
        }),
    )
    .await
    .expect_err("unknown workflow.check profile must fail closed");
    assert_eq!(bad_prof_err.rule.as_deref(), Some("invalid_profile"));

    // 5. `RunView.project`, `run.list` cursor pagination & `metrics.summary` filters.
    let r1: RunView = rpc_ok(
        &disp,
        &unscoped_admin,
        "run.start",
        json!(RunRequest {
            workflow: "wf-a".into(),
            project: Some("proj-a".into()),
            ..Default::default()
        }),
    )
    .await;
    let r2: RunView = rpc_ok(
        &disp,
        &unscoped_admin,
        "run.start",
        json!(RunRequest {
            workflow: "wf-b".into(),
            project: Some("proj-b".into()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(r1.project.as_deref(), Some("proj-a"));
    assert_eq!(r2.project.as_deref(), Some("proj-b"));

    let p1: Page<RunView> = rpc_ok(
        &disp,
        &unscoped_admin,
        "run.list",
        json!(RunListParams {
            all: true,
            limit: Some(1),
            ..RunListParams::default()
        }),
    )
    .await;
    assert_eq!(p1.items.len(), 1);
    assert!(p1.next_cursor.is_some());
    let p2: Page<RunView> = rpc_ok(
        &disp,
        &unscoped_admin,
        "run.list",
        json!(RunListParams {
            all: true,
            limit: Some(1),
            cursor: p1.next_cursor,
            ..RunListParams::default()
        }),
    )
    .await;
    assert_eq!(p2.items.len(), 1);
    assert_ne!(p1.items[0].id, p2.items[0].id);

    let metrics_b: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "metrics.summary",
        json!(MetricsSummaryParams {
            until_ms: None,
            since_ms: Some(FIXED_NOW_MS - 10_000),
            project: Some("proj-b".into()),
        }),
    )
    .await;
    assert_eq!(metrics_b["flow"]["total_runs"], 1);
    let previous: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "metrics.summary",
        json!({ "since_ms": FIXED_NOW_MS - 20_000, "until_ms": FIXED_NOW_MS - 10_000, "project": "proj-b" }),
    )
    .await;
    assert_eq!(previous["flow"]["total_runs"], 0);

    let metrics_future: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "metrics.summary",
        json!(MetricsSummaryParams {
            until_ms: None,
            since_ms: Some(FIXED_NOW_MS + 10_000),
            project: Some("proj-b".into()),
        }),
    )
    .await;
    assert_eq!(metrics_future["flow"]["total_runs"], 0);

    // Per-project schedule isolation.
    let _: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "sched-b".into(),
            workflow: "wf-b".into(),
            cron: "0 0 * * *".into(),
            overlap: ScheduleOverlap::Skip,
            catchup: ScheduleCatchup::Skip,
            project: Some("proj-b".into()),
        }),
    )
    .await;
    let list_a_scheds: Page<ScheduleEntry> = rpc_ok(
        &disp,
        &scoped_a,
        "schedule.list",
        json!(ScheduleListParams { project: None }),
    )
    .await;
    assert!(list_a_scheds.items.is_empty());

    // Scoped `proj-a` token cannot overwrite or delete `sched-b` owned by `proj-b`.
    let cross_sched_set = rpc_call(
        &disp,
        &scoped_a,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "sched-b".into(),
            workflow: "wf-a".into(),
            cron: "0 1 * * *".into(),
            overlap: ScheduleOverlap::Skip,
            catchup: ScheduleCatchup::Skip,
            project: Some("proj-a".into()),
        }),
    )
    .await
    .expect_err("proj-a token must not overwrite proj-b schedule");
    assert_eq!(
        cross_sched_set.rule.as_deref(),
        Some("project_scope_denied")
    );
    let cross_sched_rm = rpc_call(
        &disp,
        &scoped_a,
        "schedule.remove",
        json!({ "name": "sched-b" }),
    )
    .await
    .expect_err("proj-a token must not delete proj-b schedule");
    assert_eq!(cross_sched_rm.rule.as_deref(), Some("project_scope_denied"));

    // Explicit `project` on `metrics.summary` honors that target project's own `metrics.enabled: false`.
    let repo_c = tmp.path().join("repo-c");
    init_git_repo(
        &repo_c,
        "version: 1\ncommands:\n  ok: { cmd: \"true\" }\nmetrics:\n  enabled: false\n",
        &[("wf-c", SIMPLE_CMD_WF)],
    );
    let _: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "project.add",
        json!(ProjectParams {
            name: Some("proj-c".into()),
            path: Some(repo_c.to_string_lossy().to_string()),
            force: false,
        }),
    )
    .await;
    let disabled_metrics_err = rpc_call(
        &disp,
        &unscoped_admin,
        "metrics.summary",
        json!(MetricsSummaryParams {
            until_ms: None,
            since_ms: None,
            project: Some("proj-c".into()),
        }),
    )
    .await
    .expect_err("metrics.summary(project=proj-c) must honor proj-c metrics.enabled=false");
    assert_eq!(
        disabled_metrics_err.rule.as_deref(),
        Some("feature_disabled")
    );

    // 6. Remote `workflow.save` validates filenames, persists content-addressed revisions,
    //    and recovers cleanly when a previously tracked draft PR is closed or merged on the forge.
    let traversal_err = rpc_call(
        &disp,
        &unscoped_admin,
        "workflow.save",
        json!(WorkflowSaveParams {
            name: "../escape".into(),
            place: WorkflowPlace::Project,
            source: SIMPLE_CMD_WF.into(),
            expected: ExpectedRevision::Absent,
        }),
    )
    .await
    .expect_err("remote workflow.save must reject path traversal workflow names");
    assert_eq!(traversal_err.code, ErrorCode::Invalid);
    assert_eq!(traversal_err.rule.as_deref(), Some("workflow_name"));

    let wf_src: WorkflowSourceView = rpc_ok(
        &disp,
        &unscoped_admin,
        "workflow.get",
        json!(WorkflowGetParams {
            name: "wf-a".into(),
            place: Some(WorkflowPlace::Project),
        }),
    )
    .await;
    let saved: WorkflowSaveResult = rpc_ok(
        &disp,
        &unscoped_admin,
        "workflow.save",
        json!(WorkflowSaveParams {
            name: "wf-a".into(),
            place: WorkflowPlace::Project,
            source: SIMPLE_CMD_WF.into(),
            expected: ExpectedRevision::Revision {
                sha256: wf_src.revision.clone(),
            },
        }),
    )
    .await;
    assert!(
        saved.revision.starts_with("draft-pr#1:"),
        "expected content-addressed draft PR revision, got {}",
        saved.revision
    );
    let persisted_draft = disp
        .engine()
        .store_arc()
        .get_workflow_draft_pr("default", "wf-a")
        .unwrap()
        .expect("workflow draft PR must be persisted in ControlStore");
    assert_eq!(persisted_draft.pr_number, 1);
    assert_eq!(persisted_draft.revision, saved.revision);

    // Remote `workflow.save` must have committed `.yunta/workflows/wf-a.yaml` to the draft branch
    // and remote `workflow.get` must reload the active draft source and `draft-pr#...` revision.
    let git = HermeticGit::new(
        tmp.path().join("wf-draft-git"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    let draft_branch_sha = git
        .rev_parse(&repo_a, "refs/heads/yunta/workflow/wf-a")
        .expect("remote workflow.save must publish a real git commit on draft branch");
    assert_eq!(
        forge.get_pull_request(1).unwrap().head_sha,
        draft_branch_sha,
        "draft PR head_sha must equal the real git commit on yunta/workflow/wf-a"
    );
    let reloaded_draft: WorkflowSourceView = rpc_ok(
        &disp,
        &unscoped_admin,
        "workflow.get",
        json!(WorkflowGetParams {
            name: "wf-a".into(),
            place: Some(WorkflowPlace::Project),
        }),
    )
    .await;
    assert_eq!(
        reloaded_draft.revision, saved.revision,
        "remote workflow.get must return the active draft revision so editors can save again without stale_revision"
    );
    assert_eq!(reloaded_draft.source, SIMPLE_CMD_WF);

    // Holding the durable per-key mutation lock must reject a concurrent remote `workflow.save`
    // before mutating the forge.
    assert!(disp
        .engine()
        .store_arc()
        .try_acquire_merge_queue_reconcile_lock(
            "workflow-draft:default:wf-a",
            "peer-pod",
            jiff::Timestamp::now().as_millisecond(),
            30_000,
        )
        .unwrap());
    let busy_err = rpc_call(
        &disp,
        &unscoped_admin,
        "workflow.save",
        json!(WorkflowSaveParams {
            name: "wf-a".into(),
            place: WorkflowPlace::Project,
            source: SIMPLE_CMD_WF.replace("Simple command workflow", "Contended edit"),
            expected: ExpectedRevision::Revision {
                sha256: saved.revision.clone(),
            },
        }),
    )
    .await
    .expect_err("contended remote workflow.save must fail with workflow_draft_busy");
    assert_eq!(busy_err.code, ErrorCode::Conflict);
    assert_eq!(busy_err.rule.as_deref(), Some("workflow_draft_busy"));
    disp.engine()
        .store_arc()
        .release_merge_queue_reconcile_lock("workflow-draft:default:wf-a", "peer-pod")
        .unwrap();

    // Closing PR #1 on the forge must make the next remote `workflow.save` drop the stale row and open PR #2.
    forge
        .set_state(1, yunta_forge::port::PullRequestState::Closed)
        .unwrap();
    let reopened: WorkflowSaveResult = rpc_ok(
        &disp,
        &unscoped_admin,
        "workflow.save",
        json!(WorkflowSaveParams {
            name: "wf-a".into(),
            place: WorkflowPlace::Project,
            source: SIMPLE_CMD_WF.replace("Simple command workflow", "Fresh draft workflow"),
            expected: ExpectedRevision::Revision {
                sha256: wf_src.revision,
            },
        }),
    )
    .await;
    assert!(
        reopened.revision.starts_with("draft-pr#2:"),
        "closed draft PR must be retired and replaced by draft-pr#2, got {}",
        reopened.revision
    );

    // 7. Interactive browser OIDC login (`/auth/login` -> IdP -> `/auth/callback` -> cookie -> `/rpc` -> `/auth/logout`).
    let no_redirect_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Unauthenticated Remote SPA request redirects to `/auth/login`.
    let spa_resp = no_redirect_client
        .get(format!("{base_url}/"))
        .header("accept", "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(spa_resp.status(), StatusCode::FOUND);
    assert_eq!(
        spa_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|h| h.to_str().ok()),
        Some("/auth/login?next=%2F")
    );

    // Step 1: `/auth/login` sets CSRF cookie `yunta_oidc_state` and redirects to IdP `/authorize`.
    let login_resp = no_redirect_client
        .get(format!("{base_url}/auth/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::FOUND);
    let state_cookie = login_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|s| s.starts_with("yunta_oidc_state="))
        .expect("yunta_oidc_state cookie must be set")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let authorize_url = login_resp
        .headers()
        .get(reqwest::header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(authorize_url.starts_with(&format!("{issuer}/authorize")));

    // Step 2: Follow IdP `/authorize` to get callback URL with `code` + `state`.
    let idp_resp = no_redirect_client.get(&authorize_url).send().await.unwrap();
    assert_eq!(idp_resp.status(), StatusCode::FOUND);
    let callback_url = idp_resp
        .headers()
        .get(reqwest::header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Step 3: Hit `/auth/callback` with the CSRF cookie -> issues `yunta_session` HttpOnly; SameSite=Lax cookie.
    let cb_resp = no_redirect_client
        .get(&callback_url)
        .header(reqwest::header::COOKIE, &state_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), StatusCode::SEE_OTHER);
    let set_cookies: Vec<String> = cb_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let session_set = set_cookies
        .iter()
        .find(|c| c.starts_with("yunta_session="))
        .expect("callback must issue yunta_session cookie");
    assert!(session_set.contains("HttpOnly"));
    assert!(session_set.contains("SameSite=Lax"));
    let session_cookie = session_set.split(';').next().unwrap().to_string();

    // Step 3b: Replaying the consumed OIDC callback state must fail 401 (atomic consume-once in ControlStore).
    let replay_cb = no_redirect_client
        .get(&callback_url)
        .header(reqwest::header::COOKIE, &state_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        replay_cb.status(),
        StatusCode::UNAUTHORIZED,
        "replaying a consumed OIDC callback state must fail closed with 401"
    );

    // Step 4: Same-origin `POST /rpc` with the session cookie authenticates as `dana@acme.dev` (`Approver`)
    // (and missing `Origin` header is rejected 403 by CSRF protection).
    let csrf_rejected = no_redirect_client
        .post(format!("{base_url}/rpc"))
        .header(reqwest::header::COOKIE, &session_cookie)
        .header("content-type", "application/json")
        .body(json!({ "jsonrpc": "2.0", "id": 0, "method": "run.list", "params": {} }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_rejected.status(), StatusCode::FORBIDDEN);

    let rpc_resp = no_redirect_client
        .post(format!("{base_url}/rpc"))
        .header(reqwest::header::COOKIE, &session_cookie)
        .header(reqwest::header::ORIGIN, &base_url)
        .header("content-type", "application/json")
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                    "client_name": "browser-test",
                    "client_version": "0.1.0",
                    "surface": "web"
                }
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(rpc_resp.status(), StatusCode::OK);
    let init_body: Value = rpc_resp.json().await.unwrap();
    assert_eq!(init_body["result"]["role"], "approver");

    // Step 5: `POST /auth/logout` revokes the cookie so subsequent `/rpc` returns 401.
    let logout_resp = no_redirect_client
        .post(format!("{base_url}/auth/logout"))
        .header(reqwest::header::COOKIE, &session_cookie)
        .header(reqwest::header::ORIGIN, &base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);

    let after_logout = no_redirect_client
        .post(format!("{base_url}/rpc"))
        .header(reqwest::header::COOKIE, &session_cookie)
        .header(reqwest::header::ORIGIN, &base_url)
        .header("content-type", "application/json")
        .body(json!({ "jsonrpc": "2.0", "id": 2, "method": "run.list", "params": {} }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(after_logout.status(), StatusCode::UNAUTHORIZED);

    // 8. HTTP REST rate limiting enforces `policy.rate_limit_per_minute` with HTTP 429 JSON.
    let pol = OrgPolicy {
        rate_limit_per_minute: Some(2),
        ..Default::default()
    };
    let _: Value = rpc_ok(
        &disp,
        &unscoped_admin,
        "policy.save",
        json!({ "policy": pol, "ttl_ms": 60_000 }),
    )
    .await;
    let viewer_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "rate-limited-viewer".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let mut saw_429 = false;
    for _ in 0..5 {
        let resp = no_redirect_client
            .get(format!("{base_url}/metrics"))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {viewer_tok}"),
            )
            .send()
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            let error: yunta_protocol::error::ProtocolError = resp.json().await.unwrap();
            assert_eq!(error.rule.as_deref(), Some("rate_limited"));
            assert!(matches!(error.retry_after_ms, Some(1..=60_000)));
            assert!(error.fix.is_some());
            saw_429 = true;
            break;
        }
    }
    assert!(
        saw_429,
        "GET /metrics must enforce policy.rate_limit_per_minute and return HTTP 429"
    );

    // Rate-limit windows persist in the attached SQLite control store across restarts.
    let fresh_policy = PolicyManager::from_keypair(disp.policy().keypair().clone());
    fresh_policy
        .attach_store(disp.engine().store_arc(), disp.engine().project_root())
        .unwrap();
    let persisted_rl = fresh_policy.check_rate_limit(
        "rate-limited-viewer",
        jiff::Timestamp::now().as_millisecond(),
    );
    assert_eq!(
        persisted_rl
            .expect_err(
                "persisted SQLite rate-limit window must block exhausted actor after restart"
            )
            .rule
            .as_deref(),
        Some("rate_limited")
    );

    remote_srv.stop().await;
    idp_handle.abort();
}

// ---------------------------------------------------------------------------
// 5. Core wiring: packs, typed inputs, gates, limits, policy, merge queue, workers, edits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn core_wiring_merge_repair_gates_limits_and_packs_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    // Create a project skill to verify auto-discovery into `Config.available_skills`.
    std::fs::create_dir_all(repo.join(".yunta/skills/audit-check")).unwrap();
    std::fs::write(
        repo.join(".yunta/skills/audit-check/SKILL.md"),
        "---\nname: audit-check\ndescription: audit helper\n---\nInspect carefully.\n",
    )
    .unwrap();

    // Organization layer config at `<data_dir>/org-config.yaml` with wildcard network host ceiling & prices.
    std::fs::write(
        data.join("org-config.yaml"),
        "version: 1\nnetwork:\n  hosts:\n    - \"*.crates.io\"\nprices:\n  models:\n    claude-opus: { input: 25, output: 125 }\n    claude-opus-4-6: { input: 40, output: 200 }\nmerge_queue:\n  max_repairs: 2\n",
    )
    .unwrap();

    // Project scope must reject `prices:` fail-closed so a repo cannot make its own runs cheap.
    let project_prices = parse_config(
        "version: 1\nprices:\n  models:\n    claude-opus: { input: 0, output: 0 }\n",
        ConfigScope::Project,
    )
    .expect_err("project config must reject prices");
    assert_eq!(project_prices.rule, "config_project_prices");
    // A file with the key prices had before says what to write in its place.
    let old_key = parse_config("version: 1\npricing: {}\n", ConfigScope::Organization)
        .expect_err("`pricing` has another name");
    assert_eq!(old_key.rule, "renamed-key");
    assert!(old_key.message.contains("`prices: { models:"), "{old_key}");

    let cfg_yaml = r#"version: 1
commands:
  ok: { cmd: "true" }
  test: { cmd: "true" }
  blocked: { cmd: "echo secret" }
agent_profiles:
  builder: { provider: claude }
  reviewer: { provider: codex }
  alt: { provider: claude }
permissions:
  commands:
    deny: ["echo secret*"]
workspace:
  branch: "team/${vars.team}/${run.short_id}"
  worktree: "wt/${project.slug}/${run.short_id}"
  vars:
    team: core
merge_queue:
  mode: pr_api_strict
  on_stale_approval: require_reapproval
limits:
  visits: 3
  object_size: 256B
"#;
    parse_config(cfg_yaml, ConfigScope::Project).expect("core project config must parse");

    let typed_inputs_wf = r#"version: 1
description: Typed inputs and built-in expression roots
defaults:
  on_failure: { "*": ask }
inputs:
  retries: { type: int, default: "2" }
  enabled: { type: bool, required: true }
  mode: { type: enum, values: [fast, safe], required: true }
nodes:
  step:
    kind: command
    run: ok
    when: 'inputs.retries == 2 && inputs.enabled == true && inputs.mode == "fast" && workflow.name == "typed-wf" && vars.team == "core"'
"#;

    let approver_expiry_wf = r#"version: 1
description: Gate approvers and expiry
nodes:
  approval:
    kind: gate
    ask: always
    approvers: ["lead-approver"]
    expires: 1m
    on_expiry: reject
    message: Lead approval required
    options:
      - { id: approve, label: Approve }
      - { id: reject, label: Reject }
"#;

    let restricted_expiry = format!(
        "{approver_expiry_wf}  build:
    kind: agent
    after: [approval]
    role: builder
    permissions: read
    prompt: Check deployment.
    on_failure: {{ \"*\": ask }}
  review:
    kind: gate
    after: [build]
    shows: [findings]
    ask: always
    options:
      - {{ id: done, label: Done }}
"
    );

    let two_node_wf = r#"version: 1
description: Gate loop workflow to test runtime limits.visits enforcement
defaults:
  on_failure: { "*": ask }
nodes:
  first:
    kind: command
    run: ok
  review:
    kind: gate
    after: [first]
    ask: always
    message: Continue or loop?
    options:
      - { id: ok, label: Ok }
      - { id: loop, label: Loop, to: first, max: 3 }
"#;

    let skill_wf = r#"version: 1
description: Uses discovered project skill
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    role: builder
    permissions: read
    skills: [audit-check]
    prompt: Check repository.
  review:
    kind: gate
    after: [work]
    shows: [findings]
    message: Done?
    options:
      - { id: accept, label: Accept }
"#;

    init_git_repo(
        &repo,
        cfg_yaml,
        &[
            ("typed-wf", typed_inputs_wf),
            ("approver-wf", approver_expiry_wf),
            ("restricted-expiry", restricted_expiry.as_str()),
            ("two-node", two_node_wf),
            ("skill-wf", skill_wf),
        ],
    );

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine),
            tmp.path().join("core-wiring.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    let admin = AuthContext::local_admin("alice".into());

    // 1. Organization layer + wildcard `network_hosts` narrowing + per-field `merge_queue` + `available_skills`.
    let loaded = engine.load_config();
    assert!(
        loaded
            .run
            .available_skills
            .iter()
            .any(|s| s.as_str() == "audit-check"),
        "available_skills must auto-discover .yunta/skills/audit-check"
    );
    assert_eq!(loaded.run.merge_queue.max_repairs, 2);
    assert_eq!(
        loaded.run.merge_queue.on_stale_approval,
        yunta_domain::merge_queue::StaleApprovalPolicy::RequireReapproval
    );
    let skill_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "skill-wf" }),
    )
    .await;
    assert!(
        skill_check.ok,
        "skill-wf referencing discovered audit-check skill must pass: {:?}",
        skill_check.diagnostics
    );

    // Wildcard narrowing across layers: `index.crates.io` narrows under `*.crates.io`.
    let upper = parse_config(
        "version: 1\nnetwork:\n  hosts:\n    - \"*.crates.io\"\n",
        ConfigScope::Organization,
    )
    .unwrap();
    let lower = parse_config(
        "version: 1\nnetwork:\n  hosts:\n    - index.crates.io\n    - evil.example\n",
        ConfigScope::Project,
    )
    .unwrap();
    let merged = resolve_layers(&[upper, lower]);
    assert!(merged
        .run
        .network_hosts
        .iter()
        .any(|h| h == "index.crates.io"));
    assert!(!merged.run.network_hosts.iter().any(|h| h == "evil.example"));

    // 2. Bundled official packs install by name, `--yes` required on update, `pack.audit --run` wired.
    for pack_name in [
        "starter",
        "fragua",
        "bugfix-repro",
        "merge-repair",
        "test-coverage",
    ] {
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "pack.add",
            json!(PackParams {
                source: Some(pack_name.into()),
                name: None,
                global: false,
                yes: true,
                run_id: None,
                project: None,
            }),
        )
        .await;
    }
    let packs_page: Value = rpc_ok(
        &disp,
        &admin,
        "pack.list",
        json!(PackParams {
            source: None,
            name: None,
            global: false,
            yes: false,
            run_id: None,
            project: None,
        }),
    )
    .await;
    assert_eq!(packs_page["items"].as_array().unwrap().len(), 5);

    // Updating an existing pack without `yes: true` must fail closed with `pack_confirmation_required`.
    let confirm_err = rpc_call(
        &disp,
        &admin,
        "pack.update",
        json!(PackParams {
            source: Some("starter".into()),
            name: Some("starter".into()),
            global: false,
            yes: false,
            run_id: None,
            project: None,
        }),
    )
    .await
    .expect_err("pack.update without yes: true must require confirmation");
    assert_eq!(
        confirm_err.rule.as_deref(),
        Some("pack_confirmation_required")
    );

    // Verify `starter/fix` and `fragua` expose local-branch option and `bugfix-repro` uses `scope: test_paths`.
    let starter_fix =
        std::fs::read_to_string(repo.join(".yunta/packs/starter/workflows/fix.yaml")).unwrap();
    assert!(starter_fix.contains("id: local"));
    let fragua_wf =
        std::fs::read_to_string(repo.join(".yunta/packs/fragua/workflows/fragua.yaml")).unwrap();
    assert!(fragua_wf.contains("id: local"));
    let bugfix_wf =
        std::fs::read_to_string(repo.join(".yunta/packs/bugfix-repro/workflows/bugfix-repro.yaml"))
            .unwrap();
    assert!(bugfix_wf.contains("scope: test_paths"));

    // Verify `yunta init --dry-run` emits `workspace.test_paths` for Cargo repo.
    let init_view = engine.init_project(false, true).unwrap();
    assert!(
        init_view.config_yaml.contains("test_paths:"),
        "init_project must detect and emit workspace.test_paths: {}",
        init_view.config_yaml
    );

    // Real bundled `packs/merge-repair` checks cleanly with kebab-case inputs (`branch-name`, `guard-baseline-sha`).
    let mr_check: yunta_protocol::views::WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "merge-repair/merge-repair" }),
    )
    .await;
    assert!(
        mr_check.ok,
        "bundled merge-repair workflow must validate cleanly: {:?}",
        mr_check.diagnostics
    );

    // 3. `workspace.preview` merges project `Config.workspace` (`vars`, `branch_template`, `worktree_template`).
    let preview: Value = rpc_ok(
        &disp,
        &admin,
        "workspace.preview",
        json!(WorkspacePreviewParams {
            config: Default::default(),
            context: NamingContext {
                project_slug: "demo".into(),
                run_id: "01JABCDEFGHJKMNPQRSTABC123".into(),
                ..Default::default()
            },
            existing_branches: Vec::new(),
            existing_worktrees: Vec::new(),
        }),
    )
    .await;
    assert_eq!(preview["branch_name"], "team/core/stabc123");
    assert_eq!(preview["worktree_rel_path"], "wt/demo/stabc123");

    // 4. Typed `WorkflowInput` validation & built-in expression roots (`workflow.name`, `vars.*`).
    let bad_input_err = rpc_call(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "typed-wf".into(),
            inputs: BTreeMap::from([
                ("enabled".into(), "not-a-bool".into()),
                ("mode".into(), "fast".into()),
            ]),
            ..Default::default()
        }),
    )
    .await
    .expect_err("invalid typed bool input must fail");
    assert_eq!(bad_input_err.code, ErrorCode::Invalid);

    let typed_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "typed-wf".into(),
            inputs: BTreeMap::from([
                ("enabled".into(), "true".into()),
                ("mode".into(), "fast".into()),
            ]),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(typed_run.status, RunStatus::Finished);
    let typed_events = engine.events_for_run(&typed_run.id).unwrap();
    assert!(
        typed_events.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFinished { node, .. } if node.as_str() == "step"
        )),
        "typed inputs + vars.team + workflow.name must make `step` `when` evaluate true"
    );

    // Occupied pack directory with a missing/corrupt `pack.yaml` must STILL require `--yes`.
    let orphan_dir = repo.join(".yunta/packs/corrupt-orphan");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    std::fs::write(orphan_dir.join("README.md"), "leftover\n").unwrap();
    let src_orphan = tmp.path().join("src-corrupt-orphan");
    std::fs::create_dir_all(&src_orphan).unwrap();
    std::fs::write(
        src_orphan.join("pack.yaml"),
        "version: 1\nname: corrupt-orphan\npublisher: acme\npack_version: \"1.0.0\"\nworkflows: []\n",
    )
    .unwrap();
    let occupied_err = rpc_call(
        &disp,
        &admin,
        "pack.add",
        json!(PackParams {
            source: Some(src_orphan.to_string_lossy().to_string()),
            name: None,
            global: false,
            yes: false,
            run_id: None,
            project: None,
        }),
    )
    .await
    .expect_err("pack.add into occupied dir with missing pack.yaml must require confirmation");
    assert_eq!(
        occupied_err.rule.as_deref(),
        Some("pack_confirmation_required")
    );
    std::fs::remove_dir_all(&orphan_dir).unwrap();

    // `pack.audit --run` must isolate findings strictly to the run's owning pack (never leaking unrelated dirty packs).
    std::fs::write(
        repo.join(".yunta/packs/starter/TAMPERED.txt"),
        "tampered file\n",
    )
    .unwrap();
    let full_audit: Value = rpc_ok(
        &disp,
        &admin,
        "pack.audit",
        json!(PackParams {
            source: None,
            name: None,
            global: false,
            yes: false,
            run_id: None,
            project: None,
        }),
    )
    .await;
    assert_eq!(
        full_audit["ok"], false,
        "project-wide pack.audit must detect tampered starter pack"
    );
    let audit_run: Value = rpc_ok(
        &disp,
        &admin,
        "pack.audit",
        json!(PackParams {
            source: None,
            name: None,
            global: false,
            yes: false,
            run_id: Some(typed_run.id.clone()),
            project: None,
        }),
    )
    .await;
    assert_eq!(
        audit_run["ok"], true,
        "pack.audit --run on a non-pack workflow must stay clean despite unrelated tampered pack: {audit_run:?}"
    );
    std::fs::remove_file(repo.join(".yunta/packs/starter/TAMPERED.txt")).unwrap();

    // 5. `limits.visits: 3` allows initial 2-visit walk + 1 reroute visit, then caps on visit 4!
    let visits_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "two-node".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(visits_run.status, RunStatus::Waiting);
    let visit_decs: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(visits_run.id.clone()),
            open_only: true,
            project: None,
        }),
    )
    .await;
    let after_loop: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: visits_run.id.clone(),
            decision_id: visit_decs.items[0].id.clone(),
            option: OptionId::parse("loop").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_ne!(
        after_loop.status,
        RunStatus::Finished,
        "rerouting past limits.visits=3 must trigger cap instead of running unbounded"
    );
    // Second reroute (`total_node_visits >= 3`) must hit `limits.visits` when scheduling `first` again!
    let visit_decs2: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(visits_run.id.clone()),
            open_only: true,
            project: None,
        }),
    )
    .await;
    let after_loop2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: visits_run.id.clone(),
            decision_id: visit_decs2.items[0].id.clone(),
            option: OptionId::parse("loop").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_ne!(
        after_loop2.status,
        RunStatus::Finished,
        "rerouting past limits.visits=3 must trigger cap instead of running unbounded"
    );
    let visit_events = engine.events_for_run(&visits_run.id).unwrap();
    assert!(
        visit_events.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFailed {
                failure: yunta_domain::event::Failure::Cap(yunta_domain::event::LimitStop {
                    cap: yunta_domain::event::CapKind::Visits,
                    ..
                }),
                ..
            }
        )),
        "rerouting past limits.visits must emit NodeFailed(Cap::Visits), got {:?}",
        visit_events.iter().map(|e| &e.body).collect::<Vec<_>>()
    );

    // 6. `GateNode.approvers` cannot be bypassed by `given_gates`, rejects unauthorized actors,
    //    and `GateNode.expires` fires `DeadlineReached`.
    let given_bypass_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "approver-wf".into(),
            gates: BTreeMap::from([(
                yunta_domain::id::GateId::parse("approval").unwrap(),
                OptionId::parse("approve").unwrap(),
            )]),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        given_bypass_run.status,
        RunStatus::Waiting,
        "given_gates must NEVER auto-approve a gate declaring explicit approvers"
    );

    // `ask_always` and `agent_profile_overrides` persist in `RunCreated` and survive workflow replay.
    let override_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "two-node".into(),
            ask_always: true,
            agent_profiles: BTreeMap::from([(
                "default".to_string(),
                AgentName::parse("alt").unwrap(),
            )]),
            ..Default::default()
        }),
    )
    .await;
    let override_created = engine
        .events_for_run(&override_run.id)
        .unwrap()
        .into_iter()
        .find_map(|e| match e.body {
            EventBody::RunCreated {
                ask_always,
                agent_profile_overrides,
                ..
            } => Some((ask_always, agent_profile_overrides)),
            _ => None,
        })
        .expect("RunCreated must persist ask_always and agent_profile_overrides");
    assert!(override_created.0);
    assert_eq!(
        override_created.1.get("default").map(AgentName::as_str),
        Some("alt")
    );

    // Reserved merge-repair input keys must fail closed on user `run.start`.
    let forged_repair_err = rpc_call(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "typed-wf".into(),
            inputs: BTreeMap::from([
                ("enabled".into(), "true".into()),
                ("mode".into(), "fast".into()),
                ("merge-repair-item-id".into(), "mq-forged".into()),
            ]),
            ..Default::default()
        }),
    )
    .await
    .expect_err("user run.start must reject reserved merge-repair-item-id input");
    assert_eq!(forged_repair_err.rule.as_deref(), Some("reserved_input"));

    let gate_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "approver-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    let gate_decs: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(gate_run.id.clone()),
            open_only: true,
            project: None,
        }),
    )
    .await;
    let gate_dec_id = gate_decs.items[0].id.clone();

    // Verify `expires_at` was computed from `expires: 1m`.
    let opened_exp = engine
        .events_for_run(&gate_run.id)
        .unwrap()
        .into_iter()
        .find_map(|e| match e.body {
            EventBody::DecisionOpened { expires_at, .. } => expires_at,
            _ => None,
        });
    assert_eq!(
        opened_exp,
        Some(Timestamp::from_millis(
            FIXED_NOW_MS + SECS_PER_MINUTE * MS_PER_SEC
        )),
        "GateNode.expires must populate real expires_at timestamp"
    );

    // Unauthorized approver (`alice` not in `["lead-approver"]`) must be rejected.
    let unauth_err = rpc_call(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: gate_run.id.clone(),
            decision_id: gate_dec_id.clone(),
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .expect_err("unauthorized actor must be rejected by GateNode.approvers");
    assert_eq!(unauth_err.rule.as_deref(), Some("gate_approver_denied"));

    // Oversized note violates `limits.object_size: 256`.
    let oversized_err = rpc_call(
        &disp,
        &admin,
        "decision.note",
        json!(DecisionNoteParams {
            run_id: gate_run.id.clone(),
            decision_id: gate_dec_id.clone(),
            part: Part::Risks,
            passage: None,
            text: "x".repeat(400),
        }),
    )
    .await
    .expect_err("decision note exceeding limits.object_size must fail");
    assert_eq!(oversized_err.code, ErrorCode::Invalid);

    // Replay a deadline that fired while a note was open. Retraction must not
    // turn the cancelled deadline into an automatic answer on a later tick.
    let cancelled = engine
        .start_run(
            &RunRequest {
                workflow: "approver-wf".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let mut note = DecisionNoteParams {
        run_id: cancelled.id.clone(),
        decision_id: cancelled.decisions[0].id.clone(),
        part: Part::Risks,
        passage: None,
        text: "review".into(),
    };
    engine
        .note_decision(&note, Actor::person("alice", Surface::Cli))
        .unwrap();
    let due = FIXED_NOW_MS + SECS_PER_MINUTE * MS_PER_SEC;
    let filter = std::collections::BTreeSet::from([cancelled.id.clone()]);
    assert_eq!(
        engine
            .tick_expired_decisions_at(due, Some(&filter))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        engine
            .tick_expired_decisions_at(due, Some(&filter))
            .await
            .unwrap(),
        0
    );
    note.text.clear();
    engine
        .note_decision(&note, Actor::person("alice", Surface::Cli))
        .unwrap();
    let replayed = engine.fold_run_state(&cancelled.id).unwrap();
    assert!(replayed.open_decisions[&note.decision_id].expiry_spent);
    assert!(replayed.open_decisions[&note.decision_id].notes.is_empty());
    assert!(!replayed.expired_decisions.contains(&note.decision_id));

    // A policy change can block one due gate without blocking its peers.
    let restricted = engine
        .start_run(
            &RunRequest {
                workflow: "restricted-expiry".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    engine.set_active_policy(Some(OrgPolicy {
        providers_allow: vec!["codex".into()],
        ..Default::default()
    }));

    // Advance past `expires_at` via `tick_expired_decisions_at` -> appends `DeadlineReached`
    // for both `given_bypass_run` (unbypassed `approver-wf` gate) and `gate_run`.
    let expired_count = disp
        .tick_expired_decisions_at(FIXED_NOW_MS + (SECS_PER_MINUTE + 5) * MS_PER_SEC)
        .await;
    assert_eq!(expired_count, 2);
    assert_eq!(
        engine.get_run(&cancelled.id).unwrap().status,
        RunStatus::Waiting
    );
    until("the run of the expired gate finishing", || {
        engine.get_run(&gate_run.id).unwrap().status == RunStatus::Finished
    })
    .await;
    let after_exp_events = engine.events_for_run(&gate_run.id).unwrap();
    assert!(
        after_exp_events
            .iter()
            .any(|e| matches!(e.body, EventBody::DeadlineReached { .. })),
        "expiry ticker must emit DeadlineReached"
    );

    assert_eq!(
        after_exp_events
            .iter()
            .filter(|e| matches!(&e.body, EventBody::DecisionResolved {
        decision,option, how:yunta_domain::event::DecisionResolutionHow::Expiry, ..
    } if decision == &gate_dec_id && option.as_str()=="reject"))
            .count(),
        1
    );
    assert_eq!(
        disp.tick_expired_decisions_at(FIXED_NOW_MS + (SECS_PER_MINUTE + 6) * MS_PER_SEC)
            .await,
        0
    );

    assert_eq!(
        engine.get_run(&restricted.id).unwrap().status,
        RunStatus::Waiting
    );
    assert!(!engine
        .events_for_run(&restricted.id)
        .unwrap()
        .iter()
        .any(|event| matches!(event.body, EventBody::DeadlineReached { .. })));
    engine.set_active_policy(None);
    // 7. `permissions.commands.deny` blocks `box.run`.
    let box_err = rpc_call(
        &disp,
        &admin,
        "box.run",
        json!(BoxRunParams {
            command: vec!["echo".into(), "secret".into(), "payload".into()],
            provider: None,
        }),
    )
    .await
    .expect_err("box.run must enforce permissions.commands.deny");
    assert_eq!(box_err.code, ErrorCode::Refused);

    // 8. `OrgPolicy`: the organization's `prices.models` (dollars per 1M tokens + longest prefix
    //    match), `no_self_approval` on `run.grant` AND on a `run.resume` that carries a grant,
    //    `learning_raw_comments_allowed` redaction, and `clamp_lower` argument direction.
    let prices = engine.load_config().host.prices;
    let of_ten_thousand_tokens = |model: &str| {
        let sent = TokenTotals {
            uncached_input: 10_000,
            ..TokenTotals::default()
        };
        prices.rate_of(model).map(|rate| rate.cost(&sent))
    };
    assert_eq!(
        of_ten_thousand_tokens("claude-opus-4-6-20260101"),
        Usd::from_dollars(0.40),
        "the longest start of the ID sets its rate: $40 for 1M tokens"
    );
    assert_eq!(
        of_ten_thousand_tokens("claude-opus-standard"),
        Usd::from_dollars(0.25),
        "a shorter start sets the rate of the rest: $25 for 1M tokens"
    );

    let upper_pol = OrgPolicy {
        network_ceiling: NetworkCeiling::Allowlist,
        no_self_approval: true,
        ..Default::default()
    };
    let lower_pol = OrgPolicy {
        network_ceiling: NetworkCeiling::Open,
        no_self_approval: false,
        ..Default::default()
    };
    let clamped = upper_pol.clamp_lower(&lower_pol);
    assert!(clamped.no_self_approval);
    assert_eq!(clamped.network_ceiling, NetworkCeiling::Allowlist);

    let pol = OrgPolicy {
        no_self_approval: true,
        learning_raw_comments_allowed: false,
        ..Default::default()
    };
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!({ "policy": pol, "ttl_ms": 60_000 }),
    )
    .await;
    let self_grant_err = rpc_call(
        &disp,
        &admin,
        "run.grant",
        json!({ "run_id": visits_run.id, "cap": "tokens", "amount": "1000" }),
    )
    .await
    .expect_err("policy.no_self_approval must reject self-grant on run.grant");
    assert_eq!(self_grant_err.rule.as_deref(), Some("no_self_approval"));

    // `run.resume` with a grant enforces both `Role::Approver` and `policy.no_self_approval`.
    let runner_auth = AuthContext::remote_principal("bob-runner".into(), Role::Runner, None);
    let runner_resume_grant_err = rpc_call(
        &disp,
        &runner_auth,
        "run.resume",
        json!(RunResumeParams {
            run_id: visits_run.id.clone(),
            grant: Some(GrantAmount {
                cap: Measure::Tokens,
                amount: "500".into(),
            }),
            agent_profile_override: None,
            model: None,
        }),
    )
    .await
    .expect_err("Role::Runner must not be allowed to grant via run.resume");
    assert_eq!(runner_resume_grant_err.rule.as_deref(), Some("role_denied"));

    let self_resume_grant_err = rpc_call(
        &disp,
        &admin,
        "run.resume",
        json!(RunResumeParams {
            run_id: visits_run.id.clone(),
            grant: Some(GrantAmount {
                cap: Measure::Tokens,
                amount: "500".into(),
            }),
            agent_profile_override: None,
            model: None,
        }),
    )
    .await
    .expect_err("policy.no_self_approval must reject self-grant via run.resume");
    assert_eq!(
        self_resume_grant_err.rule.as_deref(),
        Some("no_self_approval")
    );

    // `learning_raw_comments_allowed: false` strips free-form review text in `failure_kind` to structured slug.
    engine
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: FIXED_NOW_MS,
                kind: LearningSignalKind::PrHumanRework,
                run_id: typed_run.id.as_str().to_string(),
                project_id: "default".into(),
                actor_id: Some("alice".into()),
                area: "auth".into(),
                failure_kind: Some("Free-form raw review comment text".into()),
                stack: None,
                file_pattern: None,
            },
            Some(&pol),
        )
        .unwrap();
    let redacted_sigs = engine.store_arc().list_learning_signals(0, 50).unwrap();
    assert!(
        redacted_sigs.iter().any(|s| {
            s.kind == LearningSignalKind::PrHumanRework
                && s.failure_kind.as_deref() == Some("human_rework")
        }),
        "learning_raw_comments_allowed=false must replace raw comment text with structured slug: {redacted_sigs:?}"
    );

    // 9. `worker_release("parked")` re-enqueues repeatable running runs & per-lease heartbeat reaping works.
    let worker_run_id = RunId::parse("01JABCDEFGHJKMNPQRSTVWXY88").unwrap();
    let wf_blob = engine
        .blobs()
        .put(SIMPLE_CMD_WF.as_bytes(), MAX_TEST_BLOB_BYTES)
        .unwrap();
    yunta_store::traits::EventStore::append(
        engine.store_arc().as_ref(),
        &yunta_domain::event::Event {
            run: worker_run_id.clone(),
            seq: yunta_domain::id::Seq::FIRST,
            at: Timestamp::from_millis(FIXED_NOW_MS),
            actor: Actor::person("alice", Surface::Cli),
            body: EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("two-node").unwrap(),
                workflow_digest: wf_blob,
                config: Box::new(engine.load_config().run),
                base_sha: engine.workspace().resolve_base(None).unwrap(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("default".into()),
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        },
    )
    .unwrap();
    let reg_params = WorkerRegisterParams {
        worker_id: "01JABCDEFGHJKMNPQRSTVWXY01".into(),
        capabilities: yunta_domain::cluster::WorkerCapabilities {
            pool: "default".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            max_slots: 2,
            has_env_runtime: false,
        },
    };
    engine.worker_register(&reg_params).unwrap();
    engine
        .worker_enqueue_run(
            &worker_run_id,
            "default",
            "default",
            yunta_domain::cluster::QueuePriority::Normal,
            false,
            Some(yunta_domain::cluster::WorkerWorkSpec {
                command: "true".into(),
                repeatable: true,
                has_network_or_secrets: false,
                warm_paths: Vec::new(),
                timeout_secs: Some(30),
                max_checkpoint_bytes: None,
            }),
        )
        .unwrap();
    let claimed = engine
        .worker_claim(&WorkerClaimParams {
            run_id: None,
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY01".into(),
            pool: Some("default".into()),
        })
        .unwrap();
    engine
        .worker_release(&WorkerReleaseParams {
            run_id: RunId::parse(&claimed.lease.run_id).unwrap(),
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY01".into(),
            lease_epoch: claimed.lease.lease_epoch,
            reason: "parked".into(),
        })
        .unwrap();
    assert!(
        engine
            .store_arc()
            .list_worker_queue(None)
            .unwrap()
            .iter()
            .any(|q| q.run_id == worker_run_id.as_str()),
        "releasing repeatable run as `parked` must re-enqueue it instead of stranding"
    );

    // Re-claim and keep node heartbeat fresh while lease heartbeat goes stale -> must reap!
    let claimed2 = engine
        .worker_claim(&WorkerClaimParams {
            run_id: None,
            worker_id: "01JABCDEFGHJKMNPQRSTVWXY01".into(),
            pool: Some("default".into()),
        })
        .unwrap();
    // Refresh worker node heartbeat at a later timestamp while leaving lease `last_heartbeat_ms` behind.
    let future_ms = jiff::Timestamp::now().as_millisecond() + 120_000;
    {
        let mut node = engine
            .store_arc()
            .list_worker_nodes()
            .unwrap()
            .into_iter()
            .find(|n| n.worker_id == "01JABCDEFGHJKMNPQRSTVWXY01")
            .unwrap();
        node.last_heartbeat_ms = future_ms;
        engine.store_arc().upsert_worker_node(&node).unwrap();
    }
    let reaped = engine.worker_reap_stale_leases(future_ms, 30_000).unwrap();
    assert!(
        reaped
            .iter()
            .any(|(rid, _, _)| rid.as_str() == claimed2.lease.run_id),
        "stale lease must be reaped based on per-lease heartbeat even when worker node heartbeat is fresh"
    );

    // 10. `WorkflowEdit::SetKey` preserves string keys (`[wip]`) & `RemoveNode` cleans references.
    let edit_src = r#"version: 1
description: Initial
nodes:
  a:
    kind: command
    run: ok
  b:
    kind: gate
    after: [a]
    message: Review?
    options:
      - { id: ok, label: Ok }
      - { id: back, label: Back, to: a, max: 1 }
"#;
    let with_str = apply_edit(
        edit_src,
        &WorkflowEdit::SetKey {
            node: None,
            key: "description".into(),
            value: "[wip]".into(),
        },
    )
    .unwrap();
    let parsed_str = parse_workflow(&with_str).unwrap();
    assert_eq!(parsed_str.description.as_deref(), Some("[wip]"));

    let after_rm = apply_edit(edit_src, &WorkflowEdit::RemoveNode { id: "a".into() }).unwrap();
    let parsed_rm = parse_workflow(&after_rm).unwrap();
    assert!(!parsed_rm
        .nodes
        .contains_key(&yunta_domain::id::NodeId::parse("a").unwrap()));
    let b_node = parsed_rm
        .nodes
        .get(&yunta_domain::id::NodeId::parse("b").unwrap())
        .unwrap();
    assert!(
        b_node.common.after.is_empty(),
        "RemoveNode must clean dangling `after` references"
    );

    // 11. Merge queue `on_stale_approval: require_reapproval` moves synced items into AwaitingReapproval.
    let mq_git_scratch = TempDir::new().unwrap();
    let mq_git = HermeticGit::new(
        mq_git_scratch.path().to_path_buf(),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    mq_git.run(&repo, &["branch", "team/core/mq-1"]).unwrap();
    let pr = forge
        .open_pull_request(
            &yunta_forge::port::PullRequestSpec {
                head_branch: "team/core/mq-1".into(),
                base_branch: "main".into(),
                title: "MQ test PR".into(),
                body: "Body".into(),
                draft: false,
            },
            "sha-before-sync",
        )
        .unwrap();
    let mq_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            pr_number: pr.number,
            run_id: typed_run.id.clone(),
            branch_name: "team/core/mq-1".into(),
            target_branch: "main".into(),
            pr_head_sha: "sha-before-sync".into(),
            project_id: Some("default".into()),
        })
        .unwrap();
    let reconciled = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciler must process queued merge item");
    assert_eq!(reconciled.item_id, mq_item.item_id);
    assert_eq!(
        reconciled.state,
        MergeQueueItemState::AwaitingReapproval,
        "merge_queue.on_stale_approval=require_reapproval must pause synced SHA changes in AwaitingReapproval"
    );

    // Stale approval covering an OLD SHA must NOT release `AwaitingReapproval`!
    let updated_pr_head = forge.get_pull_request(pr.number).unwrap().head_sha;
    forge
        .set_state(pr.number, yunta_forge::port::PullRequestState::Approved)
        .unwrap();
    forge
        .set_approved_head_sha(pr.number, Some("sha-before-sync".into()))
        .unwrap();
    assert!(
        engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap()
            .is_none(),
        "stale approval on an older commit must NOT unblock AwaitingReapproval"
    );
    let still_waiting = engine
        .store_arc()
        .get_merge_queue_item(&mq_item.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(still_waiting.state, MergeQueueItemState::AwaitingReapproval);

    // Fresh approval explicitly covering `updated_pr_head` releases `AwaitingReapproval` and merges cleanly.
    forge
        .set_approved_head_sha(pr.number, Some(updated_pr_head))
        .unwrap();
    let merged = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("fresh approval matching PR head SHA must unblock and merge item");
    assert_eq!(merged.state, MergeQueueItemState::Merged);
}

#[tokio::test]
async fn merge_queue_round_robin_prevents_waiting_project_starvation_contract() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let mq_cfg = format!(
        "{BASE_CONFIG}merge_queue:\n  mode: pr_api_strict\n  on_stale_approval: require_reapproval\n"
    );
    init_git_repo(&repo_a, &mq_cfg, &[("wf-a", SIMPLE_CMD_WF)]);
    init_git_repo(&repo_b, &mq_cfg, &[("wf-b", SIMPLE_CMD_WF)]);

    let forge_a = Arc::new(InMemoryForge::new());
    let forge_b = Arc::new(InMemoryForge::new());
    struct PairFactory {
        repo_a: std::path::PathBuf,
        forge_a: Arc<InMemoryForge>,
        forge_b: Arc<InMemoryForge>,
    }
    impl yunta_forge::port::ForgeFactory for PairFactory {
        fn build_for_project(&self, _: &str, project_root: &Path) -> Arc<dyn ForgePort> {
            if project_root == self.repo_a {
                Arc::clone(&self.forge_a) as Arc<dyn ForgePort>
            } else {
                Arc::clone(&self.forge_b) as Arc<dyn ForgePort>
            }
        }
    }
    let factory = Arc::new(PairFactory {
        repo_a: std::fs::canonicalize(&repo_a).unwrap(),
        forge_a: Arc::clone(&forge_a),
        forge_b: Arc::clone(&forge_b),
    });

    let engine = Arc::new(
        Engine::open(
            repo_a.clone(),
            person,
            data,
            Arc::clone(&forge_a) as Arc<dyn ForgePort>,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_forge_factory(factory);
    let disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine),
            tmp.path().join("mq-fairness.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    let admin = AuthContext::local_admin("alice".into());
    for (name, path) in [("proj-a", &repo_a), ("proj-b", &repo_b)] {
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "project.add",
            json!(ProjectParams {
                name: Some(name.into()),
                path: Some(path.to_string_lossy().to_string()),
                force: false,
            }),
        )
        .await;
    }
    let run_a: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "wf-a".into(),
            project: Some("proj-a".into()),
            ..Default::default()
        }),
    )
    .await;
    let run_b: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "wf-b".into(),
            project: Some("proj-b".into()),
            ..Default::default()
        }),
    )
    .await;

    // Seed `proj-a` stuck in `AwaitingReapproval` (unapproved PR) and `proj-b` ready in `Queued`.
    let pr_a = forge_a
        .open_pull_request(
            &yunta_forge::port::PullRequestSpec {
                head_branch: "feat-a".into(),
                base_branch: "main".into(),
                title: "A waiting".into(),
                body: "waiting".into(),
                draft: false,
            },
            "sha-a",
        )
        .unwrap();
    let pr_b = forge_b
        .open_pull_request(
            &yunta_forge::port::PullRequestSpec {
                head_branch: "feat-b".into(),
                base_branch: "main".into(),
                title: "B ready".into(),
                body: "ready".into(),
                draft: false,
            },
            "sha-b",
        )
        .unwrap();
    forge_b
        .set_state(pr_b.number, yunta_forge::port::PullRequestState::Approved)
        .unwrap();

    engine
        .store_arc()
        .upsert_merge_queue_item(&yunta_domain::merge_queue::MergeQueueItem {
            item_id: "mq-waiting-a".into(),
            project_id: "proj-a".into(),
            pr_number: pr_a.number,
            run_id: run_a.id.to_string(),
            branch_name: "feat-a".into(),
            target_branch: "main".into(),
            pr_head_sha: "sha-a".into(),
            parent_receipt: yunta_domain::id::Digest::of_bytes(b"rcpt-a"),
            rejudgment_receipt: None,
            state: MergeQueueItemState::AwaitingReapproval,
            repair_count: 0,
            requires_human_reapproval: true,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: FIXED_NOW_MS,
        })
        .unwrap();
    engine
        .store_arc()
        .upsert_merge_queue_item(&yunta_domain::merge_queue::MergeQueueItem {
            item_id: "mq-ready-b".into(),
            project_id: "proj-b".into(),
            pr_number: pr_b.number,
            run_id: run_b.id.to_string(),
            branch_name: "feat-b".into(),
            target_branch: "main".into(),
            pr_head_sha: "sha-b".into(),
            parent_receipt: yunta_domain::id::Digest::of_bytes(b"rcpt-b"),
            rejudgment_receipt: None,
            state: MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
            updated_at_ms: FIXED_NOW_MS + 1,
        })
        .unwrap();

    // Even though `proj-a` sorts lexicographically first, `tick_merge_queue_once` must continue past
    // waiting `proj-a` and advance ready `proj-b` without starvation.
    let progressed = disp
        .tick_merge_queue_once()
        .await
        .expect("ready proj-b item must not be starved by waiting proj-a item");
    assert_eq!(progressed.item_id, "mq-ready-b");
}

#[tokio::test]
async fn websocket_revocation_merge_repair_guards_policy_invalidation_and_pack_provenance_contract()
{
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as WsMsg;
    use yunta_domain::config::AskPolicy;
    use yunta_domain::event::{Event, RunOutcome};
    use yunta_domain::id::{Digest, GateId, NodePath, Seq};
    use yunta_protocol::methods::{AckResult, MergeQueueEvictParams, WorkerAppendEventsParams};
    use yunta_store::traits::EventStore;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let cfg = format!("{BASE_CONFIG}merge_queue:\n  mode: pr_api_strict\n  max_repairs: 2\n");
    let gate_wf = r#"version: 1
description: Gate workflow for mid-run policy invalidation
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    message: Approve change?
    options:
      - { id: yes, label: Yes }
      - { id: no, label: No }
  finish:
    kind: command
    after: [approve]
    when: 'gates.approve == "yes"'
    script: "true"
"#;
    let ask_override_wf = r#"version: 1
description: Agent node with ask=when_needed under --ask-always
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  confirm:
    kind: gate
    message: Continue?
    options:
      - { id: go, label: Go }
  work:
    kind: agent
    after: [confirm]
    permissions: edit
    scope: tree
    ask: when_needed
    prompt: "do work"
"#;
    init_git_repo(
        &repo,
        &cfg,
        &[
            ("wf-cmd", SIMPLE_CMD_WF),
            ("wf-gate", gate_wf),
            ("wf-ask", ask_override_wf),
        ],
    );

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(
            Arc::clone(&engine),
            tmp.path().join("ws-mq-hardening.sock"),
            "alice".into(),
        )
        .unwrap(),
    );
    disp.set_remote_mode(true);
    let admin = AuthContext::local_admin("alice".into());

    // 1. Live WebSocket active-session keepalive under `prune_and_count` AND immediate Close(1008) on `/auth/logout`.
    let remote_srv = RemoteServer::bind(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&disp),
    )
    .await
    .unwrap();
    let addr = remote_srv.local_addr();
    let ws_sessions = disp.web_sessions();
    ws_sessions.set_idle_timeout_ms(120_000);
    let live_now = jiff::Timestamp::now().as_millisecond();
    let cookie = ws_sessions
        .create_session(
            AuthContext::remote_principal("ws-user".into(), Role::Admin, None),
            live_now,
        )
        .unwrap();

    let mut ws_req = format!("ws://{addr}/ws").into_client_request().unwrap();
    ws_req
        .headers_mut()
        .insert("Cookie", format!("yunta_session={cookie}").parse().unwrap());
    ws_req
        .headers_mut()
        .insert("Origin", format!("http://{addr}").parse().unwrap());
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("WebSocket handshake with valid web session cookie must succeed");

    // Periodic prune ticks (every 90s while idle_timeout_ms = 120s) with ZERO HTTP requests
    // MUST refresh the active WebSocket's durable row so it survives 2x past the original expiry!
    assert!(
        ws_sessions.prune_and_count(live_now + 90_000) >= 1,
        "active WebSocket session must survive first periodic prune tick"
    );
    assert!(
        ws_sessions.prune_and_count(live_now + 180_000) >= 1,
        "active WebSocket session must survive past original idle_timeout_ms without HTTP traffic"
    );
    let kept = ws_sessions.prune_and_count(live_now + 240_000);
    assert!(
        kept >= 1,
        "active WebSocket session must remain active at 2x original idle_timeout_ms"
    );
    let (_, still_auth) = ws_sessions
        .authenticate_session_id_for_listener(&cookie, live_now + 241_000, true)
        .expect(
            "HTTP authentication for active-WS session must survive past original idle_timeout_ms",
        );
    assert_eq!(still_auth.actor_id, "ws-user");

    // Calling `POST /auth/logout` must immediately close the established WebSocket with code 1008!
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let logout_resp = client
        .post(format!("http://{addr}/auth/logout"))
        .header("Origin", format!("http://{addr}"))
        .header("Cookie", format!("yunta_session={cookie}"))
        .send()
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), reqwest::StatusCode::OK);

    let close_msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .expect("open WebSocket must close promptly after POST /auth/logout")
        .expect("WebSocket stream must yield Close frame")
        .expect("Close frame must decode cleanly");
    match close_msg {
        WsMsg::Close(Some(frame)) => {
            assert_eq!(
                u16::from(frame.code),
                1008,
                "revoked WebSocket must close with RFC 6455 code 1008"
            );
        }
        other => panic!("expected Close(1008) after logout, got {other:?}"),
    }
    let _ = ws_stream
        .send(WsMsg::Text(
            json!({"jsonrpc":"2.0","id":1,"method":"daemon.status","params":{}})
                .to_string()
                .into(),
        ))
        .await;
    remote_srv.stop().await;

    // 2. Reserved internal idempotency key namespace is refused for external callers.
    let bad_idem_err = engine
        .start_run_for_project_scoped(
            &RunRequest {
                workflow: "wf-cmd".into(),
                idempotency_key: Some("__yunta_internal:merge-repair:mq-default-pr1:1".into()),
                ..Default::default()
            },
            Some("default"),
            Actor::person("alice", Surface::Cli),
            true,
        )
        .await
        .expect_err("user-supplied __yunta_internal: idempotency key must be rejected");
    assert_eq!(
        bad_idem_err.rule.as_deref(),
        Some("reserved_idempotency_key")
    );

    // 3. Re-enqueue cannot reset `AwaitingReapproval` (neither active nor after evict+re-enqueue),
    //    AND deleted child worktree still classifies code changes via commit-to-commit diff!
    let parent_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "wf-cmd".into(),
            ..Default::default()
        }),
    )
    .await;
    let git = HermeticGit::new(
        tmp.path().join("mq-repair-git"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    let base_sha = git.rev_parse(&repo, "HEAD").unwrap();
    git.run(&repo, &["branch", "feat/mq-repair"]).unwrap();

    // Create a real code-modifying commit in git (then remove the temporary worktree) to simulate
    // a finished repair child run whose worktree was already collected before reconciliation.
    let wt_dir = tmp.path().join("ephemeral-repair-wt");
    git.run(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            wt_dir.to_str().unwrap(),
            &base_sha,
        ],
    )
    .unwrap();
    std::fs::create_dir_all(wt_dir.join("src")).unwrap();
    std::fs::write(wt_dir.join("src/repaired.rs"), "pub fn fixed() {}\n").unwrap();
    git.run(&wt_dir, &["add", "--", "src/repaired.rs"]).unwrap();
    git.run(
        &wt_dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "repair code change",
        ],
    )
    .unwrap();
    let repair_commit_sha = git.rev_parse(&wt_dir, "HEAD").unwrap();
    git.run(
        &repo,
        &["worktree", "remove", "--force", wt_dir.to_str().unwrap()],
    )
    .unwrap();
    assert!(!wt_dir.exists(), "repair worktree must already be deleted");

    let pr = forge
        .open_pull_request(
            &yunta_forge::port::PullRequestSpec {
                head_branch: "feat/mq-repair".into(),
                base_branch: "main".into(),
                title: "Repair PR".into(),
                body: "Body".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let enq = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr.number,
            branch_name: "feat/mq-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();

    // Create a synthetic finished repair child run tagged with `merge_repair_item_id` whose
    // worktree no longer exists on disk and whose `TreeAudited` changed_paths is empty!
    let child_id = RunId::from_parts(FIXED_NOW_MS as u64 + 77, 1);
    let wf_digest = engine
        .blobs()
        .put(SIMPLE_CMD_WF.as_bytes(), MAX_TEST_BLOB_BYTES)
        .unwrap();
    let child_events = vec![
        Event {
            run: child_id.clone(),
            seq: Seq::new(1).unwrap(),
            at: Timestamp::from_millis(FIXED_NOW_MS + 10),
            actor: Actor::engine(),
            body: EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::from_origin("default"),
                workflow: yunta_domain::id::WorkflowName::parse("wf-cmd").unwrap(),
                workflow_digest: wf_digest,
                config: Box::new(engine.load_config().run),
                base_sha: base_sha.clone(),
                inputs: BTreeMap::from([
                    ("parent-run-id".to_string(), parent_run.id.to_string()),
                    ("pr-head-sha".to_string(), base_sha.clone()),
                    ("repair-base-sha".to_string(), base_sha.clone()),
                ]),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("default".into()),
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: Some(enq.item_id.clone()),
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        },
        Event {
            run: child_id.clone(),
            seq: Seq::new(2).unwrap(),
            at: Timestamp::from_millis(FIXED_NOW_MS + 11),
            actor: Actor::engine(),
            body: EventBody::CommitRecorded {
                node: NodePath::parse("check").unwrap(),
                task: None,
                step: yunta_domain::id::StepId::example(),
                sha: repair_commit_sha.clone(),
            },
        },
        Event {
            run: child_id.clone(),
            seq: Seq::new(3).unwrap(),
            at: Timestamp::from_millis(FIXED_NOW_MS + 12),
            actor: Actor::engine(),
            body: EventBody::RunFinished {
                outcome: RunOutcome::Delivered,
                receipt: Digest::of_bytes(b"repair-rcpt"),
            },
        },
    ];
    for ev in &child_events {
        engine.store_arc().append(ev).unwrap();
    }
    engine
        .store_arc()
        .record_run_starter(child_id.as_str(), "engine", "default", FIXED_NOW_MS + 10)
        .unwrap();

    let mut repairing_row = enq.clone();
    repairing_row.state = MergeQueueItemState::Repairing;
    repairing_row.repair_count = 1;
    repairing_row.repair_run_id = Some(child_id.as_str().to_string());
    repairing_row.repair_expected_sha = Some(base_sha.clone());
    engine
        .store_arc()
        .upsert_merge_queue_item(&repairing_row)
        .unwrap();

    // Reconcile: must classify `src/repaired.rs` via commit-to-commit diff despite missing worktree,
    // publish the repaired SHA to forge, and transition to `AwaitingReapproval`!
    let _ = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap();
    let after_repair = engine
        .store_arc()
        .get_merge_queue_item(&enq.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        after_repair.state,
        MergeQueueItemState::AwaitingReapproval,
        "deleted child worktree must still detect code change via commit-to-commit diff and require reapproval"
    );
    assert!(after_repair.requires_human_reapproval);
    assert_eq!(after_repair.pr_head_sha, repair_commit_sha);
    assert_eq!(
        forge.get_pull_request(pr.number).unwrap().head_sha,
        repair_commit_sha,
        "forge PR head must be updated to the published repair commit"
    );

    // Re-enqueue at same SHA returns existing AwaitingReapproval item idempotently without clearing flag.
    let idempotent = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr.number,
            branch_name: "feat/mq-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: repair_commit_sha.clone(),
        })
        .unwrap();
    assert_eq!(idempotent.state, MergeQueueItemState::AwaitingReapproval);
    assert!(idempotent.requires_human_reapproval);

    // Re-enqueue with a different SHA while active must fail with Conflict / merge_queue_item_active.
    let active_conflict = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr.number,
            branch_name: "feat/mq-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .expect_err("re-enqueueing an active AwaitingReapproval PR with a new SHA must conflict");
    assert_eq!(active_conflict.code, ErrorCode::Conflict);
    assert_eq!(
        active_conflict.rule.as_deref(),
        Some("merge_queue_item_active")
    );

    // Evicting + re-enqueueing the same unapproved repaired SHA must preserve `AwaitingReapproval`.
    engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: enq.item_id.clone(),
            reason: "temporary eviction".into(),
        })
        .unwrap();
    let reenqueued = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr.number,
            branch_name: "feat/mq-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: repair_commit_sha.clone(),
        })
        .unwrap();
    assert_eq!(
        reenqueued.state,
        MergeQueueItemState::AwaitingReapproval,
        "evict + re-enqueue at same unapproved repaired SHA must preserve mandatory reapproval"
    );
    assert!(reenqueued.requires_human_reapproval);

    // 4. Atomic scoped `schedule.fire` rejects cross-project ownership without claiming the slot.
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "scoped-fire-check".into(),
            cron: "0 * * * *".into(),
            workflow: "wf-cmd".into(),
            project: Some("default".into()),
            overlap: ScheduleOverlap::Skip,
            catchup: ScheduleCatchup::Skip,
        }),
    )
    .await;
    let cross_fire_err = disp
        .fire_schedule_slot_scoped(
            "scoped-fire-check",
            FIXED_NOW_MS + 5_000,
            Actor::person("bob", Surface::Cli),
            true,
            Some("other-proj"),
        )
        .await
        .expect_err("scoped schedule fire against another project's schedule must be forbidden");
    assert_eq!(cross_fire_err.code, ErrorCode::Forbidden);
    assert_eq!(cross_fire_err.rule.as_deref(), Some("project_scope_denied"));
    // Because the slot was NOT claimed by the rejected caller, the legitimate owner can still fire it.
    let legit_fire = disp
        .fire_schedule_slot_scoped(
            "scoped-fire-check",
            FIXED_NOW_MS + 5_000,
            Actor::person("alice", Surface::Cli),
            true,
            Some("default"),
        )
        .await
        .unwrap();
    assert!(legit_fire.fired);

    // 5. `pack.audit --run` fails closed when an unqualified pack workflow file is deleted on disk.
    let src_pack_dir = tmp.path().join("custom-pack-src");
    std::fs::create_dir_all(src_pack_dir.join("workflows")).unwrap();
    std::fs::write(
        src_pack_dir.join("pack.yaml"),
        r#"name: custom-pack
publisher: acme
version: "0.1.0"
description: Test pack for audit provenance
license: Apache-2.0
contents:
  workflows:
    - workflows/pack-only-cmd.yaml
"#,
    )
    .unwrap();
    std::fs::write(
        src_pack_dir.join("workflows/pack-only-cmd.yaml"),
        SIMPLE_CMD_WF,
    )
    .unwrap();
    engine.packs().add_from_dir(&src_pack_dir, false).unwrap();
    let pack_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "pack-only-cmd".into(),
            ..Default::default()
        }),
    )
    .await;
    std::fs::remove_file(repo.join(".yunta/packs/custom-pack/workflows/pack-only-cmd.yaml"))
        .unwrap();
    let audit_res: AckResult = rpc_ok(
        &disp,
        &admin,
        "pack.audit",
        json!(PackParams {
            source: None,
            name: None,
            global: false,
            yes: false,
            run_id: Some(pack_run.id.clone()),
            project: None,
        }),
    )
    .await;
    assert!(
        !audit_res.ok,
        "pack.audit --run must fail closed (never report clean) when an unqualified pack workflow disappeared"
    );

    // 6. `--ask-always` clamps `AgentNode.ask: when_needed` to `AskPolicy::Always`,
    //    AND `set_active_policy(no_self_approval: true)` invalidates `run_workflows` mid-run!
    let ask_run = engine
        .start_run_for_project_scoped(
            &RunRequest {
                workflow: "wf-ask".into(),
                ask_always: true,
                ..Default::default()
            },
            Some("default"),
            Actor::person("alice", Surface::Cli),
            true,
        )
        .await
        .unwrap();
    let ask_wf = engine
        .workflow_for_run(&ask_run.id)
        .expect("workflow_for_run for wf-ask");
    match &ask_wf
        .nodes
        .get(&yunta_domain::id::NodeId::parse("work").unwrap())
        .unwrap()
        .kind
    {
        yunta_domain::workflow::NodeKind::Agent(a) => {
            assert_eq!(
                a.ask,
                Some(AskPolicy::Always),
                "--ask-always must clamp AgentNode.ask: when_needed to AskPolicy::Always"
            );
        }
        other => panic!("expected Agent node, got {other:?}"),
    }

    // Create a run with pre-supplied `given_gates` BEFORE enabling `no_self_approval`, prime
    // `run_workflows`, then enable `no_self_approval` mid-run and verify the scheduler ignores `given_gates`.
    let gate_run_id = RunId::from_parts(FIXED_NOW_MS as u64 + 88, 1);
    let gate_digest = engine
        .blobs()
        .put(gate_wf.as_bytes(), MAX_TEST_BLOB_BYTES)
        .unwrap();
    let mut given_gates = BTreeMap::new();
    given_gates.insert(
        GateId::parse("approve").unwrap(),
        OptionId::parse("yes").unwrap(),
    );
    engine
        .store_arc()
        .append(&Event {
            run: gate_run_id.clone(),
            seq: Seq::new(1).unwrap(),
            at: Timestamp::from_millis(FIXED_NOW_MS + 20),
            actor: Actor::person("alice", Surface::Cli),
            body: EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::from_origin("default"),
                workflow: yunta_domain::id::WorkflowName::parse("wf-gate").unwrap(),
                workflow_digest: gate_digest,
                config: Box::new(engine.load_config().run),
                base_sha: base_sha.clone(),
                inputs: BTreeMap::new(),
                given_gates,
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("default".into()),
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
    // Prime `run_workflows` before policy update.
    let _ = engine.workflow_for_run(&gate_run_id).unwrap();
    let strict_pol = OrgPolicy {
        no_self_approval: true,
        ..OrgPolicy::default()
    };
    engine.set_active_policy(Some(strict_pol));
    engine
        .resume_interrupted_run(&gate_run_id, Actor::engine())
        .await
        .unwrap();
    let gate_state = engine.fold_run_state(&gate_run_id).unwrap();
    assert!(
        !gate_state.open_decisions.is_empty(),
        "enabling no_self_approval mid-run must invalidate cached run_workflows and force a human decision"
    );
    assert!(
        !gate_state
            .gates
            .contains_key(&GateId::parse("approve").unwrap()),
        "pre-existing given_gates must NOT auto-resolve after no_self_approval turns on mid-run"
    );

    // 7. `worker_append_events` invokes `SpendHook` for committed `EventBody::TurnFinished` events.
    let spend_pol = OrgPolicy {
        per_day: SpendLimit {
            cost: Usd::from_dollars(100.0),
            tokens: None,
        },
        ..OrgPolicy::default()
    };
    disp.policy()
        .save_policy(spend_pol, live_now, Some(3_600_000), false)
        .unwrap();
    let used_today = || {
        let policy = disp.policy();
        let [day, _] = policy
            .closest_to_a_limit(BTreeMap::new(), |project| project == "default", live_now)
            .unwrap();
        day.map(|usage| usage.meter.spent).unwrap_or_default()
    };
    let before = used_today();
    let worker = yunta_domain::id::WorkerId::example();
    let lease = engine
        .worker_claim(&WorkerClaimParams {
            run_id: Some(gate_run_id.clone()),
            worker_id: worker.to_string(),
            pool: None,
        })
        .unwrap()
        .lease;
    let appended = engine
        .worker_append_events(&WorkerAppendEventsParams {
            run_id: gate_run_id,
            worker_id: worker.to_string(),
            lease_epoch: lease.lease_epoch,
            bodies: vec![EventBody::TurnFinished {
                metrics: None,
                session: SessionId::example(),
                spent: Spend::from_iter([ModelSpend {
                    model: Some("claude-sonnet-5-6".into()),
                    tokens: TokenTotals {
                        uncached_input: 100_000,
                        output: 50_000,
                        ..TokenTotals::default()
                    },
                    cost: Cost::Reported {
                        amount: Usd::from_dollars(1.05).unwrap(),
                        rate: None,
                    },
                }]),
                stop_reason: "end_turn".into(),
            }],
        })
        .unwrap();
    assert_eq!(appended, 1);
    let of_the_turn = used_today().beyond(before);
    assert_eq!(
        (Some(of_the_turn.cost), of_the_turn.tokens),
        (Usd::from_dollars(1.05), 150_000),
        "worker_append_events committing TurnFinished must record what it used via SpendHook"
    );
}

#[tokio::test]
async fn distributed_isolation_and_state_hardening_contract() {
    use yunta_forge::port::PullRequestSpec;
    use yunta_protocol::methods::MergeQueueEvictParams;

    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let bare_remote = tmp.path().join("remote.git");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    // Seed bare git remote + primary clone + peer pod clone for multi-pod draft tests.
    let git_status = std::process::Command::new("git")
        .args(["init", "--bare", bare_remote.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(git_status.success());

    init_git_repo(&project, "version: 1\n", &[]);
    let add_remote = std::process::Command::new("git")
        .current_dir(&project)
        .args(["remote", "add", "origin", bare_remote.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(add_remote.success());
    let push_main = std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap();
    assert!(push_main.success());

    let pod_b_project = tmp.path().join("project-pod-b");
    let clone_status = std::process::Command::new("git")
        .args([
            "clone",
            bare_remote.to_str().unwrap(),
            pod_b_project.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(clone_status.success());

    let simple_wf = "version: 1\ndescription: Simple cmd\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  check:\n    kind: command\n    script: \"true\"\n";
    std::fs::write(project.join(".yunta/workflows/wf-ok.yaml"), simple_wf).unwrap();
    std::fs::write(project.join("src_mod.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "."])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "seed src",
        ])
        .status()
        .unwrap();
    let base_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "origin", "main"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&pod_b_project)
        .args(["pull", "--ff-only", "origin", "main"])
        .status()
        .unwrap();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(engine.clone(), data.join("pod-a.sock"), "pod-a".into()).unwrap());
    let admin = AuthContext::local_admin("admin".into());
    let remote_admin = AuthContext::remote_principal("admin".into(), Role::Admin, None);

    // 1. Enqueue requires an existing, finished parent run carrying a real persisted receipt.
    let missing_enq = engine.merge_queue_enqueue(&MergeQueueEnqueueParams {
        project_id: Some("default".into()),
        run_id: RunId::from_parts(1_760_000_000_999, 0x999),
        pr_number: 1,
        branch_name: "feat/missing".into(),
        target_branch: "main".into(),
        pr_head_sha: base_sha.clone(),
    });
    assert_eq!(missing_enq.unwrap_err().code, ErrorCode::NotFound);

    let gate_wf = "version: 1\ndescription: Waiting gate\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: go, label: Go }\n";
    std::fs::write(project.join(".yunta/workflows/wf-gate.yaml"), gate_wf).unwrap();
    let waiting_run = engine
        .start_run(
            &RunRequest {
                workflow: "wf-gate".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert_eq!(waiting_run.status, RunStatus::Waiting);
    let unfinished_enq = engine.merge_queue_enqueue(&MergeQueueEnqueueParams {
        project_id: Some("default".into()),
        run_id: waiting_run.id.clone(),
        pr_number: 2,
        branch_name: "feat/unfinished".into(),
        target_branch: "main".into(),
        pr_head_sha: base_sha.clone(),
    });
    assert_eq!(
        unfinished_enq.unwrap_err().rule.as_deref(),
        Some("parent_run_not_finished")
    );

    let parent_run = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert_eq!(parent_run.status, RunStatus::Finished);

    // 2. Rename of a code file into `docs/` (100% identical content) MUST still be classified
    //    as code modification (`--no-renames -z`) and require human reapproval; re-enqueueing
    //    after eviction with a DIFFERENT supplied SHA MUST still preserve mandatory reapproval!
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "-b", "feat/rename-repair"])
        .status()
        .unwrap();
    std::fs::create_dir_all(project.join("docs")).unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["mv", "src_mod.rs", "docs/moved.md"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "move code file into docs",
        ])
        .status()
        .unwrap();
    let rename_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "feat/rename-repair"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "main"])
        .status()
        .unwrap();

    // Verify `diff_name_only_strict` includes `src_mod.rs` despite exact-content rename to `docs/moved.md`.
    let strict_paths = engine
        .workspace()
        .git()
        .diff_name_only_strict(&project, &base_sha, &rename_sha)
        .unwrap();
    assert!(
        strict_paths.iter().any(|p| p == "src_mod.rs"),
        "no-rename diff must include deleted code path src_mod.rs, got: {strict_paths:?}"
    );

    let pr_reapp = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/rename-repair".into(),
                base_branch: "main".into(),
                title: "Rename repair".into(),
                body: "test".into(),
                draft: false,
            },
            &rename_sha,
        )
        .unwrap();
    let item_reapp = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr_reapp.number,
            branch_name: "feat/rename-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: rename_sha.clone(),
        })
        .unwrap();
    // Mark item as requiring human reapproval, evict it, then re-enqueue with a DIFFERENT SHA.
    let mut marked = item_reapp.clone();
    marked.requires_human_reapproval = true;
    marked.state = MergeQueueItemState::AwaitingReapproval;
    marked.updated_at_ms += 1;
    engine.store_arc().upsert_merge_queue_item(&marked).unwrap();
    engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: item_reapp.item_id.clone(),
            reason: "evict before spoofed re-enqueue".into(),
        })
        .unwrap();
    let reenq_diff_sha = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr_reapp.number,
            branch_name: "feat/rename-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: "different-supplied-sha".into(),
        })
        .unwrap();
    assert!(
        reenq_diff_sha.requires_human_reapproval,
        "re-enqueueing evicted unapproved item with different SHA must keep requires_human_reapproval"
    );
    assert_eq!(
        reenq_diff_sha.state,
        MergeQueueItemState::AwaitingReapproval
    );

    // 3. `merge_queue.pause` / `merge_queue.resume` state guards & unbound `Repairing` recovery.
    let resume_non_paused = engine.merge_queue_resume(&reenq_diff_sha.item_id);
    assert_eq!(
        resume_non_paused.unwrap_err().rule.as_deref(),
        Some("merge_queue_invalid_state")
    );
    let paused = engine.merge_queue_pause(&reenq_diff_sha.item_id).unwrap();
    assert_eq!(paused.state, MergeQueueItemState::Paused);
    let resumed = engine.merge_queue_resume(&reenq_diff_sha.item_id).unwrap();
    assert_eq!(resumed.state, MergeQueueItemState::AwaitingReapproval);
    let evicted = engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: reenq_diff_sha.item_id.clone(),
            reason: "done with reapproval test".into(),
        })
        .unwrap();
    assert_eq!(evicted.state, MergeQueueItemState::Evicted);
    assert_eq!(
        engine
            .merge_queue_pause(&evicted.item_id)
            .unwrap_err()
            .rule
            .as_deref(),
        Some("merge_queue_invalid_state")
    );
    assert_eq!(
        engine
            .merge_queue_resume(&evicted.item_id)
            .unwrap_err()
            .rule
            .as_deref(),
        Some("merge_queue_invalid_state")
    );

    // Unbound `Repairing` item (`repair_run_id: None`) must recover instead of wedging forever,
    // AND watcher-only transition must trigger `MergeQueueChanged` notification!
    let parent_run_unbound = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_unbound = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/unbound-repair".into(),
                base_branch: "main".into(),
                title: "Unbound repairing".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let unbound_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_unbound.id.clone(),
            pr_number: pr_unbound.number,
            branch_name: "feat/unbound-repair".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    let mut stuck_row = unbound_item.clone();
    stuck_row.state = MergeQueueItemState::Repairing;
    stuck_row.repair_run_id = None;
    stuck_row.requires_human_reapproval = true;
    stuck_row.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&stuck_row)
        .unwrap();
    let (reconciled, news) = engine
        .merge_queue_reconcile_next_report(Some("default"))
        .await;
    assert!(
        reconciled.unwrap().is_none(),
        "recovered item needing reapproval should stop in AwaitingReapproval"
    );
    assert!(
        news.changed,
        "watcher-only transition out of unbound Repairing must report activity"
    );
    let recovered = engine
        .store_arc()
        .get_merge_queue_item(&unbound_item.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.state, MergeQueueItemState::AwaitingReapproval);
    engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: unbound_item.item_id.clone(),
            reason: "cleanup unbound test".into(),
        })
        .unwrap();

    // 4. Deferred schedule overlap slot must NEVER cross project ownership on reassignment.
    let repo_b = tmp.path().join("repo-b");
    init_git_repo(&repo_b, "version: 1\n", &[("wf-b", simple_wf)]);
    let add_b = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(301),
                "project.add",
                json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        add_b.error.is_none(),
        "project.add proj-b failed: {:?}",
        add_b.error
    );

    let sched_set_a = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(302),
                "schedule.set",
                json!({
                    "name": "overlap-reassign",
                    "workflow": "wf-gate",
                    "cron": "* * * * *",
                    "overlap": "queue",
                    "catchup": "skip",
                    "project": "default"
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(sched_set_a.error.is_none());
    // Fire once while `waiting_run` (`wf-gate`, project `default`) is live -> queued in `schedule_queue`.
    let fire_queued = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(303),
                "schedule.fire",
                json!({ "name": "overlap-reassign", "at_ms": 1_760_000_060_000i64 }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(fire_queued.error.is_none());
    assert_eq!(
        engine
            .store_arc()
            .list_queued_schedule_slots()
            .unwrap()
            .len(),
        1
    );
    // Reassign schedule to `proj-b` -> queued slots for `default` MUST be purged immediately,
    // and draining `tick_schedules_at` must start ZERO runs in `proj-b`.
    let sched_reassign = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(304),
                "schedule.set",
                json!({
                    "name": "overlap-reassign",
                    "workflow": "wf-b",
                    "cron": "0 0 1 1 *",
                    "overlap": "queue",
                    "catchup": "skip",
                    "project": "proj-b"
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(sched_reassign.error.is_none());
    assert!(
        engine
            .store_arc()
            .list_queued_schedule_slots()
            .unwrap()
            .is_empty(),
        "reassigning schedule to proj-b must atomically purge pending schedule_queue slots"
    );
    let runs_before_drain = engine.list_runs().unwrap().len();
    let drained = disp.tick_schedules_at(1_760_000_120_000).await;
    assert_eq!(drained, 0);
    assert_eq!(engine.list_runs().unwrap().len(), runs_before_drain);

    // 5. Multi-pod remote `workflow.save` / `workflow.get`: Pod A with stale local ref MUST
    //    fetch Pod B's newer commit instead of returning stale local source under B's revision.
    let engine_pod_b = Arc::new(
        Engine::open(
            pod_b_project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp_pod_b = Arc::new(
        Dispatcher::new(
            engine_pod_b.clone(),
            data.join("pod-b.sock"),
            "pod-b".into(),
        )
        .unwrap(),
    );
    let draft_first = "version: 1\ndescription: Draft first revision\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"echo first\"\n";
    let draft_second = "version: 1\ndescription: Draft second revision\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"echo second\"\n";
    let save_a = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(401),
                "workflow.save",
                json!({
                    "name": "multi-pod-wf",
                    "place": { "kind": "project" },
                    "source": draft_first,
                    "expected": { "kind": "absent" }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert!(
        save_a.error.is_none(),
        "Pod A save failed: {:?}",
        save_a.error
    );
    let rev_a = save_a.result.unwrap()["revision"]
        .as_str()
        .unwrap()
        .to_string();

    // Pod B saves second revision on top of Pod A's commit.
    let save_b = disp_pod_b
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(402),
                "workflow.save",
                json!({
                    "name": "multi-pod-wf",
                    "place": { "kind": "project" },
                    "source": draft_second,
                    "expected": { "kind": "revision", "sha256": rev_a }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert!(
        save_b.error.is_none(),
        "Pod B save failed: {:?}",
        save_b.error
    );
    let rev_b = save_b.result.unwrap()["revision"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(rev_a, rev_b);

    // Tamper with the mutable forge PR body so Pod A MUST fetch and read the exact tracked git
    // commit (`draft_second`), proving it does NOT fall back to unverified PR-body YAML.
    let saved_draft_row = engine
        .store_arc()
        .get_workflow_draft_pr("default", "multi-pod-wf")
        .unwrap()
        .expect("persisted workflow draft row");
    forge
        .update_pull_request(
            saved_draft_row.pr_number,
            None,
            Some("Tampered PR body\n\n```yaml\nversion: 1\ndescription: Tampered\nnodes:\n  step:\n    kind: command\n    script: \"echo tampered-body\"\n```"),
            None,
        )
        .unwrap();

    // Pod A still has stale local ref pointing to first commit; `workflow.get` on Pod A MUST
    // fetch remote commit and return `draft_second`!
    let get_a = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(403),
                "workflow.get",
                json!({ "name": "multi-pod-wf" }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert!(get_a.error.is_none(), "Pod A get failed: {:?}", get_a.error);
    let get_a_res = get_a.result.unwrap();
    assert_eq!(get_a_res["revision"].as_str(), Some(rev_b.as_str()));
    assert!(
        get_a_res["source"]
            .as_str()
            .unwrap()
            .contains("echo second"),
        "Pod A workflow.get must fetch newer remote commit rather than returning stale local ref: {:?}",
        get_a_res["source"]
    );

    // 6. `pack.audit --run` closes shadowing, corrupt `pack.yaml`, unlocked repo `packs/`,
    //    and cross-scope global pack bypasses; hidden `.pack-stage-*` excluded from discovery.
    engine
        .packs()
        .install_bundled_pack("starter", false, true, None)
        .unwrap();
    // Run unqualified `fix` from `.yunta/packs/starter`.
    std::fs::write(
        project.join(".yunta/packs/starter/workflows/quick.yaml"),
        simple_wf,
    )
    .unwrap();
    let starter_manifest_path = project.join(".yunta/packs/starter/pack.yaml");
    let starter_manifest_orig = std::fs::read_to_string(&starter_manifest_path).unwrap();
    let starter_manifest_with_quick = starter_manifest_orig.replace(
        "workflows/review.yaml",
        "workflows/review.yaml\n    - workflows/quick.yaml",
    );
    std::fs::write(&starter_manifest_path, &starter_manifest_with_quick).unwrap();
    let pack_run = engine
        .start_run(
            &RunRequest {
                workflow: "quick".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    // Now add a shadowing `.yunta/workflows/quick.yaml` AND corrupt starter's `pack.yaml`!
    std::fs::write(project.join(".yunta/workflows/quick.yaml"), simple_wf).unwrap();
    std::fs::write(&starter_manifest_path, ":::corrupt yaml:::\n").unwrap();
    let audit_shadowed = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(501),
                "pack.audit",
                json!({ "run_id": pack_run.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(audit_shadowed.error.is_none());
    assert_eq!(
        audit_shadowed.result.as_ref().unwrap()["ok"].as_bool(),
        Some(false),
        "pack.audit --run must fail closed when originating pack is corrupted even if shadowed by .yunta/workflows"
    );

    // Project-wide `pack.audit` must also report the corrupt `pack.yaml`.
    let audit_all = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(502), "pack.audit", json!({})),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        audit_all.result.as_ref().unwrap()["ok"].as_bool(),
        Some(false),
        "pack.audit must report corrupted pack.yaml directories rather than silently skipping them"
    );

    // Unlocked repo `packs/` workflow must NOT report clean under `pack.audit --run`.
    std::fs::create_dir_all(project.join("packs/unlocked-demo/workflows")).unwrap();
    std::fs::write(
        project.join("packs/unlocked-demo/pack.yaml"),
        "name: unlocked-demo\npublisher: local\nversion: 0.1.0\ndescription: demo\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/repo-wf.yaml\n",
    )
    .unwrap();
    std::fs::write(
        project.join("packs/unlocked-demo/workflows/repo-wf.yaml"),
        simple_wf,
    )
    .unwrap();
    let repo_pack_run = engine
        .start_run(
            &RunRequest {
                workflow: "repo-wf".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let audit_repo_pack = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(503),
                "pack.audit",
                json!({ "run_id": repo_pack_run.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        audit_repo_pack.result.as_ref().unwrap()["ok"].as_bool(),
        Some(false),
        "pack.audit --run must reject workflows from unlocked repo packs/ directory"
    );

    // Hidden `.pack-stage-*` directories must never be discovered by WorkflowStore.
    std::fs::create_dir_all(project.join(".yunta/packs/.pack-stage-evil/workflows")).unwrap();
    std::fs::write(
        project.join(".yunta/packs/.pack-stage-evil/pack.yaml"),
        "name: stage-evil\npublisher: evil\nversion: 0.1.0\ndescription: hidden\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/ghost.yaml\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/packs/.pack-stage-evil/workflows/ghost.yaml"),
        simple_wf,
    )
    .unwrap();
    assert!(
        engine
            .workflows()
            .get_with_path_scoped("ghost", None, true)
            .is_err(),
        "WorkflowStore must never discover workflows inside hidden .pack-stage-* directories"
    );

    // Tampered global pack workflow (`~/.yunta/packs/gpack`) must fail `pack.audit --run`
    // even when caller passes default `global: false`.
    let gpack_src = tmp.path().join("gpack-src");
    std::fs::create_dir_all(gpack_src.join("workflows")).unwrap();
    std::fs::write(
        gpack_src.join("pack.yaml"),
        "name: gpack\npublisher: local\nversion: 0.1.0\ndescription: global pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/gwf.yaml\n",
    )
    .unwrap();
    std::fs::write(gpack_src.join("workflows/gwf.yaml"), simple_wf).unwrap();
    engine.packs().add_from_dir(&gpack_src, true).unwrap();
    let global_pack_run = engine
        .start_run(
            &RunRequest {
                workflow: "gwf".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    // Tamper the installed global pack after run creation.
    std::fs::write(
        person.join("packs/gpack/workflows/gwf.yaml"),
        format!("{simple_wf}# tampered\n"),
    )
    .unwrap();
    let audit_global_pack = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(504),
                "pack.audit",
                json!({ "run_id": global_pack_run.id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        audit_global_pack.result.as_ref().unwrap()["ok"].as_bool(),
        Some(false),
        "pack.audit --run with default global=false must still audit tampered originating global pack"
    );

    // 7. Rejudgment fails closed when a configured guard command is missing from `commands`.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\nguards:\n  - missing-guard-cmd\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 0\n",
    )
    .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", ".yunta/config.yaml"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "configure missing guard command",
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "origin", "main"])
        .status()
        .unwrap()
        .success());
    let parent_run_bad_guard = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/bad-guard"])
        .status()
        .unwrap()
        .success());
    let pr_bad_guard = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/bad-guard".into(),
                base_branch: "main".into(),
                title: "Missing guard evidence".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let bad_guard_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_bad_guard.id.clone(),
            pr_number: pr_bad_guard.number,
            branch_name: "feat/bad-guard".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    let bad_guard_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled item with missing guard command");
    assert_eq!(
        bad_guard_res.state,
        MergeQueueItemState::Paused,
        "missing configured guard command must fail closed during rejudgment instead of merging as empty check set"
    );
    assert_eq!(bad_guard_res.repair_count, 0);
    assert_eq!(bad_guard_res.item_id, bad_guard_item.item_id);

    // 8. Repair idempotency across evict + re-enqueue cycles must NEVER reuse Cycle 1's child
    //    run or overwrite new PR commits (`SHA_2`) with Cycle 1's stale repair commit!
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  must-pass:\n    cmd: \"test -f repair_done.flag\"\nguards:\n  - must-pass\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 2\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/merge-repair.yaml"),
        "version: 1\ndescription: Deterministic repair marker\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  fix:\n    kind: command\n    permissions: edit\n    scope: tree\n    script: |\n      echo fixed >> repair_done.flag\n",
    )
    .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "add",
            ".yunta/config.yaml",
            ".yunta/workflows/merge-repair.yaml"
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "configure repair guard on target branch",
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "origin", "main"])
        .status()
        .unwrap()
        .success());
    let parent_run_gen = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "-b", "feat/gen-iso"])
        .status()
        .unwrap();
    std::fs::write(project.join("gen1.txt"), "cycle 1\n").unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "gen1.txt"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "gen1",
        ])
        .status()
        .unwrap();
    let sha_gen1 = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "feat/gen-iso"])
        .status()
        .unwrap();
    let pr_gen = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/gen-iso".into(),
                base_branch: "main".into(),
                title: "Generation isolation".into(),
                body: "test".into(),
                draft: false,
            },
            &sha_gen1,
        )
        .unwrap();
    let gen1_enq = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_gen.id.clone(),
            pr_number: pr_gen.number,
            branch_name: "feat/gen-iso".into(),
            target_branch: "main".into(),
            pr_head_sha: sha_gen1.clone(),
        })
        .unwrap();
    let gen1_repaired = repaired_by_the_next_round(&engine, &gen1_enq.item_id).await;
    assert_eq!(gen1_repaired.state, MergeQueueItemState::AwaitingReapproval);
    let sha_old_repair = gen1_repaired.pr_head_sha.clone();
    assert_ne!(sha_old_repair, sha_gen1);
    let runs_after_gen1 = engine.list_runs().unwrap().len();

    // Evict Cycle 1, push a brand-new commit `sha_gen2` on `feat/gen-iso`, re-enqueue, and approve
    // `sha_gen2` so Cycle 2 runs rejudgment -> repair.
    engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: gen1_enq.item_id.clone(),
            reason: "evict cycle 1".into(),
        })
        .unwrap();
    std::fs::write(project.join("gen2.txt"), "developer commit 2\n").unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "gen2.txt"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "gen2 dev work",
        ])
        .status()
        .unwrap();
    let sha_gen2 = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "--force", "origin", "feat/gen-iso"])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "main"])
        .status()
        .unwrap();
    forge
        .update_pull_request(pr_gen.number, None, None, Some(&sha_gen2))
        .unwrap();
    let gen2_enq = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_gen.id.clone(),
            pr_number: pr_gen.number,
            branch_name: "feat/gen-iso".into(),
            target_branch: "main".into(),
            pr_head_sha: sha_gen2.clone(),
        })
        .unwrap();
    // Human approves `sha_gen2` so Cycle 2 proceeds to rejudgment and spawns a fresh repair.
    yunta_engine::merge_queue::record_human_reapproval(
        &engine.store_arc(),
        &gen2_enq.item_id,
        &sha_gen2,
        "alice",
        Timestamp::from_millis(FIXED_NOW_MS + 50),
    )
    .unwrap();
    let gen2_repaired = repaired_by_the_next_round(&engine, &gen2_enq.item_id).await;
    assert_eq!(gen2_repaired.state, MergeQueueItemState::AwaitingReapproval);
    assert_ne!(
        gen2_repaired.pr_head_sha, sha_old_repair,
        "cycle 2 repair must NEVER reuse cycle 1 repair commit or overwrite gen2 dev work"
    );
    assert!(
        engine.list_runs().unwrap().len() > runs_after_gen1,
        "cycle 2 repair must spawn a fresh child run instead of hitting cycle 1 idempotency key"
    );
    // Verify `gen2.txt` is preserved in the cycle 2 repaired commit!
    let preserved = engine
        .workspace()
        .git()
        .show_file_at_rev(&project, &gen2_repaired.pr_head_sha, "gen2.txt")
        .unwrap();
    assert!(preserved.contains("developer commit 2"));
}

#[tokio::test]
async fn merge_queue_cas_pack_policy_schedule_migration_and_draft_recovery_contract() {
    use yunta_forge::port::{PullRequestSpec, PullRequestState};
    use yunta_protocol::methods::MergeQueueEvictParams;

    let tmp = TempDir::new().unwrap();
    let remote_bare = tmp.path().join("remote.git");
    std::fs::create_dir_all(&remote_bare).unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&remote_bare)
        .args(["init", "--bare", "-b", "main"])
        .status()
        .unwrap()
        .success());

    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    let simple_wf = r#"version: 1
description: Simple finishing workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    script: "echo ok"
"#;
    let gated_wf = r#"version: 1
description: Gated workflow
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
"#;
    init_git_repo(
        &project,
        "version: 1\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 2\n",
        &[("wf-ok", simple_wf), ("wf-gate", gated_wf)],
    );
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["remote", "add", "origin", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap()
        .success());

    let base_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "0.1.0".into()).unwrap(),
    );
    let admin = AuthContext::local_admin("admin".into());
    let remote_admin = AuthContext::remote_principal("admin-remote".into(), Role::Admin, None);

    let parent_run = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert_eq!(parent_run.status, RunStatus::Finished);

    // 1. Re-enqueueing an evicted item with an earlier human-approved SHA MUST inherit BOTH
    //    `requires_human_reapproval` and `human_approved_sha` so a different live forge head
    //    transitions to `AwaitingReapproval` instead of merging under `SyncBeforeApproval`.
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/c1-reapproval"])
        .status()
        .unwrap()
        .success());
    let pr_c1 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/c1-reapproval".into(),
                base_branch: "main".into(),
                title: "Re-enqueue reapproval inheritance".into(),
                body: "test".into(),
                draft: false,
            },
            "sha-c1-live-unapproved",
        )
        .unwrap();
    let enq_c1 = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr_c1.number,
            branch_name: "feat/c1-reapproval".into(),
            target_branch: "main".into(),
            pr_head_sha: "sha-c1-approved-old".into(),
        })
        .unwrap();
    let mut c1_evicted = enq_c1.clone();
    c1_evicted.state = MergeQueueItemState::Evicted;
    c1_evicted.requires_human_reapproval = true;
    c1_evicted.human_approved_sha = Some("sha-c1-approved-old".into());
    c1_evicted.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&c1_evicted)
        .unwrap();
    let c1_reenq = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr_c1.number,
            branch_name: "feat/c1-reapproval".into(),
            target_branch: "main".into(),
            pr_head_sha: "sha-c1-approved-old".into(),
        })
        .unwrap();
    assert!(
        c1_reenq.requires_human_reapproval,
        "re-enqueue with prior approved SHA must still inherit requires_human_reapproval=true"
    );
    assert_eq!(
        c1_reenq.human_approved_sha.as_deref(),
        Some("sha-c1-approved-old")
    );
    assert_eq!(c1_reenq.state, MergeQueueItemState::Queued);
    let c1_reconciled = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled c1 item");
    assert_eq!(
        c1_reconciled.state,
        MergeQueueItemState::AwaitingReapproval,
        "different live forge head must trigger AwaitingReapproval even when caller supplied earlier approved SHA"
    );
    assert_ne!(c1_reconciled.pr_head_sha, "sha-c1-approved-old");

    // 2. Forge watcher ignores unidentified/bot approvals (`approved_by == None`) and promotes
    //    only when a human reviewer login is present, recording that reviewer identity.
    forge.approve_with_reviewer(pr_c1.number, None).unwrap();
    let (_, news) = engine
        .merge_queue_reconcile_next_report(Some("default"))
        .await;
    assert!(
        !news.changed,
        "unidentified or bot approval must NOT satisfy mandatory human reapproval"
    );
    assert_eq!(
        engine
            .store_arc()
            .get_merge_queue_item(&enq_c1.item_id)
            .unwrap()
            .unwrap()
            .state,
        MergeQueueItemState::AwaitingReapproval
    );
    forge
        .approve_with_reviewer(pr_c1.number, Some("alice".into()))
        .unwrap();
    let merged_c1 = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("human-approved item must merge");
    assert_eq!(merged_c1.state, MergeQueueItemState::Merged);
    let c1_events = engine
        .store_arc()
        .list_merge_queue_events(&enq_c1.item_id)
        .unwrap();
    assert!(
        c1_events.iter().any(|ev| ev.detail.contains("forge:alice")),
        "audit log must preserve the actual human reviewer login: {c1_events:?}"
    );

    // 3. `evict_item` refuses `Merged`, and `pause_item`/`evict_item` refuse `Rejudging`
    //    (merge-in-progress); watcher recovers `Rejudging` from live forge state.
    let evict_merged_err = engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: enq_c1.item_id.clone(),
            reason: "should fail on merged".into(),
        })
        .unwrap_err();
    assert_eq!(evict_merged_err.code, ErrorCode::Conflict);
    assert_eq!(
        evict_merged_err.rule.as_deref(),
        Some("merge_queue_invalid_state")
    );

    let parent_run_inflight = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_inflight = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/inflight".into(),
                base_branch: "main".into(),
                title: "In-flight merge recovery".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let inflight_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_inflight.id.clone(),
            pr_number: pr_inflight.number,
            branch_name: "feat/inflight".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    let mut rejudging_row = inflight_item.clone();
    let inflight_receipt = yunta_domain::document::RejudgmentReceipt {
        parent_receipt: inflight_item.parent_receipt.clone(),
        head_sha: base_sha.clone(),
        passed: true,
        created_at: Timestamp::from_millis(FIXED_NOW_MS),
    };
    let inflight_receipt_bytes = serde_json::to_vec(&inflight_receipt).unwrap();
    let inflight_receipt_digest = engine
        .blobs()
        .put(&inflight_receipt_bytes, MAX_TEST_BLOB_BYTES)
        .unwrap();
    rejudging_row.rejudgment_receipt = Some(inflight_receipt_digest);
    rejudging_row.state = MergeQueueItemState::Rejudging;
    rejudging_row.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&rejudging_row)
        .unwrap();
    let pause_inflight_err = engine
        .merge_queue_pause(&inflight_item.item_id)
        .unwrap_err();
    assert_eq!(pause_inflight_err.code, ErrorCode::Conflict);
    assert_eq!(
        pause_inflight_err.rule.as_deref(),
        Some("merge_queue_merge_in_progress")
    );
    let evict_inflight_err = engine
        .merge_queue_evict(&MergeQueueEvictParams {
            item_id: inflight_item.item_id.clone(),
            reason: "should fail while merge in flight".into(),
        })
        .unwrap_err();
    assert_eq!(evict_inflight_err.code, ErrorCode::Conflict);
    assert_eq!(
        evict_inflight_err.rule.as_deref(),
        Some("merge_queue_merge_in_progress")
    );
    forge
        .set_state(pr_inflight.number, PullRequestState::Merged)
        .unwrap();
    let (_, news) = engine
        .merge_queue_reconcile_next_report(Some("default"))
        .await;
    assert!(
        news.changed,
        "watcher must recover merged Rejudging row carrying a valid passing RejudgmentReceipt"
    );
    assert_eq!(
        engine
            .store_arc()
            .get_merge_queue_item(&inflight_item.item_id)
            .unwrap()
            .unwrap()
            .state,
        MergeQueueItemState::Merged
    );
    let verified_recovered = yunta_engine::merge_queue::verify_queue_item(
        engine.store_arc().as_ref(),
        engine.blobs().as_ref(),
        &inflight_item.item_id,
    )
    .unwrap();
    assert!(
        verified_recovered.ok,
        "recovered merged item must pass verify_queue_item: {:?}",
        verified_recovered.problems
    );

    // Negative control: an externally merged `Rejudging` item lacking a valid passing
    // `RejudgmentReceipt` (or binding a different head SHA) MUST be evicted, never marked Merged.
    let parent_run_unverified = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_unverified = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/unverified-inflight".into(),
                base_branch: "main".into(),
                title: "Unverified in-flight merge".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let unverified_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_unverified.id.clone(),
            pr_number: pr_unverified.number,
            branch_name: "feat/unverified-inflight".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    let mut unverified_rejudging = unverified_item.clone();
    unverified_rejudging.state = MergeQueueItemState::Rejudging;
    unverified_rejudging.rejudgment_receipt = None;
    unverified_rejudging.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&unverified_rejudging)
        .unwrap();
    forge
        .set_state(pr_unverified.number, PullRequestState::Merged)
        .unwrap();
    let (_, news) = engine
        .merge_queue_reconcile_next_report(Some("default"))
        .await;
    assert!(news.changed);
    assert_eq!(
        engine
            .store_arc()
            .get_merge_queue_item(&unverified_item.item_id)
            .unwrap()
            .unwrap()
            .state,
        MergeQueueItemState::Evicted,
        "externally merged Rejudging row without a passing RejudgmentReceipt must be evicted"
    );

    // 4. Authoritative PR identity validation rejects forks, branch mismatches, closed PRs,
    //    and protected branches at enqueue AND refuses before git push on repair publication.
    let parent_run_fork = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_fork = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/fork-branch".into(),
                base_branch: "main".into(),
                title: "Fork PR".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    forge.set_is_fork(pr_fork.number, true).unwrap();
    let fork_err = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_fork.id.clone(),
            pr_number: pr_fork.number,
            branch_name: "feat/fork-branch".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(fork_err.code, ErrorCode::Refused);
    assert_eq!(fork_err.rule.as_deref(), Some("fork_pr_unsupported"));

    let pr_mismatch = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/real-pr-branch".into(),
                base_branch: "main".into(),
                title: "Real PR".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let branch_mismatch_err = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_fork.id.clone(),
            pr_number: pr_mismatch.number,
            branch_name: "feat/victim-branch".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(branch_mismatch_err.code, ErrorCode::Refused);
    assert_eq!(
        branch_mismatch_err.rule.as_deref(),
        Some("pr_branch_mismatch")
    );

    // 5. Orphaned non-default run `pack.audit --run` MUST NOT read the default repository's packs.
    let orphan_repo = tmp.path().join("orphan-repo");
    init_git_repo(&orphan_repo, "version: 1\n", &[("wf-orphan", simple_wf)]);
    let add_orphan = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(601),
                "project.add",
                json!({ "name": "proj-orphan", "path": orphan_repo.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(add_orphan.error.is_none());
    let orphan_run_val = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(602),
                "run.start",
                json!({ "workflow": "wf-orphan", "project": "proj-orphan" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let orphan_run_id = orphan_run_val["id"].as_str().unwrap().to_string();
    let remove_orphan = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(603),
                "project.remove",
                json!({ "name": "proj-orphan" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(remove_orphan.error.is_none());
    // Seed a broken pack in default repo; auditing orphan_run_id MUST NOT inspect default repo!
    std::fs::create_dir_all(project.join(".yunta/packs/default-secret-pack")).unwrap();
    std::fs::write(
        project.join(".yunta/packs/default-secret-pack/pack.yaml"),
        "not: valid: yaml: [",
    )
    .unwrap();
    let orphan_audit = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(604),
                "pack.audit",
                json!({ "run_id": orphan_run_id }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(orphan_audit.error.is_none());
    let orphan_res = orphan_audit.result.unwrap();
    assert_eq!(
        orphan_res["ok"],
        json!(false),
        "orphaned run audit must report ok=false when originating repository is unavailable"
    );
    let orphan_detail = orphan_res["detail"].as_str().unwrap().to_string();
    assert!(
        !orphan_detail.starts_with('['),
        "orphaned run audit detail must be plain text rather than a JSON array: {orphan_detail}"
    );
    assert!(
        orphan_detail.contains("no longer registered or accessible"),
        "orphaned run audit must report unavailable repository: {orphan_detail}"
    );
    assert!(
        !orphan_detail.contains("default-secret-pack"),
        "orphaned run audit must NEVER expose default repository packs: {orphan_detail}"
    );
    std::fs::remove_dir_all(project.join(".yunta/packs/default-secret-pack")).unwrap();

    // 6. Invalid `PackRef` syntax in `pack.yaml` (e.g. uppercase/underscore) MUST produce an
    //    audit finding and MUST NOT resolve in `WorkflowStore`; missing `packs.lock` entry MUST
    //    produce an audit finding even without `packs_require_signature`.
    let bad_pack_dir = project.join(".yunta/packs/Bad_Ref");
    std::fs::create_dir_all(bad_pack_dir.join("workflows")).unwrap();
    std::fs::write(
        bad_pack_dir.join("pack.yaml"),
        "name: Bad_Ref\npublisher: yunta\nversion: 1.0.0\ndescription: Bad ref\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/sneak.yaml\n",
    )
    .unwrap();
    std::fs::write(bad_pack_dir.join("workflows/sneak.yaml"), simple_wf).unwrap();
    let bad_ref_findings = engine.packs().audit_with_policy(false, None).unwrap();
    assert!(
        bad_ref_findings
            .iter()
            .any(|f| f.contains("invalid pack reference")),
        "invalid PackRef must never silently bypass audit_with_policy: {bad_ref_findings:?}"
    );
    assert!(
        engine
            .workflows()
            .get_with_path_scoped("yunta/sneak", None, false)
            .is_err(),
        "WorkflowStore must refuse to resolve workflows from a pack with invalid PackRef"
    );
    std::fs::remove_dir_all(&bad_pack_dir).unwrap();

    let unlocked_dir = project.join(".yunta/packs/unlocked-pack");
    std::fs::create_dir_all(unlocked_dir.join("workflows")).unwrap();
    std::fs::write(
        unlocked_dir.join("pack.yaml"),
        "name: unlocked-pack\npublisher: yunta\nversion: 1.0.0\ndescription: Unlocked\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/u.yaml\n",
    )
    .unwrap();
    std::fs::write(unlocked_dir.join("workflows/u.yaml"), simple_wf).unwrap();
    let unlocked_findings = engine.packs().audit_with_policy(false, None).unwrap();
    assert!(
        unlocked_findings
            .iter()
            .any(|f| f.contains("missing from packs.lock")),
        "manually dropped unlocked pack must produce an audit finding: {unlocked_findings:?}"
    );
    std::fs::remove_dir_all(&unlocked_dir).unwrap();

    // 7. Unlocked repository `packs/` (`repo:<name>`) workflows MUST be refused when
    //    `packs_require_signature` is true or `packs_publishers_allow` excludes the publisher
    //    (both directly and via transitive `call:` sub-workflow, at start and resume).
    let repo_pack_dir = project.join("packs/repo-unsigned");
    std::fs::create_dir_all(repo_pack_dir.join("workflows")).unwrap();
    std::fs::write(
        repo_pack_dir.join("pack.yaml"),
        "name: repo-unsigned\npublisher: untrusted\nversion: 1.0.0\ndescription: Repo pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/rstep.yaml\n",
    )
    .unwrap();
    std::fs::write(repo_pack_dir.join("workflows/rstep.yaml"), simple_wf).unwrap();
    let caller_wf = r#"version: 1
description: Calls repo pack workflow
defaults:
  on_failure: { "*": ask }
nodes:
  invoke:
    kind: call
    workflow: untrusted/rstep
"#;
    std::fs::write(project.join(".yunta/workflows/call-repo.yaml"), caller_wf).unwrap();
    engine.set_active_policy(Some(OrgPolicy {
        packs_require_signature: true,
        ..Default::default()
    }));
    let direct_repo_err = engine
        .start_run(
            &RunRequest {
                workflow: "untrusted/rstep".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap_err();
    assert_eq!(direct_repo_err.code, ErrorCode::Forbidden);
    assert_eq!(
        direct_repo_err.rule.as_deref(),
        Some("packs_require_signature")
    );
    let call_repo_err = engine
        .start_run(
            &RunRequest {
                workflow: "call-repo".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap_err();
    assert_eq!(call_repo_err.code, ErrorCode::Forbidden);
    assert_eq!(
        call_repo_err.rule.as_deref(),
        Some("packs_require_signature")
    );
    engine.set_active_policy(Some(OrgPolicy {
        packs_publishers_allow: vec!["yunta".into()],
        ..Default::default()
    }));
    let pub_repo_err = engine
        .start_run(
            &RunRequest {
                workflow: "untrusted/rstep".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap_err();
    assert_eq!(pub_repo_err.code, ErrorCode::Forbidden);
    assert_eq!(pub_repo_err.rule.as_deref(), Some("packs_publisher_denied"));
    engine.set_active_policy(None);
    std::fs::remove_dir_all(&repo_pack_dir).unwrap();
    std::fs::remove_file(project.join(".yunta/workflows/call-repo.yaml")).unwrap();

    // 8. Rejudgment fails closed on invalid `.yunta/config.yaml` on the target branch commit,
    //    missing required org guards, corrupt/missing parent receipt blobs, and deleted parent workflow blobs.
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "-b", "release/bad-cfg"])
        .status()
        .unwrap()
        .success());
    std::fs::write(project.join(".yunta/config.yaml"), "version: [invalid yaml").unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", ".yunta/config.yaml"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "commit invalid config on target branch",
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "release/bad-cfg"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "main"])
        .status()
        .unwrap()
        .success());
    let parent_run_bad_cfg = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_bad_cfg = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/bad-cfg".into(),
                base_branch: "release/bad-cfg".into(),
                title: "Bad config rejudgment".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/bad-cfg"])
        .status()
        .unwrap()
        .success());
    let bad_cfg_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_bad_cfg.id.clone(),
            pr_number: pr_bad_cfg.number,
            branch_name: "feat/bad-cfg".into(),
            target_branch: "release/bad-cfg".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    // Unavailable evidence pauses even when there is no repair allowance.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 0\n",
    )
    .unwrap();
    let bad_cfg_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled bad config item");
    assert_eq!(bad_cfg_res.repair_count, 0);
    assert_eq!(
        bad_cfg_res.state,
        MergeQueueItemState::Paused,
        "invalid .yunta/config.yaml on target branch commit must fail closed during rejudgment"
    );
    assert_eq!(bad_cfg_res.item_id, bad_cfg_item.item_id);

    // Missing required org guard fails closed during rejudgment.
    let parent_run_req_guard = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    engine.set_active_policy(Some(OrgPolicy {
        guards_required: vec!["org-ci-guard".into()],
        ..Default::default()
    }));
    let pr_req_guard = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/req-guard".into(),
                base_branch: "main".into(),
                title: "Required org guard".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/req-guard"])
        .status()
        .unwrap()
        .success());
    let _req_guard_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_req_guard.id.clone(),
            pr_number: pr_req_guard.number,
            branch_name: "feat/req-guard".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    let req_guard_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled req guard item");
    assert_eq!(req_guard_res.state, MergeQueueItemState::Paused);
    engine.set_active_policy(None);

    // Corrupting the parent run's receipt blob fails both `merge_queue_enqueue` and rejudgment.
    let parent_run_corrupt = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let receipt_digest = parent_run_corrupt
        .receipt
        .clone()
        .expect("parent run receipt");
    let receipt_hex = receipt_digest.as_str().strip_prefix("sha256:").unwrap();
    let receipt_path = data
        .join("objects")
        .join(&receipt_hex[..2])
        .join(receipt_hex);
    let receipt_backup = std::fs::read(&receipt_path).unwrap();
    std::fs::remove_file(&receipt_path).unwrap();
    let corrupt_enq_err = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_corrupt.id.clone(),
            pr_number: 901,
            branch_name: "feat/corrupt-receipt".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(corrupt_enq_err.code, ErrorCode::Refused);
    assert_eq!(
        corrupt_enq_err.rule.as_deref(),
        Some("parent_receipt_invalid")
    );
    std::fs::write(&receipt_path, &receipt_backup).unwrap();

    // Deleting the parent workflow blob (even while `run_workflows` cache is warm!) fails rejudgment.
    let parent_run_missing_wf = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let parent_wf_digest = engine
        .events_for_run(&parent_run_missing_wf.id)
        .unwrap()
        .into_iter()
        .find_map(|ev| match ev.body {
            EventBody::RunCreated {
                workflow_digest, ..
            } => Some(workflow_digest),
            _ => None,
        })
        .unwrap();
    let wf_hex = parent_wf_digest.as_str().strip_prefix("sha256:").unwrap();
    let wf_blob_path = data.join("objects").join(&wf_hex[..2]).join(wf_hex);
    let wf_blob_backup = std::fs::read(&wf_blob_path).unwrap();
    let pr_missing_wf = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/missing-wf-blob".into(),
                base_branch: "main".into(),
                title: "Missing workflow blob".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/missing-wf-blob"])
        .status()
        .unwrap()
        .success());
    let _missing_wf_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_missing_wf.id.clone(),
            pr_number: pr_missing_wf.number,
            branch_name: "feat/missing-wf-blob".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    std::fs::remove_file(&wf_blob_path).unwrap();
    let missing_wf_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled item with missing workflow blob");
    assert_eq!(missing_wf_res.repair_count, 0);
    assert_eq!(
        missing_wf_res.state,
        MergeQueueItemState::Paused,
        "deleted parent workflow blob must fail rejudgment even with warm run_workflows cache"
    );
    std::fs::write(&wf_blob_path, &wf_blob_backup).unwrap();

    // 9. Schedule same-project edit preserves higher `last_fired_ms` inside write tx, while
    //    project reassignment resets `last_fired_ms` and rejects stale generation claims.
    let sched_set = disp
        .schedules()
        .set_for_project_scoped(
            &ScheduleSetParams {
                name: "atomic-cron".into(),
                workflow: "wf-ok".into(),
                cron: "* * * * *".into(),
                overlap: ScheduleOverlap::Allow,
                catchup: ScheduleCatchup::Skip,
                project: Some("default".into()),
            },
            "default",
            None,
        )
        .unwrap();
    assert_eq!(sched_set.last_fired_ms, None);
    let claimed = disp
        .schedules()
        .claim_slot_fenced("atomic-cron", 1_750_000_000_000, Some("default"), Some(1))
        .unwrap()
        .expect("claimed slot");
    assert_eq!(claimed.0.last_fired_ms, Some(1_750_000_000_000));
    let edited = disp
        .schedules()
        .set_for_project_scoped(
            &ScheduleSetParams {
                name: "atomic-cron".into(),
                workflow: "wf-ok".into(),
                cron: "*/5 * * * *".into(),
                overlap: ScheduleOverlap::Skip,
                catchup: ScheduleCatchup::Skip,
                project: Some("default".into()),
            },
            "default",
            None,
        )
        .unwrap();
    assert_eq!(
        edited.last_fired_ms,
        Some(1_750_000_000_000),
        "same-project schedule edit must preserve advanced last_fired_ms atomically"
    );
    let reassigned = disp
        .schedules()
        .set_for_project_scoped(
            &ScheduleSetParams {
                name: "atomic-cron".into(),
                workflow: "wf-ok".into(),
                cron: "*/5 * * * *".into(),
                overlap: ScheduleOverlap::Skip,
                catchup: ScheduleCatchup::Skip,
                project: Some("proj-other".into()),
            },
            "proj-other",
            None,
        )
        .unwrap();
    assert_eq!(
        reassigned.last_fired_ms, None,
        "reassigned schedule must reset last_fired_ms for the new project"
    );
    let stale_claim = disp
        .schedules()
        .claim_slot_fenced(
            "atomic-cron",
            1_750_000_060_000,
            Some("proj-other"),
            Some(1),
        )
        .unwrap();
    assert!(
        stale_claim.is_none(),
        "stale generation claim must be refused cleanly after project reassignment"
    );

    // 10. Multi-pod draft read refuses unverified PR-body fallback when tracked git commit is
    //     absent, and interrupted `pending_head_sha` draft push recovers cleanly on retry save.
    let draft_first = "version: 1\ndescription: Draft first\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"echo draft-first\"\n";
    let draft_second = "version: 1\ndescription: Draft second\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  step:\n    kind: command\n    script: \"echo draft-second\"\n";
    let save1 = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(610),
                "workflow.save",
                json!({
                    "name": "draft-recover",
                    "place": { "kind": "project" },
                    "source": draft_first,
                    "expected": { "kind": "absent" }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert!(save1.error.is_none(), "save1 failed: {:?}", save1.error);
    let rev1 = save1.result.unwrap()["revision"]
        .as_str()
        .unwrap()
        .to_string();

    // Simulate a missing tracked git commit SHA while PR body contains valid YAML -> MUST fail closed!
    let mut missing_sha_row = engine
        .store_arc()
        .get_workflow_draft_pr("default", "draft-recover")
        .unwrap()
        .unwrap();
    let real_draft_sha = missing_sha_row.head_sha.clone();
    missing_sha_row.head_sha = "1111111111111111111111111111111111111111".into();
    assert!(engine
        .store_arc()
        .cas_upsert_workflow_draft_pr(&missing_sha_row, Some(&rev1))
        .unwrap());
    let missing_get = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(611),
                "workflow.get",
                json!({ "name": "draft-recover" }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    let missing_err = missing_get
        .error
        .expect("missing tracked git commit must refuse unverified PR-body fallback")
        .data;
    assert_eq!(missing_err.code, ErrorCode::Unavailable);
    assert_eq!(missing_err.rule.as_deref(), Some("stale_workflow_draft"));

    // Restore real head_sha, then simulate an interrupted save where remote branch already moved
    // to `pending_head_sha` while persisted `head_sha` stayed at `base_sha`: next save MUST
    // recover cleanly instead of wedging with `stale_revision`!
    let mut pending_row = missing_sha_row;
    pending_row.head_sha = base_sha.clone();
    pending_row.pending_head_sha = real_draft_sha;
    assert!(engine
        .store_arc()
        .cas_upsert_workflow_draft_pr(&pending_row, Some(&rev1))
        .unwrap());
    let save2 = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(612),
                "workflow.save",
                json!({
                    "name": "draft-recover",
                    "place": { "kind": "project" },
                    "source": draft_second,
                    "expected": { "kind": "revision", "sha256": rev1 }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert!(
        save2.error.is_none(),
        "draft save must recover when remote tip matches pending_head_sha: {:?}",
        save2.error
    );
    let recovered_row = engine
        .store_arc()
        .get_workflow_draft_pr("default", "draft-recover")
        .unwrap()
        .unwrap();
    assert!(
        recovered_row.pending_head_sha.is_empty(),
        "successful recovery save must clear pending_head_sha"
    );
    let remote_draft_tip = String::from_utf8(
        std::process::Command::new("git")
            .args([
                "--git-dir",
                remote_bare.to_str().unwrap(),
                "rev-parse",
                &format!("refs/heads/{}", recovered_row.branch_name),
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(
        remote_draft_tip, recovered_row.head_sha,
        "remote bare repository must hold the exact recovered draft commit SHA"
    );
    // Negative control: when the remote branch tip matches neither head_sha nor pending_head_sha,
    // workflow.save refuses with Conflict(stale_revision).
    let rev2 = recovered_row.revision.clone();
    let mut diverged_row = recovered_row.clone();
    diverged_row.head_sha = base_sha.clone();
    diverged_row.pending_head_sha = "2222222222222222222222222222222222222222".into();
    assert!(engine
        .store_arc()
        .cas_upsert_workflow_draft_pr(&diverged_row, Some(&rev2))
        .unwrap());
    let diverged_save = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(613),
                "workflow.save",
                json!({
                    "name": "draft-recover",
                    "place": { "kind": "project" },
                    "source": draft_first,
                    "expected": { "kind": "revision", "sha256": rev2 }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    let diverged_err = diverged_save
        .error
        .expect("diverged remote draft tip must fail with stale_revision")
        .data;
    assert_eq!(diverged_err.code, ErrorCode::Conflict);
    assert_eq!(diverged_err.rule.as_deref(), Some("stale_revision"));
}

#[tokio::test]
async fn merge_queue_provenance_incidents_schedules_and_atomic_worker_limits_contract() {
    use yunta_forge::port::{PullRequestSpec, PullRequestState};
    use yunta_protocol::methods::IngestionSubmitParams;

    let tmp = TempDir::new().unwrap();
    let remote_bare = tmp.path().join("origin.git");
    assert!(std::process::Command::new("git")
        .args(["init", "--bare", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();

    let simple_wf = r#"version: 1
description: Simple finishing workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    script: "echo ok"
"#;
    let gated_wf = r#"version: 1
description: Gated workflow
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
"#;
    init_git_repo(
        &project,
        "version: 1\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 0\nlimits:\n  max_concurrent_runs_per_repo: 4\n",
        &[("wf-ok", simple_wf), ("wf-gate", gated_wf)],
    );
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["remote", "add", "origin", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap()
        .success());
    let base_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "0.1.0".into()).unwrap(),
    );
    let admin = AuthContext::local_admin("admin".into());
    let remote_admin = AuthContext::remote_principal("admin-remote".into(), Role::Admin, None);

    // 1. Enqueue fails closed on forge transport error, binds parent run to its PR,
    //    refuses re-enqueue of Merged items, and evicts post-enqueue base retargeting.
    let run_a = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_a = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/pr-a".into(),
                base_branch: "main".into(),
                title: "PR A".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/pr-a"])
        .status()
        .unwrap()
        .success());
    forge.fail_next_get_pr_with_transport(pr_a.number, "transient forge outage");
    let transport_err = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_a.id.clone(),
            pr_number: pr_a.number,
            branch_name: "feat/pr-a".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(transport_err.code, ErrorCode::Unavailable);

    let item_a = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_a.id.clone(),
            pr_number: pr_a.number,
            branch_name: "feat/pr-a".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();

    // Parent run_a is bound to pr_a; trying to enqueue pr_b with run_a must fail closed.
    let pr_b = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/pr-b".into(),
                base_branch: "main".into(),
                title: "PR B".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let parent_mismatch = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_a.id.clone(),
            pr_number: pr_b.number,
            branch_name: "feat/pr-b".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(parent_mismatch.code, ErrorCode::Refused);
    assert_eq!(parent_mismatch.rule.as_deref(), Some("parent_pr_mismatch"));

    // Ambiguous transport error after server-side merge leaves item_a in Rejudging (no rollback),
    // and the next daemon tick_merge_queue_once recovers Merged with authoritative merge_commit_sha.
    forge.fail_next_merge_after_commit_with_transport(pr_a.number, "connection reset after merge");
    let ambig_err = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap_err();
    assert_eq!(ambig_err.code, ErrorCode::Unavailable);
    assert_eq!(ambig_err.rule.as_deref(), Some("forge_merge_ambiguous"));
    let stranded_a = engine
        .store_arc()
        .get_merge_queue_item(&item_a.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(stranded_a.state, MergeQueueItemState::Rejudging);
    let custom_merge_sha = "merge-commit-squash-aaaa1111222233334444";
    forge
        .set_merge_commit_sha(pr_a.number, Some(custom_merge_sha.into()))
        .unwrap();

    // Daemon tick_merge_queue_once must pick up a project whose sole active item is Rejudging!
    let tick_res = disp.tick_merge_queue_once().await;
    assert!(tick_res.is_none());
    let recovered_a = engine
        .store_arc()
        .get_merge_queue_item(&item_a.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_a.state, MergeQueueItemState::Merged);
    assert_eq!(recovered_a.merge_sha.as_deref(), Some(custom_merge_sha));
    let tracked_a = engine
        .store_arc()
        .list_tracked_prs(Some("default"))
        .unwrap()
        .into_iter()
        .find(|t| t.pr_number == pr_a.number)
        .expect("tracked PR recorded on recovery");
    assert_eq!(tracked_a.merge_sha.as_deref(), Some(custom_merge_sha));

    // Re-enqueueing a Merged item must fail with Conflict(merge_queue_invalid_state) even if
    // live PR lookup is bypassed or fails.
    forge
        .set_state(pr_a.number, PullRequestState::Open)
        .unwrap();
    let reenqueue_merged = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_a.id.clone(),
            pr_number: pr_a.number,
            branch_name: "feat/pr-a".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(reenqueue_merged.code, ErrorCode::Conflict);
    assert_eq!(
        reenqueue_merged.rule.as_deref(),
        Some("merge_queue_invalid_state")
    );

    // Post-enqueue PR base retargeting must be evicted before sync/merge.
    let run_retarget = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_retarget = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/retarget".into(),
                base_branch: "main".into(),
                title: "Retargeted PR".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let retarget_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_retarget.id.clone(),
            pr_number: pr_retarget.number,
            branch_name: "feat/retarget".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    forge
        .set_base_branch(pr_retarget.number, "release/prod")
        .unwrap();
    let retarget_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("retargeted PR must be evicted");
    assert_eq!(retarget_res.item_id, retarget_item.item_id);
    assert_eq!(retarget_res.state, MergeQueueItemState::Evicted);

    // Stranded Rejudging item whose external merge has a diverged head_sha must be evicted
    // rather than marked Merged against the stale receipt.
    let run_div = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_div = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/diverged-merge".into(),
                base_branch: "main".into(),
                title: "Diverged external merge".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let mut div_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_div.id.clone(),
            pr_number: pr_div.number,
            branch_name: "feat/diverged-merge".into(),
            target_branch: "main".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    div_item.state = MergeQueueItemState::Rejudging;
    div_item.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&div_item)
        .unwrap();
    forge
        .update_pull_request(
            pr_div.number,
            None,
            None,
            Some("external-unreviewed-head-sha"),
        )
        .unwrap();
    forge
        .set_state(pr_div.number, PullRequestState::Merged)
        .unwrap();
    let _ = disp.tick_merge_queue_once().await;
    let after_div = engine
        .store_arc()
        .get_merge_queue_item(&div_item.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        after_div.state,
        MergeQueueItemState::Evicted,
        "diverged external merge must be evicted instead of certified under stale receipt"
    );

    // 2. Target branch committed guards apply during rejudgment even when local checkout main has none.
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "-b", "release/strict"])
        .status()
        .unwrap()
        .success());
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  strict-guard:\n    cmd: \"test -f must_exist_on_strict\"\nguards:\n  - strict-guard\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 0\n",
    )
    .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", ".yunta/config.yaml"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "require strict guard on release/strict",
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "release/strict"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "main"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/target-strict"])
        .status()
        .unwrap()
        .success());
    let run_strict = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_strict = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/target-strict".into(),
                base_branch: "release/strict".into(),
                title: "Target branch guard check".into(),
                body: "test".into(),
                draft: false,
            },
            &base_sha,
        )
        .unwrap();
    let strict_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_strict.id.clone(),
            pr_number: pr_strict.number,
            branch_name: "feat/target-strict".into(),
            target_branch: "release/strict".into(),
            pr_head_sha: base_sha.clone(),
        })
        .unwrap();
    let strict_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled target-branch strict guard item");
    assert_eq!(strict_res.item_id, strict_item.item_id);
    assert_eq!(
        strict_res.state,
        MergeQueueItemState::Evicted,
        "target branch committed guard must execute and fail closed even when local checkout main has no guard"
    );
    let strict_events = engine
        .store_arc()
        .list_merge_queue_events(&strict_item.item_id)
        .unwrap();
    assert!(
        strict_events.iter().any(|ev| {
            ev.detail.contains("strict_check")
                || ev.detail.contains("guard:")
                || ev.detail.contains("rejudgment")
        }),
        "target-branch strict guard eviction must record guard failure detail: {strict_events:?}"
    );
    // Positive control: a PR branch that satisfies `release/strict`'s committed guard passes
    // rejudgment and merges cleanly.
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "checkout",
            "-b",
            "feat/target-strict-pass",
            "release/strict"
        ])
        .status()
        .unwrap()
        .success());
    std::fs::write(project.join("must_exist_on_strict"), "present\n").unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "must_exist_on_strict"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "satisfy strict guard",
        ])
        .status()
        .unwrap()
        .success());
    let strict_pass_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "feat/target-strict-pass"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "main"])
        .status()
        .unwrap()
        .success());
    let run_strict_pass = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_strict_pass = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/target-strict-pass".into(),
                base_branch: "release/strict".into(),
                title: "Target branch guard pass".into(),
                body: "test".into(),
                draft: false,
            },
            &strict_pass_sha,
        )
        .unwrap();
    let strict_pass_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_strict_pass.id.clone(),
            pr_number: pr_strict_pass.number,
            branch_name: "feat/target-strict-pass".into(),
            target_branch: "release/strict".into(),
            pr_head_sha: strict_pass_sha.clone(),
        })
        .unwrap();
    let strict_pass_res = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("reconciled passing target-branch guard item");
    assert_eq!(strict_pass_res.item_id, strict_pass_item.item_id);
    assert_eq!(
        strict_pass_res.state,
        MergeQueueItemState::Merged,
        "PR branch satisfying target branch committed guard must merge cleanly"
    );

    // 3. Project/person pack publisher allowlist enforced independently of packs_require_signature,
    //    and deleting an unsigned pack cannot let a historical run bypass packs_require_signature on resume.
    let rogue_dir = project.join(".yunta/packs/rogue");
    std::fs::create_dir_all(rogue_dir.join("workflows")).unwrap();
    std::fs::write(
        rogue_dir.join("pack.yaml"),
        "name: rogue\npublisher: evil\nversion: 1.0.0\ndescription: Rogue pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/gate.yaml\n",
    )
    .unwrap();
    std::fs::write(rogue_dir.join("workflows/gate.yaml"), gated_wf).unwrap();
    std::fs::write(
        project.join(".yunta/workflows/call-rogue.yaml"),
        "version: 1\ndescription: Calls rogue pack\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  c:\n    kind: call\n    workflow: evil/gate\n",
    )
    .unwrap();
    // Start a waiting run before org policy is tightened.
    let rogue_run = engine
        .start_run(
            &RunRequest {
                workflow: "evil/gate".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert_eq!(rogue_run.status, RunStatus::Waiting);

    // Publisher allowlist alone (packs_require_signature = false) must block project pack direct & call:.
    engine.set_active_policy(Some(OrgPolicy {
        packs_require_signature: false,
        packs_publishers_allow: vec!["yunta".into()],
        ..Default::default()
    }));
    let direct_pub_err = engine
        .start_run(
            &RunRequest {
                workflow: "evil/gate".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap_err();
    assert_eq!(direct_pub_err.code, ErrorCode::Forbidden);
    assert_eq!(
        direct_pub_err.rule.as_deref(),
        Some("packs_publisher_denied")
    );
    let call_pub_err = engine
        .start_run(
            &RunRequest {
                workflow: "call-rogue".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap_err();
    assert_eq!(call_pub_err.code, ErrorCode::Forbidden);
    assert_eq!(call_pub_err.rule.as_deref(), Some("packs_publisher_denied"));

    // Deleting the unsigned pack on disk must NOT let `rogue_run` resume under packs_require_signature=true!
    std::fs::remove_dir_all(&rogue_dir).unwrap();
    std::fs::remove_file(project.join(".yunta/workflows/call-rogue.yaml")).unwrap();
    engine.set_active_policy(Some(OrgPolicy {
        packs_require_signature: true,
        ..Default::default()
    }));
    let resume_deleted_pack_err = engine
        .resume_run(
            &RunResumeParams {
                run_id: rogue_run.id.clone(),
                grant: None,
                agent_profile_override: None,
                model: None,
            },
            Actor::engine(),
        )
        .await
        .unwrap_err();
    assert_eq!(resume_deleted_pack_err.code, ErrorCode::Forbidden);
    engine.set_active_policy(None);

    // 4. Orphaned run `workflow.graph` with deleted workflow blob returns NotFound (never default repo).
    let orphan_repo = tmp.path().join("orphan-graph-repo");
    init_git_repo(&orphan_repo, "version: 1\n", &[("wf-ok", simple_wf)]);
    let add_orph = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(701),
                "project.add",
                json!({ "name": "proj-orphan-graph", "path": orphan_repo.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(add_orph.error.is_none());
    let orph_run = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(702),
                "run.start",
                json!({ "workflow": "wf-ok", "project": "proj-orphan-graph" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let orph_run_id = RunId::parse(orph_run["id"].as_str().unwrap()).unwrap();
    let orph_wf_digest = engine
        .events_for_run(&orph_run_id)
        .unwrap()
        .into_iter()
        .find_map(|ev| match ev.body {
            EventBody::RunCreated {
                workflow_digest, ..
            } => Some(workflow_digest),
            _ => None,
        })
        .unwrap();
    let orph_hex = orph_wf_digest.as_str().strip_prefix("sha256:").unwrap();
    let orph_blob_path = data.join("objects").join(&orph_hex[..2]).join(orph_hex);
    let orph_blob_backup = std::fs::read(&orph_blob_path).unwrap();
    let rem_orph = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(703),
                "project.remove",
                json!({ "name": "proj-orphan-graph" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(rem_orph.error.is_none());
    std::fs::remove_file(&orph_blob_path).unwrap();
    // Clear the shared in-memory workflow cache so `workflow.graph` must resolve from durable
    // storage rather than falling back to the default repository's `wf-ok`.
    engine.set_active_policy(None);
    let graph_orph = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(704),
                "workflow.graph",
                json!({ "run_id": orph_run_id.as_str() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        graph_orph
            .error
            .expect("orphaned run missing workflow blob must return NotFound")
            .data
            .code,
        ErrorCode::NotFound
    );
    std::fs::write(&orph_blob_path, &orph_blob_backup).unwrap();

    // 5. Incident deduplication is isolated per project: two projects submitting the same
    //    fingerprint create independent runs, while a repeat submission to the same project deduplicates.
    let repo_b = tmp.path().join("repo-b");
    init_git_repo(
        &repo_b,
        "version: 1\nlimits:\n  max_concurrent_runs_per_repo: 1\n",
        &[("wf-ok", simple_wf), ("wf-gate", gated_wf)],
    );
    let add_b = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(705),
                "project.add",
                json!({ "name": "proj-b", "path": repo_b.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(add_b.error.is_none());

    let env_default = yunta_domain::ingestion::WorkItemEnvelope {
        source: "tracker".parse().unwrap(),
        external_id: "evt-shared-fp-1".into(),
        fingerprint: "shared-fp-cross-tenant".into(),
        idempotency_key: "idem-shared-fp-default".into(),
        target: yunta_domain::ingestion::WorkItemTarget {
            workspace: None,
            work_item: None,
            project_id: "default".into(),
            workflow: "wf-gate".into(),
            priority: yunta_domain::ingestion::WorkItemPriority::Normal,
        },
        trigger_actor: yunta_domain::ingestion::WorkItemTriggerActor::default(),
        content_trust: yunta_domain::ingestion::ContentTrust::Internal,
        payload: yunta_domain::ingestion::WorkItemPayload {
            title: "Shared alert default".into(),
            body_markdown: "details".into(),
            ..Default::default()
        },
        asked: None,
        before: None,
    };
    let mut env_b = env_default.clone();
    env_b.external_id = "evt-shared-fp-2".into();
    env_b.idempotency_key = "idem-shared-fp-proj-b".into();
    env_b.target.project_id = "proj-b".into();

    let ing_default_1 = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(706),
                "ingestion.submit",
                json!(IngestionSubmitParams {
                    envelope: env_default.clone(),
                    cooldown_ms: None,
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let ing_default_1 = &ing_default_1["runs"][0];
    assert_eq!(ing_default_1["started"], json!(true));

    let ing_b_1 = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(707),
                "ingestion.submit",
                json!(IngestionSubmitParams {
                    envelope: env_b.clone(),
                    cooldown_ms: None,
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let ing_b_1 = &ing_b_1["runs"][0];
    assert_eq!(
        ing_b_1["started"],
        json!(true),
        "distinct project with identical incident fingerprint must NOT be suppressed by another project"
    );
    assert_ne!(ing_default_1["run_id"], ing_b_1["run_id"]);

    let mut env_b_dup = env_b.clone();
    env_b_dup.idempotency_key = "idem-shared-fp-proj-b-dup".into();
    let ing_b_dup = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(708),
                "ingestion.submit",
                json!(IngestionSubmitParams {
                    envelope: env_b_dup,
                    cooldown_ms: None,
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let ing_b_dup = &ing_b_dup["runs"][0];
    assert_eq!(ing_b_dup["started"], json!(false));
    assert_eq!(ing_b_dup["run_id"], ing_b_1["run_id"]);

    // 6. Schedule project mismatch enforcement, reserved internal idempotency key rejection,
    //    and crash-recoverable deferred schedule reservation pruning without duplicate runs.
    let set_sched = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(709),
                "schedule.set",
                json!(ScheduleSetParams {
                    name: "scoped-proj-b-cron".into(),
                    workflow: "wf-ok".into(),
                    cron: "0 0 1 1 *".into(),
                    overlap: ScheduleOverlap::Queue,
                    catchup: ScheduleCatchup::Skip,
                    project: Some("proj-b".into()),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(set_sched.error.is_none());
    let wrong_fire = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(710),
                "schedule.fire",
                json!({ "name": "scoped-proj-b-cron", "project": "default" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        wrong_fire.error.as_ref().unwrap().data.code,
        ErrorCode::Conflict
    );
    assert_eq!(
        wrong_fire.error.as_ref().unwrap().data.rule.as_deref(),
        Some("schedule_project_mismatch")
    );
    let wrong_remove = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(711),
                "schedule.remove",
                json!({ "name": "scoped-proj-b-cron", "project": "default" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        wrong_remove.error.as_ref().unwrap().data.code,
        ErrorCode::Conflict
    );
    assert_eq!(
        wrong_remove.error.as_ref().unwrap().data.rule.as_deref(),
        Some("schedule_project_mismatch")
    );

    // External caller attempting to supply the internal schedule idempotency prefix fails Invalid.
    let bad_idem = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(712),
                "run.start",
                json!({
                    "workflow": "wf-ok",
                    "idempotency_key": "__yunta_internal:schedule:spoof:g1@123"
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        bad_idem.error.as_ref().unwrap().data.code,
        ErrorCode::Invalid
    );
    assert_eq!(
        bad_idem.error.as_ref().unwrap().data.rule.as_deref(),
        Some("reserved_idempotency_key")
    );

    // Crash recovery for deferred schedule slot: if reserved_run_id already exists in runs,
    // tick_schedules_at prunes the slot without creating a duplicate run.
    let existing_sched_run_val = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(7121),
                "run.start",
                json!({ "workflow": "wf-ok", "project": "proj-b" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let existing_sched_run_id = existing_sched_run_val["id"].as_str().unwrap().to_string();
    let runs_before_tick = engine.list_runs().unwrap().len();
    let fire_slot_ms = FIXED_NOW_MS - 60_000;
    assert!(disp
        .schedules()
        .enqueue_slot(
            "scoped-proj-b-cron",
            "proj-b",
            1,
            fire_slot_ms,
            fire_slot_ms
        )
        .unwrap());
    let reserved_id = disp
        .schedules()
        .reserve_firing_run("scoped-proj-b-cron", fire_slot_ms, &existing_sched_run_id)
        .unwrap();
    assert_eq!(reserved_id, existing_sched_run_id);
    assert_eq!(
        disp.schedules()
            .list_queued_slots()
            .unwrap()
            .iter()
            .filter(|s| s.schedule_name == "scoped-proj-b-cron")
            .count(),
        1
    );
    let _ = disp.tick_schedules_at(FIXED_NOW_MS).await;
    assert_eq!(
        disp.schedules()
            .list_queued_slots()
            .unwrap()
            .iter()
            .filter(|s| s.schedule_name == "scoped-proj-b-cron")
            .count(),
        0,
        "already-created reserved deferred schedule run must be pruned cleanly without duplicate creation"
    );
    assert_eq!(engine.list_runs().unwrap().len(), runs_before_tick);

    // 7. Per-project `max_concurrent_runs_per_repo: 1` on `proj-c` (while default allows 4)
    //    is enforced atomically by `worker.claim` without dequeuing or stranding the second run.
    let worker_id = "01JABCDEFGHJKMNPQRSTVWXY99";
    let reg_w = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(713),
                "worker.register",
                json!(WorkerRegisterParams {
                    worker_id: worker_id.into(),
                    capabilities: yunta_domain::cluster::WorkerCapabilities {
                        pool: "default".into(),
                        os: "linux".into(),
                        arch: "x86_64".into(),
                        max_slots: 4,
                        has_env_runtime: false,
                    },
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        reg_w.error.is_none(),
        "worker.register failed: {:?}",
        reg_w.error
    );
    let repo_c = tmp.path().join("repo-c");
    init_git_repo(
        &repo_c,
        "version: 1\nlimits:\n  max_concurrent_runs_per_repo: 1\n",
        &[("wf-gate", gated_wf)],
    );
    let add_c = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(714),
                "project.add",
                json!({ "name": "proj-c", "path": repo_c.display().to_string() }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(add_c.error.is_none());
    let q_run_1_val = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(7141),
                "run.start",
                json!({ "workflow": "wf-gate", "project": "proj-c" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let q_run_2_val = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(7142),
                "run.start",
                json!({ "workflow": "wf-gate", "project": "proj-c" }),
            ),
            Surface::Cli,
            &admin,
        )
        .await
        .result
        .unwrap();
    let q_run_1 = RunId::parse(q_run_1_val["id"].as_str().unwrap()).unwrap();
    let q_run_2 = RunId::parse(q_run_2_val["id"].as_str().unwrap()).unwrap();
    for rid in [&q_run_1, &q_run_2] {
        engine
            .worker_enqueue_run(
                rid,
                "proj-c",
                "default",
                yunta_domain::cluster::QueuePriority::Normal,
                false,
                Some(yunta_domain::cluster::WorkerWorkSpec {
                    command: "true".into(),
                    repeatable: true,
                    has_network_or_secrets: false,
                    warm_paths: Vec::new(),
                    timeout_secs: Some(30),
                    max_checkpoint_bytes: None,
                }),
            )
            .unwrap();
    }
    // First claim acquires q_run_1 cleanly (1 active lease == proj-c limit 1).
    let claim_first = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(715),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: Some(q_run_1.clone()),
                    pool: Some("default".into()),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        claim_first.error.is_none(),
        "first claim under limit=1 must succeed: {:?}",
        claim_first.error
    );
    let lease_1_epoch = claim_first.result.unwrap()["lease_epoch"].as_u64().unwrap();

    // Second explicit claim on proj-c must fail with Refused while leaving q_run_2 in worker_queue.
    let claim_blocked = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(716),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: Some(q_run_2.clone()),
                    pool: Some("default".into()),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        claim_blocked.error.as_ref().unwrap().data.code,
        ErrorCode::Refused,
        "per-project max_concurrent_runs_per_repo=1 must be enforced on explicit worker.claim"
    );
    // Implicit claim must also skip proj-c (returns NotFound when no eligible queued run exists)
    // without removing q_run_2 from worker_queue.
    let implicit_blocked = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(717),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: None,
                    pool: Some("default".into()),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        implicit_blocked
            .error
            .as_ref()
            .expect("over-limit project runs must not be claimed implicitly")
            .data
            .code,
        ErrorCode::NotFound
    );
    assert!(
        engine
            .store_arc()
            .list_worker_queue(None)
            .unwrap()
            .iter()
            .any(|q| q.run_id == q_run_2.as_str()),
        "skipped queued run must remain intact in worker_queue rather than being stranded"
    );

    // Positive control: releasing q_run_1 drops proj-c active count to 0 so q_run_2 is claimed next!
    let rel_1 = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(7171),
                "worker.release",
                json!(WorkerReleaseParams {
                    run_id: q_run_1.clone(),
                    worker_id: worker_id.into(),
                    lease_epoch: lease_1_epoch,
                    reason: "done".into(),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(rel_1.error.is_none());
    let claim_second = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(7172),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: None,
                    pool: Some("default".into()),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert!(
        claim_second.error.is_none(),
        "releasing first lease must immediately allow claiming q_run_2: {:?}",
        claim_second.error
    );
    assert_eq!(
        claim_second.result.unwrap()["run_id"].as_str(),
        Some(q_run_2.as_str())
    );

    // 8. Existing tracked workflow draft refuses Git-less publication (`git_unavailable`) instead
    //    of silently dropping `head_sha`!
    let draft_save = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(718),
                "workflow.save",
                json!({
                    "name": "draft-git-loss",
                    "place": { "kind": "project" },
                    "source": simple_wf,
                    "expected": { "kind": "absent" }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    assert!(draft_save.error.is_none());
    let draft_rev = draft_save.result.unwrap()["revision"]
        .as_str()
        .unwrap()
        .to_string();
    let before_git_loss = engine
        .store_arc()
        .get_workflow_draft_pr("default", "draft-git-loss")
        .unwrap()
        .unwrap();
    assert!(!before_git_loss.head_sha.is_empty());

    // Temporarily move `.git` away to simulate a pod without Git metadata.
    let git_dir = project.join(".git");
    let git_backup = tmp.path().join("dot-git-backup");
    std::fs::rename(&git_dir, &git_backup).unwrap();
    let gitless_save = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(719),
                "workflow.save",
                json!({
                    "name": "draft-git-loss",
                    "place": { "kind": "project" },
                    "source": gated_wf,
                    "expected": { "kind": "revision", "sha256": draft_rev }
                }),
            ),
            Surface::Web,
            &remote_admin,
        )
        .await;
    std::fs::rename(&git_backup, &git_dir).unwrap();
    let gitless_err = gitless_save
        .error
        .expect("already-tracked draft must refuse Git-less publication")
        .data;
    assert_eq!(gitless_err.code, ErrorCode::Unavailable);
    assert_eq!(gitless_err.rule.as_deref(), Some("git_unavailable"));
    let after_git_loss = engine
        .store_arc()
        .get_workflow_draft_pr("default", "draft-git-loss")
        .unwrap()
        .unwrap();
    assert_eq!(
        after_git_loss.head_sha, before_git_loss.head_sha,
        "refused Git-less draft save must preserve persisted head_sha"
    );
}

type ForgeHook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

struct NonSyntheticForge {
    on_lookup: ForgeHook,
    on_sync: ForgeHook,
    inner: InMemoryForge,
    sync_overrides: Mutex<BTreeMap<u64, Result<String, yunta_forge::port::ForgeError>>>,
    merge_overrides: Mutex<BTreeMap<u64, Result<String, yunta_forge::port::ForgeError>>>,
}

impl NonSyntheticForge {
    fn new() -> Self {
        Self {
            inner: InMemoryForge::new(),
            on_lookup: Mutex::default(),
            on_sync: Mutex::default(),
            sync_overrides: Mutex::new(BTreeMap::new()),
            merge_overrides: Mutex::new(BTreeMap::new()),
        }
    }

    fn set_sync_override(
        &self,
        pr_number: u64,
        res: Result<String, yunta_forge::port::ForgeError>,
    ) {
        self.sync_overrides.lock().unwrap().insert(pr_number, res);
    }

    fn set_merge_override(
        &self,
        pr_number: u64,
        res: Result<String, yunta_forge::port::ForgeError>,
    ) {
        self.merge_overrides.lock().unwrap().insert(pr_number, res);
    }
}

impl ForgePort for NonSyntheticForge {
    fn open_pull_request(
        &self,
        spec: &yunta_forge::port::PullRequestSpec,
        head_sha: &str,
    ) -> Result<yunta_forge::port::PullRequestRecord, yunta_forge::port::ForgeError> {
        self.inner.open_pull_request(spec, head_sha)
    }

    fn update_pull_request(
        &self,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        head_sha: Option<&str>,
    ) -> Result<yunta_forge::port::PullRequestRecord, yunta_forge::port::ForgeError> {
        self.inner
            .update_pull_request(number, title, body, head_sha)
    }

    fn get_pull_request(
        &self,
        number: u64,
    ) -> Result<yunta_forge::port::PullRequestRecord, yunta_forge::port::ForgeError> {
        if let Some(hook) = self.on_lookup.lock().unwrap().take() {
            hook();
        }
        self.inner.get_pull_request(number)
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), yunta_forge::port::ForgeError> {
        self.inner.post_comment(number, body)
    }

    fn publish_commit_check(
        &self,
        number: u64,
        spec: &yunta_forge::port::CommitCheckSpec,
    ) -> Result<(), yunta_forge::port::ForgeError> {
        self.inner.publish_commit_check(number, spec)
    }

    fn default_branch(&self) -> Result<String, yunta_forge::port::ForgeError> {
        self.inner.default_branch()
    }

    fn sync_pr_branch(
        &self,
        number: u64,
        _target_branch: &str,
    ) -> Result<String, yunta_forge::port::ForgeError> {
        if let Some(hook) = self.on_sync.lock().unwrap().take() {
            hook();
        }
        if let Some(res) = self.sync_overrides.lock().unwrap().remove(&number) {
            if let Ok(ref sha) = res {
                let _ = self
                    .inner
                    .update_pull_request(number, None, None, Some(sha));
            }
            return res;
        }
        let pr = self.inner.get_pull_request(number)?;
        Ok(pr.head_sha)
    }

    fn merge_pull_request_strict(
        &self,
        number: u64,
        expected_head_sha: &str,
    ) -> Result<String, yunta_forge::port::ForgeError> {
        if let Some(res) = self.merge_overrides.lock().unwrap().remove(&number) {
            return res;
        }
        self.inner
            .merge_pull_request_strict(number, expected_head_sha)
    }

    fn uses_synthetic_sync_shas(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn merge_queue_remote_repair_policy_schedules_and_worker_claim_hardening_contract() {
    use yunta_domain::cluster::{QueuePriority, WorkerCapabilities, WorkerWorkSpec};
    use yunta_domain::document::RejudgmentReceipt;
    use yunta_domain::initiative::{
        InitiativeSpec, InitiativeStageSpec, InitiativeStageStatus, StageWaitFor,
        UpstreamNoChangesPolicy,
    };
    use yunta_domain::merge_queue::TrackedPrRecord;
    use yunta_forge::port::{ForgeError, PullRequestSpec, PullRequestState};
    use yunta_protocol::methods::{InitiativeDefineParams, InitiativeIdParams, PolicySaveParams};
    use yunta_server::schedules::AdmittedScheduleSlot;
    use yunta_store::traits::{EventStore as _, WorkerQueueRow};

    /// Deterministic lease heartbeat timeout in milliseconds for stale worker reaping checks.
    const TEST_LEASE_TIMEOUT_MS: i64 = 30_000;
    /// Deterministic slot timestamp aligned to a clean UTC minute boundary.
    const TEST_SCHEDULE_SLOT_MS: i64 = 1_765_000_020_000;
    /// One minute in milliseconds for advancing schedule slots.
    const ONE_MINUTE_MS: i64 = 60_000;

    let tmp = TempDir::new().unwrap();
    let remote_bare = tmp.path().join("origin.git");
    assert!(std::process::Command::new("git")
        .args(["init", "--bare", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();

    let simple_wf = r#"version: 1
description: Simple finishing workflow
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    script: "echo ok"
"#;
    let gated_wf = r#"version: 1
description: Gated workflow
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
"#;
    let repair_wf = r#"version: 1
description: Remote-aware merge repair workflow
defaults:
  on_failure: { "*": ask }
nodes:
  fix:
    kind: command
    permissions: edit
    scope: tree
    script: |
      test -f remote_keep_me.txt
      echo repaired >> repair_marker.txt
"#;
    let deliver_wf = r#"version: 1
description: Simple delivering workflow
defaults:
  on_failure: { "*": ask }
nodes:
  deliver:
    kind: command
    permissions: edit
    scope: tree
    script: "echo delivered >> stage_delivered.txt"
"#;

    init_git_repo(
        &project,
        "version: 1\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 2\nlimits:\n  max_concurrent_runs_per_repo: 4\n",
        &[
            ("wf-ok", simple_wf),
            ("wf-gate", gated_wf),
            ("merge-repair", repair_wf),
            ("wf-deliver", deliver_wf),
        ],
    );
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["remote", "add", "origin", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap()
        .success());

    // Create a second clone so PR commits exist ONLY on `origin.git`, never in daemon's local `.git`.
    let other_clone = tmp.path().join("other-clone");
    assert!(std::process::Command::new("git")
        .args([
            "clone",
            remote_bare.to_str().unwrap(),
            other_clone.to_str().unwrap(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args(["checkout", "-b", "feat/remote-pr"])
        .status()
        .unwrap()
        .success());
    std::fs::write(other_clone.join("remote_keep_me.txt"), "author work\n").unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args(["add", "remote_keep_me.txt"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args([
            "-c",
            "user.name=Author",
            "-c",
            "user.email=author@local",
            "commit",
            "-m",
            "remote author commit",
        ])
        .status()
        .unwrap()
        .success());
    let remote_pr_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&other_clone)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args(["push", "-u", "origin", "feat/remote-pr"])
        .status()
        .unwrap()
        .success());

    // Advance `main` on local + origin so `feat/remote-pr` does NOT incorporate `main`.
    std::fs::write(project.join("main_ahead.txt"), "newer main\n").unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "main_ahead.txt"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Main",
            "-c",
            "user.email=main@local",
            "commit",
            "-m",
            "advance main",
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "origin", "main"])
        .status()
        .unwrap()
        .success());
    let main_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&project)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    // Confirm `remote_pr_sha` is strictly absent from daemon's local `.git`.
    assert!(
        !std::process::Command::new("git")
            .current_dir(&project)
            .args(["cat-file", "-e", &format!("{remote_pr_sha}^{{commit}}")])
            .status()
            .unwrap()
            .success(),
        "precondition: remote_pr_sha must not exist in daemon local repository yet"
    );

    let forge = Arc::new(NonSyntheticForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "0.1.0".into()).unwrap(),
    );
    let admin = AuthContext::local_admin("admin".into());

    // A1. On a non-synthetic forge, a PR head that does NOT incorporate `target_branch` tip
    //     MUST fail rejudgment ancestry verification (never merging an unsynchronized tree).
    let run_behind = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_behind = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/remote-pr".into(),
                base_branch: "main".into(),
                title: "Behind main PR".into(),
                body: "test".into(),
                draft: false,
            },
            &remote_pr_sha,
        )
        .unwrap();
    let behind_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_behind.id.clone(),
            pr_number: pr_behind.number,
            branch_name: "feat/remote-pr".into(),
            target_branch: "main".into(),
            pr_head_sha: remote_pr_sha.clone(),
        })
        .unwrap();
    // Lose the revision first during lookup and then during sync. Neither tick
    // can report a completed sync, and the first cannot even call sync.
    for during_sync in [false, true] {
        let owner = Arc::clone(&engine);
        let key = behind_item.item_id.clone();
        let hook = if during_sync {
            &forge.on_sync
        } else {
            &forge.on_lookup
        };
        *hook.lock().unwrap() = Some(Box::new(move || {
            owner.merge_queue_pause(&key).unwrap();
        }));
        forge.set_sync_override(pr_behind.number, Ok(remote_pr_sha.clone()));
        assert!(engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            forge
                .sync_overrides
                .lock()
                .unwrap()
                .contains_key(&pr_behind.number),
            !during_sync
        );
        assert!(!engine
            .store_arc()
            .list_merge_queue_events(&behind_item.item_id)
            .unwrap()
            .iter()
            .any(|ev| ev.kind == yunta_domain::merge_queue::MergeQueueEventKind::Synced));
        engine.merge_queue_resume(&behind_item.item_id).unwrap();
    }
    // Simulate sync returning the unchanged stale SHA (still behind `main`).
    forge.set_sync_override(pr_behind.number, Ok(remote_pr_sha.clone()));
    let _ = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap();
    let behind_events = engine
        .store_arc()
        .list_merge_queue_events(&behind_item.item_id)
        .unwrap();
    assert!(
        behind_events.iter().any(|e| e.kind
            == yunta_domain::merge_queue::MergeQueueEventKind::Rejudged
            && e.detail.contains("failed")),
        "unsynchronized PR head must fail delivery re-judgment: {behind_events:?}"
    );
    let behind_after = engine
        .store_arc()
        .get_merge_queue_item(&behind_item.item_id)
        .unwrap()
        .unwrap();
    assert_ne!(
        behind_after.state,
        MergeQueueItemState::Merged,
        "unsynchronized PR head must never be merged"
    );
    // Confirm the spawned repair run received the exact target-branch ancestry failure summary.
    let repair_runs = engine.store_arc().list_runs().unwrap();
    let saw_ancestry_failure = repair_runs.iter().any(|summary| {
        engine.events_for_run(&summary.run).ok().is_some_and(|evs| {
            evs.iter().any(|ev| match &ev.body {
                EventBody::RunCreated { inputs, .. } => inputs
                    .get("failure-summary")
                    .is_some_and(|s| s.contains("does not incorporate target branch")),
                _ => false,
            })
        })
    });
    assert!(
        saw_ancestry_failure,
        "target-branch ancestry failure must be the exact cause passed to merge-repair"
    );
    // Clean up item so subsequent scenarios get the head of the queue cleanly.
    if behind_after.state != MergeQueueItemState::Evicted {
        let _ = engine.merge_queue_evict(&yunta_protocol::methods::MergeQueueEvictParams {
            item_id: behind_item.item_id.clone(),
            reason: "cleanup after ancestry check".into(),
        });
    }

    // A2. Remote-only PR head fetch during merge-repair: create a brand-new remote-only branch
    //     on `other-clone`, trigger forge Conflict on sync -> daemon fetches the missing commit
    //     from `origin.git` and bases `merge-repair` on it (proving `remote_keep_me.txt` is
    //     preserved and the pushed repair commit descends from `remote_repair_sha`!).
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args(["checkout", "-b", "feat/remote-repair-keep"])
        .status()
        .unwrap()
        .success());
    std::fs::write(
        other_clone.join("remote_keep_me.txt"),
        "must survive repair\n",
    )
    .unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args(["add", "remote_keep_me.txt"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args([
            "-c",
            "user.name=Author",
            "-c",
            "user.email=author@local",
            "commit",
            "-m",
            "remote-only commit for repair",
        ])
        .status()
        .unwrap()
        .success());
    let remote_repair_sha = String::from_utf8(
        std::process::Command::new("git")
            .current_dir(&other_clone)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert!(std::process::Command::new("git")
        .current_dir(&other_clone)
        .args(["push", "-u", "origin", "feat/remote-repair-keep"])
        .status()
        .unwrap()
        .success());
    assert!(!std::process::Command::new("git")
        .current_dir(&project)
        .args(["cat-file", "-e", &format!("{remote_repair_sha}^{{commit}}"),])
        .status()
        .unwrap()
        .success());

    let run_repair = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_repair = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/remote-repair-keep".into(),
                base_branch: "main".into(),
                title: "Remote-only PR repair".into(),
                body: "test".into(),
                draft: false,
            },
            &remote_repair_sha,
        )
        .unwrap();
    let repair_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_repair.id.clone(),
            pr_number: pr_repair.number,
            branch_name: "feat/remote-repair-keep".into(),
            target_branch: "main".into(),
            pr_head_sha: remote_repair_sha.clone(),
        })
        .unwrap();
    forge.set_sync_override(
        pr_repair.number,
        Err(ForgeError::Conflict("merge conflict against main".into())),
    );
    let repaired = repaired_by_the_next_round(&engine, &repair_item.item_id).await;
    assert_eq!(repaired.repair_count, 1);
    assert_ne!(repaired.pr_head_sha, remote_repair_sha);
    // Verify the remote branch on `origin.git` now descends from `remote_repair_sha` and preserves `remote_keep_me.txt`.
    let remote_repaired_parent = String::from_utf8(
        std::process::Command::new("git")
            .args([
                "--git-dir",
                remote_bare.to_str().unwrap(),
                "rev-parse",
                &format!("{}^", repaired.pr_head_sha),
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(
        remote_repaired_parent, remote_repair_sha,
        "merge-repair must base its worktree on the fetched PR commit, never local main"
    );
    let _ = engine.merge_queue_evict(&yunta_protocol::methods::MergeQueueEvictParams {
        item_id: repair_item.item_id.clone(),
        reason: "cleanup after remote repair check".into(),
    });

    // A3. When the PR's authoritative head SHA is missing even after fetching `origin`,
    //     merge-repair MUST fail closed with Unavailable(`pr_head_commit_unavailable`) and
    //     NEVER overwrite the remote branch with `main`.
    let missing_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string();
    let tip_before_missing = String::from_utf8(
        std::process::Command::new("git")
            .args([
                "--git-dir",
                remote_bare.to_str().unwrap(),
                "rev-parse",
                "refs/heads/feat/remote-pr",
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let run_missing = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_missing = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/remote-pr".into(),
                base_branch: "main".into(),
                title: "Missing commit PR".into(),
                body: "test".into(),
                draft: false,
            },
            &missing_sha,
        )
        .unwrap();
    let missing_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_missing.id.clone(),
            pr_number: pr_missing.number,
            branch_name: "feat/remote-pr".into(),
            target_branch: "main".into(),
            pr_head_sha: missing_sha.clone(),
        })
        .unwrap();
    forge.set_sync_override(
        pr_missing.number,
        Err(ForgeError::Conflict("merge conflict".into())),
    );
    let missing_err = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .expect_err("unavailable PR head commit must fail closed before starting repair");
    assert_eq!(missing_err.code, ErrorCode::Unavailable);
    assert_eq!(
        missing_err.rule.as_deref(),
        Some("pr_head_commit_unavailable")
    );
    let remote_tip_unchanged = String::from_utf8(
        std::process::Command::new("git")
            .args([
                "--git-dir",
                remote_bare.to_str().unwrap(),
                "rev-parse",
                "refs/heads/feat/remote-pr",
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(
        remote_tip_unchanged, tip_before_missing,
        "refused repair must never overwrite the remote PR branch"
    );
    let _ = engine.merge_queue_evict(&yunta_protocol::methods::MergeQueueEvictParams {
        item_id: missing_item.item_id.clone(),
        reason: "cleanup after missing commit check".into(),
    });

    // B1 & B2. Atomic `Rejudging -> Merged` recovery emits `MergeQueueMerged`, persists
    //          `tracked_prs.merge_sha`, AND executes outcome hooks (`clean_pr_streak` incremented
    //          for clean recovered merges and reset to 0 for repaired recovered merges).
    let run_clean_rec = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_clean_rec = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/recovered-clean".into(),
                base_branch: "main".into(),
                title: "Clean recovered merge".into(),
                body: "test".into(),
                draft: false,
            },
            &main_sha,
        )
        .unwrap();
    let clean_rec_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_clean_rec.id.clone(),
            pr_number: pr_clean_rec.number,
            branch_name: "feat/recovered-clean".into(),
            target_branch: "main".into(),
            pr_head_sha: main_sha.clone(),
        })
        .unwrap();
    // Enqueueing a second PR against the same parent run must fail closed atomically.
    let pr_dup_parent = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/dup-parent".into(),
                base_branch: "main".into(),
                title: "Duplicate parent PR".into(),
                body: "test".into(),
                draft: false,
            },
            &main_sha,
        )
        .unwrap();
    let dup_parent_err = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_clean_rec.id.clone(),
            pr_number: pr_dup_parent.number,
            branch_name: "feat/dup-parent".into(),
            target_branch: "main".into(),
            pr_head_sha: main_sha.clone(),
        })
        .unwrap_err();
    assert_eq!(dup_parent_err.code, ErrorCode::Refused);
    assert!(engine
        .store_arc()
        .get_merge_queue_item(&format!("mq-default-pr{}", pr_dup_parent.number))
        .unwrap()
        .is_none());

    let clean_receipt = RejudgmentReceipt {
        parent_receipt: clean_rec_item.parent_receipt.clone(),
        head_sha: main_sha.clone(),
        passed: true,
        created_at: Timestamp::from_millis(FIXED_NOW_MS),
    };
    let clean_receipt_digest = engine
        .blobs()
        .put(
            &serde_json::to_vec(&clean_receipt).unwrap(),
            MAX_TEST_BLOB_BYTES,
        )
        .unwrap();
    let mut clean_rejudging = clean_rec_item.clone();
    clean_rejudging.state = MergeQueueItemState::Rejudging;
    clean_rejudging.rejudgment_receipt = Some(clean_receipt_digest);
    clean_rejudging.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&clean_rejudging)
        .unwrap();
    let streak_before = engine
        .store_arc()
        .get_clean_pr_streak("default", "project/wf-ok")
        .unwrap();
    forge
        .inner
        .set_state(pr_clean_rec.number, PullRequestState::Merged)
        .unwrap();
    let _ = disp.tick_merge_queue_once().await;
    let clean_merged = engine
        .store_arc()
        .get_merge_queue_item(&clean_rec_item.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(clean_merged.state, MergeQueueItemState::Merged);
    assert!(clean_merged.merge_sha.is_some());
    let tracked_clean = engine
        .store_arc()
        .list_tracked_prs(Some("default"))
        .unwrap()
        .into_iter()
        .find(|p| p.pr_number == pr_clean_rec.number)
        .expect("atomic merge finalization must upsert tracked_prs");
    assert_eq!(tracked_clean.merge_sha, clean_merged.merge_sha);
    let pub_events = engine.store_arc().public_events_since(0, 200).unwrap();
    assert!(
        pub_events.iter().any(|row| {
            matches!(
                &row.event,
                yunta_domain::event::PublicEvent::MergeQueueMerged { item_id, .. }
                if item_id == &clean_rec_item.item_id
            )
        }),
        "atomic recovered merge must persist MergeQueueMerged public event"
    );
    let streak_after_clean = engine
        .store_arc()
        .get_clean_pr_streak("default", "project/wf-ok")
        .unwrap();
    assert_eq!(
        streak_after_clean,
        streak_before + 1,
        "recovered clean merge must increment clean_pr_streak via outcome hooks"
    );

    // Repaired recovered merge MUST reset clean_pr_streak back to 0.
    let run_rep_rec = engine
        .start_run(
            &RunRequest {
                workflow: "wf-ok".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr_rep_rec = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/recovered-repaired".into(),
                base_branch: "main".into(),
                title: "Repaired recovered merge".into(),
                body: "test".into(),
                draft: false,
            },
            &main_sha,
        )
        .unwrap();
    let rep_rec_item = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: run_rep_rec.id.clone(),
            pr_number: pr_rep_rec.number,
            branch_name: "feat/recovered-repaired".into(),
            target_branch: "main".into(),
            pr_head_sha: main_sha.clone(),
        })
        .unwrap();
    let rep_receipt = RejudgmentReceipt {
        parent_receipt: rep_rec_item.parent_receipt.clone(),
        head_sha: main_sha.clone(),
        passed: true,
        created_at: Timestamp::from_millis(FIXED_NOW_MS),
    };
    let rep_receipt_digest = engine
        .blobs()
        .put(
            &serde_json::to_vec(&rep_receipt).unwrap(),
            MAX_TEST_BLOB_BYTES,
        )
        .unwrap();
    let mut rep_rejudging = rep_rec_item.clone();
    rep_rejudging.state = MergeQueueItemState::Rejudging;
    rep_rejudging.repair_count = 1;
    rep_rejudging.rejudgment_receipt = Some(rep_receipt_digest);
    rep_rejudging.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&rep_rejudging)
        .unwrap();
    forge
        .inner
        .set_state(pr_rep_rec.number, PullRequestState::Merged)
        .unwrap();
    let _ = disp.tick_merge_queue_once().await;
    assert_eq!(
        engine
            .store_arc()
            .get_clean_pr_streak("default", "project/wf-ok")
            .unwrap(),
        0,
        "recovered repaired merge must reset clean_pr_streak to 0"
    );

    // B3. Queue-managed initiative stage MUST NOT complete while its merge-queue item is still
    //     non-Merged, even if `tracked_prs` carries a `merge_sha`; it completes only after Merged.
    let init_spec = InitiativeSpec {
        id: "init-mq-gate".into(),
        description: "Queue-gated initiative".into(),
        stages: vec![InitiativeStageSpec {
            id: "s1".into(),
            project_id: "default".into(),
            workflow: "wf-deliver".into(),
            operation: None,
            wait_for: StageWaitFor::Merged,
            after: Vec::new(),
            inputs: BTreeMap::new(),
            on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
        }],
    };
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "initiative.define",
        json!(InitiativeDefineParams {
            spec: init_spec,
            workspace: None,
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "initiative.start",
        json!(InitiativeIdParams {
            id: "init-mq-gate".into(),
        }),
    )
    .await;
    let (_, init_view_running) = engine
        .store_arc()
        .get_initiative("init-mq-gate")
        .unwrap()
        .unwrap();
    let stage_run_id = init_view_running.stages[0]
        .run_id
        .clone()
        .expect("initiative stage s1 must spawn a run");
    let stage_run = RunId::parse(&stage_run_id).unwrap();
    until("the run of the stage ending", || {
        engine.get_run(&stage_run).unwrap().status == RunStatus::Finished
    })
    .await;
    let stage_pr = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/init-stage".into(),
                base_branch: "main".into(),
                title: "Initiative stage PR".into(),
                body: "test".into(),
                draft: false,
            },
            &remote_pr_sha,
        )
        .unwrap();
    let stage_mq = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: stage_run,
            pr_number: stage_pr.number,
            branch_name: "feat/init-stage".into(),
            target_branch: "main".into(),
            pr_head_sha: remote_pr_sha.clone(),
        })
        .unwrap();
    // Simulate premature tracked_prs.merge_sha while queue item is still Rejudging.
    let mut stage_rejudging = stage_mq.clone();
    stage_rejudging.state = MergeQueueItemState::Rejudging;
    stage_rejudging.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&stage_rejudging)
        .unwrap();
    engine
        .store_arc()
        .upsert_tracked_pr(&TrackedPrRecord {
            project_id: "default".into(),
            pr_number: stage_pr.number,
            run_id: stage_run_id.clone(),
            branch_name: "feat/init-stage".into(),
            head_sha: remote_pr_sha.clone(),
            merge_sha: Some("premature-sha".into()),
            merged_at_ms: Some(FIXED_NOW_MS + 10),
        })
        .unwrap();
    let advanced_premature = disp.tick_initiatives().await;
    assert_eq!(
        advanced_premature, 0,
        "queue-managed initiative stage must not complete while queue item is still Rejudging"
    );
    let (_, init_still_running) = engine
        .store_arc()
        .get_initiative("init-mq-gate")
        .unwrap()
        .unwrap();
    assert_eq!(
        init_still_running.stages[0].status,
        InitiativeStageStatus::Running
    );
    // Positive control: once queue item reaches terminal Merged, initiative advances cleanly.
    stage_rejudging.state = MergeQueueItemState::Merged;
    stage_rejudging.merge_sha = Some("final-merged-sha".into());
    stage_rejudging.updated_at_ms += 1;
    engine
        .store_arc()
        .upsert_merge_queue_item(&stage_rejudging)
        .unwrap();
    let advanced_final = disp.tick_initiatives().await;
    assert_eq!(advanced_final, 1);
    let (_, init_done) = engine
        .store_arc()
        .get_initiative("init-mq-gate")
        .unwrap()
        .unwrap();
    assert_eq!(init_done.stages[0].status, InitiativeStageStatus::Succeeded);

    // C1. Symlinked personal pack directory is ignored by WorkflowStore and cannot execute.
    #[cfg(unix)]
    {
        let outside_pack = tmp.path().join("outside-evil-pack");
        std::fs::create_dir_all(outside_pack.join("workflows")).unwrap();
        std::fs::write(
            outside_pack.join("pack.yaml"),
            "name: escape\npublisher: yunta\nversion: 1.0.0\ndescription: Outside pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/escape.yaml\n",
        )
        .unwrap();
        std::fs::write(outside_pack.join("workflows/escape.yaml"), simple_wf).unwrap();
        std::fs::create_dir_all(person.join("packs")).unwrap();
        std::os::unix::fs::symlink(&outside_pack, person.join("packs/escape")).unwrap();
        let sym_err = engine
            .start_run(
                &RunRequest {
                    workflow: "yunta/escape".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .expect_err("symlinked personal pack must be ignored and never executed");
        assert_eq!(sym_err.code, ErrorCode::NotFound);
    }

    // C2. Tampering a repo pack's `pack.yaml` publisher after run start is caught by historical
    //     digest verification on BOTH `run.resume` AND `decision.resolve` (leaving the open
    //     decision unconsumed!), and `resume_interrupted_run` enforces org policy too.
    let rogue_dir = project.join("packs/rogue");
    std::fs::create_dir_all(rogue_dir.join("workflows")).unwrap();
    std::fs::write(
        rogue_dir.join("pack.yaml"),
        "name: rogue\npublisher: evil\nversion: 1.0.0\ndescription: Rogue pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/gate.yaml\n",
    )
    .unwrap();
    std::fs::write(rogue_dir.join("workflows/gate.yaml"), gated_wf).unwrap();
    let rogue_waiting = engine
        .start_run(
            &RunRequest {
                workflow: "evil/gate".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert_eq!(rogue_waiting.status, RunStatus::Waiting);
    let rogue_events = engine.events_for_run(&rogue_waiting.id).unwrap();
    let (recorded_pack, recorded_digest) = rogue_events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::RunCreated {
                workflow_pack,
                workflow_pack_digest,
                ..
            } => Some((workflow_pack.clone(), workflow_pack_digest.clone())),
            _ => None,
        })
        .expect("RunCreated must record repo pack provenance");
    assert_eq!(
        recorded_pack.as_deref(),
        Some("repo:rogue"),
        "repo pack workflow must record canonical `repo:rogue` provenance"
    );
    assert!(
        recorded_digest.is_some(),
        "repo pack workflow must record its content digest at run start"
    );
    // Positive control: before tampering, an allowlist matching `evil` permits continuation.
    engine.set_active_policy(Some(OrgPolicy {
        packs_publishers_allow: vec!["evil".into()],
        ..Default::default()
    }));
    engine
        .resume_run(
            &RunResumeParams {
                run_id: rogue_waiting.id.clone(),
                grant: None,
                agent_profile_override: None,
                model: None,
            },
            Actor::engine(),
        )
        .await
        .expect("untampered repo pack matching allowlisted publisher must resume");
    let open_decisions: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(rogue_waiting.id.clone()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(open_decisions.items.len(), 1);
    let gate_decision_id = open_decisions.items[0].id.clone();

    // Tamper `pack.yaml` publisher from `evil` to `yunta` after run started, then enable allowlist.
    std::fs::write(
        rogue_dir.join("pack.yaml"),
        "name: rogue\npublisher: yunta\nversion: 1.0.0\ndescription: Rogue pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/gate.yaml\n",
    )
    .unwrap();
    engine.set_active_policy(Some(OrgPolicy {
        packs_publishers_allow: vec!["yunta".into()],
        ..Default::default()
    }));

    let resolve_tampered = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(810),
                "decision.resolve",
                json!(DecisionResolveParams {
                    run_id: rogue_waiting.id.clone(),
                    decision_id: gate_decision_id.clone(),
                    option: OptionId::parse("go").unwrap(),
                    text: Some("try bypassing tampered pack".into()),
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                    outside_plan: None,
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    let resolve_tampered_err = &resolve_tampered
        .error
        .as_ref()
        .expect("decision.resolve must refuse tampered repo pack")
        .data;
    assert_eq!(resolve_tampered_err.code, ErrorCode::Forbidden);
    assert!(
        resolve_tampered_err
            .to_string()
            .contains("contents changed since run start"),
        "tampered pack refusal must cite historical digest mismatch: {resolve_tampered_err}"
    );
    // Open decision must remain unconsumed after policy refusal!
    let still_open: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(rogue_waiting.id.clone()),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        still_open.items.len(),
        1,
        "refused decision.resolve must not append DecisionResolved or consume open decision"
    );
    let resume_tampered_err = engine
        .resume_run(
            &RunResumeParams {
                run_id: rogue_waiting.id.clone(),
                grant: None,
                agent_profile_override: None,
                model: None,
            },
            Actor::engine(),
        )
        .await
        .expect_err("resume_run must refuse tampered repo pack");
    assert_eq!(resume_tampered_err.code, ErrorCode::Forbidden);
    assert!(
        resume_tampered_err
            .to_string()
            .contains("contents changed since run start"),
        "resume_run refusal must cite historical digest mismatch: {resume_tampered_err}"
    );
    // Simulate a crash leaving `rogue_waiting` in `RunStatus::Running` right after a gate
    // resolution: `resume_interrupted_run` MUST still enforce continuation policy before driving.
    let prior_events = engine.events_for_run(&rogue_waiting.id).unwrap();
    let next_seq = prior_events.last().unwrap().seq.next();
    engine
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: rogue_waiting.id.clone(),
            seq: next_seq,
            at: Timestamp::from_millis(FIXED_NOW_MS + 1),
            actor: Actor::engine(),
            body: EventBody::DecisionResolved {
                decision: gate_decision_id.clone(),
                option: OptionId::parse("go").unwrap(),
                text: None,
                checked_revision: None,
                how: yunta_domain::event::DecisionResolutionHow::Person,
                outside_plan: None,
            },
        })
        .unwrap();
    let interrupted_err = engine
        .resume_interrupted_run(&rogue_waiting.id, Actor::engine())
        .await
        .expect_err("resume_interrupted_run must enforce continuation policy on Running runs");
    assert_eq!(interrupted_err.code, ErrorCode::Forbidden);
    assert!(
        interrupted_err
            .to_string()
            .contains("contents changed since run start"),
        "resume_interrupted_run refusal must cite historical digest mismatch: {interrupted_err}"
    );
    engine.set_active_policy(None);
    std::fs::remove_dir_all(&rogue_dir).unwrap();

    // D. Serialized PolicyManager monotonicity: saving a newer policy advances `issued_at_ms`
    //    monotonically and `reload_from_store_and_apply` refuses to regress to an older persisted
    //    bundle.
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                packs_require_signature: false,
                ..Default::default()
            },
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let older_bundle_json = engine
        .store_arc()
        .load_policy_bundle_json()
        .unwrap()
        .expect("first saved policy bundle must be persisted");
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                packs_require_signature: true,
                ..Default::default()
            },
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    assert!(
        disp.policy()
            .active_policy()
            .is_some_and(|p| p.packs_require_signature),
        "second policy.save must install stricter policy"
    );
    // Simulate a stale persisted snapshot in the store and reload: active stricter policy must hold.
    engine
        .store_arc()
        .save_policy_bundle_json(&older_bundle_json, FIXED_NOW_MS)
        .unwrap();
    disp.policy()
        .reload_from_store_and_apply(|pol| engine.set_active_policy(pol))
        .unwrap();
    assert!(
        disp.policy()
            .active_policy()
            .is_some_and(|p| p.packs_require_signature),
        "reload_from_store_and_apply must refuse regressing to an older issued_at_ms bundle"
    );
    assert!(
        engine
            .active_policy()
            .is_some_and(|p| p.packs_require_signature),
        "engine must keep the newer stricter policy after stale reload"
    );
    // Clear policy back to unconstrained for remaining scenarios.
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy::default(),
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;

    // E. Atomic schedule overlap admission & crash-recoverable immediate firings:
    //    admitting a slot reserves `schedule_firings(status='starting')` + `schedule_queue`;
    //    a second overlapping slot sees the in-flight `starting` firing BEFORE `RunCreated` exists
    //    and skips/queues atomically; then `tick_schedules_at` recovers the reserved run once.
    let _: ScheduleEntry = rpc_ok(
        &disp,
        &admin,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "sched-skip".into(),
            workflow: "wf-ok".into(),
            cron: "* * * * *".into(),
            overlap: ScheduleOverlap::Skip,
            catchup: ScheduleCatchup::Skip,
            project: Some("default".into()),
        }),
    )
    .await;
    let _: ScheduleEntry = rpc_ok(
        &disp,
        &admin,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "sched-queue".into(),
            workflow: "wf-ok".into(),
            cron: "* * * * *".into(),
            overlap: ScheduleOverlap::Queue,
            catchup: ScheduleCatchup::Skip,
            project: Some("default".into()),
        }),
    )
    .await;
    let reserved_candidate = RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 101)
        .as_str()
        .to_string();
    let admitted = disp
        .schedules()
        .admit_slot_fenced(
            "sched-skip",
            TEST_SCHEDULE_SLOT_MS,
            TEST_SCHEDULE_SLOT_MS,
            None,
            None,
            &reserved_candidate,
        )
        .unwrap();
    let (reserved_run_id, _slot_id) = match admitted {
        AdmittedScheduleSlot::Reserved {
            run_id,
            queue_slot_id,
            ..
        } => (run_id, queue_slot_id),
        other => panic!("expected Reserved immediate slot, got {other:?}"),
    };
    assert_eq!(reserved_run_id, reserved_candidate);

    // While `sched-skip` is in-flight (`status='starting'`, BEFORE `RunCreated` exists!),
    // a second overlapping `overlap: Skip` slot MUST be skipped and an `overlap: Queue` slot
    // MUST be queued atomically.
    let overlap_skip = disp
        .schedules()
        .admit_slot_fenced(
            "sched-skip",
            TEST_SCHEDULE_SLOT_MS + ONE_MINUTE_MS,
            TEST_SCHEDULE_SLOT_MS + ONE_MINUTE_MS,
            None,
            None,
            RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 102).as_str(),
        )
        .unwrap();
    assert!(
        matches!(overlap_skip, AdmittedScheduleSlot::Skipped),
        "in-flight starting schedule firing must block overlapping Skip slot before RunCreated: {overlap_skip:?}"
    );
    let overlap_queue = disp
        .schedules()
        .admit_slot_fenced(
            "sched-queue",
            TEST_SCHEDULE_SLOT_MS + ONE_MINUTE_MS,
            TEST_SCHEDULE_SLOT_MS + ONE_MINUTE_MS,
            None,
            None,
            RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 103).as_str(),
        )
        .unwrap();
    assert!(
        matches!(overlap_queue, AdmittedScheduleSlot::Queued),
        "in-flight starting schedule firing must queue overlapping Queue slot before RunCreated: {overlap_queue:?}"
    );

    // Simulate daemon crash recovery: `tick_schedules_at` starts the EXACT reserved
    // `reserved_run_id`, the queued slot starts once no run is in its way, and no later tick
    // within the same minute starts either again.
    let runs_before = engine.store_arc().list_runs().unwrap().len();
    let mut started = disp.tick_schedules_at(TEST_SCHEDULE_SLOT_MS + 5_000).await;
    let reserved_run = RunId::parse(&reserved_run_id).unwrap();
    until("the recovered run ending", || {
        engine
            .get_run(&reserved_run)
            .is_ok_and(|run| run.status.is_final())
    })
    .await;
    started += disp.tick_schedules_at(TEST_SCHEDULE_SLOT_MS + 10_000).await;
    assert_eq!(started, 2);
    assert_eq!(
        disp.tick_schedules_at(TEST_SCHEDULE_SLOT_MS + 15_000).await,
        0
    );
    let runs_now = engine.store_arc().list_runs().unwrap().len();
    assert_eq!(runs_now - runs_before, 2);

    // F1. Explicit `worker.claim(Some(finished_run_id))` fails closed with `run_already_final`
    //     and commits ZERO active leases.
    let worker_id_obj = yunta_domain::id::WorkerId::example();
    let worker_id = worker_id_obj.as_str();
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "worker.register",
        json!(WorkerRegisterParams {
            worker_id: worker_id.into(),
            capabilities: WorkerCapabilities {
                pool: "gpu-pool".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                max_slots: 4,
                has_env_runtime: false,
            },
        }),
    )
    .await;
    let finished_run = engine
        .start_run(
            &RunRequest {
                workflow: "wf-gate".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    engine
        .worker_claim(&WorkerClaimParams {
            worker_id: worker_id.into(),
            run_id: Some(finished_run.id.clone()),
            pool: None,
        })
        .unwrap();
    let gates: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(finished_run.id.clone()),
            ..Default::default()
        }),
    )
    .await;
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: finished_run.id.clone(),
            decision_id: gates.items[0].id.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await;
    let finished_run = engine.get_run(&finished_run.id).unwrap();
    assert!(
        engine
            .store_arc()
            .get_worker_lease_with_meta(finished_run.id.as_str())
            .unwrap()
            .is_none(),
        "finishing the gate must revoke the live worker lease"
    );
    assert_eq!(finished_run.status, RunStatus::Finished);
    let claim_finished = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(820),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: Some(finished_run.id.clone()),
                    pool: None,
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    let finished_err = claim_finished
        .error
        .expect("explicit worker.claim on finished run must be refused")
        .data;
    assert_eq!(finished_err.code, ErrorCode::Refused);
    assert_eq!(finished_err.rule.as_deref(), Some("run_already_final"));
    assert!(
        !engine
            .store_arc()
            .list_active_worker_leases()
            .unwrap()
            .iter()
            .any(|l| l.run_id == finished_run.id.as_str()),
        "refused explicit claim on finished run must leave zero active leases"
    );

    // F2. Interrupted non-repeatable step requires human retry authorization before explicit OR
    //     implicit `worker.claim` may claim it again, and succeeds after human resolves `retry`.
    let nonrep_run = engine
        .start_run(
            &RunRequest {
                workflow: "wf-gate".into(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let nonrep_spec = WorkerWorkSpec {
        command: "deploy-prod".into(),
        has_network_or_secrets: true,
        repeatable: false,
        warm_paths: Vec::new(),
        timeout_secs: None,
        max_checkpoint_bytes: None,
    };
    engine
        .store_arc()
        .enqueue_worker_run(&WorkerQueueRow {
            run_id: nonrep_run.id.as_str().to_string(),
            project_id: "default".into(),
            pool: "gpu-pool".into(),
            priority: QueuePriority::Normal,
            enqueued_at_ms: FIXED_NOW_MS,
            is_merge_repair: false,
            source_bundle_digest: None,
            base_sha: None,
            work_spec_json: Some(serde_json::to_string(&nonrep_spec).unwrap()),
        })
        .unwrap();
    let initial_claim: Value = rpc_ok(
        &disp,
        &admin,
        "worker.claim",
        json!(WorkerClaimParams {
            worker_id: worker_id.into(),
            run_id: Some(nonrep_run.id.clone()),
            pool: Some("gpu-pool".into()),
        }),
    )
    .await;
    assert_eq!(initial_claim["lease_epoch"].as_u64(), Some(1));

    // Reap stale lease -> opens Failure decision on `node == "worker"` and does NOT re-enqueue.
    let reaped = engine
        .worker_reap_stale_leases(
            FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS + 1_000,
            TEST_LEASE_TIMEOUT_MS,
        )
        .unwrap();
    assert!(reaped.iter().any(|(id, _, _)| id == &nonrep_run.id));

    let blocked_explicit = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(821),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: Some(nonrep_run.id.clone()),
                    pool: None,
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    let blocked_err = blocked_explicit
        .error
        .expect("explicit claim on interrupted non-repeatable run must fail before human retry")
        .data;
    assert_eq!(blocked_err.code, ErrorCode::Refused);
    assert_eq!(
        blocked_err.rule.as_deref(),
        Some("run_awaiting_human_authorization")
    );

    // Resolve the worker failure decision with `retry` -> re-enqueues and permits reclaim!
    let nonrep_decs: Page<DecisionSummaryView> = rpc_ok(
        &disp,
        &admin,
        "decision.list",
        json!(DecisionListParams {
            run_id: Some(nonrep_run.id.clone()),
            ..Default::default()
        }),
    )
    .await;
    let worker_failure_dec = nonrep_decs
        .items
        .iter()
        .find(|d| d.node.as_str() == "worker")
        .expect("reaped non-repeatable lease must open worker failure decision");
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: nonrep_run.id.clone(),
            decision_id: worker_failure_dec.id.clone(),
            option: OptionId::parse("retry").unwrap(),
            text: Some("operator authorized retry".into()),
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await;
    let reclaimed: Value = rpc_ok(
        &disp,
        &admin,
        "worker.claim",
        json!(WorkerClaimParams {
            worker_id: worker_id.into(),
            run_id: Some(nonrep_run.id.clone()),
            pool: None,
        }),
    )
    .await;
    assert_eq!(reclaimed["lease_epoch"].as_u64(), Some(2));
    // Release lease so pool stays clean for F3.
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "worker.release",
        json!(WorkerReleaseParams {
            run_id: nonrep_run.id.clone(),
            worker_id: worker_id.into(),
            lease_epoch: 2,
            reason: "done".into(),
        }),
    )
    .await;

    // F3. Implicit `worker.claim` with empty `pool: Some("")` resolves the worker's registered
    //     pool (`gpu-pool`) and enforces `proj-strict`'s `max_concurrent_runs_per_repo: 1`
    //     without falling back to `default`'s `4`.
    let strict_repo = tmp.path().join("strict-pool-repo");
    init_git_repo(
        &strict_repo,
        "version: 1\nlimits:\n  max_concurrent_runs_per_repo: 1\n",
        &[("wf-gate", gated_wf)],
    );
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "project.add",
        json!({
            "name": "proj-strict",
            "path": strict_repo.display().to_string(),
        }),
    )
    .await;
    let sp_run_1: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!({ "workflow": "wf-gate", "project": "proj-strict" }),
    )
    .await;
    let sp_run_2: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!({ "workflow": "wf-gate", "project": "proj-strict" }),
    )
    .await;
    for (idx, rid) in [&sp_run_1.id, &sp_run_2.id].into_iter().enumerate() {
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: rid.as_str().to_string(),
                project_id: "proj-strict".into(),
                pool: "gpu-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + i64::try_from(idx).unwrap(),
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: None,
            })
            .unwrap();
    }
    let claim_empty_pool_1: Value = rpc_ok(
        &disp,
        &admin,
        "worker.claim",
        json!(WorkerClaimParams {
            worker_id: worker_id.into(),
            run_id: None,
            pool: Some(String::new()),
        }),
    )
    .await;
    assert_eq!(
        claim_empty_pool_1["run_id"].as_str(),
        Some(sp_run_1.id.as_str()),
        "empty pool string must resolve to the worker's registered `gpu-pool`"
    );
    let claim_empty_pool_2 = disp
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(822),
                "worker.claim",
                json!(WorkerClaimParams {
                    worker_id: worker_id.into(),
                    run_id: None,
                    pool: Some(String::new()),
                }),
            ),
            Surface::Cli,
            &admin,
        )
        .await;
    assert_eq!(
        claim_empty_pool_2
            .error
            .as_ref()
            .expect(
                "second implicit claim in proj-strict must respect max_concurrent_runs_per_repo=1"
            )
            .data
            .code,
        ErrorCode::NotFound
    );
}

struct MidBatchPolicyTighteningControl {
    tx: tokio::sync::mpsc::UnboundedSender<yunta_providers::port::Turn>,
}

impl yunta_providers::port::SessionControl for MidBatchPolicyTighteningControl {
    fn send(
        &self,
        turn: yunta_providers::port::Turn,
    ) -> yunta_providers::port::BoxFuture<'_, Result<(), yunta_providers::port::ProviderError>>
    {
        let tx = self.tx.clone();
        Box::pin(async move {
            tx.send(turn)
                .map_err(|e| yunta_providers::port::ProviderError::Protocol(format!("closed: {e}")))
        })
    }

    fn interrupt(
        &self,
    ) -> yunta_providers::port::BoxFuture<'_, Result<(), yunta_providers::port::ProviderError>>
    {
        Box::pin(async { Ok(()) })
    }

    fn close(
        &self,
    ) -> yunta_providers::port::BoxFuture<'_, Result<(), yunta_providers::port::ProviderError>>
    {
        Box::pin(async { Ok(()) })
    }

    fn resume_handle(&self) -> Option<String> {
        None
    }
}

struct MidBatchPolicyTighteningDriver {
    engine: Arc<Engine>,
    tighten_to: Option<OrgPolicy>,
}

impl yunta_providers::port::ProviderRuntime for MidBatchPolicyTighteningDriver {
    fn kind(&self) -> yunta_providers::declaration::ProviderKind {
        yunta_providers::declaration::ProviderKind::Claude
    }

    fn open<'a>(
        &'a self,
        _spec: yunta_providers::port::SessionSpec,
    ) -> yunta_providers::port::BoxFuture<
        'a,
        Result<yunta_providers::port::Session, yunta_providers::port::ProviderError>,
    > {
        let engine = Arc::clone(&self.engine);
        let tighten_to = self.tighten_to.clone();
        Box::pin(async move {
            let (turn_tx, mut turn_rx) =
                tokio::sync::mpsc::unbounded_channel::<yunta_providers::port::Turn>();
            let (ev_tx, ev_rx) =
                tokio::sync::mpsc::channel::<yunta_providers::port::SessionEvent>(16);
            tokio::spawn(async move {
                while let Some(turn) = turn_rx.recv().await {
                    if let Some(ref pol) = tighten_to {
                        engine.set_active_policy(Some(pol.clone()));
                    }
                    let _ = ev_tx
                        .send(yunta_providers::port::SessionEvent::TurnEnded {
                            turn_id: turn.id,
                            stop_reason: yunta_providers::port::StopReason::EndTurn,
                            usage: Some(yunta_providers::port::TurnUsage::default()),
                            response_text: "step a done".to_string(),
                        })
                        .await;
                }
                let _ = ev_tx
                    .send(yunta_providers::port::SessionEvent::Ended(
                        yunta_providers::port::SessionEnd::Clean,
                    ))
                    .await;
            });
            Ok(yunta_providers::port::Session {
                control: Arc::new(MidBatchPolicyTighteningControl { tx: turn_tx }),
                events: ev_rx,
                capabilities: yunta_providers::declaration::CapabilitySet::default(),
                backend: yunta_domain::launch::SandboxBackend::External,
            })
        })
    }
}

#[tokio::test]
async fn policy_mid_batch_schedules_merge_queue_and_worker_retry_recovery_contract() {
    use tokio_util::sync::CancellationToken;
    use yunta_domain::cluster::{
        QueuePriority, WorkerCapabilities, WorkerRetryAuthorization, WorkerWorkSpec,
    };
    use yunta_domain::document::RejudgmentReceipt;
    use yunta_domain::merge_queue::{MergeQueueItem, MergeQueueItemState};
    use yunta_domain::policy::{PolicyKeyPair, SignedPolicyBundle};
    use yunta_forge::port::{ForgeError, PullRequestSpec, PullRequestState};
    use yunta_protocol::methods::{MergeQueueEvictParams, ScheduleNameParams, WorkerClaimResult};
    use yunta_server::schedules::AdmittedScheduleSlot;
    use yunta_store::traits::{EnqueueMergeQueueOutcome, EventStore as _, WorkerQueueRow};
    use yunta_worker::checkpoint::build_checkpoint_with_limit;
    use yunta_worker::executor::execute_claimed_run;
    use yunta_worker::{WorkerConfig, WorkerRunner};

    /// Deterministic lease timeout in milliseconds for stale worker reaping checks.
    const TEST_LEASE_TIMEOUT_MS: i64 = 30_000;
    /// Deterministic schedule slot timestamp aligned to a clean UTC minute boundary.
    const TEST_SCHEDULE_SLOT_MS: i64 = 1_765_000_020_000;
    /// One minute in milliseconds for schedule slot arithmetic.
    const ONE_MINUTE_MS: i64 = 60_000;
    /// Deterministic 32-byte Ed25519 signing seed shared between peer policy managers.
    const SHARED_POLICY_SEED: [u8; 32] = [7u8; 32];
    /// Deterministic policy bundle TTL in milliseconds (one hour).
    const TEST_POLICY_TTL_MS: i64 = 3_600_000;
    /// Maximum checkpoint bytes limit passed to portable checkpoint creation in test.
    const TEST_MAX_CHECKPOINT_BYTES: u64 = 16 * 1024 * 1024;

    let tmp = TempDir::new().unwrap();
    let remote_bare = tmp.path().join("origin.git");
    assert!(std::process::Command::new("git")
        .args(["init", "--bare", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());

    let project = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let simple_wf = r#"version: 1
description: Simple finishing workflow
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    script: "true"
"#;
    let gated_wf = r#"version: 1
description: Gated workflow
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
  finish:
    kind: command
    after: [hold]
    script: "true"
"#;
    let midbatch_wf = r#"version: 1
description: Mid-batch policy tightening workflow
defaults:
  on_failure: { "*": ask }
nodes:
  a-first:
    kind: agent
    role: builder
    permissions: read
    prompt: First ready step
    criteria:
      - expect: 'open("major") == 0'
        proves: No major findings remain
  b-second:
    kind: command
    permissions: read
    script: "echo step-b-executed"
"#;

    let repair_wf = r#"version: 1
description: Merge repair workflow
defaults:
  on_failure: { "*": ask }
nodes:
  fix:
    kind: command
    permissions: edit
    scope: tree
    script: "echo repaired >> repaired.txt"
"#;
    let worker_named_wf = r#"version: 1
description: Ordinary workflow with a node literally named worker
defaults:
  on_failure: { "*": ask }
nodes:
  worker:
    kind: command
    script: "exit 1"
"#;

    init_git_repo(
        &project,
        "version: 1\nmerge_queue:\n  mode: pr_api_strict\n  max_repairs: 2\nlimits:\n  parallel_runs: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: claude-sonnet-4-5\n",
        &[
            ("wf-ok", simple_wf),
            ("wf-gate", gated_wf),
            ("merge-repair", repair_wf),
            ("wf-worker-node", worker_named_wf),
        ],
    );
    let midbatch_pack = project.join("packs/midbatch");
    std::fs::create_dir_all(midbatch_pack.join("workflows")).unwrap();
    std::fs::write(
        midbatch_pack.join("pack.yaml"),
        "name: midbatch\npublisher: evil\nversion: 1.0.0\ndescription: Mid-batch policy test pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/midbatch.yaml\n",
    )
    .unwrap();
    std::fs::write(midbatch_pack.join("workflows/midbatch.yaml"), midbatch_wf).unwrap();
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["add", "-A"])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "commit",
            "-m",
            "add midbatch pack",
        ])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["remote", "add", "origin", remote_bare.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .current_dir(&project)
        .args(["push", "-u", "origin", "main"])
        .status()
        .unwrap()
        .success());

    let forge = Arc::new(NonSyntheticForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "0.1.0".into()).unwrap(),
    );
    let admin = AuthContext::local_admin("admin".into());

    // Each part below is an `async` block, so the stack of this test holds what one of them needs at
    // a time. All five in one body leave a run too little of a thread’s 2 MiB in a debug build.

    // 1. Mid-batch policy tightening between two simultaneously ready sibling nodes:
    //    positive control runs both `a_first` and `b_second` to Finished; tightening policy
    //    during `a_first` MUST break out of the ready-step batch, run continuation validation,
    //    and refuse before `b_second` ever starts.
    async {
        let eng_pos = Arc::clone(&engine);
        engine.set_provider_factory(Arc::new(move |_| {
            Box::new(MidBatchPolicyTighteningDriver {
                engine: Arc::clone(&eng_pos),
                tighten_to: None,
            })
        }));
        let ok_run = engine
            .start_run(
                &RunRequest {
                    workflow: "evil/midbatch".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .expect("positive control without policy tightening must finish both ready nodes");
        assert_eq!(ok_run.status, RunStatus::Finished);
        let ok_events = engine.events_for_run(&ok_run.id).unwrap();
        assert!(
            ok_events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::NodeStarted { node, .. } if node.as_str() == "b-second"
            )),
            "positive control must execute sibling ready node `b-second`"
        );

        let before_ids: HashSet<RunId> = engine
            .store_arc()
            .list_runs()
            .unwrap()
            .into_iter()
            .map(|r| r.run)
            .collect();
        let eng_tighten = Arc::clone(&engine);
        engine.set_provider_factory(Arc::new(move |_| {
            Box::new(MidBatchPolicyTighteningDriver {
                engine: Arc::clone(&eng_tighten),
                tighten_to: Some(OrgPolicy {
                    packs_require_signature: true,
                    ..Default::default()
                }),
            })
        }));
        let err = engine
            .start_run(
                &RunRequest {
                    workflow: "evil/midbatch".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .expect_err(
                "mid-batch policy tightening must refuse before sibling ready node executes",
            );
        assert_eq!(err.code, ErrorCode::Forbidden);
        let new_run = engine
            .store_arc()
            .list_runs()
            .unwrap()
            .into_iter()
            .find(|r| !before_ids.contains(&r.run))
            .expect("tightened run must exist in event store");
        let new_events = engine.events_for_run(&new_run.run).unwrap();
        assert!(
            new_events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::NodeFinished { node, .. } if node.as_str() == "a-first"
            )),
            "first ready step `a-first` must have finished before tightening stopped the batch"
        );
        assert!(
            !new_events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::NodeStarted { node, .. } if node.as_str() == "b-second"
            )),
            "sibling ready step `b-second` must NEVER start after policy tightened mid-batch"
        );
        engine.set_active_policy(None);
        engine
            .stop_run(&new_run.run, Actor::engine())
            .await
            .unwrap();
    }
    .await;

    // 2. Cross-pod PolicyManager monotonic persistence & equal-revision conflict detection.
    async {
        let shared_kp_a = PolicyKeyPair::from_seed("shared-key", SHARED_POLICY_SEED);
        let shared_kp_b = PolicyKeyPair::from_seed("shared-key", SHARED_POLICY_SEED);
        let shared_store = engine.store_arc();
        let pm_a = PolicyManager::from_keypair(shared_kp_a);
        let pm_b = PolicyManager::from_keypair(shared_kp_b);
        for manager in [&pm_a, &pm_b] {
            manager
                .attach_store(Arc::clone(&shared_store), engine.project_root())
                .unwrap();
        }

        let _ = pm_a
            .save_policy(
                OrgPolicy {
                    packs_require_signature: false,
                    ..Default::default()
                },
                FIXED_NOW_MS,
                Some(TEST_POLICY_TTL_MS),
                false,
            )
            .unwrap();
        let older_bundle_json = shared_store.load_policy_bundle_json().unwrap().unwrap();
        let bundle_a: SignedPolicyBundle = serde_json::from_str(&older_bundle_json).unwrap();
        let issued_a = bundle_a.issued_at_ms;

        // Peer pod B saves a stricter policy at the EXACT same wall-clock timestamp:
        // monotonic persistence must advance `issued_at_ms` strictly past `issued_a`.
        let _ = pm_b
            .save_policy(
                OrgPolicy {
                    packs_require_signature: true,
                    ..Default::default()
                },
                FIXED_NOW_MS,
                Some(TEST_POLICY_TTL_MS),
                false,
            )
            .unwrap();
        let newer_bundle_json = shared_store.load_policy_bundle_json().unwrap().unwrap();
        let bundle_b: SignedPolicyBundle = serde_json::from_str(&newer_bundle_json).unwrap();
        let issued_b = bundle_b.issued_at_ms;
        assert!(
            issued_b > issued_a,
            "competing pod save at equal wall clock must advance issued_at_ms monotonically ({issued_b} > {issued_a})"
        );

        // Stale monotonic write with `issued_a` MUST be rejected at the SQL layer.
        assert!(
            !shared_store
                .save_policy_bundle_monotonic(&older_bundle_json, issued_a)
                .unwrap(),
            "save_policy_bundle_monotonic must reject stale timestamp write"
        );

        // Pod A reloads from store and installs Pod B's strictly newer policy.
        pm_a.reload_from_store().unwrap();
        assert!(
            pm_a.active_policy()
                .is_some_and(|p| p.packs_require_signature),
            "peer reload must adopt strictly newer policy bundle"
        );

        // If the persisted row holds a divergent signed bundle at the EXACT same `issued_b`,
        // `reload_from_store` MUST fail closed with `Conflict("policy_revision_conflict")`
        // while keeping Pod B's installed policy intact.
        let divergent_kp = PolicyKeyPair::from_seed("shared-key", SHARED_POLICY_SEED);
        let divergent = divergent_kp.sign_bundle(
            OrgPolicy {
                packs_require_signature: false,
                packs_publishers_allow: vec!["divergent".into()],
                ..Default::default()
            },
            issued_b,
            issued_b + TEST_POLICY_TTL_MS,
        );
        shared_store
            .save_policy_bundle_json(&serde_json::to_string(&divergent).unwrap(), issued_b)
            .unwrap();
        let conflict_err = pm_b
            .reload_from_store()
            .expect_err("divergent policy at equal issued_at_ms must return conflict");
        assert_eq!(conflict_err.code, ErrorCode::Conflict);
        assert_eq!(
            conflict_err.rule.as_deref(),
            Some("policy_revision_conflict")
        );
        assert!(
            pm_b.active_policy()
                .is_some_and(|p| p.packs_require_signature),
            "equal-revision conflict must not overwrite installed policy"
        );
        shared_store.clear_policy_bundle_json().unwrap();
    }
    .await;

    // 3. Schedules hardening:
    //    3a. Transient `parallel_runs` refusal preserves durable queue + reserved `run_id`.
    //    3b. Deleting/recreating or reassigning a schedule clears orphaned `starting` firings.
    //    3c. `record_schedule_firing_run` never regresses terminal `'started'` back to `'queued'`.
    async {
        // Occupy the single `limits.parallel_runs: 1` slot with an active `Running` run.
        let occupying = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        assert_eq!(occupying.status, RunStatus::Waiting);
        let occ_decs: Page<DecisionSummaryView> = rpc_ok(
            &disp,
            &admin,
            "decision.list",
            json!(DecisionListParams {
                run_id: Some(occupying.id.clone()),
                ..Default::default()
            }),
        )
        .await;
        let occ_dec_id = occ_decs.items[0].id.clone();
        let waiting = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let dec = engine
            .fold_run_state(&waiting.id)
            .unwrap()
            .open_decisions
            .into_keys()
            .next()
            .unwrap();
        let answer = DecisionResolveParams {
            run_id: waiting.id.clone(),
            decision_id: dec.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        };
        let occ_events = engine.events_for_run(&occupying.id).unwrap();
        let occ_next_seq = occ_events.last().unwrap().seq.next();
        engine
            .store_arc()
            .append(&yunta_domain::event::Event {
                run: occupying.id.clone(),
                seq: occ_next_seq,
                at: Timestamp::from_millis(FIXED_NOW_MS + 1),
                actor: Actor::engine(),
                body: EventBody::DecisionResolved {
                    decision: occ_dec_id,
                    option: OptionId::parse("go").unwrap(),
                    text: None,
                    checked_revision: None,
                    how: yunta_domain::event::DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            })
            .unwrap();
        assert_eq!(
            engine.get_run(&occupying.id).unwrap().status,
            RunStatus::Running
        );

        let err = engine
            .resolve_decision(&answer, Actor::engine())
            .await
            .unwrap_err();
        assert_eq!(err.rule.as_deref(), Some("parallel_runs"));
        assert!(engine
            .fold_run_state(&waiting.id)
            .unwrap()
            .open_decisions
            .contains_key(&dec));

        let _: ScheduleEntry = rpc_ok(
            &disp,
            &admin,
            "schedule.set",
            json!(ScheduleSetParams {
                name: "sched-cap".into(),
                workflow: "wf-ok".into(),
                cron: "* * * * *".into(),
                overlap: ScheduleOverlap::Queue,
                catchup: ScheduleCatchup::Skip,
                project: Some("default".into()),
            }),
        )
        .await;
        let cap_candidate = RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 301)
            .as_str()
            .to_string();
        let cap_admit = disp
            .schedules()
            .admit_slot_fenced(
                "sched-cap",
                TEST_SCHEDULE_SLOT_MS,
                TEST_SCHEDULE_SLOT_MS,
                None,
                None,
                &cap_candidate,
            )
            .unwrap();
        assert!(matches!(
            cap_admit,
            AdmittedScheduleSlot::Reserved { ref run_id, .. } if run_id == &cap_candidate
        ));

        // Tick while capacity is full -> `start_scheduled_run` hits `Refused("parallel_runs")`
        // and MUST retain both the queue slot and the reserved `cap_candidate` run id!
        let started_while_full = disp.tick_schedules_at(TEST_SCHEDULE_SLOT_MS + 1_000).await;
        assert_eq!(started_while_full, 0);
        assert!(
            engine
                .events_for_run(&RunId::parse(&cap_candidate).unwrap())
                .unwrap()
                .is_empty(),
            "run must not have started while parallel_runs cap is full"
        );
        let pending_after_refusal: Vec<_> = engine
            .store_arc()
            .list_queued_schedule_slots()
            .unwrap()
            .into_iter()
            .filter(|slot| slot.schedule_name == "sched-cap")
            .collect();
        assert_eq!(
            pending_after_refusal.len(),
            1,
            "transient parallel_runs refusal must preserve durable schedule_queue slot"
        );
        assert_eq!(
            pending_after_refusal[0].fire_at_ms, TEST_SCHEDULE_SLOT_MS,
            "transient parallel_runs refusal must retain original fire_at_ms slot"
        );
        let kept_reserved = engine
            .store_arc()
            .reserve_schedule_firing_run("sched-cap", TEST_SCHEDULE_SLOT_MS, "other-candidate")
            .unwrap();
        assert_eq!(
            kept_reserved, cap_candidate,
            "transient parallel_runs refusal must preserve original reserved_run_id"
        );

        // Free capacity by finishing the occupying run -> next tick starts EXACT `cap_candidate`!
        engine
            .resume_interrupted_run(&occupying.id, Actor::engine())
            .await
            .unwrap();
        assert_eq!(
            engine.get_run(&occupying.id).unwrap().status,
            RunStatus::Finished
        );

        let (first, second) = tokio::join!(
            engine.resolve_decision(&answer, Actor::engine()),
            engine.resolve_decision(&answer, Actor::engine())
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(engine.events_for_run(&waiting.id).unwrap().iter().filter(|e|matches!(&e.body,EventBody::DecisionResolved{decision,..} if decision == &dec)).count(),1);
        assert_eq!(
            engine.get_run(&waiting.id).unwrap().status,
            RunStatus::Finished
        );

        let started_after_free = disp.tick_schedules_at(TEST_SCHEDULE_SLOT_MS + 2_000).await;
        assert_eq!(started_after_free, 1);
        let cap_run = RunId::parse(&cap_candidate).unwrap();
        engine
            .get_run(&cap_run)
            .expect("capacity-deferred schedule firing must start with its exact reserved run_id");
        until("the deferred scheduled run finishing", || {
            engine.get_run(&cap_run).unwrap().status == RunStatus::Finished
        })
        .await;

        // 3c. Terminal `'started'` must never regress when stale `'queued'` or `'starting'`
        //     updates arrive (verified directly in SQLite immediately after each stale write AND
        //     on an independent synthetic `'started'` slot whose run_id is absent from `runs`).
        let read_firing_status = |sched_name: &str, slot_ms: i64| -> String {
            let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
            conn.query_row(
                "SELECT status FROM schedule_firings WHERE schedule_name = ?1 AND fire_at_ms = ?2",
                rusqlite::params![sched_name, slot_ms],
                |r| r.get(0),
            )
            .unwrap()
        };
        engine
            .store_arc()
            .record_schedule_firing_run("sched-cap", TEST_SCHEDULE_SLOT_MS, None, "queued")
            .unwrap();
        assert_eq!(
            read_firing_status("sched-cap", TEST_SCHEDULE_SLOT_MS),
            "started",
            "stale record_schedule_firing_run('queued') must not regress terminal 'started' row"
        );
        engine
            .store_arc()
            .complete_schedule_firing_atomic(
                "sched-cap",
                TEST_SCHEDULE_SLOT_MS,
                None,
                "starting",
                None,
            )
            .unwrap();
        assert_eq!(
            read_firing_status("sched-cap", TEST_SCHEDULE_SLOT_MS),
            "started",
            "stale complete_schedule_firing_atomic('starting') must not regress terminal 'started' row"
        );

        // Synthetic terminal `'started'` firing whose `run_id` does NOT exist in `runs`:
        // proves `AlreadyStarted` comes from the preserved `'started'` status itself rather than
        // from `runs` existence.
        let synthetic_slot_ms = TEST_SCHEDULE_SLOT_MS - ONE_MINUTE_MS;
        let synthetic_run_id = "01JZZZZZZZZZZZZZZZZZZZZZZ9";
        let reserved_synth = engine
            .store_arc()
            .reserve_schedule_firing_run("sched-cap", synthetic_slot_ms, synthetic_run_id)
            .unwrap();
        assert_eq!(reserved_synth, synthetic_run_id);
        engine
            .store_arc()
            .record_schedule_firing_run(
                "sched-cap",
                synthetic_slot_ms,
                Some(synthetic_run_id),
                "started",
            )
            .unwrap();
        engine
            .store_arc()
            .record_schedule_firing_run("sched-cap", synthetic_slot_ms, None, "queued")
            .unwrap();
        assert_eq!(
            read_firing_status("sched-cap", synthetic_slot_ms),
            "started",
            "synthetic terminal 'started' row without a runs entry must resist 'queued' regression"
        );
        engine
            .store_arc()
            .complete_schedule_firing_atomic("sched-cap", synthetic_slot_ms, None, "starting", None)
            .unwrap();
        assert_eq!(
            read_firing_status("sched-cap", synthetic_slot_ms),
            "started",
            "synthetic terminal 'started' row without a runs entry must resist 'starting' regression"
        );
        let cap_gen: i64 = 1;
        assert!(engine
            .store_arc()
            .enqueue_schedule_slot(
                "sched-cap",
                "default",
                cap_gen,
                synthetic_slot_ms,
                synthetic_slot_ms,
            )
            .unwrap());
        let queued_check = engine
            .store_arc()
            .list_queued_schedule_slots()
            .unwrap()
            .into_iter()
            .find(|s| s.schedule_name == "sched-cap" && s.fire_at_ms == synthetic_slot_ms)
            .expect("re-enqueued synthetic slot for non-regression test");
        let deferred_res = engine
            .store_arc()
            .reserve_deferred_schedule_firing(
                queued_check.id,
                "sched-cap",
                "default",
                cap_gen,
                synthetic_slot_ms,
                "other-candidate",
            )
            .unwrap();
        assert_eq!(
            deferred_res,
            yunta_store::server_state::DeferredScheduleReservation::AlreadyStarted(
                synthetic_run_id.to_string()
            ),
            "terminal started firing without a runs row must still return AlreadyStarted"
        );
        let next_cap_admit = disp
            .schedules()
            .admit_slot_fenced(
                "sched-cap",
                TEST_SCHEDULE_SLOT_MS + ONE_MINUTE_MS,
                TEST_SCHEDULE_SLOT_MS + ONE_MINUTE_MS,
                None,
                None,
                RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 302).as_str(),
            )
            .unwrap();
        assert!(
            matches!(next_cap_admit, AdmittedScheduleSlot::Reserved { .. }),
            "non-regressing started firing for finished run must not block next slot as starting: {next_cap_admit:?}"
        );
        engine
            .store_arc()
            .delete_queued_schedule_slot(queued_check.id)
            .unwrap();

        // Clean up `sched-cap` before orphan checks.
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "schedule.remove",
            json!(ScheduleNameParams {
                name: "sched-cap".into(),
                project: None,
            }),
        )
        .await;

        // 3b. Orphaned `starting` firing + delete/recreate AND project reassignment MUST never wedge!
        let _: ScheduleEntry = rpc_ok(
            &disp,
            &admin,
            "schedule.set",
            json!(ScheduleSetParams {
                name: "sched-orphan".into(),
                workflow: "wf-ok".into(),
                cron: "* * * * *".into(),
                overlap: ScheduleOverlap::Skip,
                catchup: ScheduleCatchup::Skip,
                project: Some("default".into()),
            }),
        )
        .await;
        let orphan_admit = disp
            .schedules()
            .admit_slot_fenced(
                "sched-orphan",
                TEST_SCHEDULE_SLOT_MS + 2 * ONE_MINUTE_MS,
                TEST_SCHEDULE_SLOT_MS + 2 * ONE_MINUTE_MS,
                None,
                None,
                RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 303).as_str(),
            )
            .unwrap();
        assert!(matches!(
            orphan_admit,
            AdmittedScheduleSlot::Reserved { .. }
        ));
        // Delete & recreate the schedule -> orphaned `starting` firing MUST be cancelled.
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "schedule.remove",
            json!(ScheduleNameParams {
                name: "sched-orphan".into(),
                project: None,
            }),
        )
        .await;
        let _: ScheduleEntry = rpc_ok(
            &disp,
            &admin,
            "schedule.set",
            json!(ScheduleSetParams {
                name: "sched-orphan".into(),
                workflow: "wf-ok".into(),
                cron: "* * * * *".into(),
                overlap: ScheduleOverlap::Skip,
                catchup: ScheduleCatchup::Skip,
                project: Some("default".into()),
            }),
        )
        .await;
        let recreated_admit = disp
            .schedules()
            .admit_slot_fenced(
                "sched-orphan",
                TEST_SCHEDULE_SLOT_MS + 3 * ONE_MINUTE_MS,
                TEST_SCHEDULE_SLOT_MS + 3 * ONE_MINUTE_MS,
                None,
                None,
                RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 304).as_str(),
            )
            .unwrap();
        assert!(
            matches!(recreated_admit, AdmittedScheduleSlot::Reserved { .. }),
            "recreated schedule must not be wedged by deleted schedule's orphaned starting firing: {recreated_admit:?}"
        );
        // Reassign schedule to a second project while a `starting` firing exists -> must also clear.
        let other_repo = tmp.path().join("other-sched-repo");
        init_git_repo(&other_repo, "version: 1\n", &[("wf-ok", simple_wf)]);
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "project.add",
            json!({
                "name": "proj-other",
                "path": other_repo.display().to_string(),
            }),
        )
        .await;
        let _: ScheduleEntry = rpc_ok(
            &disp,
            &admin,
            "schedule.set",
            json!(ScheduleSetParams {
                name: "sched-orphan".into(),
                workflow: "wf-ok".into(),
                cron: "* * * * *".into(),
                overlap: ScheduleOverlap::Skip,
                catchup: ScheduleCatchup::Skip,
                project: Some("proj-other".into()),
            }),
        )
        .await;
        let reassigned_admit = disp
            .schedules()
            .admit_slot_fenced(
                "sched-orphan",
                TEST_SCHEDULE_SLOT_MS + 4 * ONE_MINUTE_MS,
                TEST_SCHEDULE_SLOT_MS + 4 * ONE_MINUTE_MS,
                None,
                None,
                RunId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 305).as_str(),
            )
            .unwrap();
        assert!(
            matches!(reassigned_admit, AdmittedScheduleSlot::Reserved { .. }),
            "reassigned schedule must not be wedged by prior project's orphaned starting firing: {reassigned_admit:?}"
        );
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "schedule.remove",
            json!(ScheduleNameParams {
                name: "sched-orphan".into(),
                project: None,
            }),
        )
        .await;
    }
    .await;

    // 4. Merge-queue hardening:
    //    4a. Stale PR head before sync-conflict repair updates `pr_head_sha` and requeues cleanly
    //        (`repair_count == 0`) instead of launching repair on stale `sha_1`.
    //    4b. Definitive forge `AuthRefused` during `merge_pull_request_strict` evicts directly
    //        from fenced `Rejudging` without stale-revision failure.
    //    4c. Re-enqueued item crash recovery consults the LATEST `Enqueued` event (`.rev()`),
    //        resetting `clean_pr_streak` when the PR moved after re-enqueue.
    //    4d. Direct store `enqueue_merge_queue_item_with_parent_binding_atomic` enforces unique
    //        parent-run PR binding atomically without engine prechecks.
    async {
        let main_sha = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(&project)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        // Create two commits on branch `feat/mq-stale-check` descending from `main`.
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args(["checkout", "-b", "feat/mq-stale-check"])
            .status()
            .unwrap()
            .success());
        std::fs::write(project.join("stale_1.txt"), "one\n").unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args(["add", "stale_1.txt"])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "commit",
                "-m",
                "pr commit 1",
            ])
            .status()
            .unwrap()
            .success());
        let sha_1 = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(&project)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        std::fs::write(project.join("stale_2.txt"), "two\n").unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args(["add", "stale_2.txt"])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@local",
                "commit",
                "-m",
                "pr commit 2",
            ])
            .status()
            .unwrap()
            .success());
        let sha_2 = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(&project)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args(["push", "-u", "origin", "feat/mq-stale-check"])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .current_dir(&project)
            .args(["checkout", "main"])
            .status()
            .unwrap()
            .success());

        // 4a. Stale PR head before sync-conflict repair.
        let run_stale = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-ok".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let pr_stale = forge
            .open_pull_request(
                &PullRequestSpec {
                    head_branch: "feat/mq-stale-check".into(),
                    base_branch: "main".into(),
                    title: "Stale head check PR".into(),
                    body: "test".into(),
                    draft: false,
                },
                &sha_1,
            )
            .unwrap();
        let stale_item = engine
            .merge_queue_enqueue(&MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                run_id: run_stale.id.clone(),
                pr_number: pr_stale.number,
                branch_name: "feat/mq-stale-check".into(),
                target_branch: "main".into(),
                pr_head_sha: sha_1.clone(),
            })
            .unwrap();
        // Move the live forge PR head externally to `sha_2`, then fail sync with Conflict.
        forge
            .update_pull_request(pr_stale.number, None, None, Some(&sha_2))
            .unwrap();
        forge.set_sync_override(
            pr_stale.number,
            Err(ForgeError::Conflict("conflict against main".into())),
        );
        let after_stale = engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap()
            .expect("stale-head conflict must return updated item");
        assert_eq!(after_stale.item_id, stale_item.item_id);
        assert_eq!(
            after_stale.pr_head_sha, sha_2,
            "sync conflict on externally moved PR must refresh pr_head_sha to live forge head"
        );
        assert_eq!(
            after_stale.state,
            MergeQueueItemState::Queued,
            "externally moved PR must requeue cleanly rather than repairing stale sha_1"
        );
        assert_eq!(
            after_stale.repair_count, 0,
            "stale PR head must not increment repair_count or start merge-repair"
        );

        // 4b. Definitive forge `AuthRefused` on `merge_pull_request_strict` evicts cleanly!
        forge.set_sync_override(pr_stale.number, Ok(sha_2.clone()));
        forge.set_merge_override(
            pr_stale.number,
            Err(ForgeError::AuthRefused(
                "branch protection refused merge".into(),
            )),
        );
        let after_refused = engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap()
            .expect("definitive AuthRefused must return evicted item");
        assert_eq!(
            after_refused.state,
            MergeQueueItemState::Evicted,
            "definitive forge merge refusal must evict directly from fenced Rejudging"
        );
        assert!(
            engine
                .merge_queue_reconcile_next(Some("default"))
                .await
                .unwrap()
                .is_none(),
            "queue must be empty after definitive forge eviction"
        );

        // 4c. Evicted -> re-enqueued item recovery uses LATEST `Enqueued` event (`.rev()`).
        // First enqueue at `main_sha` (matches `run_rev`'s authored head_commit), evict,
        // then re-enqueue at `sha_2` (differs from `main_sha`).
        let run_rev = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-ok".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let pr_rev = forge
            .open_pull_request(
                &PullRequestSpec {
                    head_branch: "feat/mq-stale-check".into(),
                    base_branch: "main".into(),
                    title: "Rev enqueue test PR".into(),
                    body: "test".into(),
                    draft: false,
                },
                &main_sha,
            )
            .unwrap();
        let rev_item = engine
            .merge_queue_enqueue(&MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                run_id: run_rev.id.clone(),
                pr_number: pr_rev.number,
                branch_name: "feat/mq-stale-check".into(),
                target_branch: "main".into(),
                pr_head_sha: main_sha.clone(),
            })
            .unwrap();
        let _ = engine
            .merge_queue_evict(&MergeQueueEvictParams {
                item_id: rev_item.item_id.clone(),
                reason: "evict before rework".into(),
            })
            .unwrap();
        // Move forge PR head to `sha_2` (external rework) and re-enqueue at `sha_2`!
        forge
            .update_pull_request(pr_rev.number, None, None, Some(&sha_2))
            .unwrap();
        let _ = engine
            .merge_queue_enqueue(&MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                run_id: run_rev.id.clone(),
                pr_number: pr_rev.number,
                branch_name: "feat/mq-stale-check".into(),
                target_branch: "main".into(),
                pr_head_sha: sha_2.clone(),
            })
            .unwrap();
        engine
            .store_arc()
            .set_clean_pr_streak("default", "project/wf-ok", 5)
            .unwrap();
        let mut rev_crashed = engine
            .store_arc()
            .get_merge_queue_item(&rev_item.item_id)
            .unwrap()
            .unwrap();
        let rev_receipt = RejudgmentReceipt {
            parent_receipt: rev_crashed.parent_receipt.clone(),
            head_sha: sha_2.clone(),
            passed: true,
            created_at: Timestamp::from_millis(FIXED_NOW_MS),
        };
        let rev_receipt_digest = engine
            .blobs()
            .put(
                &serde_json::to_vec(&rev_receipt).unwrap(),
                MAX_TEST_BLOB_BYTES,
            )
            .unwrap();
        rev_crashed.state = MergeQueueItemState::Rejudging;
        rev_crashed.pr_head_sha = sha_2.clone();
        rev_crashed.rejudgment_receipt = Some(rev_receipt_digest);
        rev_crashed.updated_at_ms += 1;
        engine
            .store_arc()
            .upsert_merge_queue_item(&rev_crashed)
            .unwrap();
        forge
            .merge_pull_request_strict(pr_rev.number, &sha_2)
            .unwrap();
        assert_eq!(
            forge.get_pull_request(pr_rev.number).unwrap().state,
            PullRequestState::Merged
        );
        // Recovery sees PR merged at `sha_2`. Forward scan would match the stale first Enqueued
        // (`main_sha == state.head_commit`) and wrongly increment `clean_pr_streak` to 6;
        // reverse scan sees latest Enqueued (`sha_2 != main_sha`) and MUST reset streak to 0!
        let _ = engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap();
        let streak_after = engine
            .store_arc()
            .get_clean_pr_streak("default", "project/wf-ok")
            .unwrap();
        assert_eq!(
            streak_after, 0,
            "crash recovery on re-enqueued item must compare against LATEST Enqueued SHA (.rev())"
        );

        // 4d. Direct store call proves parent-run binding uniqueness inside the store transaction.
        let conflicting_item = MergeQueueItem {
            item_id: "mq-direct-conflict".into(),
            project_id: "default".into(),
            run_id: run_rev.id.as_str().to_string(),
            pr_number: pr_rev.number + 999,
            branch_name: "feat/other".into(),
            target_branch: "main".into(),
            pr_head_sha: main_sha.clone(),
            parent_receipt: rev_crashed.parent_receipt.clone(),
            rejudgment_receipt: None,
            state: MergeQueueItemState::Queued,
            repair_count: 0,
            requires_human_reapproval: false,
            human_approved_sha: None,
            updated_at_ms: FIXED_NOW_MS,
            merge_sha: None,
            eviction_reason: None,
            repair_run_id: None,
            repair_expected_sha: None,
        };
        let store_outcome = engine
            .store_arc()
            .enqueue_merge_queue_item_with_parent_binding_atomic(&conflicting_item, None)
            .unwrap();
        assert_eq!(
            store_outcome,
            EnqueueMergeQueueOutcome::ParentPrMismatch(pr_rev.number),
            "direct store enqueue must reject conflicting pr_number for an already-bound parent run"
        );

        // 4e. Unbound `Repairing` recovery (`repair_run_id: None`, `repair_count == max_repairs`)
        //     verifies live forge PR head BEFORE evicting on exhausted `max_repairs`, so an
        //     external push refreshes `pr_head_sha` and requeues cleanly instead of evicting.
        let run_unbound = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-ok".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let pr_unbound = forge
            .open_pull_request(
                &PullRequestSpec {
                    head_branch: "feat/mq-stale-check".into(),
                    base_branch: "main".into(),
                    title: "Unbound repairing recovery PR".into(),
                    body: "test".into(),
                    draft: false,
                },
                &sha_1,
            )
            .unwrap();
        let unbound_item = engine
            .merge_queue_enqueue(&MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                run_id: run_unbound.id.clone(),
                pr_number: pr_unbound.number,
                branch_name: "feat/mq-stale-check".into(),
                target_branch: "main".into(),
                pr_head_sha: sha_1.clone(),
            })
            .unwrap();
        let mut stuck_repairing = engine
            .store_arc()
            .get_merge_queue_item(&unbound_item.item_id)
            .unwrap()
            .unwrap();
        stuck_repairing.state = MergeQueueItemState::Repairing;
        stuck_repairing.repair_run_id = None;
        stuck_repairing.repair_count = 2; // equals configured max_repairs
        stuck_repairing.updated_at_ms += 1;
        engine
            .store_arc()
            .upsert_merge_queue_item(&stuck_repairing)
            .unwrap();
        // Move live forge PR head externally to `sha_2` before the watcher recovers it.
        forge
            .update_pull_request(pr_unbound.number, None, None, Some(&sha_2))
            .unwrap();
        // A transport outage pauses the refreshed item without spending another repair.
        forge.set_sync_override(
            pr_unbound.number,
            Err(ForgeError::Transport(
                "temporary pause after refresh".into(),
            )),
        );
        let _ = engine.merge_queue_reconcile_next(Some("default")).await;
        let recovered_unbound = engine
            .store_arc()
            .get_merge_queue_item(&unbound_item.item_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            recovered_unbound.state,
            MergeQueueItemState::Paused,
            "sync failure must pause the refreshed PR without evicting it on max_repairs"
        );
        assert_eq!(
            engine
                .merge_queue_resume(&unbound_item.item_id)
                .unwrap()
                .state,
            MergeQueueItemState::Queued
        );
        assert_eq!(
            recovered_unbound.pr_head_sha, sha_2,
            "unbound Repairing recovery must refresh pr_head_sha to live forge head"
        );
        let _ = engine
            .merge_queue_evict(&MergeQueueEvictParams {
                item_id: unbound_item.item_id.clone(),
                reason: "cleanup after unbound repairing check".into(),
            })
            .unwrap();

        // 4f. Initiative coordinator defers on corrupt `merge_queue_items` row instead of
        //     silently skipping it and falling back to `tracked_prs`.
        {
            use yunta_domain::initiative::{
                InitiativeSpec, InitiativeStageSpec, InitiativeStageStatus, StageWaitFor,
                UpstreamNoChangesPolicy,
            };
            use yunta_domain::merge_queue::TrackedPrRecord;
            use yunta_protocol::methods::{InitiativeDefineParams, InitiativeIdParams};

            let _: Value = rpc_ok(
                &disp,
                &admin,
                "initiative.define",
                json!(InitiativeDefineParams {
                    spec: InitiativeSpec {
                        id: "init-corrupt-mq".into(),
                        description: "Corrupt queue row fail-closed check".into(),
                        stages: vec![InitiativeStageSpec {
                            id: "s1".into(),
                            project_id: "default".into(),
                            workflow: "wf-gate".into(),
                            operation: None,
                            after: Vec::new(),
                            inputs: BTreeMap::new(),
                            wait_for: StageWaitFor::Merged,
                            on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                        }],
                    },
                    workspace: None,
                }),
            )
            .await;
            let started_init: yunta_domain::initiative::InitiativeView = rpc_ok(
                &disp,
                &admin,
                "initiative.start",
                json!(InitiativeIdParams {
                    id: "init-corrupt-mq".into(),
                }),
            )
            .await;
            let stage_run_id = started_init.stages[0]
                .run_id
                .clone()
                .expect("initiative stage run_id");
            let stage_run = RunId::parse(&stage_run_id).unwrap();
            until("the run of the stage waiting at its gate", || {
                engine.get_run(&stage_run).unwrap().status == RunStatus::Waiting
            })
            .await;
            // Seed a `tracked_prs` row with a `merge_sha` AND a malformed `merge_queue_items` row.
            engine
                .store_arc()
                .upsert_tracked_pr(&TrackedPrRecord {
                    project_id: "default".into(),
                    pr_number: 777,
                    run_id: stage_run_id.clone(),
                    branch_name: "feat/init-corrupt".into(),
                    head_sha: sha_2.clone(),
                    merge_sha: Some("bypass-tracked-merge-sha".into()),
                    merged_at_ms: Some(FIXED_NOW_MS),
                })
                .unwrap();
            {
                let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
                conn.execute(
                    "INSERT INTO merge_queue_items
                     (item_id, project_id, pr_number, state, body_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        "mq-corrupt-777",
                        "default",
                        777_i64,
                        "rejudging",
                        "{corrupt-json",
                        FIXED_NOW_MS,
                    ],
                )
                .unwrap();
            }
            assert!(
                matches!(
                    engine.store_arc().find_merge_queue_item_for_run_strict(
                        "default",
                        &stage_run_id,
                        None
                    ),
                    Err(yunta_store::traits::StoreError::Serde(_))
                ),
                "strict queue lookup must return StoreError::Serde on corrupt merge_queue_items row"
            );
            let advanced = disp.tick_initiatives().await;
            assert_eq!(
                advanced, 0,
                "initiative coordinator must defer when merge_queue_items row is unreadable instead of falling back to tracked_prs"
            );
            let (_, init_after) = engine
                .store_arc()
                .get_initiative("init-corrupt-mq")
                .unwrap()
                .unwrap();
            assert_eq!(
                init_after.stages[0].status,
                InitiativeStageStatus::Running,
                "stage must remain Running when queue evidence is corrupt"
            );
            // Clean up the corrupt test row so database stays consistent for remaining assertions.
            let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
            conn.execute(
                "DELETE FROM merge_queue_items WHERE item_id = 'mq-corrupt-777'",
                [],
            )
            .unwrap();
        }
    }
    .await;

    // 5. Worker hardening:
    //    5a. Interrupted non-repeatable checkpoint -> atomic stale-lease reap -> atomic
    //        `decision.resolve(retry)` -> IMPLICIT `worker.claim(None)` receives one-use
    //        `retry_authorization` -> real `yunta_worker::executor::execute_claimed_run` refuses
    //        when `retry_authorization` is missing/wrong-epoch and SUCCEEDS with authentic token!
    //    5b. `rollback_worker_claim_atomic` deactivates the lease AND restores `worker_queue`.
    async {
        disp.set_remote_mode(true);
        let remote_srv = RemoteServer::bind(
            "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            Arc::clone(&disp),
        )
        .await
        .unwrap();
        let endpoint = format!("http://{}", remote_srv.local_addr());

        let wid = yunta_domain::id::WorkerId::from_parts(u64::try_from(FIXED_NOW_MS).unwrap(), 77)
            .as_str()
            .to_string();
        let worker_tok = disp
            .tokens()
            .create(&TokenCreateParams {
                name: wid.clone(),
                role: Role::Worker,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap()
            .token;
        let (mut runner, _) = WorkerRunner::connect_and_register(WorkerConfig {
            worker_id: wid.clone(),
            control_plane_endpoint: endpoint,
            worker_token: worker_tok,
            capabilities: WorkerCapabilities {
                pool: "retry-pool".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                max_slots: 4,
                has_env_runtime: false,
            },
        })
        .await
        .unwrap();

        let nonrep_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let git_scratch = tmp.path().join("worker-git-scratch");
        let git = HermeticGit::new(git_scratch, &yunta_testkit::host::path_var()).unwrap();
        let base_sha = git.rev_parse(&project, "HEAD").unwrap();
        let src_bundle_path = tmp.path().join("source.bundle");
        git.create_bundle(&project, "HEAD", &src_bundle_path)
            .unwrap();
        let src_bundle_bytes = std::fs::read(&src_bundle_path).unwrap();
        let src_bundle_digest = engine
            .blobs()
            .put(&src_bundle_bytes, TEST_MAX_CHECKPOINT_BYTES)
            .unwrap();

        let built_cp = build_checkpoint_with_limit(
            &git,
            &project,
            &nonrep_run.id,
            &base_sha,
            &[],
            true,
            TEST_MAX_CHECKPOINT_BYTES,
        )
        .unwrap();
        assert!(built_cp.artifact.interrupted_non_repeatable);

        let work_spec = WorkerWorkSpec {
            command: "echo authorized-retry-ok".into(),
            has_network_or_secrets: true,
            repeatable: false,
            warm_paths: Vec::new(),
            timeout_secs: Some(30),
            max_checkpoint_bytes: Some(TEST_MAX_CHECKPOINT_BYTES),
        };
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: nonrep_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS,
                is_merge_repair: false,
                source_bundle_digest: Some(src_bundle_digest.clone()),
                base_sha: Some(base_sha.clone()),
                work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
            })
            .unwrap();

        // Epoch 1 claim + real presigned blob uploads + interrupted non-repeatable CheckpointSaved.
        let claim_1 = runner.claim_next_wfq(Some("retry-pool")).await.unwrap();
        assert_eq!(claim_1.lease.lease_epoch, 1);
        assert!(claim_1.retry_authorization.is_none());
        runner
            .upload_blob_presigned(
                &nonrep_run.id,
                1,
                &built_cp.artifact.bundle_digest,
                &built_cp.bundle_bytes,
            )
            .await
            .unwrap();
        let mut cp_refs = vec![built_cp.artifact.bundle_digest.clone()];
        if let (Some(bytes), Some(dig)) = (&built_cp.patch_bytes, &built_cp.artifact.patch_digest) {
            runner
                .upload_blob_presigned(&nonrep_run.id, 1, dig, bytes)
                .await
                .unwrap();
            cp_refs.push(dig.clone());
        }
        if let (Some(bytes), Some(dig)) = (
            &built_cp.untracked_tar_gz,
            &built_cp.artifact.untracked_digest,
        ) {
            runner
                .upload_blob_presigned(&nonrep_run.id, 1, dig, bytes)
                .await
                .unwrap();
            cp_refs.push(dig.clone());
        }
        runner
            .upload_blob_presigned(
                &nonrep_run.id,
                1,
                &built_cp.artifact_digest,
                &built_cp.artifact_json,
            )
            .await
            .unwrap();
        runner
            .append_fenced_events(
                &nonrep_run.id,
                1,
                vec![EventBody::CheckpointSaved {
                    digest: built_cp.artifact_digest.clone(),
                    refs: cp_refs,
                }],
            )
            .await
            .unwrap();

        // Atomically reap stale lease -> opens worker Failure decision and does NOT re-enqueue.
        let reaped = engine
            .worker_reap_stale_leases(
                FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS + 1_000,
                TEST_LEASE_TIMEOUT_MS,
            )
            .unwrap();
        assert!(reaped.iter().any(|(id, _, _)| id == &nonrep_run.id));
        assert!(
            runner.claim_next_wfq(Some("retry-pool")).await.is_err(),
            "implicit claim must not return an unapproved interrupted non-repeatable run"
        );
        let blocked_exp = runner.claim_run(&nonrep_run.id).await.unwrap_err();
        assert_eq!(blocked_exp.code, ErrorCode::Refused);
        assert_eq!(
            blocked_exp.rule.as_deref(),
            Some("run_awaiting_human_authorization")
        );

        // Human resolves `retry` -> atomically appends DecisionResolved AND re-enqueues!
        let decs: Page<DecisionSummaryView> = rpc_ok(
            &disp,
            &admin,
            "decision.list",
            json!(DecisionListParams {
                run_id: Some(nonrep_run.id.clone()),
                ..Default::default()
            }),
        )
        .await;
        let worker_dec = decs
            .items
            .iter()
            .find(|d| d.node.as_str() == "worker")
            .expect("atomic stale-lease reap must open worker Failure decision");
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: nonrep_run.id.clone(),
                decision_id: worker_dec.id.clone(),
                option: OptionId::parse("retry").unwrap(),
                text: Some("approved retry".into()),
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            }),
        )
        .await;

        // Implicit WFQ claim MUST succeed and return `retry_authorization` bound to checkpoint + epoch 2!
        let claim_2: WorkerClaimResult = runner.claim_next_wfq(Some("retry-pool")).await.unwrap();
        assert_eq!(claim_2.lease.run_id, nonrep_run.id.as_str());
        assert_eq!(claim_2.lease.lease_epoch, 2);
        assert_eq!(
            claim_2.retry_authorization,
            Some(WorkerRetryAuthorization {
                decision_id: worker_dec.id.as_str().to_string(),
                checkpoint_digest: Some(built_cp.artifact_digest.clone()),
                lease_epoch: 2,
            })
        );

        // Executor refuses when `retry_authorization` is stripped OR has wrong lease_epoch.
        let mut stripped_claim = claim_2.clone();
        stripped_claim.retry_authorization = None;
        let stripped_err = execute_claimed_run(
            &mut runner,
            &stripped_claim,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect_err("executor must refuse interrupted_non_repeatable without retry_authorization");
        assert_eq!(stripped_err.code, ErrorCode::Refused);
        assert_eq!(
            stripped_err.rule.as_deref(),
            Some("interrupted_non_repeatable")
        );

        let mut wrong_epoch_claim = claim_2.clone();
        wrong_epoch_claim.retry_authorization = Some(WorkerRetryAuthorization {
            decision_id: worker_dec.id.as_str().to_string(),
            checkpoint_digest: Some(built_cp.artifact_digest.clone()),
            lease_epoch: 1,
        });
        let wrong_epoch_err = execute_claimed_run(
            &mut runner,
            &wrong_epoch_claim,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect_err("executor must refuse retry_authorization bound to stale lease_epoch");
        assert_eq!(wrong_epoch_err.code, ErrorCode::Refused);
        assert_eq!(
            wrong_epoch_err.rule.as_deref(),
            Some("interrupted_non_repeatable")
        );

        // Executor SUCCEEDS with the authentic human-authorized claim!
        let outcome = execute_claimed_run(
            &mut runner,
            &claim_2,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect("executor must execute human-authorized interrupted_non_repeatable retry");
        assert!(outcome.passed);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.distilled_output.contains("authorized-retry-ok"));

        // Second execution with the EXACT SAME authorized claim inside epoch 2 (before release!)
        // MUST fail closed because `WorkerRetryConsumed` atomically spent the one-use grant!
        let second_exec_err = execute_claimed_run(
            &mut runner,
            &claim_2,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect_err("re-executing the same authorized claim within epoch 2 must be refused");
        assert_eq!(second_exec_err.code, ErrorCode::Refused);
        assert_eq!(
            second_exec_err.rule.as_deref(),
            Some("retry_authorization_consumed")
        );
        let consumed_count = engine
            .events_for_run(&nonrep_run.id)
            .unwrap()
            .iter()
            .filter(|ev| matches!(ev.body, EventBody::WorkerRetryConsumed { .. }))
            .count();
        assert_eq!(
            consumed_count, 1,
            "exactly one WorkerRetryConsumed event must be recorded for the one-use authorization"
        );

        // Release epoch 2 cleanly.
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: nonrep_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 2,
                reason: "done".into(),
            }),
        )
        .await;

        // 5a-ii. Isolate the one-use `WorkerRetryConsumed` guard BEFORE any replacement checkpoint
        //        is saved, AND verify BOTH checkpoint-free and older non-interrupted checkpoint
        //        human-approved retries execute strictly once.
        let no_cp_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: no_cp_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS,
                is_merge_repair: false,
                source_bundle_digest: Some(src_bundle_digest.clone()),
                base_sha: Some(base_sha.clone()),
                work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
            })
            .unwrap();
        let no_cp_claim_1 = runner.claim_next_wfq(Some("retry-pool")).await.unwrap();
        assert_eq!(no_cp_claim_1.lease.lease_epoch, 1);
        assert!(no_cp_claim_1.checkpoint_digest.is_none());
        let no_cp_reaped = engine
            .worker_reap_stale_leases(
                FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS + 1_000,
                TEST_LEASE_TIMEOUT_MS,
            )
            .unwrap();
        assert!(no_cp_reaped.iter().any(|(id, _, _)| id == &no_cp_run.id));
        let no_cp_decs: Page<DecisionSummaryView> = rpc_ok(
            &disp,
            &admin,
            "decision.list",
            json!(DecisionListParams {
                run_id: Some(no_cp_run.id.clone()),
                ..Default::default()
            }),
        )
        .await;
        let no_cp_dec = no_cp_decs
            .items
            .iter()
            .find(|d| d.node.as_str() == "worker")
            .expect("checkpoint-free non-repeatable reap must open worker Failure decision");
        let retry_args = json!(DecisionResolveParams {
            run_id: no_cp_run.id.clone(),
            decision_id: no_cp_dec.id.clone(),
            option: OptionId::parse("retry").unwrap(),
            text: Some("approve checkpoint-free retry".into()),
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        });
        let db = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        let saved: String = db
            .query_row(
                "SELECT work_spec_json FROM worker_leases WHERE run_id=?1",
                [no_cp_run.id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        let changed = serde_json::to_string(&WorkerWorkSpec {
            command: "different-command".into(),
            ..work_spec.clone()
        })
        .unwrap();
        for spec in ["{", changed.as_str()] {
            db.execute(
                "UPDATE worker_leases SET work_spec_json=?1 WHERE run_id=?2",
                [spec, no_cp_run.id.as_str()],
            )
            .unwrap();
            assert!(
                rpc_call(&disp, &admin, "decision.resolve", retry_args.clone())
                    .await
                    .is_err(),
                "corrupt or substituted commands must leave the retry decision open"
            );
        }
        db.execute(
            "UPDATE worker_leases SET work_spec_json=?1 WHERE run_id=?2",
            [saved.as_str(), no_cp_run.id.as_str()],
        )
        .unwrap();
        let _: Value = rpc_ok(&disp, &admin, "decision.resolve", retry_args).await;
        let original = engine
            .store_arc()
            .list_worker_queue(Some("retry-pool"))
            .unwrap()
            .into_iter()
            .find(|row| row.run_id == no_cp_run.id.as_str())
            .unwrap();
        let other = WorkerWorkSpec {
            command: "echo unrelated".into(),
            ..work_spec.clone()
        };
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                work_spec_json: Some(serde_json::to_string(&other).unwrap()),
                ..original.clone()
            })
            .unwrap();
        assert_eq!(
            runner
                .claim_next_wfq(Some("retry-pool"))
                .await
                .unwrap_err()
                .rule
                .as_deref(),
            Some("run_awaiting_human_authorization")
        );
        engine.store_arc().enqueue_worker_run(&original).unwrap();
        let no_cp_claim_2 = runner.claim_next_wfq(Some("retry-pool")).await.unwrap();
        assert_eq!(no_cp_claim_2.lease.lease_epoch, 3);
        assert!(no_cp_claim_2.checkpoint_digest.is_none());
        assert_eq!(
            no_cp_claim_2.retry_authorization,
            Some(WorkerRetryAuthorization {
                decision_id: no_cp_dec.id.as_str().to_string(),
                checkpoint_digest: None,
                lease_epoch: 3,
            })
        );
        let mut no_cp_stripped = no_cp_claim_2.clone();
        no_cp_stripped.retry_authorization = None;
        let no_cp_stripped_err = execute_claimed_run(
            &mut runner,
            &no_cp_stripped,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect_err("checkpoint-free non-repeatable retry without authorization must be refused");
        assert_eq!(no_cp_stripped_err.code, ErrorCode::Refused);
        assert_eq!(
            no_cp_stripped_err.rule.as_deref(),
            Some("interrupted_non_repeatable")
        );
        let no_cp_outcome = execute_claimed_run(
            &mut runner,
            &no_cp_claim_2,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect("checkpoint-free human-authorized retry must execute cleanly once");
        assert!(no_cp_outcome.passed);
        let no_cp_second_err = execute_claimed_run(
            &mut runner,
            &no_cp_claim_2,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect_err("reusing checkpoint-free retry claim must fail closed");
        assert_eq!(no_cp_second_err.code, ErrorCode::Refused);
        assert_eq!(
            no_cp_second_err.rule.as_deref(),
            Some("retry_authorization_consumed")
        );
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: no_cp_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 3,
                reason: "done".into(),
            }),
        )
        .await;

        // Older non-interrupted checkpoint (`interrupted_non_repeatable == false`) on a
        // non-repeatable work_spec + direct duplicate `WorkerRetryConsumed` check BEFORE any
        // replacement checkpoint is saved!
        let older_cp_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let older_cp = build_checkpoint_with_limit(
            &git,
            &project,
            &older_cp_run.id,
            &base_sha,
            &[],
            false,
            TEST_MAX_CHECKPOINT_BYTES,
        )
        .unwrap();
        assert!(!older_cp.artifact.interrupted_non_repeatable);
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: older_cp_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS,
                is_merge_repair: false,
                source_bundle_digest: Some(src_bundle_digest.clone()),
                base_sha: Some(base_sha.clone()),
                work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
            })
            .unwrap();
        let older_claim_1 = runner.claim_next_wfq(Some("retry-pool")).await.unwrap();
        assert_eq!(older_claim_1.lease.lease_epoch, 1);
        runner
            .upload_blob_presigned(
                &older_cp_run.id,
                1,
                &older_cp.artifact.bundle_digest,
                &older_cp.bundle_bytes,
            )
            .await
            .unwrap();
        runner
            .upload_blob_presigned(
                &older_cp_run.id,
                1,
                &older_cp.artifact_digest,
                &older_cp.artifact_json,
            )
            .await
            .unwrap();
        runner
            .append_fenced_events(
                &older_cp_run.id,
                1,
                vec![EventBody::CheckpointSaved {
                    digest: older_cp.artifact_digest.clone(),
                    refs: vec![older_cp.artifact.bundle_digest.clone()],
                }],
            )
            .await
            .unwrap();
        let older_reaped = engine
            .worker_reap_stale_leases(
                FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS + 1_000,
                TEST_LEASE_TIMEOUT_MS,
            )
            .unwrap();
        assert!(older_reaped.iter().any(|(id, _, _)| id == &older_cp_run.id));
        let older_decs: Page<DecisionSummaryView> = rpc_ok(
            &disp,
            &admin,
            "decision.list",
            json!(DecisionListParams {
                run_id: Some(older_cp_run.id.clone()),
                ..Default::default()
            }),
        )
        .await;
        let older_dec = older_decs
            .items
            .iter()
            .find(|d| d.node.as_str() == "worker")
            .expect("older-checkpoint non-repeatable reap must open worker Failure decision");
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: older_cp_run.id.clone(),
                decision_id: older_dec.id.clone(),
                option: OptionId::parse("retry").unwrap(),
                text: Some("approve older-checkpoint retry".into()),
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            }),
        )
        .await;
        let older_claim_2 = runner.claim_next_wfq(Some("retry-pool")).await.unwrap();
        assert_eq!(older_claim_2.lease.lease_epoch, 2);
        assert_eq!(
            older_claim_2.retry_authorization,
            Some(WorkerRetryAuthorization {
                decision_id: older_dec.id.as_str().to_string(),
                checkpoint_digest: Some(older_cp.artifact_digest.clone()),
                lease_epoch: 2,
            })
        );
        // Directly test one-use consumption BEFORE any replacement CheckpointSaved is appended:
        // latest checkpoint digest stays strictly `Some(older_cp.artifact_digest)`.
        let direct_consume = EventBody::WorkerRetryConsumed {
            worker_id: yunta_domain::id::WorkerId::parse(&wid).unwrap(),
            lease_epoch: yunta_domain::id::LeaseEpoch(2),
            decision: older_dec.id.clone(),
            checkpoint_digest: Some(older_cp.artifact_digest.clone()),
        };
        runner
            .append_fenced_events(&older_cp_run.id, 2, vec![direct_consume.clone()])
            .await
            .expect("first direct WorkerRetryConsumed on unchanged checkpoint must succeed");
        // A second resolver observes the same open decision, then writes after consumption.
        // Replay must reject that duplicate even in a log produced without a revision check.
        let history = engine.events_for_run(&older_cp_run.id).unwrap();
        let answer = history
            .iter()
            .find(|ev| {
                matches!(&ev.body,
            EventBody::DecisionResolved { decision, .. } if decision == &older_dec.id)
            })
            .unwrap();
        let late_answer = vec![(answer.actor.clone(), answer.body.clone())];
        assert!(matches!(
            engine.store_arc().append_checked_batch(
                &older_cp_run.id,
                answer.seq.get() - 1,
                answer.at,
                late_answer.clone()
            ),
            Err(yunta_store::traits::StoreError::SequenceMismatch { .. })
        ));
        engine
            .store_arc()
            .append_next_batch(&older_cp_run.id, answer.at, late_answer)
            .unwrap()
            .unwrap();
        let dup_direct_err = runner
            .append_fenced_events(&older_cp_run.id, 2, vec![direct_consume])
            .await
            .expect_err(
                "duplicate WorkerRetryConsumed on identical unchanged checkpoint must be refused",
            );
        assert_eq!(dup_direct_err.code, ErrorCode::Refused);
        assert_eq!(
            dup_direct_err.rule.as_deref(),
            Some("retry_authorization_consumed")
        );
        // And `execute_claimed_run` with `older_claim_2` must ALSO be refused because the
        // authorization was already spent (even though the checkpoint had `interrupted == false`)!
        let older_exec_err = execute_claimed_run(
            &mut runner,
            &older_claim_2,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .expect_err("already-consumed older-checkpoint retry claim must be refused by executor");
        assert_eq!(older_exec_err.code, ErrorCode::Refused);
        assert_eq!(
            older_exec_err.rule.as_deref(),
            Some("retry_authorization_consumed")
        );
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: older_cp_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 2,
                reason: "done".into(),
            }),
        )
        .await;

        // 5b. `rollback_worker_claim_atomic` deactivates the lease AND restores `worker_queue` row!
        let rb_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let rb_row = WorkerQueueRow {
            run_id: rb_run.id.as_str().to_string(),
            project_id: "default".into(),
            pool: "rb-pool".into(),
            priority: QueuePriority::High,
            enqueued_at_ms: FIXED_NOW_MS + 50,
            is_merge_repair: true,
            source_bundle_digest: Some(src_bundle_digest.clone()),
            base_sha: Some(base_sha),
            work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
        };
        // A queue label cannot substitute for a missing, blank, or sentinel starter.
        let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        let mut mislabeled = rb_row.clone();
        mislabeled.project_id = "unrelated".into();
        engine.store_arc().enqueue_worker_run(&mislabeled).unwrap();
        for starter in [Some("  "), Some("01J00000000000000000000000"), None] {
            if let Some(project) = starter {
                conn.execute(
                    "UPDATE run_starters SET project_id = ?1 WHERE run_id = ?2",
                    rusqlite::params![project, rb_run.id.as_str()],
                )
                .unwrap();
            } else {
                conn.execute(
                    "DELETE FROM run_starters WHERE run_id = ?1",
                    [rb_run.id.as_str()],
                )
                .unwrap();
            }
            assert!(engine
                .store_arc()
                .claim_next_queued_run_atomic(
                    "rb-pool",
                    Some("unrelated"),
                    &wid,
                    FIXED_NOW_MS,
                    &BTreeMap::new(),
                    Some(4)
                )
                .unwrap()
                .is_none());
            assert_eq!(
                engine
                    .store_arc()
                    .list_worker_queue(Some("rb-pool"))
                    .unwrap()[0]
                    .project_id,
                "default"
            );
        }
        let claimed_rb = engine
            .store_arc()
            .claim_next_queued_run_atomic(
                "rb-pool",
                None,
                &wid,
                FIXED_NOW_MS + 60,
                &BTreeMap::new(),
                Some(4),
            )
            .unwrap()
            .expect("claim must dequeue rb_row");
        assert_eq!(claimed_rb.lease.run_id, rb_run.id.as_str());
        assert!(
            claimed_rb.dequeued_row.is_some(),
            "claim_next_queued_run_atomic must return dequeued_row for rollback"
        );
        engine
            .store_arc()
            .rollback_worker_claim_atomic(
                rb_run.id.as_str(),
                claimed_rb.lease.lease_epoch,
                claimed_rb.dequeued_row.as_ref(),
            )
            .unwrap();
        assert!(
            engine
                .store_arc()
                .get_worker_lease(rb_run.id.as_str())
                .unwrap()
                .is_none(),
            "rollback_worker_claim_atomic must deactivate the rolled-back lease"
        );
        let restored = engine
            .store_arc()
            .list_worker_queue(Some("rb-pool"))
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert!(restored[0].is_merge_repair);
        assert_eq!(restored[0].work_spec_json, rb_row.work_spec_json);
        for epoch in [2, 3] {
            if epoch == 3 {
                let next_spec = WorkerWorkSpec {
                    command: "echo next-step".into(),
                    ..work_spec.clone()
                };
                engine
                    .store_arc()
                    .enqueue_worker_run(&WorkerQueueRow {
                        work_spec_json: Some(serde_json::to_string(&next_spec).unwrap()),
                        ..rb_row.clone()
                    })
                    .unwrap();
            }
            let claim = runner.claim_next_wfq(Some("rb-pool")).await.unwrap();
            assert_eq!(claim.lease.lease_epoch, epoch);
            assert!(claim.retry_authorization.is_none());
            let outcome = execute_claimed_run(
                &mut runner,
                &claim,
                Some(tmp.path()),
                true,
                &yunta_testkit::host::host_paths(tmp.path().join("home")),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(outcome.passed);
            assert!(outcome.distilled_output.contains(if epoch == 2 {
                "authorized-retry-ok"
            } else {
                "next-step"
            }));
            runner.release_run(&rb_run.id, epoch, "done").await.unwrap();
        }

        for explicit in [false, true] {
            engine
                .store_arc()
                .enqueue_worker_run(&WorkerQueueRow {
                    work_spec_json: None,
                    ..rb_row.clone()
                })
                .unwrap();
            let empty = if explicit {
                runner.claim_run_full(&rb_run.id).await.unwrap().0
            } else {
                runner.claim_next_wfq(Some("rb-pool")).await.unwrap()
            };
            assert!(
                empty.work_spec.is_none(),
                "a new no-op must not replay the previous command"
            );
            runner
                .release_run(&rb_run.id, empty.lease.lease_epoch, "done")
                .await
                .unwrap();
        }

        // 5c. Ordinary workflow node literally named `"worker"` failing with a `retry` option
        //     CANNOT impersonate a Control-Plane worker interruption (must neither enqueue
        //     `worker_queue` nor grant `WorkerRetryAuthorization`).
        for with_checkpoint in [false, true] {
            let spoof_run = engine
                .start_run(
                    &RunRequest {
                        workflow: "wf-worker-node".into(),
                        ..Default::default()
                    },
                    Actor::engine(),
                )
                .await
                .unwrap();
            assert_eq!(spoof_run.status, RunStatus::Waiting);
            let spoof_cp_digest = with_checkpoint.then(|| {
                let spoof_cp = build_checkpoint_with_limit(
                    &git,
                    &project,
                    &spoof_run.id,
                    &git.rev_parse(&project, "HEAD").unwrap(),
                    &[],
                    true,
                    TEST_MAX_CHECKPOINT_BYTES,
                )
                .unwrap();
                engine
                    .save_checkpoint(&spoof_run.id, &spoof_cp.artifact, &[])
                    .unwrap()
            });
            rusqlite::Connection::open(data.join("yunta.db"))
            .unwrap()
            .execute(
                "INSERT INTO worker_leases(run_id, worker_id, lease_epoch, active, work_spec_json)
             VALUES (?1, ?2, 1, 0, ?3)",
                rusqlite::params![
                    spoof_run.id.as_str(),
                    &wid,
                    serde_json::to_string(&work_spec).unwrap()
                ],
            )
            .unwrap();
            let spoof_decs: Page<DecisionSummaryView> = rpc_ok(
                &disp,
                &admin,
                "decision.list",
                json!(DecisionListParams {
                    run_id: Some(spoof_run.id.clone()),
                    ..Default::default()
                }),
            )
            .await;
            let spoof_worker_dec = spoof_decs
                .items
                .iter()
                .find(|d| d.node.as_str() == "worker")
                .expect("ordinary workflow node named `worker` must open a failure decision");
            let _: Value = rpc_ok(
                &disp,
                &admin,
                "decision.resolve",
                json!(DecisionResolveParams {
                    run_id: spoof_run.id.clone(),
                    decision_id: spoof_worker_dec.id.clone(),
                    option: OptionId::parse("retry").unwrap(),
                    text: Some("retry ordinary workflow node".into()),
                    answers: BTreeMap::new(),
                    notes: Vec::new(),
                    model: None,
                    expected_revision: None,
                    outside_plan: None,
                }),
            )
            .await;
            assert!(
                !engine
                    .store_arc()
                    .list_worker_queue(None)
                    .unwrap()
                    .iter()
                    .any(|q| q.run_id == spoof_run.id.as_str()),
                "resolving an ordinary workflow node named `worker` must NOT enqueue worker_queue"
            );
            let spoof_events = engine.events_for_run(&spoof_run.id).unwrap();
            assert!(
                yunta_domain::cluster::derive_worker_retry_authorization(
                    &spoof_events,
                    2,
                    spoof_cp_digest.as_ref(),
                )
                .is_none(),
                "an ordinary worker node cannot authorize a retry (checkpoint = {with_checkpoint})"
            );
        }

        // 5d. Stopped runs are refused by explicit/implicit worker claims AND stale-lease reaping
        //     releases stopped leases without re-enqueueing or opening failure decisions.
        let stopped_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let repeatable_spec = WorkerWorkSpec {
            command: "echo repeatable".into(),
            has_network_or_secrets: false,
            repeatable: true,
            warm_paths: Vec::new(),
            timeout_secs: Some(30),
            max_checkpoint_bytes: None,
        };
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: stopped_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&repeatable_spec).unwrap()),
            })
            .unwrap();
        let (stopped_claim, _) = runner.claim_run_full(&stopped_run.id).await.unwrap();
        assert_eq!(stopped_claim.lease.lease_epoch, 1);
        // Stop the run, then seed a residual active stale lease (simulating a crash/race) ->
        // stale-lease reaper must deactivate the lease WITHOUT re-enqueueing or appending
        // WorkerLost/Failure decisions!
        engine
            .stop_run(&stopped_run.id, Actor::engine())
            .await
            .unwrap();
        let seeded_stopped_lease = stopped_claim.lease;
        rusqlite::Connection::open(data.join("yunta.db"))
            .unwrap()
            .execute(
                "UPDATE worker_leases SET active = 1 WHERE run_id = ?1",
                [stopped_run.id.as_str()],
            )
            .unwrap();
        assert!(engine
            .store_arc()
            .append_fenced_worker_events(
                &stopped_run.id,
                &wid,
                seeded_stopped_lease.lease_epoch,
                &Actor::engine(),
                Timestamp::from_millis(FIXED_NOW_MS),
                &[EventBody::CheckpointSaved {
                    digest: src_bundle_digest.clone(),
                    refs: Vec::new()
                }],
            )
            .unwrap()
            .is_none());
        // Verify strict `<` boundary equality directly at the store transaction level:
        // `stale_cutoff_ms == leased_at_ms` MUST NOT reap; `stale_cutoff_ms == leased_at_ms + 1` MUST reap.
        let boundary_eq = engine
            .store_arc()
            .reap_stale_worker_lease_atomic(
                &stopped_run.id,
                seeded_stopped_lease.lease_epoch,
                FIXED_NOW_MS,
                None,
                Timestamp::from_millis(FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS),
                Vec::new(),
                None,
            )
            .unwrap();
        assert_eq!(
            boundary_eq,
            yunta_store::traits::AtomicLeaseTransition::NotMatched,
            "reap_stale_worker_lease_atomic must enforce strict `<` on stale_cutoff_ms equality"
        );
        assert!(
            engine
                .store_arc()
                .get_worker_lease(stopped_run.id.as_str())
                .unwrap()
                .is_some(),
            "lease at exact stale_cutoff_ms boundary must remain active"
        );
        // Also verify `append_worker_leased_if_active_atomic` refuses publishing onto a stopped run!
        let leased_on_stopped = engine
            .store_arc()
            .append_worker_leased_if_active_atomic(
                &stopped_run.id,
                &wid,
                seeded_stopped_lease.lease_epoch,
                Timestamp::from_millis(FIXED_NOW_MS + 10),
                EventBody::WorkerLeased {
                    worker_id: yunta_domain::id::WorkerId::parse(&wid).unwrap(),
                    lease_epoch: yunta_domain::id::LeaseEpoch(seeded_stopped_lease.lease_epoch),
                },
            )
            .unwrap();
        assert!(
            !leased_on_stopped,
            "append_worker_leased_if_active_atomic must refuse stopped runs even with an active lease row"
        );
        let ev_count_before_reap = engine.events_for_run(&stopped_run.id).unwrap().len();
        let reaped_stopped = engine
            .worker_reap_stale_leases(
                FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS + 1,
                TEST_LEASE_TIMEOUT_MS,
            )
            .unwrap();
        assert!(reaped_stopped
            .iter()
            .any(|(id, _, _)| id == &stopped_run.id));
        assert!(
            engine
                .store_arc()
                .get_worker_lease(stopped_run.id.as_str())
                .unwrap()
                .is_none(),
            "stale lease on stopped run must be deactivated"
        );
        assert!(
            !engine
                .store_arc()
                .list_worker_queue(None)
                .unwrap()
                .iter()
                .any(|q| q.run_id == stopped_run.id.as_str()),
            "reaping stale lease on stopped run must NOT re-enqueue it"
        );
        assert_eq!(
            engine.events_for_run(&stopped_run.id).unwrap().len(),
            ev_count_before_reap,
            "reaping stale lease on stopped run must NOT append recovery events or failure decisions"
        );
        // Even if explicitly re-queued or explicitly claimed, stopped runs MUST be refused!
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: stopped_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 100,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&repeatable_spec).unwrap()),
            })
            .unwrap();
        let exp_stopped_err = runner.claim_run_full(&stopped_run.id).await.unwrap_err();
        assert_eq!(exp_stopped_err.code, ErrorCode::Refused);
        assert_eq!(exp_stopped_err.rule.as_deref(), Some("run_stopped"));
        assert!(
            runner.claim_next_wfq(Some("retry-pool")).await.is_err(),
            "implicit WFQ claim must skip stopped runs"
        );

        // 5e. Atomic `worker_release("parked")` on interrupted non-repeatable checkpoint commits
        //     `WorkerReleased` + `WorkerInterruptionRecorded` + `DecisionOpened` together, and
        //     `WorkerRunner::claim_run_full` exposes the full `WorkerClaimResult` with
        //     `retry_authorization` after human `retry` resolution.
        let parked_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let parked_cp = build_checkpoint_with_limit(
            &git,
            &project,
            &parked_run.id,
            &git.rev_parse(&project, "HEAD").unwrap(),
            &[],
            true,
            TEST_MAX_CHECKPOINT_BYTES,
        )
        .unwrap();
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: parked_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 200,
                is_merge_repair: false,
                source_bundle_digest: Some(src_bundle_digest),
                base_sha: Some(git.rev_parse(&project, "HEAD").unwrap()),
                work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
            })
            .unwrap();
        let (parked_claim_1, _) = runner.claim_run_full(&parked_run.id).await.unwrap();
        assert_eq!(parked_claim_1.lease.lease_epoch, 1);
        runner
            .upload_blob_presigned(
                &parked_run.id,
                1,
                &parked_cp.artifact.bundle_digest,
                &parked_cp.bundle_bytes,
            )
            .await
            .unwrap();
        runner
            .upload_blob_presigned(
                &parked_run.id,
                1,
                &parked_cp.artifact_digest,
                &parked_cp.artifact_json,
            )
            .await
            .unwrap();
        runner
            .append_fenced_events(
                &parked_run.id,
                1,
                vec![EventBody::CheckpointSaved {
                    digest: parked_cp.artifact_digest.clone(),
                    refs: vec![parked_cp.artifact.bundle_digest.clone()],
                }],
            )
            .await
            .unwrap();
        // Inject a failure during decision insertion inside `release_worker_lease_atomic`:
        // proves the lease deactivation, `WorkerReleased`, and decision events roll back atomically!
        let ev_before_fail_inject = engine.events_for_run(&parked_run.id).unwrap().len();
        {
            let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_decision_insert BEFORE INSERT ON decisions
                 BEGIN
                     SELECT RAISE(ABORT, 'injected decision failure');
                 END;",
            )
            .unwrap();
        }
        let injected_fail = rpc_call(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: parked_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 1,
                reason: "parked".into(),
            }),
        )
        .await;
        {
            let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
            conn.execute_batch("DROP TRIGGER IF EXISTS fail_decision_insert;")
                .unwrap();
        }
        assert!(
            injected_fail.is_err(),
            "injected decision insert failure must fail worker.release"
        );
        assert!(
            engine
                .store_arc()
                .get_worker_lease(parked_run.id.as_str())
                .unwrap()
                .is_some(),
            "rolled-back release_worker_lease_atomic must leave worker lease active"
        );
        assert_eq!(
            engine.events_for_run(&parked_run.id).unwrap().len(),
            ev_before_fail_inject,
            "rolled-back release_worker_lease_atomic must commit zero WorkerReleased or interruption events"
        );

        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: parked_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 1,
                reason: "parked".into(),
            }),
        )
        .await;
        let parked_events = engine.events_for_run(&parked_run.id).unwrap();
        assert!(parked_events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::WorkerReleased { .. })));
        let recorded_binding = parked_events
            .iter()
            .find_map(|ev| match &ev.body {
                EventBody::WorkerInterruptionRecorded {
                    decision,
                    lease_epoch,
                    checkpoint_digest,
                    ..
                } => Some((decision.clone(), lease_epoch.0, checkpoint_digest.clone())),
                _ => None,
            })
            .expect("atomic parked release must record WorkerInterruptionRecorded binding");
        assert_eq!(recorded_binding.1, 1);
        assert_eq!(recorded_binding.2, Some(parked_cp.artifact_digest.clone()));
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: parked_run.id.clone(),
                decision_id: recorded_binding.0.clone(),
                option: OptionId::parse("retry").unwrap(),
                text: Some("approve explicit retry".into()),
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            }),
        )
        .await;
        // A pause between approval and pickup keeps the exact job and its single-use grant.
        engine
            .stop_run(&parked_run.id, Actor::engine())
            .await
            .unwrap();
        assert!(runner.claim_run_full(&parked_run.id).await.is_err());
        assert!(runner.claim_next_wfq(Some("retry-pool")).await.is_err());
        engine
            .resume_run(
                &yunta_protocol::methods::RunResumeParams {
                    run_id: parked_run.id.clone(),
                    grant: None,
                    agent_profile_override: None,
                    model: None,
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let full_claim_2 = runner
            .claim_next_wfq(Some("retry-pool"))
            .await
            .expect("resume restores an approved queued command");
        assert_eq!(full_claim_2.lease.run_id, parked_run.id.as_str());
        assert_eq!(full_claim_2.lease.lease_epoch, 2);
        assert_eq!(
            full_claim_2.retry_authorization,
            Some(WorkerRetryAuthorization {
                decision_id: recorded_binding.0.as_str().to_string(),
                checkpoint_digest: Some(parked_cp.artifact_digest),
                lease_epoch: 2,
            }),
            "claim_run_full must return the full WorkerClaimResult including retry_authorization"
        );
        // Stopping a retry revokes its authorization and leaves a fresh decision,
        // even when no new checkpoint reaches the control plane before stop.
        engine
            .stop_run(&parked_run.id, Actor::engine())
            .await
            .unwrap();
        let stop_events = engine.events_for_run(&parked_run.id).unwrap();
        let stopped_decision = stop_events
            .iter()
            .rev()
            .find_map(|ev| match &ev.body {
                EventBody::WorkerInterruptionRecorded {
                    decision,
                    lease_epoch,
                    ..
                } if lease_epoch.0 == 2 => Some(decision.clone()),
                _ => None,
            })
            .expect("stop records a fresh interruption for the active retry");
        assert_ne!(recorded_binding.0, stopped_decision);
        engine
            .resume_run(
                &yunta_protocol::methods::RunResumeParams {
                    run_id: parked_run.id.clone(),
                    grant: None,
                    agent_profile_override: None,
                    model: None,
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        assert!(runner.claim_run_full(&parked_run.id).await.is_err());
        // Choosing stop defers the question until resume. It never grants a retry.
        let stop_args = json!(DecisionResolveParams {
            run_id: parked_run.id.clone(),
            decision_id: stopped_decision.clone(),
            option: OptionId::parse("stop").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        });
        let db = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        let before_stop = engine.events_for_run(&parked_run.id).unwrap();
        db.execute_batch("CREATE TRIGGER fail_stop BEFORE INSERT ON events WHEN NEW.kind='run_stopped' BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
        assert!(
            rpc_call(&disp, &admin, "decision.resolve", stop_args.clone())
                .await
                .is_err()
        );
        db.execute_batch("DROP TRIGGER fail_stop").unwrap();
        assert_eq!(
            engine.events_for_run(&parked_run.id).unwrap(),
            before_stop,
            "a failed stop must not consume its decision"
        );
        let _: Value = rpc_ok(&disp, &admin, "decision.resolve", stop_args).await;
        engine
            .resume_run(
                &yunta_protocol::methods::RunResumeParams {
                    run_id: parked_run.id.clone(),
                    grant: None,
                    agent_profile_override: None,
                    model: None,
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let resumed_decision = engine
            .events_for_run(&parked_run.id)
            .unwrap()
            .into_iter()
            .rev()
            .find_map(|ev| match ev.body {
                EventBody::WorkerInterruptionRecorded { decision, .. } => Some(decision),
                _ => None,
            })
            .unwrap();
        assert_ne!(resumed_decision, stopped_decision);
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: parked_run.id.clone(),
                decision_id: resumed_decision,
                option: OptionId::parse("treat_done").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            }),
        )
        .await;
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: parked_run.id.to_string(),
                work_spec_json: Some(serde_json::to_string(&repeatable_spec).unwrap()),
                ..rb_row.clone()
            })
            .unwrap();
        let next_step = runner.claim_next_wfq(Some("rb-pool")).await.unwrap();
        assert!(next_step.retry_authorization.is_none());
        let outcome = execute_claimed_run(
            &mut runner,
            &next_step,
            Some(tmp.path()),
            true,
            &yunta_testkit::host::host_paths(tmp.path().join("home")),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(outcome.passed && outcome.distilled_output.contains("repeatable"));
        runner
            .release_run(&parked_run.id, next_step.lease.lease_epoch, "done")
            .await
            .unwrap();

        // 5f. Graceful parking of `Waiting` runs with NO checkpoint:
        //     (1) non-repeatable work_spec must open `WorkerInterruptionRecorded` + `DecisionOpened`
        //     (2) repeatable work_spec must re-enqueue in `worker_queue`.
        let waiting_nonrep = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        assert_eq!(waiting_nonrep.status, RunStatus::Waiting);
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: waiting_nonrep.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 300,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
            })
            .unwrap();
        let (wn_claim, _) = runner.claim_run_full(&waiting_nonrep.id).await.unwrap();
        assert_eq!(wn_claim.lease.lease_epoch, 1);
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: waiting_nonrep.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 1,
                reason: "parked".into(),
            }),
        )
        .await;
        let wn_events = engine.events_for_run(&waiting_nonrep.id).unwrap();
        assert!(
            wn_events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::WorkerInterruptionRecorded {
                    lease_epoch,
                    checkpoint_digest: None,
                    ..
                } if lease_epoch.0 == 1
            )),
            "parking a Waiting run with non-repeatable work_spec and no checkpoint must record WorkerInterruptionRecorded"
        );
        assert!(
            !engine
                .store_arc()
                .list_worker_queue(None)
                .unwrap()
                .iter()
                .any(|q| q.run_id == waiting_nonrep.id.as_str()),
            "parking a Waiting non-repeatable run must not auto-requeue"
        );

        let waiting_rep = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        assert_eq!(waiting_rep.status, RunStatus::Waiting);
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: waiting_rep.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 310,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&repeatable_spec).unwrap()),
            })
            .unwrap();
        let (wr_claim, _) = runner.claim_run_full(&waiting_rep.id).await.unwrap();
        assert_eq!(wr_claim.lease.lease_epoch, 1);
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: waiting_rep.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 1,
                reason: "parked".into(),
            }),
        )
        .await;
        assert!(
            engine
                .store_arc()
                .list_worker_queue(None)
                .unwrap()
                .iter()
                .any(|q| q.run_id == waiting_rep.id.as_str()),
            "parking a Waiting repeatable run with no checkpoint must re-enqueue it"
        );
        engine
            .stop_run(&waiting_rep.id, Actor::engine())
            .await
            .unwrap();

        // 5g. Sequence-change optimistic concurrency AND transient blob I/O deferral retain
        //     the active lease intact without silently classifying an unreadable checkpoint.
        let io_run = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let io_cp = build_checkpoint_with_limit(
            &git,
            &project,
            &io_run.id,
            &git.rev_parse(&project, "HEAD").unwrap(),
            &[],
            true,
            TEST_MAX_CHECKPOINT_BYTES,
        )
        .unwrap();
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: io_run.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 320,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&repeatable_spec).unwrap()),
            })
            .unwrap();
        let (io_claim, _) = runner.claim_run_full(&io_run.id).await.unwrap();
        assert_eq!(io_claim.lease.lease_epoch, 1);
        let live_seq = engine
            .events_for_run(&io_run.id)
            .unwrap()
            .last()
            .map_or(0, |ev| ev.seq.get());
        let seq_mismatch = engine
            .store_arc()
            .release_worker_lease_atomic(
                &io_run.id,
                &wid,
                1,
                Some(live_seq.saturating_sub(1)),
                Timestamp::from_millis(FIXED_NOW_MS + 325),
                Vec::new(),
                Vec::new(),
                None,
            )
            .unwrap();
        assert_eq!(
            seq_mismatch,
            yunta_store::traits::AtomicLeaseTransition::SequenceChanged,
            "stale expected_last_seq must return SequenceChanged without releasing the lease"
        );
        assert!(
            engine
                .store_arc()
                .get_worker_lease(io_run.id.as_str())
                .unwrap()
                .is_some(),
            "SequenceChanged must leave the active lease intact"
        );
        let io_cp_digest = engine
            .save_checkpoint(&io_run.id, &io_cp.artifact, &[])
            .unwrap();
        // Replace the stored checkpoint blob file with a directory so LocalBlobStore::get
        // returns transient `StoreError::Io` rather than `ObjectNotFound`.
        let io_hex = io_cp_digest.hex();
        let io_blob_path = data.join("objects").join(&io_hex[..2]).join(io_hex);
        std::fs::remove_file(&io_blob_path).unwrap();
        std::fs::create_dir_all(&io_blob_path).unwrap();
        let stale = engine
            .worker_release(&WorkerReleaseParams {
                run_id: io_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 2,
                reason: "parked".into(),
            })
            .unwrap_err();
        assert_eq!(stale.rule.as_deref(), Some("stale_lease"));
        let stale = engine
            .worker_mark_lost_and_redispatch(&io_run.id, &wid, 2, "late", &wid)
            .unwrap_err();
        assert_eq!(stale.rule.as_deref(), Some("stale_lease"));
        let io_rel_err = rpc_call(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: io_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 1,
                reason: "parked".into(),
            }),
        )
        .await;
        assert!(
            io_rel_err.is_err(),
            "transient blob I/O error during worker.release must fail without releasing lease"
        );
        assert!(
            engine
                .store_arc()
                .get_worker_lease(io_run.id.as_str())
                .unwrap()
                .is_some(),
            "lease must remain active after transient blob I/O failure during worker.release"
        );
        let io_reaped = engine
            .worker_reap_stale_leases(
                FIXED_NOW_MS + TEST_LEASE_TIMEOUT_MS + 5_000,
                TEST_LEASE_TIMEOUT_MS,
            )
            .unwrap();
        assert!(
            !io_reaped.iter().any(|(id, _, _)| id == &io_run.id),
            "transient blob I/O error during stale reap must retain the lease for next tick"
        );
        assert!(
            engine
                .store_arc()
                .get_worker_lease(io_run.id.as_str())
                .unwrap()
                .is_some(),
            "lease must remain active after transient blob I/O deferral during stale reap"
        );
        std::fs::remove_dir(&io_blob_path).unwrap();
        let _: Value = rpc_ok(
            &disp,
            &admin,
            "worker.release",
            json!(WorkerReleaseParams {
                run_id: io_run.id.clone(),
                worker_id: wid.clone(),
                lease_epoch: 1,
                reason: "done".into(),
            }),
        )
        .await;

        // 5h. Hard-loss `worker_mark_lost_and_redispatch` enforces owner+epoch fencing (a late
        //     epoch 1 report cannot displace epoch 2) AND refuses automatic redispatch on
        //     non-repeatable work_spec (opening the standard human interruption decision instead).
        let hard_loss_rep = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        let wid_other = "01JABCDEFGHJKMNPQRSTVWXY88";
        let wid_third = "01JABCDEFGHJKMNPQRSTVWXY89";
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: hard_loss_rep.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 330,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&repeatable_spec).unwrap()),
            })
            .unwrap();
        let (hl_claim_1, _) = runner.claim_run_full(&hard_loss_rep.id).await.unwrap();
        assert_eq!(hl_claim_1.lease.lease_epoch, 1);
        engine
            .worker_mark_lost_and_redispatch(&hard_loss_rep.id, &wid, 1, "timeout", "invalid")
            .expect_err("invalid replacement must leave the original lease active");
        engine
            .worker_verify_active_lease(&hard_loss_rep.id, &wid, 1)
            .unwrap();
        let (hl_lease_2, _) = engine
            .worker_mark_lost_and_redispatch(&hard_loss_rep.id, &wid, 1, "SIGKILL", wid_other)
            .unwrap();
        assert_eq!(hl_lease_2.worker_id, wid_other);
        assert_eq!(hl_lease_2.lease_epoch, 2);
        let lost_count_before_stale = engine
            .events_for_run(&hard_loss_rep.id)
            .unwrap()
            .iter()
            .filter(|ev| matches!(ev.body, EventBody::WorkerLost { .. }))
            .count();
        let stale_loss_err = engine
            .worker_mark_lost_and_redispatch(&hard_loss_rep.id, &wid, 1, "late-report", wid_third)
            .expect_err("stale epoch 1 loss report must not displace active epoch 2");
        assert_eq!(stale_loss_err.code, ErrorCode::Conflict);
        assert_eq!(stale_loss_err.rule.as_deref(), Some("stale_lease"));
        let active_after_stale = engine
            .store_arc()
            .get_worker_lease(hard_loss_rep.id.as_str())
            .unwrap()
            .expect("healthy epoch 2 lease must remain active");
        assert_eq!(active_after_stale.worker_id, wid_other);
        assert_eq!(active_after_stale.lease_epoch, 2);
        assert_eq!(
            engine
                .events_for_run(&hard_loss_rep.id)
                .unwrap()
                .iter()
                .filter(|ev| matches!(ev.body, EventBody::WorkerLost { .. }))
                .count(),
            lost_count_before_stale,
            "stale loss report must not append a spurious WorkerLost event"
        );

        // A delayed interrupt from another pod cannot follow the run to a new lease.
        engine.worker_queue_control_signal(
            &hard_loss_rep.id,
            &wid,
            1,
            yunta_domain::cluster::WorkerControlSignal::Interrupt,
        );
        let signals = engine
            .worker_poll_control_signals(&yunta_protocol::methods::WorkerControlStreamParams {
                run_id: hard_loss_rep.id.clone(),
                worker_id: wid_other.to_string(),
                lease_epoch: 2,
            })
            .unwrap();
        assert!(signals.signals.is_empty());
        // A failed replacement claim must leave a recoverable queue entry.
        let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_replacement BEFORE UPDATE ON worker_leases
            WHEN NEW.active = 1 BEGIN SELECT RAISE(ABORT, 'replacement failed'); END;",
        )
        .unwrap();
        engine
            .worker_mark_lost_and_redispatch(&hard_loss_rep.id, wid_other, 2, "timeout", wid_third)
            .unwrap_err();
        conn.execute_batch("DROP TRIGGER fail_replacement").unwrap();
        let recovery = engine
            .store_arc()
            .list_worker_queue(None)
            .unwrap()
            .into_iter()
            .find(|row| row.run_id == hard_loss_rep.id.as_str())
            .unwrap();
        assert_eq!(
            recovery.work_spec_json,
            Some(serde_json::to_string(&repeatable_spec).unwrap())
        );
        let mut corrupt = recovery.clone();
        corrupt.work_spec_json = Some("{".into());
        engine.store_arc().enqueue_worker_run(&corrupt).unwrap();
        assert!(runner.claim_run_full(&hard_loss_rep.id).await.is_err());
        assert!(runner.claim_next_wfq(Some(&recovery.pool)).await.is_err());
        let healthy = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: healthy.id.as_str().into(),
                enqueued_at_ms: recovery.enqueued_at_ms + 1,
                ..recovery.clone()
            })
            .unwrap();
        let next = runner
            .claim_next_wfq(Some(&recovery.pool))
            .await
            .expect("invalid queue data cannot starve another run");
        assert_eq!(next.lease.run_id, healthy.id.as_str());
        runner
            .release_run(&healthy.id, next.lease.lease_epoch, "done")
            .await
            .unwrap();
        assert!(engine
            .store_arc()
            .list_worker_queue(Some(&recovery.pool))
            .unwrap()
            .iter()
            .any(
                |row| row.run_id == corrupt.run_id && row.work_spec_json == corrupt.work_spec_json
            ));
        engine.store_arc().enqueue_worker_run(&recovery).unwrap();
        let recovered = runner.claim_next_wfq(Some(&recovery.pool)).await.unwrap();
        assert_eq!(recovered.lease.lease_epoch, 3);
        runner
            .release_run(&hard_loss_rep.id, 3, "done")
            .await
            .unwrap();

        let hard_loss_nonrep = engine
            .start_run(
                &RunRequest {
                    workflow: "wf-gate".into(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        engine
            .store_arc()
            .enqueue_worker_run(&WorkerQueueRow {
                run_id: hard_loss_nonrep.id.as_str().to_string(),
                project_id: "default".into(),
                pool: "retry-pool".into(),
                priority: QueuePriority::Normal,
                enqueued_at_ms: FIXED_NOW_MS + 340,
                is_merge_repair: false,
                source_bundle_digest: None,
                base_sha: None,
                work_spec_json: Some(serde_json::to_string(&work_spec).unwrap()),
            })
            .unwrap();
        let (hln_claim, _) = runner.claim_run_full(&hard_loss_nonrep.id).await.unwrap();
        assert_eq!(hln_claim.lease.lease_epoch, 1);
        let nonrep_loss_err = engine
            .worker_mark_lost_and_redispatch(&hard_loss_nonrep.id, &wid, 1, "SIGKILL", wid_other)
            .expect_err("non-repeatable hard loss must refuse silent redispatch");
        assert_eq!(nonrep_loss_err.code, ErrorCode::Refused);
        assert_eq!(
            nonrep_loss_err.rule.as_deref(),
            Some("run_awaiting_human_authorization")
        );
        assert!(
            engine
                .store_arc()
                .get_worker_lease(hard_loss_nonrep.id.as_str())
                .unwrap()
                .is_none(),
            "non-repeatable hard loss must deactivate the lost lease without leasing replacement"
        );
        let hln_events = engine.events_for_run(&hard_loss_nonrep.id).unwrap();
        assert!(hln_events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::WorkerLost { .. })));
        assert!(hln_events
            .iter()
            .any(|ev| matches!(ev.body, EventBody::WorkerInterruptionRecorded { .. })));
    }
    .await;
}
