//! Server contract tests for outer `DaemonService` local Maintenance Mode,
//! atomic `Maintenance -> Ready` transitions preserving live Unix/WebSocket pushes,
//! browser session cookies, single `LocalWeb` listener ownership, build identity,
//! lock release ordering, lost `signing.key` recovery vs tampered signature fail-closed,
//! remote redaction hygiene, and `HttpClient::server_info().role`.

#![cfg(unix)]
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
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use yunta_client::http::HttpClient;
use yunta_client::socket::UnixSocketClient;
use yunta_domain::event::{Actor, Event, EventBody, Surface};
use yunta_domain::id::{Digest, ProjectId, RunId, Seq, Timestamp, WorkflowName};
use yunta_domain::policy::{OrgPolicy, SignedPolicyBundle};
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::trust::DaemonCaBundle;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AckResult, DaemonStopParams, DiagnoseBundle, InitializeResult, Role, RunRequest,
    TokenCreateParams, TokenCreatedView, TokenPurpose,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    DaemonStatusView, MigrationApplyParams, MigrationApplyResult, MigrationDomain,
    MigrationPlanView, MigrationRisk, RunView,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::gateway::GatewayConfig;
use yunta_server::http::RemoteServer;
use yunta_server::maintenance::{
    build_sqlite_migration_plan, sanitize_plan_for_remote, DaemonRuntimeConfig, DaemonService,
    MaintenanceContext, MIGRATION_ID_POLICY_BUNDLE_RECOVERY, MIGRATION_ID_SQLITE_SCHEMA,
};
use yunta_server::outbox::WebhookWorkerConfig;
use yunta_server::policy::{inspect_persisted_policy_bundle, PolicyAttachError, PolicyManager};
use yunta_server::socket::{
    DaemonLock, DaemonLockMetadata, LocalDaemon, LocalDaemonOptions, DEFAULT_WATCHDOG_INTERVAL,
};
use yunta_store::backend::ControlStore;
use yunta_store::lock::DatabaseFileLock;
use yunta_store::migrations::inspect_sqlite_readonly;
use yunta_store::traits::EventStore;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
}

fn setup_git_project_with_workflow(dir: &Path) {
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::write(dir.join("README.md"), "maintenance contract\n").unwrap();
    std::fs::write(dir.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        dir.join(".yunta/workflows/gateflow.yaml"),
        r#"version: 1
description: Simple gate workflow
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: yes, label: Approve }
"#,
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
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }
}

/// A gateway configuration the Ready dispatcher accepts.
fn working_gateway() -> GatewayConfig {
    GatewayConfig {
        enabled: true,
        upstream_endpoint: "https://api.example.invalid".into(),
        upstream_path: "/messages".into(),
        provider_api_key: "sk-ant-secret-gw-key".into(),
        provider_header: "x-api-key".into(),
    }
}

fn build_drifted_maintenance_context(
    tmp: &TempDir,
    gateway: GatewayConfig,
    seed_running_run: bool,
) -> (MaintenanceContext, std::path::PathBuf, std::path::PathBuf) {
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project_with_workflow(&project);
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let db_path = data.join("yunta.db");
    let socket_path = tmp.path().join("daemon.sock");

    // Initialize clean schema-8 database, optionally seed an interrupted Running run,
    // then drop additive `tokens.local_person` to produce real physical schema drift.
    {
        let store = ControlStore::open_sqlite(&db_path).unwrap();
        if seed_running_run {
            let run_id = RunId::from_parts(1_760_000_000_001, 1);
            let ev = Event {
                run: run_id,
                seq: Seq::FIRST,
                at: Timestamp::from_millis(1_760_000_000_001),
                actor: Actor::person("alice", Surface::Cli),
                body: EventBody::RunCreated {
                    target: None,
                    project: ProjectId::example(),
                    workflow: WorkflowName::parse("gateflow").unwrap(),
                    workflow_digest: Digest::of_bytes(b"wf"),
                    config: Box::default(),
                    base_sha: "HEAD".into(),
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
            };
            store.append(&ev).unwrap();
        }
    }
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("ALTER TABLE tokens DROP COLUMN local_person;")
            .unwrap();
    }

    let insp = inspect_sqlite_readonly(&db_path).unwrap();
    let kp = PolicyManager::load_existing_keypair(&data).unwrap();
    let initial_plan =
        build_sqlite_migration_plan(&db_path, &data, true, &insp, kp.as_ref()).unwrap();
    assert!(initial_plan.maintenance_mode);
    assert!(!initial_plan.ready);
    assert!(initial_plan
        .items
        .iter()
        .any(|i| i.id == MIGRATION_ID_SQLITE_SCHEMA));

    let runtime_cfg = DaemonRuntimeConfig {
        connector_forges: Default::default(),
        connector_installer: None,
        build_id: Some("build-maint-test".into()),
        exe_path: Some("/usr/local/bin/yunta".into()),
        exe_fingerprint: Some("fp-maint-test".into()),
        env_backend_pref: Some("inmemory".into()),
        storage_secrets: vec!["top-secret-storage-token".into()],
        oidc_verifier: None,
        ca_bundle: DaemonCaBundle::default(),
        gateway: Some(gateway),
        webhook_cfg: WebhookWorkerConfig::default(),
        schedule_poll: Duration::from_secs(30),
        receipt_renderer: None,
        remote_mode: false,
        price_lists: None,
    };

    let ctx = MaintenanceContext {
        project_root: project,
        person_dir: person,
        data_dir: data,
        db_path: db_path.clone(),
        socket_path: socket_path.clone(),
        actor_id: "alice".into(),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("home")),
        forge: Arc::new(InMemoryForge::new()),
        forge_factory: None,
        clock: fixed_clock(),
        runtime_cfg,
        reason: "schema drift detected: missing columns: tokens.local_person".into(),
        initial_plan,
    };
    (ctx, db_path, socket_path)
}

#[tokio::test]
async fn maintenance_mode_preserves_live_unix_and_ws_pushes_cookies_local_web_build_info_and_lock_order(
) {
    let tmp = TempDir::new().unwrap();
    let (ctx, db_path, socket_path) =
        build_drifted_maintenance_context(&tmp, working_gateway(), true);
    let service = DaemonService::new_maintenance(ctx);

    let sock_lock = DaemonLock::try_acquire(
        &socket_path,
        &DaemonLockMetadata::current(
            service.build_id(),
            service.exe_path(),
            service.exe_fingerprint(),
        ),
    )
    .unwrap();
    let db_lock = DatabaseFileLock::try_acquire(&db_path).unwrap();

    // Another acquirer must observe yunta.db.lock held while daemon owns it.
    assert!(DatabaseFileLock::try_acquire(&db_path)
        .err()
        .expect("db lock held")
        .is_locked());

    let daemon = LocalDaemon::bind_with_service_and_locks(
        socket_path.clone(),
        sock_lock,
        Some(db_lock),
        Arc::clone(&service),
        LocalDaemonOptions {
            watchdog_interval: DEFAULT_WATCHDOG_INTERVAL,
            idle_exit: None,
        },
    )
    .await
    .unwrap();

    // 1. Connect Unix socket client during Maintenance Mode.
    let unix_client = UnixSocketClient::connect(&socket_path, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let init_before = unix_client.server_info().clone();
    assert!(init_before.maintenance_reason.is_some());
    assert_eq!(init_before.build_id.as_deref(), Some("build-maint-test"));
    assert_eq!(
        init_before.exe_path.as_deref(),
        Some("/usr/local/bin/yunta")
    );
    assert_eq!(
        init_before.exe_fingerprint.as_deref(),
        Some("fp-maint-test")
    );

    // 2. Non-maintenance RPC returns Unavailable(migration_required); diagnose & plan succeed with zero DB readers.
    let start_err = unix_client
        .call::<_, RunView>(
            "run.start",
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "gateflow".into(),
                request: None,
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
            },
        )
        .await
        .unwrap_err();
    assert_eq!(start_err.code, ErrorCode::Unavailable);
    assert_eq!(start_err.rule.as_deref(), Some("migration_required"));

    let diag: DiagnoseBundle = unix_client
        .call("daemon.diagnose", &json!({}))
        .await
        .unwrap();
    assert!(diag.run_event_kinds.is_empty());

    let plan: MigrationPlanView = unix_client
        .call("migration.plan", &json!({}))
        .await
        .unwrap();
    assert!(plan.maintenance_mode);
    assert!(!plan.ready);
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].id, MIGRATION_ID_SQLITE_SCHEMA);

    // 3. Service and GateLink tokens are refused during Maintenance, while local Admin Web token succeeds!
    let svc_tok_err = unix_client
        .call::<_, TokenCreatedView>(
            "token.create",
            &TokenCreateParams {
                name: "ci".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(svc_tok_err.code, ErrorCode::Unavailable);
    assert_eq!(svc_tok_err.rule.as_deref(), Some("migration_required"));

    let gate_tok_err = unix_client
        .call::<_, TokenCreatedView>(
            "token.create",
            &TokenCreateParams {
                name: "gate".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::GateLink,
                expires_at_ms: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(gate_tok_err.code, ErrorCode::Unavailable);
    assert_eq!(gate_tok_err.rule.as_deref(), Some("migration_required"));

    let remote_admin = AuthContext::remote_principal("remote-admin".into(), Role::Admin, None);
    let remote_web_resp = service
        .handle_with_auth(
            RpcRequest::new(
                RpcId::Number(98),
                "token.create",
                serde_json::to_value(TokenCreateParams {
                    name: "remote-web".into(),
                    role: Role::Admin,
                    project: None,
                    purpose: TokenPurpose::Web,
                    expires_at_ms: None,
                })
                .unwrap(),
            ),
            Surface::Cli,
            &remote_admin,
        )
        .await;
    assert_eq!(
        remote_web_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::Unavailable.json_rpc_code())
    );

    let web_tok: TokenCreatedView = unix_client
        .call(
            "token.create",
            &TokenCreateParams {
                name: "open-maint".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::Web,
                expires_at_ms: None,
            },
        )
        .await
        .unwrap();
    let web_url = web_tok.web_url.expect("local web listener bound");
    let local_web_addr_before = service.local_web_addr().expect("local web addr");

    // 4. Redeem `?t=` to obtain session cookie, verify `/rpc` cookie works, and open a live WS connection BEFORE transition.
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let login_resp = http.get(&web_url).send().await.unwrap();
    assert_eq!(login_resp.status(), reqwest::StatusCode::SEE_OTHER);
    let set_cookie = login_resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

    let rpc_url = format!("http://{local_web_addr_before}/rpc");
    let origin = format!("http://{local_web_addr_before}");
    let rpc_maint = http
        .post(&rpc_url)
        .header("origin", &origin)
        .header("cookie", &cookie_pair)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"daemon.status","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(rpc_maint.status(), reqwest::StatusCode::OK);
    let rpc_maint_json: Value = rpc_maint.json().await.unwrap();
    assert!(rpc_maint_json["result"]["maintenance_reason"].is_string());

    // Open WebSocket client on the loopback listener during Maintenance Mode and subscribe to `runs`.
    let mut ws_req = format!("ws://{local_web_addr_before}/ws")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    ws_req
        .headers_mut()
        .insert("Cookie", HeaderValue::from_str(&cookie_pair).unwrap());
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();

    // Subscribe BOTH the Unix socket client AND the WebSocket client BEFORE transition.
    let mut unix_notifs = unix_client.subscribe_notifications();
    unix_client.subscribe("runs", None).await.unwrap();

    ws_stream
        .send(WsMessage::Text(
            json!({"jsonrpc":"2.0","id":10,"method":"subscribe","params":{"topic":"runs"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let ws_sub_ack = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ws_sub_json: Value = serde_json::from_str(ws_sub_ack.to_text().unwrap()).unwrap();
    assert!(ws_sub_json.get("error").is_none());

    // 5. RBAC enforcement: Viewer and Runner cannot invoke `migration.apply`.
    for denied_role in [Role::Viewer, Role::Runner] {
        let auth = AuthContext::remote_principal("user".into(), denied_role, None);
        let resp = service
            .handle_with_auth(
                RpcRequest::new(RpcId::Number(99), "migration.apply", json!({})),
                Surface::Cli,
                &auth,
            )
            .await;
        assert_eq!(
            resp.error.as_ref().map(|e| e.code),
            Some(ErrorCode::Forbidden.json_rpc_code())
        );
    }

    // 6. Apply migrations as local Admin -> repairs DB, transitions atomically Maintenance -> Ready!
    let apply_res: MigrationApplyResult = unix_client
        .call("migration.apply", &MigrationApplyParams::default())
        .await
        .unwrap();
    assert!(apply_res.ok);
    assert!(apply_res.maintenance_cleared);
    assert!(apply_res.remaining.is_empty());
    assert_eq!(apply_res.applied.len(), 1);
    let backup_path = apply_res.applied[0]
        .backup_path
        .as_ref()
        .expect("local backup path");
    assert!(Path::new(backup_path).is_file());

    // 7. Post-transition parity: build info byte-identical, gateway active, browser cookie survives with zero 401,
    //    single LocalWeb listener reused with exact same SocketAddr!
    let init_after: InitializeResult = unix_client
        .call(
            "initialize",
            &json!({
                "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                "client_name": "test",
                "client_version": "0.1.0",
                "surface": "cli"
            }),
        )
        .await
        .unwrap();
    assert!(init_after.maintenance_reason.is_none());
    assert_eq!(init_after.build_id, init_before.build_id);
    assert_eq!(init_after.exe_path, init_before.exe_path);
    assert_eq!(init_after.exe_fingerprint, init_before.exe_fingerprint);

    let ready_disp = daemon.ready_dispatcher().expect("transitioned to Ready");
    assert!(
        ready_disp.gateway().is_enabled(),
        "configure_dispatcher must activate gateway across Maintenance -> Ready"
    );

    let rpc_ready = http
        .post(&rpc_url)
        .header("origin", &origin)
        .header("cookie", &cookie_pair)
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"daemon.status","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        rpc_ready.status(),
        reqwest::StatusCode::OK,
        "browser session cookie must survive Maintenance -> Ready with zero 401"
    );
    let rpc_ready_json: Value = rpc_ready.json().await.unwrap();
    assert!(rpc_ready_json["result"]["maintenance_reason"].is_null());

    let web_tok_after: TokenCreatedView = unix_client
        .call(
            "token.create",
            &TokenCreateParams {
                name: "open-ready".into(),
                role: Role::Admin,
                project: None,
                purpose: TokenPurpose::Web,
                expires_at_ms: None,
            },
        )
        .await
        .unwrap();
    assert!(web_tok_after
        .web_url
        .as_deref()
        .unwrap()
        .starts_with(&format!("http://{local_web_addr_before}/?t=")));
    assert_eq!(service.local_web_addr(), Some(local_web_addr_before));

    // 8. Live push continuity across Maintenance -> Ready: start a run and assert BOTH the
    //    existing Unix socket client AND the existing WebSocket client receive `run_changed` without reconnecting!
    let started_run: RunView = unix_client
        .call(
            "run.start",
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "gateflow".into(),
                request: None,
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
            },
        )
        .await
        .unwrap();

    let unix_got_push = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(notif) = unix_notifs.recv().await {
                if notif.params.get("kind").and_then(Value::as_str) == Some("run_changed")
                    && notif.params["change"].get("run_id").and_then(Value::as_str)
                        == Some(started_run.id.as_str())
                {
                    return true;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        unix_got_push,
        "existing Unix socket subscriber must receive live run_changed push after Maintenance -> Ready"
    );

    let ws_got_push = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = ws_stream.next().await {
            if let Ok(txt) = frame.to_text() {
                if let Ok(val) = serde_json::from_str::<Value>(txt) {
                    if val.get("method").and_then(Value::as_str) == Some("subscription.event")
                        && val["params"].get("kind").and_then(Value::as_str) == Some("run_changed")
                        && val["params"]["change"]
                            .get("run_id")
                            .and_then(Value::as_str)
                            == Some(started_run.id.as_str())
                    {
                        return true;
                    }
                }
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        ws_got_push,
        "existing WebSocket subscriber must receive live run_changed push after Maintenance -> Ready"
    );

    // 9. Stop daemon cleanly and verify lock release order: yunta.db.lock is immediately free!
    drop(ws_stream);
    drop(unix_client);
    daemon.stop().await;

    let _reacquired_db_lock = DatabaseFileLock::try_acquire(&db_path)
        .expect("LocalDaemon::stop must release yunta.db.lock before returning");
    assert!(!DaemonLock::is_locked(&socket_path));
}

#[tokio::test]
async fn ready_setup_failure_during_transition_keeps_daemon_in_maintenance_mode() {
    let tmp = TempDir::new().unwrap();
    let bad_gateway = GatewayConfig {
        provider_header: "not a header name".into(),
        ..working_gateway()
    };
    let (ctx, _db_path, _socket_path) = build_drifted_maintenance_context(&tmp, bad_gateway, false);
    let service = DaemonService::new_maintenance(ctx);

    let resp = service
        .handle(
            RpcRequest::new(RpcId::Number(1), "migration.apply", json!({})),
            Surface::Cli,
        )
        .await;
    assert_eq!(
        resp.error.as_ref().and_then(|e| e.data.rule.as_deref()),
        Some("invalid_gateway_header"),
        "a gateway the Ready dispatcher cannot configure must fail the transition: {:?}",
        resp.error
    );
    assert!(
        service.ready_dispatcher().is_none(),
        "daemon must remain in Maintenance Mode when Ready setup fails"
    );

    // `daemon.stop { only_if_idle: true }` still succeeds cleanly in Maintenance Mode.
    let stop_resp = service
        .handle(
            RpcRequest::new(
                RpcId::Number(2),
                "daemon.stop",
                serde_json::to_value(DaemonStopParams { only_if_idle: true }).unwrap(),
            ),
            Surface::Cli,
        )
        .await;
    assert!(stop_resp.error.is_none());
    let ack: AckResult = serde_json::from_value(stop_resp.result.unwrap()).unwrap();
    assert!(ack.ok);
}

#[tokio::test]
async fn lost_signing_key_recovers_via_maintenance_while_tampered_same_key_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project_with_workflow(&project);
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let db_path = data.join("yunta.db");
    let socket_path = tmp.path().join("daemon.sock");

    // 1. Save a valid signed OrgPolicy bundle, then delete `signing.key` to simulate lost local key.
    {
        let store = Arc::new(ControlStore::open_sqlite(&db_path).unwrap());
        let pm = PolicyManager::load_or_create(&data).unwrap();
        pm.attach_store(Arc::clone(&store), &project).unwrap();
        pm.save_policy(OrgPolicy::default(), 1_760_000_000_000, None, false)
            .unwrap();
    }
    let key_path = data.join("signing.key");
    assert!(key_path.is_file());
    std::fs::remove_file(&key_path).unwrap();

    // 2. Read-only inspection creates ZERO signing.key file and emits `store.policy_bundle_recovery`.
    let insp = inspect_sqlite_readonly(&db_path).unwrap();
    let kp_none = PolicyManager::load_existing_keypair(&data).unwrap();
    assert!(kp_none.is_none());
    assert!(
        !key_path.exists(),
        "load_existing_keypair must never create signing.key on disk"
    );

    let plan = build_sqlite_migration_plan(&db_path, &data, true, &insp, None).unwrap();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].id, MIGRATION_ID_POLICY_BUNDLE_RECOVERY);
    assert_eq!(plan.items[0].domain, MigrationDomain::PolicyState);
    assert_eq!(plan.items[0].risk, MigrationRisk::PolicyReset);

    // 3. Boot DaemonService into Maintenance Mode and apply `store.policy_bundle_recovery`.
    let service = DaemonService::new_maintenance(MaintenanceContext {
        project_root: project,
        person_dir: person,
        data_dir: data.clone(),
        db_path: db_path.clone(),
        socket_path,
        actor_id: "alice".into(),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(tmp.path().join("home")),
        forge: Arc::new(InMemoryForge::new()),
        forge_factory: None,
        clock: fixed_clock(),
        runtime_cfg: DaemonRuntimeConfig::default(),
        reason: "persisted policy_state missing matching signing.key".into(),
        initial_plan: plan,
    });
    let apply_resp = service
        .handle(
            RpcRequest::new(
                RpcId::Number(1),
                "migration.apply",
                serde_json::to_value(MigrationApplyParams {
                    ids: vec![MIGRATION_ID_POLICY_BUNDLE_RECOVERY.into()],
                    include_advisory: false,
                    expected_revisions: BTreeMap::new(),
                })
                .unwrap(),
            ),
            Surface::Cli,
        )
        .await;
    assert!(apply_resp.error.is_none(), "err: {:?}", apply_resp.error);
    let applied: MigrationApplyResult = serde_json::from_value(apply_resp.result.unwrap()).unwrap();
    assert!(applied.maintenance_cleared);
    assert!(
        key_path.is_file(),
        "recovery must generate a fresh signing.key"
    );
    assert!(service.ready_dispatcher().is_some());

    // 4. Same-key tampered signature MUST ALWAYS fail closed (never offered as policy_bundle_recovery!).
    let existing_kp = PolicyManager::load_existing_keypair(&data)
        .unwrap()
        .expect("fresh keypair");
    let mut bundle =
        existing_kp.sign_bundle(OrgPolicy::default(), 1_760_000_000_000, 1_760_003_600_000);
    bundle.signature_hex = "00".repeat(64);
    let tampered_json = serde_json::to_string(&bundle).unwrap();
    let err =
        inspect_persisted_policy_bundle(Some(&tampered_json), Some(&existing_kp)).unwrap_err();
    assert!(matches!(err, PolicyAttachError::SignatureInvalid { .. }));

    // Persisting tampered same-key bundle causes `build_sqlite_migration_plan` to fail closed!
    {
        let disp = service.ready_dispatcher().unwrap();
        disp.engine()
            .store_arc()
            .save_policy_bundle_json(&tampered_json, 1_760_000_000_000)
            .unwrap();
    }
    let tampered_insp = inspect_sqlite_readonly(&db_path).unwrap();
    let plan_err =
        build_sqlite_migration_plan(&db_path, &data, true, &tampered_insp, Some(&existing_kp))
            .unwrap_err();
    assert_eq!(plan_err.code, ErrorCode::Refused);
    assert_eq!(plan_err.rule.as_deref(), Some("policy_bundle_invalid"));
    // Ensure SignedPolicyBundle import stays exercised cleanly.
    let _: SignedPolicyBundle = bundle;
}

#[tokio::test]
async fn remote_http_maintenance_endpoints_role_negotiation_and_person_migration_redaction() {
    let tmp = TempDir::new().unwrap();
    let (ctx, _db_path, _socket_path) =
        build_drifted_maintenance_context(&tmp, working_gateway(), false);
    let maint_service = DaemonService::new_maintenance(ctx);
    let maint_http = RemoteServer::bind_service(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        Arc::clone(&maint_service),
    )
    .await
    .unwrap();
    let maint_addr = maint_http.local_addr();
    let raw_http = reqwest::Client::new();

    // /healthz -> 200 OK with mode == "maintenance"
    let hz = raw_http
        .get(format!("http://{maint_addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(hz.status(), reqwest::StatusCode::OK);
    let hz_json: Value = hz.json().await.unwrap();
    assert_eq!(hz_json["ok"], json!(true));
    assert_eq!(hz_json["mode"], json!("maintenance"));

    // /metrics and /blobs -> 503 Service Unavailable (migration_required)
    let metrics_resp = raw_http
        .get(format!("http://{maint_addr}/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        metrics_resp.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let metrics_err: Value = metrics_resp.json().await.unwrap();
    assert_eq!(metrics_err["rule"], json!("migration_required"));

    let digest = Digest::of_bytes(b"hello");
    let blob_resp = raw_http
        .get(format!("http://{maint_addr}/blobs/{}", digest.as_str()))
        .send()
        .await
        .unwrap();
    assert_eq!(blob_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    maint_http.stop().await;

    // Now test Ready RemoteServer: HttpClient::server_info().role + remote migration hygiene!
    let tmp2 = TempDir::new().unwrap();
    let project = tmp2.path().join("project");
    let person = tmp2.path().join("person");
    let data = tmp2.path().join("data");
    setup_git_project_with_workflow(&project);
    std::fs::create_dir_all(&person).unwrap();
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp2.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(Dispatcher::new(engine, data.join("d.sock"), "alice".into()).unwrap());
    let admin_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "admin-ci".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let viewer_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "viewer-ci".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let url = format!("http://{}", remote.local_addr());

    let admin_client = HttpClient::connect(&url, &admin_tok.token, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert_eq!(admin_client.server_info().role, Role::Admin);
    assert_eq!(admin_client.role(), Role::Admin);

    let viewer_client = HttpClient::connect(&url, &viewer_tok.token, "test", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert_eq!(viewer_client.server_info().role, Role::Viewer);
    assert_eq!(viewer_client.role(), Role::Viewer);

    // Remote `migration.plan` returns ready plan and `migration.apply` refuses `config.person.*` with Forbidden.
    let plan: MigrationPlanView = admin_client
        .call("migration.plan", &json!({}))
        .await
        .unwrap();
    assert!(plan.ready);
    assert!(plan.items.iter().all(|i| i.backup_path.is_none()));

    let person_err = admin_client
        .call::<_, MigrationApplyResult>(
            "migration.apply",
            &MigrationApplyParams {
                ids: vec!["config.person.auto_models".into()],
                include_advisory: false,
                expected_revisions: BTreeMap::new(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(person_err.code, ErrorCode::Forbidden);

    // Sanity check `daemon.status` over remote HTTP returns `maintenance_reason: None`.
    let status: DaemonStatusView = admin_client
        .call("daemon.status", &json!({}))
        .await
        .unwrap();
    assert!(status.maintenance_reason.is_none());

    // Verify remote hygiene sanitization: strips `config.person.*`, strips `backup_path`, redacts secrets.
    let mut raw_plan = MigrationPlanView {
        ready: false,
        maintenance_mode: false,
        schema_version: 8,
        supported_schema_version: 8,
        projection_version: 1,
        supported_projection_version: 1,
        items: vec![
            yunta_protocol::views::PendingMigrationView {
                id: "config.person.auto_models".into(),
                domain: MigrationDomain::ConfigYaml,
                severity: yunta_protocol::views::MigrationSeverity::Advisory,
                risk: MigrationRisk::UserFileEdit,
                target: "~/.yunta/config.yaml".into(),
                summary: "person".into(),
                preview: "secret".into(),
                backup_path: Some("/tmp/person.bak".into()),
                reversible: true,
                expected_revision: None,
            },
            yunta_protocol::views::PendingMigrationView {
                id: "store.sqlite.schema_repair".into(),
                domain: MigrationDomain::StoreSchema,
                severity: yunta_protocol::views::MigrationSeverity::Blocking,
                risk: MigrationRisk::SchemaRepair,
                target: "/tmp/yunta.db".into(),
                summary: "repair".into(),
                preview: "token sk-ant-api03-1234567890abcdef1234567890abcdef".into(),
                backup_path: Some("/tmp/yunta.pre.db".into()),
                reversible: true,
                expected_revision: None,
            },
        ],
    };
    let redactor = yunta_sandbox::env::SecretRedactor::new(vec![
        "sk-ant-api03-1234567890abcdef1234567890abcdef".into(),
    ]);
    sanitize_plan_for_remote(&mut raw_plan, &redactor);
    assert_eq!(raw_plan.items.len(), 1);
    assert_eq!(raw_plan.items[0].id, "store.sqlite.schema_repair");
    assert!(raw_plan.items[0].backup_path.is_none());
    assert!(!raw_plan.items[0]
        .preview
        .contains("sk-ant-api03-1234567890"));

    // Verify failed `start_run_for_project` leaves ZERO orphan events/runs/run_starters rows,
    // including when an error aborts the `run_starters` projection inside the commit transaction!
    {
        let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_starter_insert BEFORE INSERT ON run_starters
             BEGIN SELECT RAISE(ABORT, 'simulated run_starters failure'); END;",
        )
        .unwrap();
    }
    let starter_err = disp
        .engine()
        .start_run_for_project(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "gateflow".into(),
                request: None,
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
            },
            Some("proj-atomic"),
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert_eq!(starter_err.code, ErrorCode::Internal);
    assert!(
        disp.engine().store_arc().list_runs().unwrap().is_empty(),
        "failed start_run_for_project must leave zero orphan runs"
    );
    {
        let conn = rusqlite::Connection::open(data.join("yunta.db")).unwrap();
        let ev_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        let run_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))
            .unwrap();
        let starter_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM run_starters", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            ev_count, 0,
            "failed start_run_for_project must leave zero orphan events"
        );
        assert_eq!(
            run_count, 0,
            "failed start_run_for_project must leave zero orphan runs"
        );
        assert_eq!(
            starter_count, 0,
            "failed start_run_for_project must leave zero orphan starters"
        );
    }

    remote.stop().await;
}

#[tokio::test]
async fn engine_fold_run_state_recovers_from_stale_and_corrupt_run_snapshots() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    setup_git_project_with_workflow(&project);
    std::fs::create_dir_all(&person).unwrap();

    let engine = Engine::open(
        project,
        person,
        data.clone(),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let run = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "gateflow".into(),
                request: None,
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
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    let initial_state = engine.fold_run_state(&run.id).unwrap();
    let expected_seq = initial_state.last_seq;
    assert!(expected_seq >= 1);

    // Seed an explicit snapshot row first (non-terminal runs with < 16 events do not auto-snapshot),
    // and verify it loads cleanly before mutating it!
    engine
        .store_arc()
        .save_run_snapshot(&run.id, &initial_state)
        .unwrap();
    assert!(
        engine
            .store_arc()
            .load_run_snapshot(&run.id)
            .unwrap()
            .is_some(),
        "seeded snapshot must be present before mutation"
    );

    let db_path = data.join("yunta.db");
    // 1. Stale `snapshot_version = 0` with decoy mutated `base_sha`: Engine::fold_run_state MUST
    //    discard the stale snapshot and replay the true `base_sha` and `workflow` from `events`!
    let mut decoy_state = initial_state.clone();
    decoy_state.base_sha = "stale-decoy-sha".to_string();
    let decoy_json = serde_json::to_string(&decoy_state).unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let updated = conn
            .execute(
                "UPDATE run_snapshots SET snapshot_version = 0, state_json = ?2 WHERE run_id = ?1",
                rusqlite::params![run.id.as_str(), decoy_json],
            )
            .unwrap();
        assert_eq!(
            updated, 1,
            "stale snapshot UPDATE must modify exactly 1 row"
        );
    }
    let replayed_stale = engine.fold_run_state(&run.id).unwrap();
    assert_eq!(
        replayed_stale.workflow.as_ref().map(|w| w.as_str()),
        Some("gateflow")
    );
    assert_eq!(replayed_stale.base_sha, initial_state.base_sha);
    assert_ne!(replayed_stale.base_sha, "stale-decoy-sha");
    assert_eq!(replayed_stale.last_seq, expected_seq);

    // 2. Corrupt `state_json` at current `snapshot_version`: Engine::fold_run_state MUST catch
    //    `StoreError::Serde` and replay cleanly from `events`!
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let updated = conn
            .execute(
                "UPDATE run_snapshots SET snapshot_version = ?2, state_json = '{corrupt' WHERE run_id = ?1",
                rusqlite::params![
                    run.id.as_str(),
                    i64::from(yunta_store::migrations::PROJECTION_VERSION),
                ],
            )
            .unwrap();
        assert_eq!(
            updated, 1,
            "corrupt snapshot UPDATE must modify exactly 1 row"
        );
    }
    let replayed_corrupt = engine.fold_run_state(&run.id).unwrap();
    assert_eq!(
        replayed_corrupt.workflow.as_ref().map(|w| w.as_str()),
        Some("gateflow")
    );
    assert_eq!(replayed_corrupt.base_sha, initial_state.base_sha);
    assert_eq!(replayed_corrupt.last_seq, expected_seq);
}

#[tokio::test]
async fn maintenance_gate_redacts_remote_paths_and_scrubs_internal_faults() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let home = tmp.path().join("home");
    for dir in [&repo, &person, &data, &home] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let db_path = data.join("yunta.db");
    let store = ControlStore::open_sqlite(&db_path).unwrap();
    let inspection = inspect_sqlite_readonly(&db_path).unwrap();
    drop(store);

    let plan = build_sqlite_migration_plan(&db_path, &data, true, &inspection, None).unwrap();
    let service = DaemonService::new_maintenance(MaintenanceContext {
        project_root: repo.clone(),
        person_dir: person.clone(),
        data_dir: data.clone(),
        db_path: db_path.clone(),
        socket_path: tmp.path().join("d.sock"),
        actor_id: "ana".into(),
        external_sandbox: true,
        host_paths: yunta_testkit::host::host_paths(home.clone()),
        forge: Arc::new(InMemoryForge::new()),
        forge_factory: None,
        clock: Arc::new(|| Timestamp::from_millis(1_780_000_000_000)),
        runtime_cfg: DaemonRuntimeConfig {
            storage_secrets: vec!["maint-secret-999".to_string()],
            ..Default::default()
        },
        reason: format!("db {} locked with maint-secret-999", db_path.display()),
        initial_plan: plan,
    });

    let remote_admin = AuthContext::remote_principal("remote-admin".into(), Role::Admin, None);
    let resp = service
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), "run.start", json!({})),
            Surface::Cli,
            &remote_admin,
        )
        .await;
    let err = resp.error.unwrap().data;
    assert_eq!(err.rule.as_deref(), Some("migration_required"));
    let reason = err.data["reason"].as_str().unwrap_or_default();
    assert!(!reason.contains(&db_path.display().to_string()));
    assert!(!reason.contains("maint-secret-999"));
}
