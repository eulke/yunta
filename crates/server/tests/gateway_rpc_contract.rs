//! Server RPC contract tests for provider gateways: remote `config.get` & `run.events`
//! redaction, merged vs isolated `config.check`, async `run.preflight` loopback probing,
//! built-in gateway precedence, and `box.run --provider`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::config::Config;
use yunta_domain::event::{Event, EventBody, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{
    BoxRunParams, ConfigCheckParams, ConfigGetParams, PolicySaveParams, PreflightMode, Role,
    RunEventsParams, RunIdParams, RunPreflightParams, RunRequest,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    Page, PreflightIssueKind, PreflightReport, VerifyReport, WorkflowCheckView,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_store::traits::{BlobStore as _, EventStore as _};
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_760_000_000_000))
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
    let git = HermeticGit::new(scratch.path().to_path_buf()).unwrap();
    git.run(dir, &["init", "-b", "main"]).unwrap();
    git.commit_all(dir, "init").unwrap();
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

#[tokio::test]
async fn server_gateway_rpc_contracts_redaction_config_check_preflight_and_box_run() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    // Create an org-layer config inside `data/org-config.yaml` with dynamic gateway URL & CA bundle
    // so both remote callers (which exclude person config) and local callers see it.
    let dead_port = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let ca_file = tmp.path().join("corp-ca.pem");
    std::fs::write(
        &ca_file,
        "-----BEGIN CERTIFICATE-----\nMIIBSERVER\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "\
version: 1
gateways:
  dyn:
    url:
      file: \"/etc/corp/secret-gateway-url\"
    access: private
    ca_bundle: {:?}
  down:
    url: \"http://127.0.0.1:{dead_port}\"
    access: private
providers:
  claude-dyn:
    cli: claude
    gateway: dyn
  claude-down:
    cli: claude
    gateway: down
",
            ca_file.to_string_lossy()
        ),
    )
    .unwrap();

    init_git_repo(
        &project,
        r#"version: 1
runners:
  dev:
    provider: claude-down
commands:
  ok:
    cmd: "true"
"#,
        &[
            (
                "agent-wf",
                "\
version: 1
defaults:
  on_failure: { \"*\": ask }
nodes:
  work:
    kind: agent
    prompt: Test
    runner: dev
",
            ),
            (
                "cmd-wf",
                "\
version: 1
defaults:
  on_failure: { \"*\": ask }
nodes:
  check:
    kind: command
    run: ok
",
            ),
        ],
    );

    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
        )
        .unwrap(),
    );
    // Plant a stale `claude-gateway-settings.json` under the real session layout
    // `<data_dir>/r/<run>/s/<session>/` BEFORE constructing `Dispatcher::new` to verify that
    // daemon startup sweeps orphaned secret-bearing settings files.
    let stale_settings_dir = data.join("r/stale-run/s/sess-1");
    std::fs::create_dir_all(&stale_settings_dir).unwrap();
    let stale_settings =
        stale_settings_dir.join(yunta_providers::claude::CLAUDE_GATEWAY_SETTINGS_FILENAME);
    std::fs::write(
        &stale_settings,
        r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"leaked"}}"#,
    )
    .unwrap();
    assert!(stale_settings.exists());

    let disp =
        Arc::new(Dispatcher::new(engine.clone(), data.join("d.sock"), "admin".into()).unwrap());
    #[cfg(unix)]
    assert!(
        !stale_settings.exists(),
        "Dispatcher::new must sweep `<data_dir>/r/<run>/s/<session>/claude-gateway-settings.json`"
    );

    let local_admin = AuthContext::local_admin("alice".into());
    let remote_admin = AuthContext::remote_principal("bob".into(), Role::Admin, None);

    // 1. Remote `config.get` redacts `ca_bundle` and dynamic `GatewayUrl::File` payload.
    let remote_cfg: Config = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "config.get",
            json!(ConfigGetParams {
                scope: None,
                project: None,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let dyn_gw = remote_cfg
        .gateways
        .get(&yunta_domain::id::GatewayId::parse("dyn").unwrap())
        .expect("org gateway visible remotely");
    assert_eq!(dyn_gw.ca_bundle.as_deref(), Some("<redacted>"));
    assert_eq!(
        dyn_gw.url,
        yunta_domain::config::GatewayUrl::File("<redacted>".into())
    );

    // 2. Remote `run.events` scrubs `EventBody::RunCreated.config` via `redacted_for_remote_wire`.
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "cmd-wf".into(),
                request: None,
                inputs: BTreeMap::new(),
                project: None,
                base: None,
                runners: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                with_changes: false,
                idempotency_key: None,
            },
            yunta_domain::event::Actor::engine(),
        )
        .await
        .unwrap();
    let ev_page: Page<Event> = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "run.events",
            json!(RunEventsParams {
                run_id: run.id.clone(),
                cursor: None,
                limit: Some(50),
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let created_cfg = ev_page
        .items
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::RunCreated { config, .. } => Some(config.as_ref()),
            _ => None,
        })
        .expect("RunCreated event");
    let created_dyn = created_cfg
        .gateways
        .get(&yunta_domain::id::GatewayId::parse("dyn").unwrap())
        .unwrap();
    assert_eq!(created_dyn.ca_bundle.as_deref(), Some("<redacted>"));
    assert_eq!(
        created_dyn.url,
        yunta_domain::config::GatewayUrl::File("<redacted>".into())
    );

    // 2b. Remote `run.events` also redacts dynamic and built-in `SessionOpened.gateway` origins
    //     while keeping literal gateway origins visible and keeping full labels visible locally.
    let sess_run_id = yunta_domain::id::RunId::from_parts(1_760_000_000_500, 99);
    let seq1 = yunta_domain::id::Seq::new(1).unwrap();
    let recorded_cfg = engine.load_config();
    engine
        .store_arc()
        .append(&Event {
            run: sess_run_id.clone(),
            seq: seq1,
            at: Timestamp::from_millis(1_760_000_000_500),
            actor: yunta_domain::event::Actor::engine(),
            body: EventBody::RunCreated {
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("agent-wf").unwrap(),
                workflow_digest: yunta_domain::id::Digest::of_bytes(b"agent-wf"),
                config: Box::new(recorded_cfg),
                base_sha: "0000000000000000000000000000000000000000".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                runner_overrides: BTreeMap::new(),
                ask_always: false,
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
            },
        })
        .unwrap();
    engine
        .store_arc()
        .append(&Event {
            run: sess_run_id.clone(),
            seq: seq1.next(),
            at: Timestamp::from_millis(1_760_000_001_000),
            actor: yunta_domain::event::Actor::engine(),
            body: EventBody::SessionOpened {
                session: yunta_domain::id::SessionId::from_parts(1_760_000_001_000, 1),
                task: None,
                node: yunta_domain::id::NodePath::parse("work").unwrap(),
                visit: 1,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                model: "sonnet".into(),
                resume_handle: None,
                requested_model: None,
                review_role: None,
                runner_name: None,
                gateway: Some("dyn (https://secret-internal.corp:8443, private)".into()),
            },
        })
        .unwrap();
    engine
        .store_arc()
        .append(&Event {
            run: sess_run_id.clone(),
            seq: seq1.next().next(),
            at: Timestamp::from_millis(1_760_000_002_000),
            actor: yunta_domain::event::Actor::engine(),
            body: EventBody::SessionOpened {
                session: yunta_domain::id::SessionId::from_parts(1_760_000_002_000, 2),
                task: None,
                node: yunta_domain::id::NodePath::parse("work").unwrap(),
                visit: 2,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                model: "sonnet".into(),
                resume_handle: None,
                requested_model: None,
                review_role: None,
                runner_name: None,
                gateway: Some("yunta-server (http://127.0.0.1:41234, private)".into()),
            },
        })
        .unwrap();
    let remote_sess_page: Page<Event> = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "run.events",
            json!(RunEventsParams {
                run_id: sess_run_id.clone(),
                cursor: Some("1".into()),
                limit: Some(50),
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let remote_gw_labels: Vec<String> = remote_sess_page
        .items
        .iter()
        .filter_map(|ev| match &ev.body {
            EventBody::SessionOpened { gateway, .. } => gateway.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        remote_gw_labels,
        vec![
            "dyn (dynamic, private)".to_string(),
            "yunta-server (private)".to_string(),
        ]
    );
    let local_sess_page: Page<Event> = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "run.events",
            json!(RunEventsParams {
                run_id: sess_run_id.clone(),
                cursor: Some("1".into()),
                limit: Some(50),
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let local_gw_labels: Vec<String> = local_sess_page
        .items
        .iter()
        .filter_map(|ev| match &ev.body {
            EventBody::SessionOpened { gateway, .. } => gateway.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        local_gw_labels,
        vec![
            "dyn (https://secret-internal.corp:8443, private)".to_string(),
            "yunta-server (http://127.0.0.1:41234, private)".to_string(),
        ]
    );

    // Finalize `sess_run_id` with a persisted receipt blob and verify BOTH `run.receipt` and
    // `run.verify` redact dynamic and built-in gateway origins for remote callers while keeping
    // them visible locally.
    let receipt_obj = yunta_domain::document::Receipt {
        pending_usage: Default::default(),
        run: sess_run_id.clone(),
        through: seq1.next().next(),
        log_digest: yunta_domain::id::Digest::of_bytes(b"log"),
        delivered_commit: None,
        accepted_without_evidence: Vec::new(),
        sessions: vec![
            yunta_domain::document::ReceiptSession {
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                model: "sonnet".into(),
                sandbox: "external".into(),
                gateway: Some("dyn (https://secret-internal.corp:8443, private)".into()),
            },
            yunta_domain::document::ReceiptSession {
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                model: "sonnet".into(),
                sandbox: "external".into(),
                gateway: Some("yunta-server (http://127.0.0.1:41234, private)".into()),
            },
        ],
        tokens: yunta_domain::document::TokenTotals::default(),
        cited_objects: Vec::new(),
        knowledge_pins: Vec::new(),
        workflow_outputs: BTreeMap::new(),
        created_at: Timestamp::from_millis(1_760_000_003_000),
    };
    let receipt_digest = engine
        .blobs()
        .put(&serde_json::to_vec(&receipt_obj).unwrap(), 65_536)
        .unwrap();
    engine
        .store_arc()
        .append(&Event {
            run: sess_run_id.clone(),
            seq: seq1.next().next().next(),
            at: Timestamp::from_millis(1_760_000_003_000),
            actor: yunta_domain::event::Actor::engine(),
            body: EventBody::RunFinished {
                outcome: yunta_domain::event::RunOutcome::NoChanges,
                receipt: receipt_digest,
            },
        })
        .unwrap();
    let remote_receipt: yunta_domain::document::Receipt = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "run.receipt",
            json!(RunIdParams {
                run_id: sess_run_id.clone(),
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let remote_receipt_gws: Vec<Option<String>> = remote_receipt
        .sessions
        .iter()
        .map(|s| s.gateway.clone())
        .collect();
    assert_eq!(
        remote_receipt_gws,
        vec![
            Some("dyn (dynamic, private)".to_string()),
            Some("yunta-server (private)".to_string()),
        ]
    );
    let remote_verify: VerifyReport = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "run.verify",
            json!(RunIdParams {
                run_id: sess_run_id.clone(),
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let remote_verify_gws: Vec<Option<String>> = remote_verify
        .receipt
        .expect("verify report includes receipt")
        .sessions
        .iter()
        .map(|s| s.gateway.clone())
        .collect();
    assert_eq!(
        remote_verify_gws,
        vec![
            Some("dyn (dynamic, private)".to_string()),
            Some("yunta-server (private)".to_string()),
        ],
        "run.verify must redact dynamic and built-in gateway origins for remote callers"
    );
    let local_verify: VerifyReport = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "run.verify",
            json!(RunIdParams {
                run_id: sess_run_id,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let local_verify_gws: Vec<Option<String>> = local_verify
        .receipt
        .expect("local verify report includes receipt")
        .sessions
        .iter()
        .map(|s| s.gateway.clone())
        .collect();
    assert_eq!(
        local_verify_gws,
        vec![
            Some("dyn (https://secret-internal.corp:8443, private)".to_string()),
            Some("yunta-server (http://127.0.0.1:41234, private)".to_string()),
        ]
    );

    // 3. `run.preflight` asynchronously probes local loopback gateway and reports GatewayUnavailable.
    let preflight: PreflightReport = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "run.preflight",
            json!(RunPreflightParams {
                run: RunRequest {
                    workflow: "agent-wf".into(),
                    request: None,
                    inputs: BTreeMap::new(),
                    project: None,
                    base: None,
                    runners: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    with_changes: false,
                    idempotency_key: None,
                },
                mode: PreflightMode::Readiness,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!preflight.ok);
    assert!(
        preflight.issues.iter().any(|i| matches!(
            &i.kind,
            PreflightIssueKind::GatewayUnavailable { provider, gateway }
                if provider == "claude-down" && gateway == "down"
        )),
        "expected GatewayUnavailable for stopped loopback gateway: {:?}",
        preflight.issues
    );

    // 4. `config.check` isolated `source` validates single-file syntax without failing on cross-layer
    //    `unknown_gateway`, whereas merged mode validates cross-layer policy & gateway rules.
    let isolated_check: WorkflowCheckView = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "config.check",
            json!(ConfigCheckParams {
                path: None,
                source: Some(
                    "version: 1\nproviders:\n  claude-p:\n    cli: claude\n    gateway: external-org-gw\n"
                        .into()
                ),
                scope: Some("person".into()),
                project: None,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(
        isolated_check.ok,
        "isolated single-file config.check must allow cross-layer gateway refs: {:?}",
        isolated_check.diagnostics
    );

    // Merged `config.check` catches OrgPolicy gateway denial even with `scope: Some("project")`.
    let mut deny_pol = OrgPolicy::default();
    deny_pol.network_hosts_deny.push("localhost".into());
    engine.set_active_policy(Some(deny_pol));
    let merged_check: WorkflowCheckView = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "config.check",
            json!(ConfigCheckParams {
                path: None,
                source: None,
                scope: Some("project".into()),
                project: None,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!merged_check.ok);
    assert!(
        merged_check
            .diagnostics
            .iter()
            .any(|d| d.rule == "policy_host_denied"),
        "merged config.check must report OrgPolicy gateway host denial: {:?}",
        merged_check.diagnostics
    );
    engine.set_active_policy(None);

    // 5. `box.run --provider claude-down` injects credential-free ANTHROPIC_BASE_URL.
    let box_val = rpc_call(
        &disp,
        &local_admin,
        "box.run",
        json!(BoxRunParams {
            command: vec!["echo $ANTHROPIC_BASE_URL".into()],
            provider: Some("claude-down".into()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(box_val["exit_code"], 0);
    assert!(
        box_val["stdout"]
            .as_str()
            .unwrap_or("")
            .contains(&format!("http://127.0.0.1:{dead_port}")),
        "expected ANTHROPIC_BASE_URL from box.run --provider: {box_val}"
    );
}

#[tokio::test]
async fn server_and_engine_policy_agree_on_canonical_gateway_provider_id_in_providers_allow() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    // Organization binds custom profile `claude-corp` (`cli: claude`, `gateway: corp`).
    std::fs::write(
        data.join("org-config.yaml"),
        r#"
version: 1
gateways:
  corp:
    url: "https://gw.example.com"
    access: public
providers:
  claude-corp:
    cli: claude
    gateway: corp
"#,
    )
    .unwrap();

    // Project runner references bare `provider: claude`, which resolves to canonical `claude-corp`.
    init_git_repo(
        &project,
        r#"
version: 1
runners:
  dev:
    provider: claude
  other:
    provider: codex
commands:
  ok:
    cmd: "true"
"#,
        &[
            (
                "cmd-wf",
                r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: ok
"#,
            ),
            (
                "agent-wf",
                r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
  work:
    kind: agent
    after: [approve]
    runner: dev
    permissions: read
    prompt: "hello"
    criteria:
      - expect: 'open("major") == 0'
        proves: No major findings remain
"#,
            ),
        ],
    );

    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
        )
        .unwrap(),
    );
    let disp =
        Arc::new(Dispatcher::new(engine.clone(), data.join("d.sock"), "admin".into()).unwrap());
    let local_admin = AuthContext::local_admin("alice".into());

    // Save an active OrgPolicy via `policy.save` permitting ONLY canonical `claude-corp`:
    // BOTH server `PolicyStore` AND engine policy must admit bare `provider: claude`.
    let pol = OrgPolicy {
        providers_allow: vec!["claude-corp".to_string()],
        ..OrgPolicy::default()
    };
    rpc_call(
        &disp,
        &local_admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: pol,
            ttl_ms: None,
        }),
    )
    .await
    .unwrap();

    // `run.preflight` on `agent-wf` (using `dev -> claude -> claude-corp`) must pass policy!
    let preflight: PreflightReport = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "run.preflight",
            json!(RunPreflightParams {
                run: RunRequest {
                    workflow: "agent-wf".into(),
                    request: None,
                    inputs: BTreeMap::new(),
                    project: None,
                    base: None,
                    runners: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    with_changes: false,
                    idempotency_key: None,
                },
                mode: PreflightMode::Readiness,
            }),
        )
        .await
        .expect(
            "server policy must not refuse canonical `claude-corp` when runner names bare `claude`",
        ),
    )
    .unwrap();
    assert!(
        !preflight
            .errors
            .iter()
            .any(|e| e.contains("policy_provider_denied")),
        "canonical gateway-bound provider must satisfy providers_allow: {:?}",
        preflight.errors
    );

    // `run.start` on `agent-wf` (whose `work` node uses `dev -> claude -> claude-corp`, pausing
    // at `approve` gate) passes both server and engine policy consistently, while overriding
    // `work` to `other` (`codex`) is refused with `policy_provider_denied`.
    let started = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            runners: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
        }),
    )
    .await;
    assert!(
        started.is_ok(),
        "run.start with runner `dev` (`claude` -> `claude-corp`) must pass providers_allow: {started:?}"
    );

    let denied_runner = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            runners: BTreeMap::from([(
                "work".to_string(),
                yunta_domain::id::RunnerName::parse("other").unwrap(),
            )]),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
        }),
    )
    .await
    .expect_err("excluded runner `other` (`codex`) must be refused by policy");
    assert_eq!(
        denied_runner.rule.as_deref(),
        Some("policy_provider_denied")
    );

    // Bare runner override `claude` resolves to canonical `claude-corp` in server policy (reaching
    // `unknown_runner` rather than `policy_provider_denied`), whereas bare `codex` is refused by
    // server policy immediately.
    let bare_claude = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            runners: BTreeMap::from([(
                "work".to_string(),
                yunta_domain::id::RunnerName::parse("claude").unwrap(),
            )]),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
        }),
    )
    .await
    .expect_err("undeclared runner override `claude` fails runner lookup after passing policy");
    assert_eq!(bare_claude.rule.as_deref(), Some("unknown_runner"));

    let denied = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            runners: BTreeMap::from([(
                "work".to_string(),
                yunta_domain::id::RunnerName::parse("codex").unwrap(),
            )]),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
        }),
    )
    .await
    .expect_err("excluded bare provider `codex` must be refused by policy");
    assert_eq!(denied.rule.as_deref(), Some("policy_provider_denied"));
}

#[tokio::test]
async fn remote_run_events_redacts_run_environment_refreshed_and_tracks_added_dynamic_gateways() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    init_git_repo(
        &project,
        "version: 1\ncommands:\n  ok: \"true\"\nrunners:\n  dev:\n    provider: claude\n",
        &[(
            "demo",
            "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  entry:\n    kind: gate\n    options:\n      - id: go\n        label: Go\n  work:\n    kind: command\n    after: [entry]\n    run: ok\n",
        )],
    );

    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(Arc::clone(&engine), data.join("d.sock"), "admin".into()).unwrap();
    let remote_auth = AuthContext::remote_principal("bob".into(), Role::Admin, None);

    let started = engine
        .start_run(
            &RunRequest {
                workflow: "demo".to_string(),
                request: Some("redaction check".to_string()),
                ..Default::default()
            },
            yunta_domain::event::Actor::person("bob", Surface::Cli),
        )
        .await
        .unwrap();
    let run_id = started.id;

    // Seed a RunEnvironmentRefreshed event introducing a dynamic-URL gateway + network.ca_bundle,
    // followed by a SessionOpened referencing that dynamic gateway.
    let mut refreshed_cfg = Config {
        network_ca_bundle: Some("/etc/ssl/certs/secret-corp-ca.pem".to_string()),
        ..Default::default()
    };
    refreshed_cfg.gateways.insert(
        yunta_domain::id::GatewayId::parse("dyn-corp").unwrap(),
        yunta_domain::config::GatewayConfig {
            url: yunta_domain::config::GatewayUrl::File("/etc/yunta/secret-gw.url".to_string()),
            access: yunta_domain::config::GatewayAccess::Private,
            ca_bundle: Some("/etc/ssl/certs/gw-ca.pem".to_string()),
            direct_egress: false,
            base_url_env: None,
            auth: None,
            source_scope: Some(yunta_domain::config::ConfigScope::Organization),
        },
    );
    let st = engine.events_for_run(&run_id).unwrap().iter().fold(
        yunta_domain::fold::RunState::default(),
        yunta_domain::fold::fold,
    );
    engine
        .store_arc()
        .append_decision_batch(
            &run_id,
            st.last_seq,
            Timestamp::from_millis(1_760_000_000_005),
            vec![
                (
                    yunta_domain::event::Actor::engine(),
                    EventBody::RunEnvironmentRefreshed {
                        config: Box::new(refreshed_cfg),
                        refreshed_fields: vec!["gateways(organization)".to_string()],
                    },
                ),
                (
                    yunta_domain::event::Actor::engine(),
                    EventBody::SessionOpened {
                        session: yunta_domain::id::SessionId::from_parts(1_760_000_000_005, 1),
                        task: None,
                        node: yunta_domain::id::NodePath::parse("work").unwrap(),
                        visit: 1,
                        provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                        model: "sonnet".to_string(),
                        resume_handle: None,
                        requested_model: None,
                        review_role: None,
                        runner_name: None,
                        gateway: Some(
                            "dyn-corp (https://secret-internal.corp:8443, private)".to_string(),
                        ),
                    },
                ),
            ],
            None,
            None,
            None,
        )
        .unwrap();

    let ev_page: Page<Event> = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_auth,
            "run.events",
            json!(RunEventsParams {
                run_id: run_id.clone(),
                cursor: None,
                limit: Some(50),
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let serialized = serde_json::to_string(&ev_page.items).unwrap();
    assert!(
        !serialized.contains("/etc/ssl/certs/secret-corp-ca.pem"),
        "remote run.events must redact RunEnvironmentRefreshed.config.network_ca_bundle"
    );
    assert!(
        !serialized.contains("/etc/yunta/secret-gw.url"),
        "remote run.events must redact RunEnvironmentRefreshed.config.gateways dynamic URL source"
    );
    assert!(
        !serialized.contains("secret-internal.corp"),
        "dynamic_gateway_ids_for_run must include dynamic gateways introduced by RunEnvironmentRefreshed"
    );
}

#[tokio::test]
async fn provider_probe_rpc_enforces_admin_role_policy_tenancy_and_offline_confinement() {
    use yunta_protocol::methods::{ProviderProbeParams, ProviderProbeResult};

    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    // Create a minimal fake ACP executable that responds to JSON-RPC `initialize` cleanly offline.
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_acp = bin_dir.join("fake-probe-acp");
    std::fs::write(
        &fake_acp,
        "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{}}}\\n'\n  break\ndone\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake_acp, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Write a secret file for external gateway auth testing so we prove secret resolution & redaction.
    let secret_file = tmp.path().join("gw-token.txt");
    let secret_val = "probe-super-secret-token-999";
    std::fs::write(&secret_file, format!("{secret_val}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Bind a local TCP listener so the loopback gateway reachability check passes deterministically.
    let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_port = gw_listener.local_addr().unwrap().port();

    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            concat!(
                "version: 1\n",
                "secrets:\n",
                "  GW_TOK:\n",
                "    file: \"{}\"\n",
                "gateways:\n",
                "  corp-gw:\n",
                "    url: \"http://127.0.0.1:{}\"\n",
                "    access: private\n",
                "    auth:\n",
                "      secret: GW_TOK\n",
                "providers:\n",
                "  probe-acp:\n",
                "    acp: [\"{}\"]\n",
                "    gateway: corp-gw\n",
                "  missing-acp:\n",
                "    acp: [\"definitely-missing-probe-cli-xyz\"]\n",
            ),
            secret_file.display(),
            gw_port,
            fake_acp.display(),
        ),
    )
    .unwrap();

    init_git_repo(
        &project,
        "version: 1\nrunners:\n  dev:\n    provider: probe-acp\n",
        &[],
    );

    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(Arc::clone(&engine), data.join("d.sock"), "admin".into()).unwrap();

    // 1. Non-admin role is refused with Forbidden.
    let viewer = AuthContext::remote_principal("viewer".into(), Role::Viewer, None);
    let err = rpc_call(
        &disp,
        &viewer,
        "provider.probe",
        json!(ProviderProbeParams {
            provider: "probe-acp".into(),
            project: None,
            loads: None,
        }),
    )
    .await
    .expect_err("viewer must be refused provider.probe");
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Forbidden);

    // 2. Remote `loads: "person"` is refused with remote_loads_person_forbidden.
    let remote_admin = AuthContext::remote_principal("admin".into(), Role::Admin, None);
    let err = rpc_call(
        &disp,
        &remote_admin,
        "provider.probe",
        json!(ProviderProbeParams {
            provider: "probe-acp".into(),
            project: None,
            loads: Some("person".into()),
        }),
    )
    .await
    .expect_err("remote loads: person must be forbidden");
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Forbidden);
    assert_eq!(err.rule.as_deref(), Some("remote_loads_person_forbidden"));

    // 3. Invalid `loads` value returns Invalid(invalid_loads).
    let local_admin = AuthContext::local_admin("admin".into());
    let err = rpc_call(
        &disp,
        &local_admin,
        "provider.probe",
        json!(ProviderProbeParams {
            provider: "probe-acp".into(),
            project: None,
            loads: Some("invalid-mode".into()),
        }),
    )
    .await
    .expect_err("invalid loads must be rejected");
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Invalid);
    assert_eq!(err.rule.as_deref(), Some("invalid_loads"));

    // 4. Project-scoped remote admin cannot probe another project.
    let scoped_admin =
        AuthContext::remote_principal("scoped".into(), Role::Admin, Some("alpha".into()));
    let err = rpc_call(
        &disp,
        &scoped_admin,
        "provider.probe",
        json!(ProviderProbeParams {
            provider: "probe-acp".into(),
            project: Some("beta".into()),
            loads: None,
        }),
    )
    .await
    .expect_err("cross-project probe must be forbidden");
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Forbidden);
    assert_eq!(err.rule.as_deref(), Some("project_scope_denied"));

    // 5. OrgPolicy with `guards_required` STILL allows `provider.probe` (omits guards_required).
    let pol = OrgPolicy {
        guards_required: vec!["nonexistent_guard".into()],
        ..Default::default()
    };
    let _ = rpc_call(
        &disp,
        &local_admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: pol,
            ttl_ms: Some(60_000),
        }),
    )
    .await
    .unwrap();

    // 6. Confined ACP probe succeeds offline (`Network::None`), resolves gateway secret without
    //    leaking it, and defaults remote callers to `loads: "run"`.
    let res: ProviderProbeResult = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "provider.probe",
            json!(ProviderProbeParams {
                provider: "probe-acp".into(),
                project: None,
                loads: None,
            }),
        )
        .await
        .expect("provider.probe must succeed even when guards_required is set"),
    )
    .unwrap();
    assert!(res.ok, "probe should pass: {res:?}");
    assert_eq!(res.loads, "run");
    assert_eq!(res.kind, "acp");
    assert!(res.checks.iter().any(|c| c.name == "binary" && c.ok));
    assert!(res.checks.iter().any(|c| c.name == "confinement" && c.ok));
    assert!(res.checks.iter().any(|c| c.name == "gateway" && c.ok));
    assert!(res.checks.iter().any(|c| c.name == "startup" && c.ok));
    assert!(res.checks.iter().any(|c| c.name == "auth" && c.ok));
    let res_json = serde_json::to_string(&res).unwrap();
    assert!(
        !res_json.contains(secret_val),
        "gateway secret must never appear in probe output"
    );

    // 7. Missing binary returns `ok: false` with a failing `binary` check.
    let missing: ProviderProbeResult = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "provider.probe",
            json!(ProviderProbeParams {
                provider: "missing-acp".into(),
                project: None,
                loads: None,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!missing.ok);
    assert!(missing.checks.iter().any(|c| c.name == "binary" && !c.ok));

    // 8. `execution: remote_only` refuses local `provider.probe`.
    let remote_only_pol = OrgPolicy {
        execution: yunta_domain::policy::ExecutionMode::RemoteOnly,
        ..Default::default()
    };
    let _ = rpc_call(
        &disp,
        &local_admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: remote_only_pol,
            ttl_ms: Some(60_000),
        }),
    )
    .await
    .unwrap();
    let local_err = rpc_call(
        &disp,
        &local_admin,
        "provider.probe",
        json!(ProviderProbeParams {
            provider: "probe-acp".into(),
            project: None,
            loads: None,
        }),
    )
    .await
    .expect_err("execution: remote_only must refuse local provider.probe");
    assert_eq!(local_err.rule.as_deref(), Some("policy_remote_only"));

    drop(gw_listener);
}
