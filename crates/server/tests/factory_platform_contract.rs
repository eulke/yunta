//! Control-Plane factory platform contract suite:
//! - `MetricsDisabledContract` (zero collection, `feature_disabled` RPCs, `initialize` omission, HTTP 403 `/metrics`)
//! - `KnowledgeReplayContract` (Control-Plane HTTP RAG double, deterministic crash/resume replay with server stopped, `network: none` & anti-SSRF blocks, no caching on error)
//! - `LearningGuardContract` (deterministic pre-clustering, strict anti-weakening guard before PR creation, Draft PR creation, `reject_cooldown`, `purge_run` & `purge_actor`)
//! - Performance budgets: `< 15 ms` p95 event append & `< 200 ms` `metrics.summary` over 10,000 runs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use yunta_client::http::HttpClient;
use yunta_domain::event::{Actor, ActorKind, Event, EventBody, KnowledgeStatus, Surface};
use yunta_domain::id::{
    Digest, NodePath, ProjectId, RunId, Seq, StepId, StepKind, Timestamp, WorkflowName,
};
use yunta_domain::learning::{
    LearningProposalStatus, LearningSignal, LearningSignalKind, ProposedFileChange,
};
use yunta_domain::metrics::{ActorAttributionCeiling, MetricsSummaryView};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::rag::{RagAuthMode, RagSourceConfig, RagTransport, RagTrustLevel};
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::rag::RagQueryContext;
use yunta_forge::port::{ForgePort, InMemoryForge};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AckResult, Capability, EmptyParams, LearningDismissParams, LearningProposalsResult,
    LearningPurgeActorParams, LearningPurgeRunParams, LearningSignalsParams, LearningSignalsResult,
    LearningTriggerParams, LearningTriggerResult, MetricsExportResult, MetricsFlakyResult,
    PolicySaveParams, PolicyStatusView, Role, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::RunView;
use yunta_sandbox::env::SecretRedactor;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_store::postgres::{PostgresConfig, PostgresStore};
use yunta_store::traits::EventStore;

const SIMPLE_CFG: &str = r#"version: 1
commands:
  ok:
    cmd: "true"
"#;

const OPEN_GATE_WF: &str = r#"version: 1
description: Gate workflow for RAG and learning tests
defaults:
  on_failure: { "*": ask }
nodes:
  review:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

async fn setup_platform_server() -> (
    TempDir,
    Arc<InMemoryForge>,
    Arc<Dispatcher>,
    RemoteServer,
    String,
    String,
) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "platform fixture\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), SIMPLE_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/gate.yaml"), OPEN_GATE_WF).unwrap();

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
            false,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .expect("engine"),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let dispatcher =
        Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "admin".into()).unwrap());
    let admin_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "admin-tok".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&dispatcher))
        .await
        .expect("bind");
    let endpoint = server.local_addr().to_string();
    (tmp, forge, dispatcher, server, endpoint, admin_tok)
}

async fn http_get_response(
    endpoint: &str,
    path: &str,
    bearer: Option<&str>,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(endpoint).await.unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {endpoint}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

async fn http_get_status(endpoint: &str, path: &str, bearer: Option<&str>) -> u16 {
    http_get_response(endpoint, path, bearer).await.0
}

#[tokio::test]
async fn metrics_disabled_contract_and_10000_run_summary_under_200ms() {
    let (_tmp, _forge, dispatcher, _server, endpoint, token) = setup_platform_server().await;
    dispatcher
        .engine()
        .record_flaky_test("default", "suite::payments::retry", true)
        .unwrap();

    // 1. Seed 10,000 runs and verify `metrics.summary` completes well under 200 ms!
    dispatcher.engine().seed_benchmark_runs(10_000).unwrap();

    let client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert!(
        client.capabilities().contains(&Capability::Metrics),
        "metrics capability should be advertised when enabled"
    );

    let t0 = Instant::now();
    let summary: MetricsSummaryView = client
        .call("metrics.summary", &EmptyParams {})
        .await
        .unwrap();
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        elapsed_ms < 200,
        "metrics.summary over 10,000 runs took {elapsed_ms} ms (budget < 200 ms)"
    );
    assert_eq!(summary.flow.as_ref().unwrap().total_runs, 10_000);
    assert_eq!(
        summary
            .quality_rework
            .as_ref()
            .unwrap()
            .quarantined_flaky_tests,
        1
    );

    let flaky: MetricsFlakyResult = client.call("metrics.flaky", &EmptyParams {}).await.unwrap();
    assert_eq!(flaky.tests.len(), 1);
    let export: MetricsExportResult = client
        .call("metrics.export", &EmptyParams {})
        .await
        .unwrap();
    assert!(export.prometheus.contains("yunta_factory_runs_total 10000"));
    // Unauthenticated remote GET /metrics MUST be rejected with 401.
    assert_eq!(http_get_status(&endpoint, "/metrics", None).await, 401);
    let (metrics_status, metrics_headers, metrics_body) =
        http_get_response(&endpoint, "/metrics", Some(&token)).await;
    assert_eq!(metrics_status, 200);
    assert!(
        metrics_headers.lines().any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("content-type")
                    && v.trim().eq_ignore_ascii_case(
                        "application/openmetrics-text; version=1.0.0; charset=utf-8",
                    )
            })
        }),
        "GET /metrics must return OpenMetrics 1.0.0 content-type, got:\n{metrics_headers}"
    );
    assert!(
        metrics_body.contains("yunta_factory_runs_total 10000"),
        "GET /metrics body missing factory run counter:\n{metrics_body}"
    );
    for reason in ["after_failure", "sent_back"] {
        let counter = format!("yunta_factory_repeat_visits_total{{reason=\"{reason}\"}} 0");
        assert!(
            metrics_body.contains(&counter),
            "GET /metrics body missing `{counter}`:\n{metrics_body}"
        );
    }
    assert!(
        metrics_body.trim_end().ends_with("# EOF"),
        "GET /metrics body must end with OpenMetrics # EOF sentinel:\n{metrics_body}"
    );
    for help_line in metrics_body.lines().filter(|l| l.starts_with("# HELP ")) {
        assert!(
            !help_line.ends_with(".."),
            "OpenMetrics # HELP line must not have double periods: `{help_line}`"
        );
    }

    // 2. Deny `economics` quadrant -> summary omits `economics` while keeping `flow`!
    let _: PolicyStatusView = client
        .call(
            "policy.save",
            &PolicySaveParams {
                policy: OrgPolicy {
                    metrics_allowed: true,
                    metrics_groups_deny: vec!["economics".into()],
                    ..Default::default()
                },
                ttl_ms: None,
            },
        )
        .await
        .unwrap();
    let filtered: MetricsSummaryView = client
        .call("metrics.summary", &EmptyParams {})
        .await
        .unwrap();
    assert!(filtered.flow.is_some());
    assert!(filtered.economics.is_none());

    // 3. Flip `policy.metrics_allowed: false` -> `MetricsDisabledContract`!
    let _: PolicyStatusView = client
        .call(
            "policy.save",
            &PolicySaveParams {
                policy: OrgPolicy {
                    metrics_allowed: false,
                    ..Default::default()
                },
                ttl_ms: None,
            },
        )
        .await
        .unwrap();

    let fresh_client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert!(
        !fresh_client.capabilities().contains(&Capability::Metrics),
        "metrics capability MUST be omitted from initialize when disabled"
    );

    for method in ["metrics.summary", "metrics.flaky", "metrics.export"] {
        let err = fresh_client
            .call::<_, serde_json::Value>(method, &EmptyParams {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Refused);
        assert_eq!(err.rule.as_deref(), Some("feature_disabled"));
    }
    assert_eq!(
        http_get_status(&endpoint, "/metrics", Some(&token)).await,
        403
    );
}

#[tokio::test]
async fn knowledge_replay_contract_with_live_rag_double_stopped_on_resume() {
    let (_tmp, _forge, dispatcher, _server, endpoint, token) = setup_platform_server().await;
    let client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    // Start a real open run so `KnowledgeConsulted` appends cleanly into the event log.
    let run: RunView = client
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Spawn a real HTTP RAG double on loopback.
    let rag_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rag_addr = rag_listener.local_addr().unwrap();
    let rag_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = rag_listener.accept().await {
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            if !req_str.contains("Ed25519") {
                let mut more = [0u8; 4096];
                let _ = stream.read(&mut more).await;
            }
            let body = serde_json::to_vec(&json!({
                "chunks": [
                    { "id": "doc-1", "uri": "https://wiki.internal/auth", "title": "OIDC Auth", "text": "Always verify Ed25519 signatures before trusting bundles.", "score_milli": 910 },
                    { "id": "doc-dup", "uri": "https://wiki.internal/auth2", "title": "OIDC Auth Dup", "text": "Always verify Ed25519 signatures before trusting bundles.", "score_milli": 800 },
                    { "id": "doc-noise", "uri": "https://wiki.internal/noise", "title": "Noise", "text": "Irrelevant note.", "score_milli": 120 }
                ]
            }))
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
    });

    // Anti-SSRF rejects cloud metadata endpoint unconditionally.
    assert!(dispatcher
        .engine()
        .rag()
        .register_source(RagSourceConfig {
            source_id: "evil-ssrf".into(),
            endpoint: "http://169.254.169.254/latest/meta-data".into(),
            transport: RagTransport::Http,
            tool_name: None,
            top_k: 6,
            max_chunk_bytes: 1536,
            max_response_bytes: 12288,
            min_score_milli: 450,
            trust_level: RagTrustLevel::ExternalUntrusted,
            auth_mode: RagAuthMode::ProjectPrincipal,
            allowed_projects: Vec::new(),
            allowed_groups: Vec::new(),
            allowed_hosts: Vec::new(),
            allowed_internal_cidrs: vec!["169.254.169.254".into()],
            ..RagSourceConfig::default()
        })
        .is_err());

    // Register the loopback RAG double with explicit internal CIDR allowlist.
    dispatcher
        .engine()
        .rag()
        .register_source(RagSourceConfig {
            source_id: "corp-wiki-rag".into(),
            endpoint: format!("http://{rag_addr}/search"),
            transport: RagTransport::Http,
            tool_name: None,
            top_k: 6,
            max_chunk_bytes: 1536,
            max_response_bytes: 12288,
            min_score_milli: 450,
            trust_level: RagTrustLevel::ExternalUntrusted,
            auth_mode: RagAuthMode::ActorOidc,
            allowed_projects: vec!["default".into()],
            allowed_groups: Vec::new(),
            allowed_hosts: Vec::new(),
            allowed_internal_cidrs: vec!["127.0.0.0/8".into()],
            ..RagSourceConfig::default()
        })
        .unwrap();

    let redactor = SecretRedactor::new(vec!["SECRET_TOKEN_123".into()]);
    let node_path = NodePath::parse("plan").unwrap();
    let step1 = StepId::derive(&node_path, 1, None, StepKind::SessionOpen, 1);

    // Hard block under `network: none`.
    let net_none_ctx = RagQueryContext {
        run_id: run.id.clone(),
        node_path: node_path.clone(),
        visit_index: 1,
        step_id: step1.clone(),
        project_id: "default".into(),
        actor_kind: ActorKind::Person,
        actor_groups: Vec::new(),
        actor_subject: Some("person@acme.test".into()),
        actor_oidc_token: Some("person-oidc-jwt".into()),
        project_attributes: BTreeMap::new(),
        network_is_none: true,
        node_is_edit: false,
        policy_allow_untrusted_with_edit: false,
        use_replay_cache: true,
    };
    let net_err = dispatcher
        .engine()
        .query_rag_for_run("corp-wiki-rag", "Ed25519", &net_none_ctx, &redactor)
        .await
        .unwrap_err();
    assert_eq!(net_err.code, ErrorCode::Refused);

    // Live query succeeds, filters noise/dups, delimits untrusted chunk, persists blob & event!
    let live_ctx = RagQueryContext {
        network_is_none: false,
        ..net_none_ctx
    };
    let live_res = dispatcher
        .engine()
        .query_rag_for_run(
            "corp-wiki-rag",
            "Ed25519 SECRET_TOKEN_123",
            &live_ctx,
            &redactor,
        )
        .await
        .unwrap();
    assert_eq!(live_res.status, KnowledgeStatus::Ok);
    assert!(!live_res.from_replay_cache);
    assert_eq!(live_res.chunks.len(), 1);
    assert!(live_res.chunks[0].untrusted_delimited);
    assert!(live_res.chunks[0].text.contains("Ed25519"));

    // STOP the live RAG server completely!
    rag_task.abort();

    // Simulate crash/resume with a DIFFERENT StepId -> rehydrate from `KnowledgeConsulted`
    // and confirm deterministic replay succeeds with identical chunks while RAG server is DOWN!
    let seeded = dispatcher.engine().rehydrate_rag_replay(&run.id).unwrap();
    assert_eq!(seeded, 1);
    let step2 = StepId::derive(&node_path, 1, None, StepKind::SessionOpen, 99);
    let resumed_ctx = RagQueryContext {
        step_id: step2,
        ..live_ctx.clone()
    };
    let replayed = dispatcher
        .engine()
        .query_rag_for_run(
            "corp-wiki-rag",
            "Ed25519 SECRET_TOKEN_123",
            &resumed_ctx,
            &redactor,
        )
        .await
        .unwrap();
    assert!(replayed.from_replay_cache);
    assert_eq!(replayed.chunks, live_res.chunks);

    // A different query hitting the now-stopped server records `KnowledgeStatus::Error` and is NOT cached!
    let failed_res = dispatcher
        .engine()
        .query_rag_for_run("corp-wiki-rag", "uncached query", &resumed_ctx, &redactor)
        .await
        .unwrap();
    assert_eq!(failed_res.status, KnowledgeStatus::Error);
    assert!(!failed_res.from_replay_cache);
    let failed_retry = dispatcher
        .engine()
        .query_rag_for_run("corp-wiki-rag", "uncached query", &resumed_ctx, &redactor)
        .await
        .unwrap();
    assert!(
        !failed_retry.from_replay_cache,
        "timeout/error MUST never be cached"
    );
}

#[tokio::test]
async fn learning_guard_contract_rejects_weakening_opens_draft_pr_and_enforces_cooldown_and_purge()
{
    let (_tmp, forge, dispatcher, _server, endpoint, token) = setup_platform_server().await;
    let client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    // Record 3 recurring failure signals under default privacy ceiling (`actor_attribution: none`).
    let run1 = RunId::example();
    for i in 0..3u64 {
        dispatcher
            .engine()
            .record_learning_signal(
                LearningSignal {
                    signal_seq: 0,
                    at_ms: 1_700_000_000_000 + i as i64,
                    kind: LearningSignalKind::PrHumanRework,
                    run_id: if i == 0 {
                        run1.as_str().to_string()
                    } else {
                        format!("01ARZ3NDEKTSV4RRFFQ69G5FA{i}")
                    },
                    project_id: "default".into(),
                    actor_id: Some("alice@acme.test".into()),
                    area: "payments".into(),
                    failure_kind: Some("guards".into()),
                    stack: Some("rust".into()),
                    file_pattern: Some("crates/payments/**".into()),
                },
                None,
            )
            .unwrap();
    }

    // Verify zero person identifiers stored when attribution ceiling is `none` + deterministic cluster formed.
    let sig_res: LearningSignalsResult = client
        .call("learning.signals", &LearningSignalsParams::default())
        .await
        .unwrap();
    assert_eq!(sig_res.signals.len(), 3);
    assert!(sig_res.signals.iter().all(|s| s.actor_id.is_none()));
    assert_eq!(sig_res.clusters.len(), 1);
    assert_eq!(sig_res.clusters[0].signal_count, 3);

    // 1. Proposal attempting to weaken guards MUST be rejected before PR creation!
    let guard_err = client
        .call::<_, LearningTriggerResult>(
            "learning.trigger",
            &LearningTriggerParams {
                target_source_id: Some("team-standards".into()),
                changes: vec![ProposedFileChange {
                    path: ".yunta/config.yaml".into(),
                    before: "guards:\n  - cargo test\n  - cargo clippy\n".into(),
                    after: "guards:\n  - cargo test\n".into(),
                    is_required_source_doc: false,
                }],
            },
        )
        .await
        .unwrap_err();
    assert_eq!(guard_err.code, ErrorCode::Forbidden);
    assert_eq!(guard_err.rule.as_deref(), Some("learning_guard_violation"));
    assert!(
        forge.get_pull_request(1).is_err(),
        "no PR may be created on guard violation"
    );

    // 2. Proposal attempting to alter `applies_when` on a required-source doc MUST be rejected!
    let sel_err = client
        .call::<_, LearningTriggerResult>(
            "learning.trigger",
            &LearningTriggerParams {
                target_source_id: Some("org-security".into()),
                changes: vec![ProposedFileChange {
                    path: "security/crypto.md".into(),
                    before: "---\napplies_when:\n  stack: [rust]\n---\nRule\n".into(),
                    after: "---\napplies_when:\n  stack: [go]\n---\nRule\n".into(),
                    is_required_source_doc: true,
                }],
            },
        )
        .await
        .unwrap_err();
    assert_eq!(sel_err.code, ErrorCode::Forbidden);

    // 3. Valid additive proposal opens a Draft PR!
    let trig: LearningTriggerResult = client
        .call(
            "learning.trigger",
            &LearningTriggerParams {
                target_source_id: Some("team-standards".into()),
                changes: vec![ProposedFileChange {
                    path: "rules/payments-guards.md".into(),
                    before: String::new(),
                    after: "# Run clippy before submitting\nAlways run `cargo clippy`.\n".into(),
                    is_required_source_doc: false,
                }],
            },
        )
        .await
        .unwrap();
    assert_eq!(trig.proposals_opened.len(), 1);
    let prop = &trig.proposals_opened[0];
    assert_eq!(prop.status, LearningProposalStatus::DraftPrOpen);
    let pr_num = prop.pr_number.expect("draft pr opened");
    let pr_rec = forge.get_pull_request(pr_num).unwrap();
    assert!(pr_rec.draft, "learning proposal MUST open as a Draft PR");

    // 4. Dismiss proposal -> sets reject_cooldown -> subsequent trigger skips cluster!
    let dismissed: yunta_domain::learning::LearningProposal = client
        .call(
            "learning.dismiss",
            &LearningDismissParams {
                proposal_id: prop.proposal_id.clone(),
                cooldown_ms: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(dismissed.status, LearningProposalStatus::Dismissed);
    assert!(dismissed.cooldown_until_ms.is_some());

    let props_list: LearningProposalsResult = client
        .call("learning.proposals", &EmptyParams {})
        .await
        .unwrap();
    assert_eq!(props_list.proposals.len(), 1);

    let retry_trig: LearningTriggerResult = client
        .call("learning.trigger", &LearningTriggerParams::default())
        .await
        .unwrap();
    assert!(retry_trig.proposals_opened.is_empty());
    assert_eq!(retry_trig.skipped_cooldown, 1);

    // 5. `learning.purge_run` and `learning.purge_actor` scrub data cleanly!
    let purged_run: AckResult = client
        .call(
            "learning.purge_run",
            &LearningPurgeRunParams { run_id: run1 },
        )
        .await
        .unwrap();
    assert!(purged_run.ok);

    // Enable individual attribution and test `learning.purge_actor`.
    let individual_policy = OrgPolicy {
        actor_attribution_ceiling: ActorAttributionCeiling::Individual,
        ..Default::default()
    };
    dispatcher
        .engine()
        .record_learning_signal(
            LearningSignal {
                signal_seq: 0,
                at_ms: 1_700_000_001_000,
                kind: LearningSignalKind::RunCompleted,
                run_id: "01ARZ3NDEKTSV4RRFFQ69G5FZZ".into(),
                project_id: "default".into(),
                actor_id: Some("bob@acme.test".into()),
                area: "api".into(),
                failure_kind: None,
                stack: None,
                file_pattern: None,
            },
            Some(&individual_policy),
        )
        .unwrap();
    let purged_actor: AckResult = client
        .call(
            "learning.purge_actor",
            &LearningPurgeActorParams {
                actor_id: "bob@acme.test".into(),
            },
        )
        .await
        .unwrap();
    assert!(purged_actor.ok);
    assert!(purged_actor
        .detail
        .as_deref()
        .unwrap_or("")
        .contains("purged 1"));
}

#[test]
fn postgres_event_append_p95_under_15ms() {
    let dsn = match std::env::var("YUNTA_TEST_POSTGRES_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            assert!(
                std::env::var("YUNTA_REQUIRE_FACTORY_SERVICES").is_err(),
                "YUNTA_TEST_POSTGRES_URL must be set when YUNTA_REQUIRE_FACTORY_SERVICES=1"
            );
            return;
        }
    };
    let schema = format!(
        "yunta_fp_{}_{}",
        std::process::id(),
        jiff::Timestamp::now().as_millisecond()
    );
    let pg = PostgresStore::connect(PostgresConfig {
        dsn,
        schema,
        ..PostgresConfig::default()
    })
    .expect("connect real postgres");
    let run = RunId::example();
    let mut latencies_us = Vec::with_capacity(200);

    let init = Event {
        run: run.clone(),
        seq: Seq::FIRST,
        at: Timestamp::from_millis(1_700_000_000_000),
        actor: Actor::engine(),
        body: EventBody::RunCreated {
            target: None,
            project: ProjectId::example(),
            workflow: WorkflowName::example(),
            workflow_digest: Digest::of_bytes(b"wf"),
            config: Box::default(),
            base_sha: "abc123".into(),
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
    };
    pg.append(&init).unwrap();

    for i in 0..200u64 {
        let ev = Event {
            run: run.clone(),
            seq: Seq::new(i + 2).unwrap(),
            at: Timestamp::from_millis(1_700_000_000_000 + i as i64),
            actor: Actor::engine(),
            body: EventBody::CommitRecorded {
                sha: format!("sha-{i}"),
                node: NodePath::parse("implement").unwrap(),
                task: None,
                step: StepId::derive(
                    &NodePath::parse("implement").unwrap(),
                    1,
                    None,
                    StepKind::SessionOpen,
                    u32::try_from(i).unwrap_or(0),
                ),
            },
        };
        let t0 = Instant::now();
        pg.append(&ev).unwrap();
        latencies_us.push(t0.elapsed().as_micros());
    }
    latencies_us.sort_unstable();
    let p95_us = latencies_us[189];
    assert!(
        p95_us < 15_000,
        "postgres event append p95 was {p95_us} us (budget < 15000 us)"
    );
}
