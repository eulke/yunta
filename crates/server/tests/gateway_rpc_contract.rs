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
    BoxRunParams, ConfigCheckParams, ConfigGetParams, PreflightMode, Role, RunEventsParams,
    RunPreflightParams, RunRequest,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{Page, PreflightIssueKind, PreflightReport, WorkflowCheckView};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_store::traits::EventStore as _;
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
                run_id: sess_run_id,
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
