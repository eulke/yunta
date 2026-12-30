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
use yunta_domain::config::{Config, GatewayAccess};
use yunta_domain::event::{Event, EventBody, Surface};
use yunta_domain::id::Timestamp;
use yunta_domain::launch::GatewaySource;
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
    let git = HermeticGit::new(
        scratch.path().to_path_buf(),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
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

/// Whether a refused `run.start` carries a launch report with an issue under `rule`.
fn refused_by(err: &yunta_protocol::error::ProtocolError, rule: &str) -> bool {
    PreflightReport::of_refusal(err)
        .is_some_and(|report| report.issues.iter().any(|issue| issue.kind.rule() == rule))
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
    let ca_file = tmp.path().join("corp-ca.pem");
    let ca_pem = {
        let mut params = rcgen::CertificateParams::new(vec!["Corp Root".to_string()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .self_signed(&rcgen::KeyPair::generate().unwrap())
            .unwrap()
            .pem()
    };
    std::fs::write(&ca_file, ca_pem).unwrap();
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "\
version: 1
network:
  ca_bundle: {:?}
providers:
  claude-dyn:
    cli: claude
    gateway:
      file: \"/etc/corp/secret-gateway-url\"
      access: private
  claude-down:
    cli: claude
    gateway:
      url: \"http://127.0.0.1:1\"
      access: private
",
            ca_file.to_string_lossy()
        ),
    )
    .unwrap();

    init_git_repo(
        &project,
        r#"version: 1
agent_profiles:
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
    role: dev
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
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    // A secret-bearing Claude Code settings file a crashed daemon left in a session directory
    // and in the probe's scratch directory is gone once the next daemon starts.
    let left = [data.join("r/stale-run/s/sess-1"), data.join("b/p1/s")].map(|dir| {
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(yunta_providers::claude::CLAUDE_GATEWAY_SETTINGS_FILENAME);
        std::fs::write(&file, r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"leaked"}}"#).unwrap();
        file
    });
    let disp =
        Arc::new(Dispatcher::new(engine.clone(), data.join("d.sock"), "admin".into()).unwrap());
    for file in &left {
        assert!(!file.exists(), "{} must go at daemon start", file.display());
    }

    let local_admin = AuthContext::local_admin("alice".into());
    let remote_admin = AuthContext::remote_principal("bob".into(), Role::Admin, None);

    // 1. Remote `config.get` redacts `network.ca_bundle` and a dynamic `GatewayUrl::File` payload.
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
    assert_eq!(
        remote_cfg.host.network_ca_bundle.as_deref(),
        Some("<redacted>")
    );
    let dyn_gw = remote_cfg
        .host
        .providers
        .get(&yunta_domain::id::ProviderId::parse("claude-dyn").unwrap())
        .and_then(|p| p.gateway.as_ref())
        .expect("org provider gateway visible remotely");
    assert_eq!(
        dyn_gw.url,
        yunta_domain::config::GatewayUrl::File("<redacted>".into())
    );

    // 2. `EventBody::RunCreated.config` freezes no host value, so remote `run.events` carries none.
    let run = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "cmd-wf".into(),
                request: None,
                inputs: BTreeMap::new(),
                project: None,
                base: None,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                with_changes: false,
                idempotency_key: None,
                limit: Default::default(),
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
            EventBody::RunCreated { config, .. } => Some(serde_json::to_value(config).unwrap()),
            _ => None,
        })
        .expect("RunCreated event");
    assert!(created_cfg.get("gateways").is_none(), "{created_cfg}");
    let page_text = serde_json::to_string(&ev_page.items).unwrap();
    assert!(
        !page_text.contains("/etc/corp/secret-gateway-url"),
        "{page_text}"
    );

    // 2b. Remote `run.events` hides a gateway origin a host source gave and keeps the built-in
    //     gateway's; a local reader sees both.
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
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("agent-wf").unwrap(),
                workflow_digest: yunta_domain::id::Digest::of_bytes(b"agent-wf"),
                config: Box::new(recorded_cfg.run),
                base_sha: "0000000000000000000000000000000000000000".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                ask_always: false,
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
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
                goes_on_from: None,
                session: yunta_domain::id::SessionId::from_parts(1_760_000_001_000, 1),
                task: None,
                node: yunta_domain::id::NodePath::parse("work").unwrap(),
                visit: 1,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                model: "sonnet".into(),
                resume_handle: None,
                model_name: None,
                cli: None,
                effort: None,
                review_role: None,
                agent_profile_name: None,
                launch: launch_through(
                    "https://secret-internal.corp:8443",
                    GatewaySource::Dynamic,
                    GatewayAccess::Private,
                ),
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
                goes_on_from: None,
                session: yunta_domain::id::SessionId::from_parts(1_760_000_002_000, 2),
                task: None,
                node: yunta_domain::id::NodePath::parse("work").unwrap(),
                visit: 2,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                model: "sonnet".into(),
                resume_handle: None,
                model_name: None,
                cli: None,
                effort: None,
                review_role: None,
                agent_profile_name: None,
                launch: launch_through(
                    "http://127.0.0.1:41234",
                    GatewaySource::Builtin,
                    GatewayAccess::Private,
                ),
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
    assert_eq!(
        event_gateway_origins(&remote_sess_page),
        vec![
            "<redacted>".to_string(),
            "http://127.0.0.1:41234".to_string()
        ]
    );
    // A remote reader still learns which keys the machine's managed settings set: they are
    // keys, never a value.
    assert_eq!(
        event_managed_keys(&remote_sess_page),
        vec![MANAGED_KEYS.map(str::to_string).to_vec(); 2]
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
    assert_eq!(
        event_gateway_origins(&local_sess_page),
        vec![
            "https://secret-internal.corp:8443".to_string(),
            "http://127.0.0.1:41234".to_string()
        ]
    );

    // Finalize `sess_run_id` with a persisted receipt blob: `run.receipt` and `run.verify` hide
    // the origin a host source gave from a remote caller and keep it for a local one.
    let receipt_obj = yunta_domain::document::Receipt {
        target: None,
        pending_usage: Default::default(),
        at_least: false,
        run: sess_run_id.clone(),
        through: seq1.next().next(),
        log_digest: yunta_domain::id::Digest::of_bytes(b"log"),
        delivered_commit: None,
        accepted_without_evidence: Vec::new(),
        sessions: vec![
            yunta_domain::document::ReceiptSession {
                goes_on_from: None,
                id: yunta_domain::id::SessionId::example(),
                node: yunta_domain::id::NodePath::parse("sort").unwrap(),
                task: None,
                role: None,
                took_over: None,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                cli: None,
                model: "claude-sonnet-5-6".into(),
                model_name: "Sonnet 5.6".into(),
                stand_in: None,
                earlier_stand_ins: Vec::new(),
                sandbox: "external".into(),
                launch: launch_through(
                    "https://secret-internal.corp:8443",
                    GatewaySource::Dynamic,
                    GatewayAccess::Private,
                ),
            },
            yunta_domain::document::ReceiptSession {
                goes_on_from: None,
                id: yunta_domain::id::SessionId::example(),
                node: yunta_domain::id::NodePath::parse("sort").unwrap(),
                task: None,
                role: None,
                took_over: None,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                cli: None,
                model: "claude-sonnet-5-6".into(),
                model_name: "Sonnet 5.6".into(),
                stand_in: None,
                earlier_stand_ins: Vec::new(),
                sandbox: "external".into(),
                launch: launch_through(
                    "http://127.0.0.1:41234",
                    GatewaySource::Builtin,
                    GatewayAccess::Private,
                ),
            },
        ],
        spent: yunta_domain::spend::Spend::default(),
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
    assert_eq!(
        receipt_gateway_origins(&remote_receipt),
        vec![
            "<redacted>".to_string(),
            "http://127.0.0.1:41234".to_string()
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
    assert_eq!(
        receipt_gateway_origins(
            &remote_verify
                .receipt
                .expect("verify report includes receipt")
        ),
        vec![
            "<redacted>".to_string(),
            "http://127.0.0.1:41234".to_string()
        ],
        "run.verify hides the origin a host source gave from a remote caller"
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
    assert_eq!(
        receipt_gateway_origins(
            &local_verify
                .receipt
                .expect("local verify report includes receipt")
        ),
        vec![
            "https://secret-internal.corp:8443".to_string(),
            "http://127.0.0.1:41234".to_string()
        ]
    );

    // 3. `run.preflight` asynchronously probes local loopback gateway and reports GatewayUnavailable.
    let preflight: PreflightReport = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "run.preflight",
            json!(RunPreflightParams {
                follows: None,
                run: RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "agent-wf".into(),
                    request: None,
                    inputs: BTreeMap::new(),
                    project: None,
                    base: None,
                    agent_profiles: BTreeMap::new(),
                    models: Vec::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    with_changes: false,
                    idempotency_key: None,
                    limit: Default::default(),
                },
                mode: PreflightMode::Readiness,
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!preflight.ok());
    assert!(
        preflight.issues.iter().any(|i| matches!(
            &i.kind,
            PreflightIssueKind::GatewayUnavailable { provider } if provider == "claude-down"
        )),
        "expected GatewayUnavailable for stopped loopback gateway: {:?}",
        preflight.issues
    );

    // 4. `config.check` isolated `source` validates single-file syntax without failing on a
    //    credential secret another layer declares, whereas merged mode validates cross-layer
    //    policy & gateway rules.
    let isolated_check: WorkflowCheckView = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "config.check",
            json!(ConfigCheckParams {
                path: None,
                source: Some(
                    "version: 1\nproviders:\n  claude-p:\n    cli: claude\n    gateway: https://gw.example.com\n    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n"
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
        "isolated single-file config.check must allow a secret another layer declares: {:?}",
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
    assert_eq!(
        box_val["stdout"].as_str().map(str::trim),
        Some("http://127.0.0.1:1"),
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

    // Organization binds custom profile `claude-corp` (`cli: claude`) to a gateway.
    std::fs::write(
        data.join("org-config.yaml"),
        r#"
version: 1
providers:
  claude-corp:
    cli: claude
    gateway: "https://gw.example.com"
"#,
    )
    .unwrap();

    // Project agent profile references bare `provider: claude`, which resolves to canonical `claude-corp`.
    init_git_repo(
        &project,
        r#"
version: 1
agent_profiles:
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
    role: dev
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
            yunta_testkit::host::host_paths(tmp.path().join("home")),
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
                follows: None,
                run: RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "agent-wf".into(),
                    request: None,
                    inputs: BTreeMap::new(),
                    project: None,
                    base: None,
                    agent_profiles: BTreeMap::new(),
                    models: Vec::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    with_changes: false,
                    idempotency_key: None,
                    limit: Default::default(),
                },
                mode: PreflightMode::Readiness,
            }),
        )
        .await
        .expect(
            "server policy must not refuse canonical `claude-corp` when agent profile names bare `claude`",
        ),
    )
    .unwrap();
    assert!(
        !preflight.issues.iter().any(|issue| matches!(
            &issue.kind,
            PreflightIssueKind::PolicyDenied { rule } if rule == "policy_provider_denied"
        )),
        "canonical gateway-bound provider must satisfy providers_allow: {:?}",
        preflight.issues
    );

    // `run.start` on `agent-wf` (whose `work` node uses `dev -> claude -> claude-corp`, pausing
    // at `approve` gate) passes both server and engine policy consistently, while overriding
    // `work` to `other` (`codex`) is refused with `policy_provider_denied`.
    let started = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            agent_profiles: BTreeMap::new(),
            models: Vec::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert!(
        started.is_ok(),
        "run.start with agent profile `dev` (`claude` -> `claude-corp`) must pass providers_allow: {started:?}"
    );

    let denied_runner = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            agent_profiles: BTreeMap::from([(
                "work".to_string(),
                yunta_domain::id::AgentName::parse("other").unwrap(),
            )]),
            models: Vec::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
            limit: Default::default(),
        }),
    )
    .await
    .expect_err("excluded agent profile `other` (`codex`) must be refused by policy");
    assert!(
        refused_by(&denied_runner, "policy_provider_denied"),
        "{denied_runner:?}"
    );

    // Bare agent profile override `claude` resolves to canonical `claude-corp` in server policy (reaching
    // `unknown_agent_profile` rather than `policy_provider_denied`), whereas bare `codex` is refused by
    // server policy immediately.
    let bare_claude = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            agent_profiles: BTreeMap::from([(
                "work".to_string(),
                yunta_domain::id::AgentName::parse("claude").unwrap(),
            )]),
            models: Vec::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
            limit: Default::default(),
        }),
    )
    .await
    .expect_err("undeclared agent profile override `claude` fails agent profile lookup after passing policy");
    assert!(
        refused_by(&bare_claude, "unknown_agent_profile"),
        "{bare_claude:?}"
    );
    assert!(
        !refused_by(&bare_claude, "policy_provider_denied"),
        "{bare_claude:?}"
    );

    let denied = rpc_call(
        &disp,
        &local_admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "agent-wf".into(),
            request: None,
            inputs: BTreeMap::new(),
            project: None,
            base: None,
            agent_profiles: BTreeMap::from([(
                "work".to_string(),
                yunta_domain::id::AgentName::parse("codex").unwrap(),
            )]),
            models: Vec::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            with_changes: false,
            idempotency_key: None,
            limit: Default::default(),
        }),
    )
    .await
    .expect_err("excluded bare provider `codex` must be refused by policy");
    assert!(refused_by(&denied, "policy_provider_denied"), "{denied:?}");
}

/// A remote reader's events, receipt, verification and decision keep a literal gateway origin,
/// lose one a host command printed, and hold no daemon-side detail of an issue that stopped a
/// launch: only the code, message and fix written for a remote reader.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_remote_reader_keeps_literal_gateway_origins_and_no_launch_issue_detail() {
    use yunta_domain::event::{DecisionKind, DecisionOption, Failure};
    use yunta_domain::launch::{LaunchIssue, ReadStep, SecretIssue, TrustStoreIssue};
    use yunta_engine::engine::{sanitize_config_layer_error, ConfigLayerLoadState};

    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    init_git_repo(&project, "version: 1\n", &[]);
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            false,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(Arc::clone(&engine), data.join("d.sock"), "admin".into()).unwrap();
    let remote = AuthContext::remote_principal("bob".into(), Role::Admin, None);
    let local = AuthContext::local_admin("alice".into());

    // What only this machine may know: a layer's path and parser words, a trust store path and
    // the OS answer, and what a secret's source printed.
    let daemon_details = [
        "/srv/daemon-home/machine.yaml",
        "machine-parser-words",
        "/srv/daemon-home/corp-ca.pem",
        "os error 13",
        "vault printed token-shaped-output",
        "secret-internal.corp",
    ];
    let layer_state = ConfigLayerLoadState::Invalid {
        path: std::path::PathBuf::from("/srv/daemon-home/machine.yaml"),
        rule: "config_unknown_key".into(),
        message: "machine-parser-words".into(),
        fix: None,
        line: Some(3),
        column: Some(1),
        length: None,
    };
    let layer = yunta_domain::launch::InvalidConfigLayer {
        local: sanitize_config_layer_error(
            yunta_domain::config::ConfigScope::Machine,
            &layer_state,
            false,
        )
        .unwrap(),
        remote: sanitize_config_layer_error(
            yunta_domain::config::ConfigScope::Machine,
            &layer_state,
            true,
        )
        .unwrap(),
    };
    let issues: Vec<LaunchIssue> = vec![
        layer.into(),
        TrustStoreIssue::Unreadable {
            path: "/srv/daemon-home/corp-ca.pem".into(),
            step: ReadStep::Read,
            error: "Permission denied (os error 13)".into(),
        }
        .into(),
        SecretIssue::Unresolved {
            name: yunta_domain::id::SecretName::parse("GW_TOKEN").unwrap(),
            detail: "vault printed token-shaped-output".into(),
        }
        .into(),
    ];

    let run_id = yunta_domain::id::RunId::from_parts(1_760_000_000_700, 7);
    let node = yunta_domain::id::NodePath::parse("work").unwrap();
    let decision = yunta_domain::id::DecisionId::example();
    let opened = |n: u128, launch: yunta_domain::launch::SessionLaunch| EventBody::SessionOpened {
        goes_on_from: None,
        session: yunta_domain::id::SessionId::from_parts(1_760_000_000_700, n),
        task: None,
        node: node.clone(),
        visit: 1,
        provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
        model: "sonnet".to_string(),
        resume_handle: None,
        model_name: None,
        cli: None,
        effort: None,
        review_role: None,
        agent_profile_name: None,
        launch,
    };
    let dynamic = launch_through(
        "https://secret-internal.corp:8443",
        GatewaySource::Dynamic,
        GatewayAccess::Private,
    );
    let literal = launch_through(
        "https://gw.corp.example:443",
        GatewaySource::Literal,
        GatewayAccess::Public,
    );
    let receipt = yunta_domain::document::Receipt {
        target: None,
        pending_usage: Default::default(),
        at_least: false,
        run: run_id.clone(),
        through: yunta_domain::id::Seq::new(5).unwrap(),
        log_digest: yunta_domain::id::Digest::of_bytes(b"log"),
        delivered_commit: None,
        accepted_without_evidence: Vec::new(),
        sessions: [&dynamic, &literal]
            .into_iter()
            .map(|launch| yunta_domain::document::ReceiptSession {
                goes_on_from: None,
                id: yunta_domain::id::SessionId::example(),
                node: yunta_domain::id::NodePath::parse("sort").unwrap(),
                task: None,
                role: None,
                took_over: None,
                provider: yunta_domain::id::ProviderId::parse("claude").unwrap(),
                cli: None,
                model: "claude-sonnet-5-6".into(),
                model_name: "Sonnet 5.6".into(),
                stand_in: None,
                earlier_stand_ins: Vec::new(),
                sandbox: "seatbelt".into(),
                launch: launch.clone(),
            })
            .collect(),
        spent: yunta_domain::spend::Spend::default(),
        cited_objects: Vec::new(),
        knowledge_pins: Vec::new(),
        workflow_outputs: BTreeMap::new(),
        created_at: Timestamp::from_millis(1_760_000_000_706),
    };
    let receipt_digest = engine
        .blobs()
        .put(&serde_json::to_vec(&receipt).unwrap(), 65_536)
        .unwrap();
    let bodies = vec![
        EventBody::RunCreated {
            target: None,
            project: yunta_domain::id::ProjectId::example(),
            workflow: yunta_domain::id::WorkflowName::parse("agent-wf").unwrap(),
            workflow_digest: yunta_domain::id::Digest::of_bytes(b"agent-wf"),
            config: Box::new(engine.load_config().run),
            base_sha: "0000000000000000000000000000000000000000".to_string(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            agent_profile_overrides: BTreeMap::new(),
            models: Default::default(),
            ask_always: false,
            work_item_fingerprint: None,
            effective_level: None,
            spend_project: None,
            merge_repair_item_id: None,
            workflow_pack: None,
            workflow_pack_digest: None,
            project_config_blob: None,
            remote_caller: false,
        },
        opened(1, dynamic.clone()),
        opened(2, literal.clone()),
        EventBody::NodeFailed {
            node: node.clone(),
            visit: 2,
            failure: Failure::LaunchRefused {
                issues: issues.clone(),
            },
        },
        EventBody::DecisionOpened {
            decision: decision.clone(),
            decision_kind: DecisionKind::Failure,
            node: node.clone(),
            menu: ["retry", "stop"]
                .into_iter()
                .map(|id| DecisionOption {
                    id: yunta_domain::id::OptionId::parse(id).unwrap(),
                    label: id.to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                })
                .collect(),
            commit: None,
            expires_at: None,
            parked_session: None,
            discarded_auto: None,
            allowed_approvers: None,
            about: None,
        },
        EventBody::RunFinished {
            outcome: yunta_domain::event::RunOutcome::NoChanges,
            receipt: receipt_digest,
        },
    ];
    for (i, body) in bodies.into_iter().enumerate() {
        engine
            .store_arc()
            .append(&Event {
                run: run_id.clone(),
                seq: yunta_domain::id::Seq::new(u64::try_from(i).unwrap() + 1).unwrap(),
                at: Timestamp::from_millis(1_760_000_000_700 + i64::try_from(i).unwrap()),
                actor: yunta_domain::event::Actor::engine(),
                body,
            })
            .unwrap();
    }

    let read = |auth: AuthContext, method: &'static str, params: Value| {
        let disp = &disp;
        async move { rpc_call(disp, &auth, method, params).await.unwrap() }
    };
    let events_params = json!(RunEventsParams {
        run_id: run_id.clone(),
        cursor: None,
        limit: Some(50),
    });
    let run_params = json!(RunIdParams {
        run_id: run_id.clone(),
    });
    let decision_params = json!(yunta_protocol::methods::DecisionGetParams {
        run_id: run_id.clone(),
        decision_id: decision.clone(),
        text: None,
        notes: Vec::new(),
    });

    let remote_events = read(remote.clone(), "run.events", events_params.clone()).await;
    let remote_receipt = read(remote.clone(), "run.receipt", run_params.clone()).await;
    let remote_verify = read(remote.clone(), "run.verify", run_params.clone()).await;
    let remote_decision = read(remote.clone(), "decision.get", decision_params.clone()).await;
    for (method, answer) in [
        ("run.events", &remote_events),
        ("run.receipt", &remote_receipt),
        ("run.verify", &remote_verify),
        ("decision.get", &remote_decision),
    ] {
        let text = answer.to_string();
        for detail in daemon_details {
            assert!(
                !text.contains(detail),
                "remote `{method}` carries daemon-side `{detail}`: {text}"
            );
        }
    }
    let remote_page: Page<Event> = serde_json::from_value(remote_events).unwrap();
    assert_eq!(
        event_gateway_origins(&remote_page),
        vec![
            "<redacted>".to_string(),
            "https://gw.corp.example:443".to_string()
        ]
    );
    let remote_receipt: yunta_domain::document::Receipt =
        serde_json::from_value(remote_receipt).unwrap();
    assert_eq!(
        receipt_gateway_origins(&remote_receipt),
        vec![
            "<redacted>".to_string(),
            "https://gw.corp.example:443".to_string()
        ]
    );
    let remote_verify: VerifyReport = serde_json::from_value(remote_verify).unwrap();
    assert_eq!(
        receipt_gateway_origins(&remote_verify.receipt.unwrap()),
        vec![
            "<redacted>".to_string(),
            "https://gw.corp.example:443".to_string()
        ]
    );
    let remote_decision: yunta_protocol::views::DecisionView =
        serde_json::from_value(remote_decision).unwrap();
    let remote_fixes: Vec<(String, String, String)> = issues
        .iter()
        .map(|issue| {
            (
                issue.code().to_string(),
                issue.message(true),
                issue.fix(true),
            )
        })
        .collect();
    assert_eq!(
        remote_decision
            .launch_issues
            .iter()
            .map(|issue| (issue.code.clone(), issue.message.clone(), issue.fix.clone()))
            .collect::<Vec<_>>(),
        remote_fixes
    );

    // A local reader sees every origin and the full text of each issue.
    let local_page: Page<Event> =
        serde_json::from_value(read(local.clone(), "run.events", events_params).await).unwrap();
    assert_eq!(
        event_gateway_origins(&local_page),
        vec![
            "https://secret-internal.corp:8443".to_string(),
            "https://gw.corp.example:443".to_string()
        ]
    );
    let local_decision: yunta_protocol::views::DecisionView =
        serde_json::from_value(read(local, "decision.get", decision_params).await).unwrap();
    assert_eq!(
        local_decision
            .launch_issues
            .iter()
            .map(|issue| issue.message.clone())
            .collect::<Vec<_>>(),
        issues
            .iter()
            .map(|issue| issue.message(false))
            .collect::<Vec<_>>()
    );
    assert!(local_decision.launch_issues[1]
        .message
        .contains("/srv/daemon-home/corp-ca.pem"));
}

/// The keys a launch on a machine with managed settings records.
const MANAGED_KEYS: [&str; 2] = ["env.ANTHROPIC_BASE_URL", "apiKeyHelper"];

/// A launch through a gateway on a machine whose managed settings set `MANAGED_KEYS`, otherwise
/// the example launch.
fn launch_through(
    origin: &str,
    source: GatewaySource,
    access: GatewayAccess,
) -> yunta_domain::launch::SessionLaunch {
    yunta_domain::launch::SessionLaunch {
        gateway: Some(yunta_domain::launch::LaunchGateway {
            origin: origin.to_string(),
            source,
            access,
        }),
        managed_keys: MANAGED_KEYS.map(str::to_string).to_vec(),
        ..yunta_domain::launch::SessionLaunch::example()
    }
}

/// The managed keys each `session_opened` of a page records, in order.
fn event_managed_keys(page: &Page<Event>) -> Vec<Vec<String>> {
    page.items
        .iter()
        .filter_map(|ev| match &ev.body {
            EventBody::SessionOpened { launch, .. } => Some(launch.managed_keys.clone()),
            _ => None,
        })
        .collect()
}

/// The gateway origin each `session_opened` of a page records, in order.
fn event_gateway_origins(page: &Page<Event>) -> Vec<String> {
    page.items
        .iter()
        .filter_map(|ev| match &ev.body {
            EventBody::SessionOpened { launch, .. } => {
                launch.gateway.as_ref().map(|gw| gw.origin.clone())
            }
            _ => None,
        })
        .collect()
}

/// The gateway origin each session of a receipt records, in order.
fn receipt_gateway_origins(receipt: &yunta_domain::document::Receipt) -> Vec<String> {
    receipt
        .sessions
        .iter()
        .filter_map(|s| s.launch.gateway.as_ref().map(|gw| gw.origin.clone()))
        .collect()
}

#[tokio::test]
async fn provider_probe_rpc_enforces_admin_role_policy_tenancy_and_proves_each_step() {
    use yunta_domain::config::LoadsPolicy;
    use yunta_protocol::methods::{ProbeStepState, ProviderProbeParams, ProviderProbeResult};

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

    // Write a secret file the gateway-bound provider passes, so we prove it never leaks into output.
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
                "providers:\n",
                "  probe-acp:\n",
                "    acp: [\"{}\"]\n",
                "    gateway:\n",
                "      url: \"http://127.0.0.1:{}\"\n",
                "      access: private\n",
                "      base_url_env: PROBE_BASE_URL\n",
                "    secrets:\n",
                "      - PROBE_TOKEN: GW_TOK\n",
                "  missing-acp:\n",
                "    acp: [\"definitely-missing-probe-cli-xyz\"]\n",
            ),
            secret_file.display(),
            fake_acp.display(),
            gw_port,
        ),
    )
    .unwrap();

    init_git_repo(
        &project,
        "version: 1\nagent_profiles:\n  dev:\n    provider: probe-acp\n",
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
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(Arc::clone(&engine), data.join("d.sock"), "admin".into()).unwrap();

    let probe = |provider: &str, loads: Option<LoadsPolicy>, project: Option<&str>| {
        json!(ProviderProbeParams {
            provider: provider.into(),
            project: project.map(str::to_string),
            loads,
            turn: false,
        })
    };

    // 1. Non-admin role is refused with Forbidden.
    let viewer = AuthContext::remote_principal("viewer".into(), Role::Viewer, None);
    let err = rpc_call(
        &disp,
        &viewer,
        "provider.probe",
        probe("probe-acp", None, None),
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
        probe("probe-acp", Some(LoadsPolicy::Person), None),
    )
    .await
    .expect_err("remote loads: person must be forbidden");
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Forbidden);
    assert_eq!(err.rule.as_deref(), Some("remote_loads_person_forbidden"));

    // 3. A `loads` value that names no policy is refused as invalid parameters.
    let local_admin = AuthContext::local_admin("admin".into());
    let err = rpc_call(
        &disp,
        &local_admin,
        "provider.probe",
        json!({ "provider": "probe-acp", "loads": "invalid-mode" }),
    )
    .await
    .expect_err("invalid loads must be rejected");
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Invalid);

    // 4. Project-scoped remote admin cannot probe another project.
    let scoped_admin =
        AuthContext::remote_principal("scoped".into(), Role::Admin, Some("alpha".into()));
    let err = rpc_call(
        &disp,
        &scoped_admin,
        "provider.probe",
        probe("probe-acp", None, Some("beta")),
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

    // 6. The probe of a remote caller proves each step offline, defaults to `loads: run`, names
    //    no path of the server and never leaks the provider's secret.
    let res: ProviderProbeResult = serde_json::from_value(
        rpc_call(
            &disp,
            &remote_admin,
            "provider.probe",
            probe("probe-acp", None, None),
        )
        .await
        .expect("provider.probe must succeed even when guards_required is set"),
    )
    .unwrap();
    assert!(res.ready(), "probe should pass: {res:#?}");
    assert_eq!(res.verdict, "Ready.");
    assert_eq!(res.plan.loads, LoadsPolicy::Run);
    assert_eq!(res.cli.path, None, "{res:#?}");
    let states: Vec<(&str, ProbeStepState)> = res
        .proof
        .iter()
        .map(|step| (step.step.as_str(), step.state))
        .collect();
    assert_eq!(
        states,
        vec![
            ("starts", ProbeStepState::Passed),
            ("login", ProbeStepState::Passed),
            ("handshake", ProbeStepState::Passed),
            ("host", ProbeStepState::Passed),
            ("turn", ProbeStepState::NotRun),
        ],
        "{res:#?}"
    );
    let res_json = serde_json::to_string(&res).unwrap();
    assert!(
        !res_json.contains(secret_val),
        "gateway secret must never appear in probe output"
    );
    assert!(
        !res_json.contains(&tmp.path().display().to_string()),
        "a remote caller learns no path of the server: {res_json}"
    );

    // 7. A missing binary is a problem on the plan's `cli` line, and nothing is proven.
    let missing: ProviderProbeResult = serde_json::from_value(
        rpc_call(
            &disp,
            &local_admin,
            "provider.probe",
            probe("missing-acp", None, None),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!missing.ready());
    assert_eq!(missing.verdict, "Not ready: 1 problem.");
    let cli_line = missing
        .plan
        .lines
        .iter()
        .find(|line| line.part == yunta_domain::launch::LaunchPart::Cli)
        .unwrap_or_else(|| panic!("a `cli` line: {missing:#?}"));
    assert_eq!(
        cli_line.problem.as_ref().map(|p| p.code.as_str()),
        Some("provider_binary_not_found"),
        "{missing:#?}"
    );
    assert!(missing.proof.is_empty(), "{missing:#?}");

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
        probe("probe-acp", None, None),
    )
    .await
    .expect_err("execution: remote_only must refuse local provider.probe");
    assert_eq!(local_err.rule.as_deref(), Some("policy_remote_only"));

    drop(gw_listener);
}
