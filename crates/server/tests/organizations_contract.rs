//! Organization policy, signed bundle, key-through-gateway, JWKS, `yunta/verified`,
//! `remote_only`, `no_self_approval`, `redaction.patterns`, spend ceilings, rate limits,
//! separate `audit.export`, and 1,000-request gateway latency benchmark.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use yunta_client::http::HttpClient;
use yunta_domain::event::Surface;
use yunta_domain::id::{OptionId, Timestamp};
use yunta_domain::policy::{verify_policy_bundle, ExecutionMode, OrgPolicy};
use yunta_domain::spend::{SpendLimit, Usd, Used};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::{InMemoryForge, PullRequestState};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AuditExportPage, AuditExportParams, DecisionResolveParams, DecisionResolveResult,
    DiagnoseBundle, DiagnoseParams, EmptyParams, PolicySaveParams, PolicyStatusView, Role,
    RunIdParams, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{PreflightReport, RunView};
use yunta_server::dispatch::Dispatcher;
use yunta_server::gateway::{GatewayConfig, GatewayState, RunTokenClaims};
use yunta_server::http::RemoteServer;
use yunta_testkit::parity::until;

const ORG_CFG: &str = r#"version: 1
agent_profiles:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#;

const ORG_WF: &str = r#"version: 1
description: Plan gate, PR, and external approval for org policy verification
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: plan, max: 2 }
  apply:
    kind: command
    after: [approve]
    permissions: edit
    scope: tree
    script: "printf 'org-updated\n' > README.md"
  open-pr:
    kind: pull_request
    after: [apply]
    title: Org Verified PR
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
"#;

/// Whether a refused `run.start` carries a launch report with an issue under `rule`.
fn refused_by(err: &ProtocolError, rule: &str) -> bool {
    PreflightReport::of_refusal(err)
        .is_some_and(|report| report.issues.iter().any(|issue| issue.kind.rule() == rule))
}

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn setup_org_fixture() -> (TempDir, Arc<InMemoryForge>, Arc<Dispatcher>) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "org fixture\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), ORG_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/ship.yaml"), ORG_WF).unwrap();

    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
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
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let disp =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "local-user".into()).unwrap());
    (tmp, forge, disp)
}

#[tokio::test]
async fn policy_model_refusal_remote_only_no_self_approval_verified_check_and_audit() {
    let (_tmp, forge, disp) = setup_org_fixture();
    let srv = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let endpoint = srv.local_addr().to_string();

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
    let alice_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "alice".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let bob_tok = disp
        .tokens()
        .create(&TokenCreateParams {
            name: "bob".into(),
            role: Role::Approver,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;

    let admin = HttpClient::connect(&endpoint, &admin_tok, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let alice = HttpClient::connect(&endpoint, &alice_tok, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    let bob = HttpClient::connect(&endpoint, &bob_tok, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    // 1. Without a policy, policy.status reports active=false.
    let initial: PolicyStatusView = admin.call("policy.status", &EmptyParams {}).await.unwrap();
    assert!(!initial.active);

    // 2. Save a strict policy that forbids gpt-5.3-codex -> run.start refused with policy_model_denied.
    let saved_strict: PolicyStatusView = admin
        .call(
            "policy.save",
            &PolicySaveParams {
                policy: OrgPolicy {
                    models_allow: vec!["claude-sonnet-4-6".into()],
                    ..OrgPolicy::default()
                },
                ttl_ms: Some(60_000),
            },
        )
        .await
        .unwrap();
    assert!(saved_strict.active);
    let bundle = saved_strict.bundle.as_ref().expect("signed bundle");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(
        verify_policy_bundle(bundle, &disp.policy().keypair().public_key_bytes(), now_ms).is_ok()
    );

    let req = RunRequest {
        workspace: None,
        work_item: None,
        workflow: "ship".into(),
        request: Some("Ship feature".into()),
        inputs: BTreeMap::new(),
        gates: BTreeMap::new(),
        ask_always: false,
        base: None,
        with_changes: false,
        agent_profiles: BTreeMap::new(),
        models: Vec::new(),
        idempotency_key: Some("org-1".into()),
        project: None,
        limit: Default::default(),
    };
    let denied = alice
        .call::<_, RunView>("run.start", &req)
        .await
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode::Refused);
    assert!(refused_by(&denied, "policy_model_denied"), "{denied:?}");

    // 3. Save policy allowing gpt-5.3-codex, requiring remote_only + no_self_approval + redaction pattern.
    let _: PolicyStatusView = admin
        .call(
            "policy.save",
            &PolicySaveParams {
                policy: OrgPolicy {
                    models_allow: vec!["gpt-5.3-codex".into()],
                    execution: ExecutionMode::RemoteOnly,
                    no_self_approval: true,
                    redaction_patterns: vec![r"CORP_SECRET_[0-9]{6}".to_string()],
                    per_day: SpendLimit {
                        cost: Usd::from_dollars(10.0),
                        tokens: None,
                    },
                    ..OrgPolicy::default()
                },
                ttl_ms: Some(60_000),
            },
        )
        .await
        .unwrap();

    // Local (non-remote) run must be refused under `execution: remote_only`.
    let local_resp = disp
        .handle(
            RpcRequest::new(RpcId::Number(1), "run.start", json!(req)),
            Surface::Cli,
        )
        .await;
    let local_err = local_resp.error.expect("local run must be refused");
    assert_eq!(local_err.data.code, ErrorCode::Refused);
    assert!(
        refused_by(&local_err.data, "policy_remote_only"),
        "{local_err:?}"
    );

    // Remote run by alice succeeds with ZERO policy network calls per step!
    let run: RunView = alice.call("run.start", &req).await.unwrap();
    assert_eq!(disp.policy().step_network_calls(), 0);
    let dec_id = run.decisions.iter().find(|d| d.open).unwrap().id.clone();

    for (client, allowed) in [(&alice, false), (&bob, true)] {
        let params = json!({"run_id":run.id});
        let detail: serde_json::Value = client.call("run.get", &params).await.unwrap();
        let page: serde_json::Value = client.call("run.list", &json!({})).await.unwrap();
        let row = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == run.id.as_str())
            .unwrap();
        for item in [&detail, row] {
            let decision = item["decisions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["id"] == dec_id.as_str())
                .unwrap();
            assert_eq!(decision["can_resolve"], allowed);
        }
    }

    // Self-approval by alice must be rejected with Forbidden (`no_self_approval`).
    let self_err = alice
        .call::<_, RunView>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec_id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(self_err.code, ErrorCode::Forbidden);
    assert_eq!(self_err.rule.as_deref(), Some("no_self_approval"));

    // Bob (different actor) approves -> PR opens -> PR approved -> run.sync finishes and publishes `yunta/verified`!
    let after_bob: RunView = bob
        .call::<_, DecisionResolveResult>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec_id.clone(),
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
        )
        .await
        .unwrap()
        .run;
    let pr = after_bob.pull_request.expect("PR opened");
    forge
        .set_state(pr.number, PullRequestState::Approved)
        .unwrap();
    let finished: RunView = bob
        .call(
            "run.sync",
            &RunIdParams {
                run_id: run.id.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(finished.status, yunta_domain::event::RunStatus::Finished);
    assert_eq!(disp.policy().step_network_calls(), 0);

    let replayed: RunView = bob
        .call::<_, DecisionResolveResult>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec_id,
                option: OptionId::parse("approve").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            },
        )
        .await
        .unwrap()
        .run;
    assert_eq!(replayed.revision, finished.revision);
    let receipt = finished.receipt.expect("a finished run has a receipt");
    until("the check of the receipt reaching the pull request", || {
        let checks = forge.checks_for(pr.number);
        checks
            .iter()
            .any(|check| check.receipt_digest == receipt.as_str())
    })
    .await;
    let checks = forge.checks_for(pr.number);
    assert_eq!(checks.len(), 1, "expected yunta/verified check on PR");
    assert_eq!(checks[0].context, "yunta/verified");
    assert_eq!(checks[0].state, "success");
    assert!(!checks[0].workflow_digest.is_empty());
    assert!(!checks[0].receipt_digest.is_empty());

    // 4. Verify policy redaction pattern masks matching tokens in logs and daemon.diagnose.
    disp.append_log("emitted token CORP_SECRET_123456 during check");
    let diag: DiagnoseBundle = admin
        .call("daemon.diagnose", &DiagnoseParams { run_id: None })
        .await
        .unwrap();
    assert!(diag
        .daemon_log_tail
        .iter()
        .all(|line| !line.contains("CORP_SECRET_123456")));
    assert!(diag
        .daemon_log_tail
        .iter()
        .any(|line| line.contains("[REDACTED]")));

    // 5. The project's limit of a day refuses new runs once reached.
    let used = Used {
        cost: Usd::from_dollars(10.0).unwrap(),
        tokens: 4_000_000,
        unpriced_tokens: 0,
    };
    disp.policy()
        .record_spend("default", &used, now_ms)
        .unwrap();
    let spend_err = alice
        .call::<_, RunView>(
            "run.start",
            &RunRequest {
                idempotency_key: Some("org-2".into()),
                ..req
            },
        )
        .await
        .unwrap_err();
    assert_eq!(spend_err.code, ErrorCode::Refused);
    assert!(refused_by(&spend_err, "project_limit"), "{spend_err:?}");

    // 6. Rate limiting refuses burst requests and records rejections in audit.
    let _: PolicyStatusView = admin
        .call(
            "policy.save",
            &PolicySaveParams {
                policy: OrgPolicy {
                    rate_limit_per_minute: Some(2),
                    ..OrgPolicy::default()
                },
                ttl_ms: Some(60_000),
            },
        )
        .await
        .unwrap();
    let _: PolicyStatusView = alice.call("policy.status", &EmptyParams {}).await.unwrap();
    let _: PolicyStatusView = alice.call("policy.status", &EmptyParams {}).await.unwrap();
    let rl_err = alice
        .call::<_, PolicyStatusView>("policy.status", &EmptyParams {})
        .await
        .unwrap_err();
    assert_eq!(rl_err.code, ErrorCode::Refused);
    assert_eq!(rl_err.rule.as_deref(), Some("rate_limited"));

    // 7. Audit export captures allowed commands, policy rejections, and rate limits as JSON Lines.
    let audit: AuditExportPage = admin
        .call(
            "audit.export",
            &AuditExportParams {
                since_seq: Some(0),
                limit: Some(100),
            },
        )
        .await
        .unwrap();
    assert!(audit
        .records
        .iter()
        .any(|r| r.rule.as_deref() == Some("policy_model_denied")));
    assert!(audit
        .records
        .iter()
        .any(|r| r.rule.as_deref() == Some("no_self_approval")));
    assert!(audit
        .records
        .iter()
        .any(|r| r.rule.as_deref() == Some("project_limit")));
    assert!(audit
        .records
        .iter()
        .any(|r| r.rule.as_deref() == Some("rate_limited")));
    assert_eq!(audit.jsonl.lines().count(), audit.records.len());

    srv.stop().await;
}

#[tokio::test]
async fn gateway_injects_provider_key_publishes_jwks_and_adds_under_20ms_median() {
    let (_tmp, _forge, disp) = setup_org_fixture();
    let real_provider_key = "sk-server-only-provider-key-987654";

    // Start local fixed-body upstream HTTP server asserting it receives `x-api-key: <real_provider_key>`.
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let expected_key = real_provider_key.to_string();
    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = upstream_listener.accept().await else {
                break;
            };
            let key = expected_key.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut content_len = 0usize;
                let mut saw_key = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let t = line.trim();
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.trim().eq_ignore_ascii_case("x-api-key") && v.trim() == key {
                            saw_key = true;
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let resp_body = if saw_key {
                    b"{\"ok\":true,\"key_injected\":true,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}"
                        as &[u8]
                } else {
                    b"{\"ok\":true,\"key_injected\":false,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}"
                        as &[u8]
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = w.write_all(head.as_bytes()).await;
                let _ = w.write_all(resp_body).await;
                let _ = w.flush().await;
            });
        }
    });

    // Enable the server's included gateway.
    disp.gateway()
        .configure(
            GatewayConfig {
                enabled: true,
                upstream_endpoint: upstream_addr.to_string(),
                upstream_path: "/messages".into(),
                provider_api_key: real_provider_key.into(),
                provider_header: "x-api-key".into(),
            },
            &yunta_sandbox::ca_bundle::CaBundle::default(),
        )
        .unwrap();

    let srv = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let gw_addr = srv.local_addr();

    // 1. Verify /.well-known/jwks.json publishes the server's Ed25519 public key.
    let (status, jwks_bytes) = raw_http(gw_addr, "GET", "/.well-known/jwks.json", None, b"").await;
    assert_eq!(status, 200);
    let jwks: serde_json::Value = serde_json::from_slice(&jwks_bytes).unwrap();
    assert_eq!(jwks["keys"][0]["kty"], json!("OKP"));
    assert_eq!(jwks["keys"][0]["crv"], json!("Ed25519"));
    assert_eq!(
        jwks["keys"][0]["x"],
        json!(disp.policy().keypair().public_key_jwk_x())
    );

    // 2. Seed a live run and issue a signed RunToken (session never sees `real_provider_key`!).
    use yunta_store::traits::EventStore as _;
    let live_run = yunta_domain::id::RunId::from_parts(1_700_000_000_000, 1);
    disp.engine()
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: live_run.clone(),
            seq: yunta_domain::id::Seq::FIRST,
            at: yunta_domain::id::Timestamp::from_millis(1_700_000_000_000),
            actor: yunta_domain::event::Actor::engine(),
            body: yunta_domain::event::EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::parse("ship").unwrap(),
                workflow_digest: yunta_domain::id::Digest::of_bytes(b"ship"),
                config: Box::default(),
                base_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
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
        })
        .unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let run_token = GatewayState::issue_run_token(
        disp.policy().keypair(),
        &RunTokenClaims {
            run_id: live_run.as_str().to_string(),
            actor_id: "alice".into(),
            project: "default".into(),
            allowed_models: vec!["claude-sonnet-4-6".into()],
            max_tokens: Some(50_000),
            expires_at_ms: now_ms + 60_000,
            key_id: disp.policy().keypair().key_id().into(),
        },
    );
    assert!(!run_token.contains(real_provider_key));

    // Disallowed model must be refused (403).
    let (denied_status, _) = raw_http(
        gw_addr,
        "POST",
        "/gateway/messages",
        Some(&run_token),
        br#"{"model":"gpt-5.3-codex"}"#,
    )
    .await;
    assert_eq!(denied_status, 403);

    // Allowed model forwards and upstream confirms server-side provider key was injected!
    let payload = br#"{"model":"claude-sonnet-4-6","prompt":"hi"}"#;
    let (ok_status, ok_body) = raw_http(
        gw_addr,
        "POST",
        "/gateway/messages",
        Some(&run_token),
        payload,
    )
    .await;
    assert_eq!(ok_status, 200);
    let parsed: serde_json::Value = serde_json::from_slice(&ok_body).unwrap();
    assert_eq!(parsed["key_injected"], json!(true));

    // 3. Performance probe: 1,000 requests direct vs 1,000 requests through gateway -> median delta < 20 ms!
    let mut direct_us = Vec::with_capacity(1_000);
    for _ in 0..1_000 {
        let t0 = Instant::now();
        let (st, _) = raw_http(upstream_addr, "POST", "/messages", None, payload).await;
        assert_eq!(st, 200);
        direct_us.push(t0.elapsed().as_micros());
    }
    let mut gw_us = Vec::with_capacity(1_000);
    for _ in 0..1_000 {
        let t0 = Instant::now();
        let (st, _) = raw_http(
            gw_addr,
            "POST",
            "/gateway/messages",
            Some(&run_token),
            payload,
        )
        .await;
        assert_eq!(st, 200);
        gw_us.push(t0.elapsed().as_micros());
    }
    direct_us.sort_unstable();
    gw_us.sort_unstable();
    let direct_med_us = direct_us[500];
    let gw_med_us = gw_us[500];
    let added_ms = gw_med_us.saturating_sub(direct_med_us) as f64 / 1000.0;
    assert!(
        added_ms < 20.0,
        "gateway added median latency {added_ms:.2}ms exceeded 20ms budget (direct={direct_med_us}us, gw={gw_med_us}us)"
    );

    srv.stop().await;
    upstream_task.abort();
}

async fn raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let auth_line = bearer
        .map(|tok| format!("Authorization: Bearer {tok}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth_line}Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.trim().split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut resp = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut resp).await.unwrap();
    }
    (status, resp)
}
