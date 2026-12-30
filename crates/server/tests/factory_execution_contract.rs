//! End-to-end integration tests verifying real factory execution semantics:
//! - Scheduler `Step::ProvisionEnv` / `YUNTA_ENV_*` injection / `Step::ReleaseEnv`
//! - Real HTTPS (`rustls`) RAG double over both HTTP `/search` and MCP Streamable HTTP (`tools/call` + SSE),
//!   DNS anti-SSRF refusal, OIDC group/token forwarding, and offline replay
//! - Recursive `walkdir` knowledge mtime invalidation and Git URL injection rejection
//! - Real SQL median durations, 4-quadrant counts, rolling 7-day flaky counts, authenticated `/metrics`,
//!   project `metrics.enabled: false` opt-out, real Git branch commits in `learning.trigger`, and broadened AST guards
//! - Real `$YUNTA_REPORT` JUnit XML execution, real `pr_api_strict` DeliveryJudge merge queue + `merge_repair`
//!   spawning + clean PR streak + Phase B learning signals
//! - Adoption Levels 0/1/2 enforcement, `server.ingestion.routing`, and `packs.require_signature` on `run.start`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_domain::environment::{
    EnvResetStrategy, EnvServiceReadiness, EnvServiceResources, EnvServiceSpec, EnvironmentSpec,
};
use yunta_domain::event::{Actor, ActorKind, Event, EventBody, RunOutcome, RunStatus, Surface};
use yunta_domain::id::{Digest, PackRef, ProjectId, RunId, Seq, StepId, Timestamp, WorkflowName};
use yunta_domain::ingestion::{
    plain_destinations, AdoptionLevel, ContentTrust, Destination, UntrustedMode, WorkItemEnvelope,
    WorkItemPayload, WorkItemPriority, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_domain::knowledge::{KnowledgeSourceKind, KnowledgeSourceSpec};
use yunta_domain::learning::{
    check_learning_proposal_guard, LearningSignal, LearningSignalKind, ProposedFileChange,
};
use yunta_domain::merge_queue::{MergeQueueConfig, MergeQueueItemState, MergeQueueMode};
use yunta_domain::policy::{OrgPolicy, PolicyKeyPair};
use yunta_domain::rag::{RagAuthMode, RagSourceConfig, RagTransport, RagTrustLevel};
use yunta_engine::engine::{Clock, Engine, WorkToAdmit};
use yunta_engine::knowledge::validate_git_knowledge_url;
use yunta_engine::rag::RagQueryContext;
use yunta_forge::port::{ForgePort, InMemoryForge, PullRequestSpec};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AdoptionPromoteParams, KnowledgeSearchParams, KnowledgeSearchResult, LearningTriggerParams,
    LearningTriggerResult, MergeQueueEnqueueParams, MergeQueueVerifyResult, MetricsFlakyResult,
    Role, RunRequest, TokenCreateParams, TokenPurpose,
};
use yunta_protocol::views::{PreflightIssueKind, PreflightReport};
use yunta_sandbox::env::SecretRedactor;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_store::traits::EventStore;
use yunta_testkit::parity::until;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_750_000_000_000))
}

fn init_git_repo(dir: &std::path::Path) {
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
        assert!(st.success(), "git {args:?} failed");
    }
}

#[tokio::test]
async fn scheduler_provisions_environment_injects_yunta_env_vars_and_releases_on_finish() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# env test\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"version: 1
workspace:
  environments:
    pg-test:
      max_total_ttl: 5m
      reset_strategy: recreate
      services:
        postgres:
          image: "ghcr.io/yunta/postgres@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
          port: 5432
commands:
  check-env:
    cmd: "test -n \"$YUNTA_ENV_POSTGRES_HOST\" && test -n \"$YUNTA_ENV_POSTGRES_PORT\""
    environment: pg-test
agent_profiles:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/env-cmd.yaml"),
        r#"version: 1
description: Run command inside provisioned ephemeral environment
defaults:
  on_failure: { "*": ask }
nodes:
  verify-db:
    kind: command
    run: check-env
"#,
    )
    .unwrap();
    init_git_repo(&project);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        project,
        person,
        data,
        forge,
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
                workflow: "env-cmd".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();

    assert_eq!(run.status, yunta_domain::event::RunStatus::Finished);
    let events = engine.events_for_run(&run.id).unwrap();
    let provisioned = events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::EnvironmentProvisioned {
                env_name,
                endpoints,
            } => Some((env_name.as_str().to_string(), endpoints.clone())),
            _ => None,
        })
        .expect("run must record EnvironmentProvisioned");
    assert_eq!(provisioned.0, "pg-test");
    assert!(provisioned.1.contains_key("postgres"));

    assert!(
        events.iter().any(|e| matches!(
            &e.body,
            EventBody::EnvironmentReleased { env_name, .. } if env_name.as_str() == "pg-test"
        )),
        "run must record EnvironmentReleased before finish"
    );
    assert_eq!(
        engine.compose_envs().active_count(),
        0,
        "all ephemeral environments must be released on finish"
    );
}

#[tokio::test]
async fn https_rag_http_and_mcp_streamable_http_with_oidc_groups_and_offline_replay() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# rag test\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\ncommands:\n  ok:\n    cmd: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/gate.yaml"),
        "version: 1\ndescription: Gate\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    ask: always\n    options:\n      - { id: ok, label: Ok }\n",
    )
    .unwrap();
    init_git_repo(&project);

    // Build a real self-signed TLS CA + server cert for 127.0.0.1.
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let mut srv_params =
        rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap();
    srv_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let srv_key = rcgen::KeyPair::generate().unwrap();
    let srv_cert = srv_params.signed_by(&srv_key, &issuer).unwrap();

    let rustls_cfg = axum_server::tls_rustls::RustlsConfig::from_pem(
        srv_cert.pem().into_bytes(),
        srv_key.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();

    let app = Router::new()
        .route(
            "/search",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let groups = body["actor_context"]["groups"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                Json(json!({
                    "chunks": [{
                        "id": "doc-1",
                        "title": format!("OIDC:{auth}|groups:{groups}"),
                        "text": "HTTPS RAG result body",
                        "uri": "https://kb.example/doc/1",
                        "score": 0.99
                    }]
                }))
            }),
        )
        .route(
            "/mcp",
            post(|Json(body): Json<Value>| async move {
                let method = body["method"].as_str().unwrap_or("");
                let query = body["params"]["arguments"]["query"]
                    .as_str()
                    .unwrap_or("none");
                let sse = format!(
                    "event: message\ndata: {}\n\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("MCP {method} result for {query}")
                            }]
                        }
                    })
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
            }),
        );

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    let handle = axum_server::Handle::new();
    let srv_handle = handle.clone();
    let srv_task = tokio::spawn(async move {
        let _ = axum_server::from_tcp_rustls(std_listener, rustls_cfg)
            .unwrap()
            .handle(srv_handle)
            .serve(app.into_make_service())
            .await;
    });

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine
        .rag()
        .set_ca_bundle(
            yunta_sandbox::ca_bundle::CaBundle::from_pem(ca_cert.pem().as_bytes())
                .unwrap()
                .into(),
        )
        .unwrap();

    // 1. DNS/IP anti-SSRF MUST block `127.0.0.1` when `allowed_internal_cidrs` is empty!
    let ssrf_reg_err = engine
        .rag()
        .register_source(RagSourceConfig {
            source_id: "ssrf-blocked".into(),
            transport: RagTransport::Http,
            endpoint: format!("https://127.0.0.1:{}/search", addr.port()),
            trust_level: RagTrustLevel::Curated,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(ssrf_reg_err.code, ErrorCode::Forbidden);
    assert_eq!(ssrf_reg_err.rule.as_deref(), Some("rag_ssrf_blocked"));

    let run = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "gate".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();

    let base_ctx = RagQueryContext {
        run_id: run.id.clone(),
        node_path: yunta_domain::id::NodePath::parse("plan").unwrap(),
        visit_index: 1,
        step_id: StepId::example(),
        project_id: "default".into(),
        actor_kind: ActorKind::Person,
        node_is_edit: false,
        network_is_none: false,
        policy_allow_untrusted_with_edit: false,
        actor_subject: Some("alice@acme.test".into()),
        actor_groups: vec!["payments-eng".into()],
        actor_oidc_token: Some("oidc-jwt-token-xyz".into()),
        project_attributes: BTreeMap::new(),
        use_replay_cache: true,
    };

    // 2. Register allowlisted HTTPS `/search` AND `McpStreamableHttp` `/mcp` sources!
    engine
        .rag()
        .register_source(RagSourceConfig {
            source_id: "corp-http".into(),
            transport: RagTransport::Http,
            endpoint: format!("https://127.0.0.1:{}/search", addr.port()),
            trust_level: RagTrustLevel::Curated,
            auth_mode: RagAuthMode::ActorOidc,
            allowed_internal_cidrs: vec!["127.0.0.0/8".into()],
            ..Default::default()
        })
        .unwrap();
    engine
        .rag()
        .register_source(RagSourceConfig {
            source_id: "corp-mcp".into(),
            transport: RagTransport::McpStreamableHttp,
            endpoint: format!("https://127.0.0.1:{}/mcp", addr.port()),
            trust_level: RagTrustLevel::Curated,
            allowed_internal_cidrs: vec!["127.0.0.0/8".into()],
            ..Default::default()
        })
        .unwrap();

    // A daemon whose configuration gives no trust store refuses the search with that diagnostic
    // instead of reaching the source with the system's roots alone.
    let broken_layers = tempfile::tempdir().unwrap();
    std::fs::write(
        broken_layers.path().join("org-config.yaml"),
        "version: 1\nnetwork: [\n",
    )
    .unwrap();
    engine
        .rag()
        .set_ca_bundle(
            yunta_engine::trust::DaemonCaBundle::load(
                &yunta_testkit::host::host_paths(broken_layers.path().join("home")),
                broken_layers.path(),
                None,
                broken_layers.path(),
                false,
            )
            .await,
        )
        .unwrap();
    let no_trust_store = engine
        .query_rag_for_run("corp-http", "jwt", &base_ctx, &SecretRedactor::default())
        .await
        .unwrap_err();
    assert_eq!(no_trust_store.rule.as_deref(), Some("config_invalid"));
    assert!(
        no_trust_store.problem.contains("org-config.yaml"),
        "{}",
        no_trust_store.problem
    );
    engine
        .rag()
        .set_ca_bundle(
            yunta_sandbox::ca_bundle::CaBundle::from_pem(ca_cert.pem().as_bytes())
                .unwrap()
                .into(),
        )
        .unwrap();

    let http_res = engine
        .query_rag_for_run("corp-http", "jwt", &base_ctx, &SecretRedactor::default())
        .await
        .unwrap();
    assert!(!http_res.from_replay_cache);
    assert_eq!(http_res.chunks.len(), 1);
    assert!(http_res.chunks[0]
        .title
        .contains("OIDC:Bearer oidc-jwt-token-xyz"));
    assert!(http_res.chunks[0].title.contains("groups:payments-eng"));

    let mcp_res = engine
        .query_rag_for_run("corp-mcp", "ledger", &base_ctx, &SecretRedactor::default())
        .await
        .unwrap();
    assert!(!mcp_res.from_replay_cache);
    assert_eq!(mcp_res.chunks.len(), 1);
    assert!(mcp_res.chunks[0]
        .text
        .contains("MCP tools/call result for ledger"));

    // 3. Stop the HTTPS RAG server completely, open a fresh restarted Engine with an empty
    //    RagBroker on the same data_dir, rehydrate from event log, and confirm offline replay
    //    succeeds deterministically with ZERO network calls!
    handle.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
    let restarted = Engine::open(
        project,
        person,
        data,
        forge,
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(broken_layers.path().join("home")),
    )
    .unwrap();
    restarted
        .rag()
        .register_source(RagSourceConfig {
            source_id: "corp-http".into(),
            transport: RagTransport::Http,
            endpoint: format!("https://127.0.0.1:{}/search", addr.port()),
            trust_level: RagTrustLevel::Curated,
            auth_mode: RagAuthMode::ActorOidc,
            allowed_internal_cidrs: vec!["127.0.0.0/8".into()],
            ..Default::default()
        })
        .unwrap();
    let seeded = restarted.rehydrate_rag_replay(&run.id).unwrap();
    assert_eq!(seeded, 2);

    let replayed = restarted
        .query_rag_for_run("corp-http", "jwt", &base_ctx, &SecretRedactor::default())
        .await
        .unwrap();
    assert!(replayed.from_replay_cache);
    assert_eq!(replayed.chunks, http_res.chunks);

    // 4. Verify remote `knowledge.search` ignores spoofed client `actor_groups` and exposes RAG sources!
    let sock = tmp.path().join("data/daemon.sock");
    let dispatcher = Arc::new(Dispatcher::new(engine.clone(), sock, "0.1.0".into()).unwrap());
    let viewer_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "viewer".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), dispatcher.clone())
        .await
        .unwrap();
    let client = HttpClient::connect(
        &server.local_addr().to_string(),
        &viewer_tok,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let sources: Value = client.call("knowledge.sources", &json!({})).await.unwrap();
    let source_ids: Vec<&str> = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["source_id"].as_str())
        .collect();
    assert!(source_ids.contains(&"corp-http"));
    assert!(source_ids.contains(&"corp-mcp"));

    // Knowledge recursive subdirectory mtime invalidation + Git URL injection rejection.
    let kb_dir = tmp.path().join("project/docs/sub/deep");
    std::fs::create_dir_all(&kb_dir).unwrap();
    let rule_path = kb_dir.join("rule.md");
    std::fs::write(&rule_path, "# Initial Rule\nalpha-token\n").unwrap();
    engine
        .knowledge()
        .register_project_source(KnowledgeSourceSpec {
            source_id: "nested-docs".into(),
            kind: KnowledgeSourceKind::Local,
            location: "docs".into(),
            git_ref: None,
            mode: yunta_domain::knowledge::KnowledgeMode::default(),
            precedence: 200,
            required: false,
            allowed_projects: Vec::new(),
            allowed_groups: vec!["allowed-team".into()],
            pinned_sha: None,
        })
        .unwrap();
    // Remote viewer has empty verified `auth.groups`, so spoofing `actor_groups: ["allowed-team"]` MUST return 0 hits!
    let spoofed: KnowledgeSearchResult = client
        .call(
            "knowledge.search",
            &KnowledgeSearchParams {
                query: "alpha-token".into(),
                source_id: Some("nested-docs".into()),
                project_id: None,
                actor_groups: vec!["allowed-team".into()],
                limit: Some(5),
            },
        )
        .await
        .unwrap();
    assert!(
        spoofed.hits.is_empty(),
        "remote caller must not bypass ACL by spoofing actor_groups"
    );

    // Local search hits initial content, then modifying nested file invalidates cache!
    let hit1 = engine
        .knowledge()
        .search(
            &KnowledgeSearchParams {
                query: "alpha-token".into(),
                source_id: Some("nested-docs".into()),
                project_id: None,
                actor_groups: vec!["allowed-team".into()],
                limit: Some(5),
            },
            None,
        )
        .unwrap();
    assert_eq!(hit1.hits.len(), 1);
    std::fs::write(&rule_path, "# Updated Rule\nbeta-unique-token-999\n").unwrap();
    let hit2 = engine
        .knowledge()
        .search(
            &KnowledgeSearchParams {
                query: "beta-unique-token-999".into(),
                source_id: Some("nested-docs".into()),
                project_id: None,
                actor_groups: vec!["allowed-team".into()],
                limit: Some(5),
            },
            None,
        )
        .unwrap();
    assert_eq!(
        hit2.hits.len(),
        1,
        "recursive walkdir fingerprint must detect nested file updates"
    );

    // Git URL security checks block unsafe schemes, leading `-`, and IMDS/loopback hosts.
    for bad_url in [
        "http://example.com/repo.git",
        "file:///etc/passwd",
        "ext::sh -c id",
        "-u/tmp/pwn",
        "https://169.254.169.254/latest/meta-data",
        "https://127.0.0.1/internal.git",
    ] {
        assert!(
            validate_git_knowledge_url(bad_url).is_err(),
            "unsafe git URL `{bad_url}` must be rejected"
        );
    }
    assert!(validate_git_knowledge_url("https://git.example/org/rules.git").is_ok());
}

#[tokio::test]
async fn real_sql_median_flaky_counts_project_metrics_opt_out_and_learning_git_commit() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# metrics test\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    init_git_repo(&project);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data,
            forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let store = engine.store_arc();

    // Insert 3 finished runs with skewed durations: 100 ms, 200 ms, 100_000 ms.
    // True SQL median MUST be 200 ms (NOT mean 33_433 ms!).
    for (idx, dur_ms) in [100i64, 200, 100_000].into_iter().enumerate() {
        let rid = RunId::parse(format!("01J0000000000000000000000{idx}")).unwrap();
        let created = Event {
            run: rid.clone(),
            seq: Seq::FIRST,
            at: Timestamp::from_millis(1_750_000_000_000),
            actor: Actor::engine(),
            body: EventBody::RunCreated {
                target: None,
                project: ProjectId::example(),
                workflow: WorkflowName::parse("fragua").unwrap(),
                workflow_digest: Digest::of_bytes(b"wf"),
                config: Box::default(),
                base_sha: "abc1234".into(),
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
        let finished = Event {
            run: rid,
            seq: Seq::FIRST.next(),
            at: Timestamp::from_millis(1_750_000_000_000 + dur_ms),
            actor: Actor::engine(),
            body: EventBody::RunFinished {
                outcome: RunOutcome::Delivered,
                receipt: Digest::of_bytes(b"rcpt"),
            },
        };
        store.append(&created).unwrap();
        store.append(&finished).unwrap();
    }

    // Record real 7-day rolling flaky observations: test_a observed failing 3 times (quarantine!),
    // test_b observed failing once (not quarantined).
    let now_ms = 1_750_000_000_000i64;
    for i in 0..3 {
        store
            .upsert_flaky_test("default", "suite::mod::test_a", now_ms + i, false)
            .unwrap();
    }
    store
        .upsert_flaky_test("default", "suite::mod::test_b", now_ms, false)
        .unwrap();

    let summary = engine.metrics_summary(None).unwrap();
    let flow = summary.flow.expect("flow quadrant");
    assert_eq!(flow.total_runs, 3);
    assert_eq!(flow.delivered_runs, 3);
    assert_eq!(
        flow.median_duration_ms, 200,
        "median must be 200 ms (true median of [100, 200, 100000]), not mean"
    );

    let flaky: MetricsFlakyResult = engine.metrics_flaky(None).unwrap();
    let a = flaky
        .tests
        .iter()
        .find(|t| t.test_id == "suite::mod::test_a")
        .unwrap();
    assert_eq!(a.failures, 3);
    assert!(a.total_runs >= 3);
    assert!(a.quarantined);
    let b = flaky
        .tests
        .iter()
        .find(|t| t.test_id == "suite::mod::test_b")
        .unwrap();
    assert_eq!(b.failures, 1);
    assert!(!b.quarantined);

    // Project opt-out `metrics.enabled: false` disables metrics when allowed by policy.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\nmetrics:\n  enabled: false\n",
    )
    .unwrap();
    let opt_out_err = engine.metrics_summary(None).unwrap_err();
    assert_eq!(opt_out_err.code, ErrorCode::Refused);
    assert_eq!(opt_out_err.rule.as_deref(), Some("feature_disabled"));

    // Restore metrics enabled and verify real Git branch commit in `learning.trigger`.
    std::fs::write(project.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    for i in 0..3 {
        engine
            .record_learning_signal(
                LearningSignal {
                    signal_seq: 0,
                    at_ms: now_ms + i,
                    kind: LearningSignalKind::RunCompleted,
                    run_id: format!("run-{i}"),
                    project_id: "default".into(),
                    actor_id: None,
                    area: "eng".into(),
                    failure_kind: Some("missing_clippy_fix".into()),
                    stack: Some("rust".into()),
                    file_pattern: Some("crates/**".into()),
                },
                None,
            )
            .unwrap();
    }
    let triggered: LearningTriggerResult = engine
        .learning_trigger(
            &LearningTriggerParams {
                target_source_id: Some("project-knowledge".into()),
                changes: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(triggered.proposals_opened.len(), 1);
    let pr_num = triggered.proposals_opened[0].pr_number.unwrap();
    let pr = engine.forge_port().get_pull_request(pr_num).unwrap();
    assert!(pr.draft, "learning proposal PR must always be Draft");
    // Verify the branch commit ACTUALLY exists in the project's real Git repository!
    let git_out = std::process::Command::new("git")
        .current_dir(&project)
        .args(["rev-parse", "--verify", &pr.head_branch])
        .output()
        .unwrap();
    assert!(
        git_out.status.success(),
        "learning branch `{}` must exist as a real git commit",
        pr.head_branch
    );
    assert_eq!(
        String::from_utf8_lossy(&git_out.stdout).trim(),
        pr.head_sha,
        "Draft PR head_sha must equal the real git commit SHA"
    );

    // Broadened AST guard blocks weakening judges, permissions.paths.deny, read.mode: open, network.hosts, and raising adoption.level.
    for (before, after, label) in [
        (
            "version: 1\njudges:\n  - Cargo.toml\n  - tests/**\n",
            "version: 1\njudges:\n  - Cargo.toml\n",
            "removing judge entry",
        ),
        (
            "version: 1\npermissions:\n  paths:\n    deny: [secrets/**]\n",
            "version: 1\npermissions:\n  paths:\n    deny: []\n",
            "removing permissions.paths.deny",
        ),
        (
            "version: 1\npermissions:\n  read:\n    mode: restricted\n",
            "version: 1\npermissions:\n  read:\n    mode: open\n",
            "widening permissions.read.mode to open",
        ),
        (
            "version: 1\nnetwork:\n  hosts: [crates.io]\n",
            "version: 1\nnetwork:\n  hosts: [crates.io, evil.invalid]\n",
            "widening network.hosts",
        ),
        (
            "version: 1\nadoption:\n  level: 1\n",
            "version: 1\nadoption:\n  level: 2\n",
            "raising adoption.level",
        ),
    ] {
        let res = check_learning_proposal_guard(&[ProposedFileChange {
            path: ".yunta/config.yaml".into(),
            before: before.into(),
            after: after.into(),
            is_required_source_doc: false,
        }]);
        assert!(res.is_err(), "AST guard must reject {label}");
    }
}

/// Invalid settings pause delivery before sync. Only a failed guard can spend a repair.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/engine/src/merge_queue.rs`
#[tokio::test]
async fn real_junit_report_and_merge_queue_delivery_judge_with_repair_and_learning_signal() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# mq real test\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"version: 1
guards: [junit-guard]
merge_queue:
  mode: pr_api_strict
  max_repairs: 1
commands:
  junit-guard:
    cmd: |
      if test -f ok.flag; then
        echo '<testsuite name="unit"><testcase classname="a" name="ok"><system-out><error>harmless log</error></system-out></testcase></testsuite>' > "$YUNTA_REPORT"
      else
        echo '<testsuite name="unit"><testcase classname="a" name="ok"><failure>missing flag</failure></testcase></testsuite>' > "$YUNTA_REPORT"
        exit 1
      fi
    report: junit_xml
    repeatable: true
"#,
    )
    .unwrap();
    std::fs::write(project.join("ok.flag"), "green\n").unwrap();
    std::fs::write(
        project.join(".yunta/workflows/default.yaml"),
        "version: 1\ndescription: Default finished parent run\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ok:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/merge-repair.yaml"),
        "version: 1\ndescription: Repair\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  r:\n    kind: command\n    run: junit-guard\n",
    )
    .unwrap();
    init_git_repo(&project);

    let head_sha = String::from_utf8(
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

    let st = std::process::Command::new("git")
        .current_dir(&project)
        .args(["branch", "feat/pr-1"])
        .status()
        .unwrap();
    assert!(st.success());

    let forge = Arc::new(InMemoryForge::new());
    let pr1 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "feat/pr-1".into(),
                base_branch: "main".into(),
                title: "PR 1".into(),
                body: "passes guard".into(),
                draft: false,
            },
            &head_sha,
        )
        .unwrap();

    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person,
            data,
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    assert_eq!(
        engine.effective_merge_queue_config().unwrap(),
        MergeQueueConfig {
            mode: MergeQueueMode::PrApiStrict,
            max_repairs: 1,
            ..Default::default()
        }
    );

    let parent_run = engine
        .start_run(
            &RunRequest {
                workflow: "default".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    assert_eq!(parent_run.status, yunta_domain::event::RunStatus::Finished);

    // 1. Enqueue PR #1 and reconcile with REAL DeliveryJudge (no hardcoded bool!).
    let item1 = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run.id.clone(),
            pr_number: pr1.number,
            branch_name: "feat/pr-1".into(),
            target_branch: "main".into(),
            pr_head_sha: head_sha.clone(),
        })
        .unwrap();
    let merged = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("item1 reconciled");
    assert_eq!(merged.state, MergeQueueItemState::Merged);
    let verified: MergeQueueVerifyResult = engine.merge_queue_verify(&item1.item_id).unwrap();
    assert!(verified.ok, "RejudgmentReceipt must verify cleanly");
    assert!(verified.rejudgment_receipt.unwrap().passed);

    // Clean PR streak incremented to 1 and `PrMergedClean` Phase B signal captured!
    assert_eq!(
        engine
            .store_arc()
            .get_clean_pr_streak("default", "project/default")
            .unwrap(),
        1
    );
    let signals = engine.store_arc().list_learning_signals(0, 10).unwrap();
    assert!(signals
        .iter()
        .any(|s| s.kind == LearningSignalKind::PrMergedClean));

    // 2. Create a broken branch commit missing `ok.flag` -> real DeliveryJudge fails -> spawns `merge-repair`!
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["checkout", "-b", "broken-pr"])
        .status()
        .unwrap();
    std::fs::remove_file(project.join("ok.flag")).unwrap();
    std::process::Command::new("git")
        .current_dir(&project)
        .args(["commit", "-am", "break guard"])
        .status()
        .unwrap();
    let broken_sha = String::from_utf8(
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
        .args(["checkout", "main"])
        .status()
        .unwrap();

    let parent_run_2 = engine
        .start_run(
            &RunRequest {
                workflow: "default".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr2 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "broken-pr".into(),
                base_branch: "main".into(),
                title: "PR 2".into(),
                body: "fails guard".into(),
                draft: false,
            },
            &broken_sha,
        )
        .unwrap();
    engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_2.id.clone(),
            pr_number: pr2.number,
            branch_name: "broken-pr".into(),
            target_branch: "main".into(),
            pr_head_sha: broken_sha.clone(),
        })
        .unwrap();
    // An unavailable check pauses the item without paying for a repair.
    let config_path = project.join(".yunta/config.yaml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    let blocked = config
        .replace(
            "guards: [junit-guard]",
            "limits: {judgment_timeout: 1s}\nguards: [junit-guard]",
        )
        .replace("test -f ok.flag", "mkfifo blocked && cat blocked");
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git-target"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    let commit_guards = |contents: String| {
        std::fs::write(&config_path, contents).unwrap();
        git.run(&project, &["add", ".yunta/config.yaml"]).unwrap();
        git.run(&project, &["commit", "-m", "Update target guard"])
            .unwrap();
    };
    commit_guards(blocked);
    let before = engine.list_runs().unwrap().len();
    let paused = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.state, MergeQueueItemState::Paused);
    assert_eq!(paused.repair_count, 0);
    assert!(paused.rejudgment_receipt.is_some());
    assert_eq!(engine.list_runs().unwrap().len(), before);
    // A bad deadline or missing command must not silently remove the guard on resume.
    for (invalid, fails_to_parse) in [
        (
            format!("{config}\nlimits: {{judgment_timeout: 0s}}\n"),
            true,
        ),
        (
            config.replace("guards: [junit-guard]", "guards: [missing]"),
            false,
        ),
    ] {
        commit_guards(invalid);
        engine.merge_queue_resume(&paused.item_id).unwrap();
        let lookups = forge.get_pull_request_calls(pr2.number);
        let retry = engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.state, MergeQueueItemState::Paused);
        assert_eq!(retry.repair_count, 0);
        if fails_to_parse {
            assert_eq!(forge.get_pull_request_calls(pr2.number), lookups);
        }
        assert_eq!(engine.list_runs().unwrap().len(), before);
    }
    commit_guards(config);
    engine.merge_queue_resume(&paused.item_id).unwrap();
    let repaired = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("item2 reconciled");
    assert_eq!(
        repaired.repair_count, 1,
        "red rejudgment must spawn a real merge-repair child run"
    );
    assert_eq!(
        repaired.state,
        MergeQueueItemState::Repairing,
        "failed/waiting merge-repair must remain Repairing and never fabricate a fake SHA"
    );
    assert!(
        !repaired.pr_head_sha.contains("-repaired-"),
        "merge-repair must never fabricate a synthetic repaired SHA"
    );

    // 3. Install an actual fixing `merge-repair` workflow that restores `ok.flag` and commits a code fix ->
    //    real new git SHA is recorded and transitions to `AwaitingReapproval`!
    std::fs::write(
        project.join(".yunta/workflows/merge-repair.yaml"),
        r#"version: 1
description: Repair with code fix
defaults:
  on_failure: { "*": ask }
nodes:
  fix:
    kind: command
    permissions: edit
    scope: tree
    script: |
      echo green > ok.flag
      echo "// repaired" > fix.rs
"#,
    )
    .unwrap();
    let parent_run_3 = engine
        .start_run(
            &RunRequest {
                workflow: "default".into(),
                ..RunRequest::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let pr3 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "broken-pr".into(),
                base_branch: "main".into(),
                title: "PR 3".into(),
                body: "repaired automatically".into(),
                draft: false,
            },
            &broken_sha,
        )
        .unwrap();
    let queued3 = engine
        .merge_queue_enqueue(&MergeQueueEnqueueParams {
            project_id: Some("default".into()),
            run_id: parent_run_3.id.clone(),
            pr_number: pr3.number,
            branch_name: "broken-pr".into(),
            target_branch: "main".into(),
            pr_head_sha: broken_sha.clone(),
        })
        .unwrap();
    let repairing = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .expect("item3 reconciled");
    assert_eq!(repairing.item_id, queued3.item_id);
    assert_eq!(repairing.state, MergeQueueItemState::Repairing);
    // The next round puts what the repair delivered on the pull request.
    engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap();
    let real_repaired = engine
        .store_arc()
        .get_merge_queue_item(&queued3.item_id)
        .unwrap()
        .unwrap();
    assert_eq!(real_repaired.repair_count, 1);
    assert_eq!(real_repaired.state, MergeQueueItemState::AwaitingReapproval);
    assert!(real_repaired.requires_human_reapproval);
    assert_ne!(real_repaired.pr_head_sha, broken_sha);
    assert!(!real_repaired.pr_head_sha.contains("-repaired-"));
}

#[tokio::test]
async fn adoption_levels_0_1_2_ingestion_routing_and_run_start_pack_signature_enforcement() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# adoption test\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"version: 1
adoption:
  level: 2
workspace:
  test_paths:
    - "tests/**"
server:
  ingestion:
    routing:
      - match:
          source: tracker
          labels: ["bug"]
        project_id: "default"
        workflow: "routed-wf"
        priority: high
        input_map:
          component: "auth"
commands:
  ok:
    cmd: "true"
agent_profiles:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/routed-wf.yaml"),
        r#"version: 1
description: Routed workflow
defaults:
  on_failure: { "*": ask }
inputs:
  component:
    type: text
    required: false
nodes:
  review:
    kind: gate
    ask: when_needed
    shows: [changes]
    options:
      - { id: approve, label: Approve }
"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/edit-broad.yaml"),
        r#"version: 1
description: Broad edit workflow
defaults:
  on_failure: { "*": ask }
nodes:
  code:
    kind: agent
    role: builder
    permissions: edit
    scope: ["src/**"]
    prompt: "Edit src"
"#,
    )
    .unwrap();
    init_git_repo(&project);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );

    // 1. Level 0 (`adoption_state` default = 0): `edit-broad` (scope != `test_paths`) MUST be refused!
    let lvl0_err = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "edit-broad".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert_eq!(lvl0_err.code, ErrorCode::Refused);
    assert_eq!(
        lvl0_err.rule.as_deref(),
        Some("adoption_level_0_scope_test_paths")
    );

    // 2. Promote `project/routed-wf` to Level 1 and submit via `ingestion.submit` with EMPTY target workflow ->
    //    `server.ingestion.routing` resolves workflow `"routed-wf"` + `input_map["component"] = "auth"`,
    //    AND Level 1 raises `ask: never` -> `ask: always` on the non-external `shows: [changes]` gate!
    engine
        .adoption_promote(
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "project/routed-wf".into(),
                target_level: 1,
            },
            None,
        )
        .unwrap();
    let envelope = WorkItemEnvelope {
        source: "tracker".parse().unwrap(),
        external_id: "acme/app#42".into(),
        fingerprint: "tracker:acme/app#42".into(),
        idempotency_key: "route-42".into(),
        target: WorkItemTarget {
            workspace: None,
            work_item: None,
            project_id: String::new(),
            workflow: String::new(),
            priority: WorkItemPriority::Normal,
        },
        trigger_actor: WorkItemTriggerActor {
            external_account_id: "alice".into(),
            trusted: false,
        },
        content_trust: ContentTrust::Internal,
        payload: WorkItemPayload {
            title: "Fix login".into(),
            body_markdown: "details".into(),
            labels: vec!["bug".into()],
            facts: Default::default(),
            artifacts: Vec::new(),
        },
        asked: None,
        before: None,
    };
    let routes = &engine.load_config().run.ingestion_routes;
    let destination = plain_destinations(routes, &envelope, false).remove(0);
    let ing = engine
        .ingest_work_item(
            &WorkToAdmit::new(envelope, destination),
            None,
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(ing.effective_level, AdoptionLevel::GuardedUnproven);
    let rid = ing.run_id;
    let run_view = engine.get_run(&rid).unwrap();
    assert_eq!(run_view.workflow.as_str(), "routed-wf");
    // Level 1 forced the `ask: never` gate showing `changes` to open a human decision!
    assert_eq!(
        run_view.decisions.iter().filter(|d| d.open).count(),
        1,
        "Level 1 must raise ask to always on non-external gates showing changes"
    );

    // Passing pre-answered `given_gates` on a Level 1 run MUST be stripped so the human gate STILL opens!
    let mut pre_gates = BTreeMap::new();
    pre_gates.insert(
        yunta_domain::id::GateId::parse("review").unwrap(),
        yunta_domain::id::OptionId::parse("approve").unwrap(),
    );
    let stripped_run = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "routed-wf".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: pre_gates,
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(
        stripped_run.decisions.iter().filter(|d| d.open).count(),
        1,
        "Level 1 must strip pre-answered given_gates on non-external gates showing changes"
    );
    // Restart a fresh Engine on the same data_dir to verify Level 1 survives workflow rehydration!
    let restarted_engine = Engine::open(
        project.clone(),
        person.clone(),
        data.clone(),
        forge.clone(),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let rehydrated = restarted_engine.get_run(&stripped_run.id).unwrap();
    assert_eq!(rehydrated.decisions.iter().filter(|d| d.open).count(), 1);

    // 3. `packs.require_signature: true` blocks `run.start` when an unsigned pack is installed, and allows once signed!
    let pack_src = tmp.path().join("sample-pack");
    std::fs::create_dir_all(pack_src.join("workflows")).unwrap();
    std::fs::write(
        pack_src.join("pack.yaml"),
        "name: signed-wf\npublisher: yunta\nversion: 1.0.0\ndescription: Signed pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/w.yaml\n",
    )
    .unwrap();
    std::fs::write(
        pack_src.join("workflows/w.yaml"),
        "version: 1\ndescription: Pack wf\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  g:\n    kind: gate\n    ask: always\n    options:\n      - { id: ok, label: Ok }\n",
    )
    .unwrap();
    engine.packs().add_from_dir(&pack_src, false).unwrap();

    let kp = PolicyKeyPair::from_seed("yunta-pub", [0x55; 32]);
    let mut keys = BTreeMap::new();
    keys.insert("yunta".into(), kp.public_key_hex());
    engine.set_active_policy(Some(OrgPolicy {
        packs_require_signature: true,
        packs_publisher_keys: keys,
        untrusted_mode: UntrustedMode::GateBeforeAnyAgent,
        ..Default::default()
    }));

    let sig_err = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "routed-wf".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap_err();
    assert_eq!(sig_err.code, ErrorCode::Forbidden);
    assert_eq!(sig_err.rule.as_deref(), Some("packs_require_signature"));

    let pref = PackRef::parse("yunta/signed-wf").unwrap();
    engine.packs().sign_locked_entry(false, &pref, &kp).unwrap();
    let ok_run = engine
        .start_run(
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "routed-wf".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
            Actor::person("alice", Surface::Cli),
        )
        .await
        .unwrap();
    assert_eq!(ok_run.workflow.as_str(), "routed-wf");

    // 4. Verify `EnvironmentSpec` typed K8s manifests deserialize into real `k8s-openapi` resources.
    let mut services = BTreeMap::new();
    services.insert(
        "postgres".to_string(),
        EnvServiceSpec {
            image: "ghcr.io/yunta/postgres@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            port: 5432,
            env: BTreeMap::new(),
            readiness: Some(EnvServiceReadiness {
                tcp_port: 5432,
                timeout_secs: 30,
            }),
            resources: EnvServiceResources {
                cpu: "1".into(),
                memory: "512Mi".into(),
            },
        },
    );
    let env_spec = EnvironmentSpec {
        name: "k8s-pg".into(),
        max_total_ttl_secs: 300,
        reset_strategy: EnvResetStrategy::Recreate,
        seed_command: None,
        services,
    };
    let k8s_prov = engine
        .provision_k8s_environment(&ok_run.id, &env_spec, None)
        .unwrap();
    assert!(k8s_prov
        .manifests
        .pod_yaml
        .contains("automountServiceAccountToken: false"));
    assert!(k8s_prov.manifests.pod_yaml.contains("runAsNonRoot: true"));
    let _ = engine
        .release_k8s_environment(&ok_run.id, "k8s-pg", &k8s_prov.stack_id, "done")
        .unwrap();
}

#[tokio::test]
async fn security_and_runtime_hardening_invariants_hold_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let project_b = tmp.path().join("project-b");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(project_b.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# hardening\n").unwrap();
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "version: 1\nguards:\n  - cargo-test\n  - cargo-clippy\ncommands:\n  cargo-test:\n    cmd: \"true\"\n  cargo-clippy:\n    cmd: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/simple.yaml"),
        "version: 1\ndescription: Simple\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  ok:\n    kind: command\n    script: \"true\"\n",
    )
    .unwrap();
    std::fs::write(project_b.join("README.md"), "# repo b\n").unwrap();
    std::fs::write(project_b.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        project_b.join(".yunta/workflows/stage-b.yaml"),
        "version: 1\ndescription: Repo B stage\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  approve:\n    kind: gate\n    ask: always\n    options:\n      - { id: go, label: Go }\n",
    )
    .unwrap();
    init_git_repo(&project);
    init_git_repo(&project_b);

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
        .unwrap(),
    );
    let sock = tmp.path().join("data/daemon.sock");
    let dispatcher = Arc::new(Dispatcher::new(engine.clone(), sock, "0.1.0".into()).unwrap());

    // 1. `GET /metrics` enforces `Method::MetricsExport` RBAC (Worker -> 403, Viewer -> 200).
    let worker_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "worker-metrics".into(),
            role: Role::Worker,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let viewer_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "viewer-metrics".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), dispatcher.clone())
        .await
        .unwrap();
    let http_client = reqwest::Client::new();
    let metrics_url = format!("http://{}/metrics", server.local_addr());
    let worker_resp = http_client
        .get(&metrics_url)
        .header("Authorization", format!("Bearer {worker_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        worker_resp.status().as_u16(),
        403,
        "Worker token must receive 403 Forbidden on /metrics"
    );
    let viewer_resp = http_client
        .get(&metrics_url)
        .header("Authorization", format!("Bearer {viewer_tok}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        viewer_resp.status().as_u16(),
        200,
        "Viewer token must receive 200 OK on /metrics"
    );

    // 2. Git knowledge URL validation blocks local paths & SCP private/IMDS hosts, accepts valid SCP.
    for bad in [
        "/etc/passwd",
        "/tmp/local-repo",
        "git@127.0.0.1:org/repo.git",
        "git@169.254.169.254:latest/meta-data",
        "git@localhost:org/repo.git",
    ] {
        assert!(
            validate_git_knowledge_url(bad).is_err(),
            "unsafe git location `{bad}` must be rejected"
        );
    }
    assert!(validate_git_knowledge_url("git@git.example:org/rules.git").is_ok());

    // 3. `RagAuthMode::ActorOidc` fails closed without an actor OIDC token even if a stored credential exists.
    engine
        .rag()
        .register_source(RagSourceConfig {
            source_id: "oidc-strict".into(),
            transport: RagTransport::Http,
            endpoint: "https://rag.example.test/search".into(),
            trust_level: RagTrustLevel::Curated,
            auth_mode: RagAuthMode::ActorOidc,
            ..Default::default()
        })
        .unwrap();
    engine
        .rag()
        .set_credential("oidc-strict", "stored-fallback-must-not-be-used")
        .unwrap();
    let missing_oidc_ctx = RagQueryContext {
        run_id: RunId::example(),
        node_path: yunta_domain::id::NodePath::parse("plan").unwrap(),
        visit_index: 1,
        step_id: StepId::derive(
            &yunta_domain::id::NodePath::parse("plan").unwrap(),
            1,
            None,
            yunta_domain::id::StepKind::SessionOpen,
            1,
        ),
        project_id: "default".into(),
        actor_kind: ActorKind::Person,
        actor_groups: Vec::new(),
        actor_subject: Some("alice".into()),
        actor_oidc_token: None,
        project_attributes: BTreeMap::new(),
        network_is_none: false,
        node_is_edit: false,
        policy_allow_untrusted_with_edit: false,
        use_replay_cache: false,
    };
    let oidc_err = engine
        .rag()
        .query(
            "oidc-strict",
            "policy",
            &missing_oidc_ctx,
            &SecretRedactor::default(),
            engine.blobs(),
        )
        .await
        .unwrap_err();
    assert_eq!(oidc_err.code, ErrorCode::Unauthenticated);
    assert_eq!(
        oidc_err.rule.as_deref(),
        Some("rag_actor_oidc_token_required")
    );

    // 4. Learning guard reads authoritative `before` from git base_branch (forged `before: ""` cannot bypass!),
    //    and rejects sequence-form `network: [...]`, `permissions.read.allow` additions, and nested security fields.
    for i in 0..3 {
        engine
            .record_learning_signal(
                LearningSignal {
                    signal_seq: 0,
                    at_ms: 1_750_000_000_000 + i,
                    kind: LearningSignalKind::RunCompleted,
                    run_id: format!("forge-run-{i}"),
                    project_id: "default".into(),
                    actor_id: None,
                    area: "core".into(),
                    failure_kind: Some("test_failure".into()),
                    stack: Some("rust".into()),
                    file_pattern: None,
                },
                None,
            )
            .unwrap();
    }
    let forged_err = engine
        .learning_trigger(
            &LearningTriggerParams {
                target_source_id: Some("project-knowledge".into()),
                changes: vec![ProposedFileChange {
                    path: ".yunta/config.yaml".into(),
                    before: String::new(),
                    after: "version: 1\nguards:\n  - cargo-test\n".into(),
                    is_required_source_doc: false,
                }],
            },
            None,
        )
        .unwrap_err();
    assert_eq!(forged_err.code, ErrorCode::Forbidden);
    assert_eq!(forged_err.rule.as_deref(), Some("learning_guard_violation"));

    for (before, after, label) in [
        (
            "version: 1\nnetwork: []\n",
            "version: 1\nnetwork: [evil.invalid]\n",
            "sequence-form network widening",
        ),
        (
            "version: 1\npermissions:\n  read:\n    allow: []\n",
            "version: 1\npermissions:\n  read:\n    allow: [\"~/.ssh\"]\n",
            "permissions.read.allow addition",
        ),
        (
            "version: 1\ndirect_push:\n  allowed: false\n",
            "version: 1\ndirect_push:\n  allowed: true\n",
            "direct_push.allowed true",
        ),
        (
            "version: 1\npacks:\n  require_signature: true\n",
            "version: 1\npacks:\n  require_signature: false\n",
            "packs.require_signature false",
        ),
        (
            "version: 1\nadoption:\n  max_level: 1\n",
            "version: 1\nadoption:\n  max_level: 3\n",
            "adoption.max_level widening",
        ),
        (
            "version: 1\nadoption:\n  level: 0\n",
            "version: 1\nadoption: {}\n",
            "deleting adoption.level",
        ),
        (
            "version: 1\nadoption:\n  max_level: 1\n",
            "version: 1\n",
            "deleting adoption.max_level",
        ),
        (
            "version: 1\npacks:\n  require_signature: true\n",
            "version: 1\npacks: {}\n",
            "deleting packs.require_signature",
        ),
        (
            "version: 1\nnodes:\n  p:\n    kind: agent\n    network: none\n",
            "version: 1\nnodes:\n  p:\n    kind: agent\n",
            "deleting network: none",
        ),
    ] {
        assert!(
            check_learning_proposal_guard(&[ProposedFileChange {
                path: ".yunta/config.yaml".into(),
                before: before.into(),
                after: after.into(),
                is_required_source_doc: false,
            }])
            .is_err(),
            "AST guard must reject {label}"
        );
    }

    // 5. Virgin compose environments for distinct nonces on the same long run ID produce distinct OCI network names.
    let mut env_svcs = BTreeMap::new();
    env_svcs.insert(
        "db".to_string(),
        EnvServiceSpec {
            image: "ghcr.io/yunta/pg@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            port: 5432,
            env: BTreeMap::new(),
            readiness: None,
            resources: EnvServiceResources::default(),
        },
    );
    let env_spec = EnvironmentSpec {
        name: "integration-db".into(),
        max_total_ttl_secs: 60,
        reset_strategy: EnvResetStrategy::Recreate,
        seed_command: None,
        services: env_svcs,
    };
    let p1 = engine
        .compose_envs()
        .provision_async("01J00000000000000000000999-delivery-1", &env_spec, &[])
        .await
        .unwrap();
    let p2 = engine
        .compose_envs()
        .provision_async("01J00000000000000000000999-delivery-2", &env_spec, &[])
        .await
        .unwrap();
    assert_ne!(
        p1.stack_id, p2.stack_id,
        "distinct delivery nonces must not collide on stack ID"
    );
    assert_ne!(
        p1.compose_yaml, p2.compose_yaml,
        "distinct delivery nonces must generate distinct compose network names"
    );
    engine
        .compose_envs()
        .release_async(&p1.stack_id)
        .await
        .unwrap();
    engine
        .compose_envs()
        .release_async(&p2.stack_id)
        .await
        .unwrap();

    // 6. Untrusted ingestion records `untrusted-entry` gate and increments `harness_health.untrusted_gated_runs == 1`.
    let envelope = WorkItemEnvelope {
        source: "tracker".parse().unwrap(),
        external_id: "acme/app#999".into(),
        fingerprint: "tracker:acme/app#999".into(),
        idempotency_key: "untrusted-999".into(),
        target: WorkItemTarget {
            workspace: None,
            work_item: None,
            project_id: "default".into(),
            workflow: "simple".into(),
            priority: WorkItemPriority::Normal,
        },
        trigger_actor: WorkItemTriggerActor {
            external_account_id: "outsider".into(),
            trusted: false,
        },
        content_trust: ContentTrust::ExternalUntrusted,
        payload: WorkItemPayload {
            title: "External PR".into(),
            body_markdown: "untrusted body".into(),
            labels: Vec::new(),
            facts: Default::default(),
            artifacts: Vec::new(),
        },
        asked: None,
        before: None,
    };
    let destination = Destination::of_target(&envelope.target);
    let untrusted_ing = engine
        .ingest_work_item(
            &WorkToAdmit::new(envelope, destination),
            None,
            Actor::person("outsider", Surface::Cli),
        )
        .await
        .unwrap();
    assert!(untrusted_ing.gated_untrusted);
    let metrics = engine.metrics_summary(None).unwrap();
    assert_eq!(
        metrics.harness_health.unwrap().untrusted_gated_runs,
        1,
        "untrusted-entry gate must be counted in harness_health.untrusted_gated_runs"
    );

    // 7. Cross-repo initiative spawns stage in repo B, and `decision.resolve` routes to repo B's cached Engine!
    let admin_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "admin-init".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let admin_client = HttpClient::connect(
        &server.local_addr().to_string(),
        &admin_tok,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let _: Value = admin_client
        .call(
            "project.add",
            &json!({ "name": "repo-b", "path": project_b.display().to_string() }),
        )
        .await
        .unwrap();
    let init_spec = json!({
        "id": "init-cross-repo",
        "title": "Cross repo routing",
        "stages": [{
            "id": "s1",
            "project_id": "repo-b",
            "workflow": "stage-b",
            "depends_on": [],
            "inputs": {}
        }]
    });
    let _: Value = admin_client
        .call("initiative.define", &json!({ "spec": init_spec }))
        .await
        .unwrap();
    let started: Value = admin_client
        .call("initiative.start", &json!({ "id": "init-cross-repo" }))
        .await
        .unwrap();
    let stage_run_id = started["stages"][0]["run_id"]
        .as_str()
        .expect("stage s1 must spawn a real child run in repo-b");
    let stage_run = RunId::parse(stage_run_id).unwrap();
    until("the run in repo-b waiting at its gate", || {
        engine.get_run(&stage_run).unwrap().status == RunStatus::Waiting
    })
    .await;
    let run_view: Value = admin_client
        .call("run.get", &json!({ "run_id": stage_run_id }))
        .await
        .unwrap();
    let dec_id = run_view["decisions"][0]["id"]
        .as_str()
        .expect("repo-b gate must open a decision");
    let resolved: Value = admin_client
        .call(
            "decision.resolve",
            &json!({
                "run_id": stage_run_id,
                "decision_id": dec_id,
                "option": "go"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        resolved["run"]["status"].as_str(),
        Some("finished"),
        "decision.resolve must route to repo-b's Engine and finish the stage run"
    );

    // 8. Multi-project org-policy enforcement: same-named workflow on `repo-b` using a disallowed
    //    provider MUST be refused on both `run.start` and `initiative.start`!
    std::fs::write(
        project_b.join(".yunta/config.yaml"),
        "version: 1\nagent_profiles:\n  disallowed:\n    provider: codex\n    model: gpt-5.3-codex\n",
    )
    .unwrap();
    std::fs::write(
        project_b.join(".yunta/workflows/simple.yaml"),
        "version: 1\ndescription: Disallowed provider in repo-b\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  p:\n    kind: agent\n    role: disallowed\n    permissions: read\n    criteria:\n      - expect: 'open(\"major\") == 0'\n        proves: \"clean\"\n    prompt: \"Run\"\n",
    )
    .unwrap();
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    dispatcher
        .policy()
        .save_policy(
            OrgPolicy {
                providers_allow: vec!["claude".into()],
                ..Default::default()
            },
            now_ms,
            None,
            false,
        )
        .unwrap();
    let repo_b_tok = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "runner-repo-b".into(),
            role: Role::Runner,
            project: Some("repo-b".into()),
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap()
        .token;
    let repo_b_client = HttpClient::connect(
        &server.local_addr().to_string(),
        &repo_b_tok,
        "cli",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .unwrap();
    let run_pol_err = repo_b_client
        .call::<_, Value>(
            "run.start",
            &RunRequest {
                workspace: None,
                work_item: None,
                workflow: "simple".into(),
                request: None,
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                agent_profiles: BTreeMap::new(),
                models: Vec::new(),
                base: None,
                with_changes: false,
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        run_pol_err.code,
        ErrorCode::Refused,
        "secondary-project workflow using disallowed provider must be rejected on run.start"
    );
    let refused = PreflightReport::of_refusal(&run_pol_err)
        .expect("run.start is refused by its launch report");
    assert!(
        refused.issues.iter().any(|issue| {
            matches!(
                issue.kind,
                PreflightIssueKind::PolicyDenied { .. } | PreflightIssueKind::Provider { .. }
            ) && issue.message.contains("codex")
        }),
        "expected provider policy denial for codex, got: {:?}",
        refused.issues
    );
    let init_pol_spec = json!({
        "id": "init-policy-blocked",
        "title": "Blocked by providers_allow",
        "stages": [{
            "id": "s1",
            "project_id": "repo-b",
            "workflow": "simple",
            "depends_on": [],
            "inputs": {}
        }]
    });
    let _: Value = admin_client
        .call("initiative.define", &json!({ "spec": init_pol_spec }))
        .await
        .unwrap();
    let init_pol_err = admin_client
        .call::<_, Value>("initiative.start", &json!({ "id": "init-policy-blocked" }))
        .await
        .unwrap_err();
    assert_eq!(
        init_pol_err.code,
        ErrorCode::Refused,
        "initiative.start must enforce providers_allow org policy on secondary-project stages"
    );
    assert!(
        init_pol_err.problem.contains("codex"),
        "expected provider policy denial for codex on initiative.start, got: {}",
        init_pol_err.problem
    );
}

/// A refused search tells the agent which source and policy block it, separately from the remedy.
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/tools/session_handler.rs`, `crates/engine/src/tools/mod.rs`
#[cfg(unix)]
#[tokio::test]
async fn session_rag_enforces_network_none_and_declared_knowledge_rag_sources() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::mpsc;
    use yunta_domain::launch::SandboxBackend;
    use yunta_providers::declaration::{CapabilitySet, ProviderKind};
    use yunta_providers::port::{
        BoxFuture, ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd,
        SessionEvent, SessionSpec, StopReason, Turn,
    };

    struct RagProbeControl {
        tx: mpsc::Sender<Turn>,
    }
    impl SessionControl for RagProbeControl {
        fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
            let tx = self.tx.clone();
            Box::pin(async move {
                let _ = tx.send(turn).await;
                Ok(())
            })
        }
        fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn resume_handle(&self) -> Option<String> {
            None
        }
    }
    struct RagProbeProvider {
        kind: ProviderKind,
        source_to_query: String,
        results: Arc<std::sync::Mutex<Vec<Value>>>,
    }
    impl ProviderRuntime for RagProbeProvider {
        fn kind(&self) -> ProviderKind {
            self.kind
        }
        fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
            let source = self.source_to_query.clone();
            let results = Arc::clone(&self.results);
            Box::pin(async move {
                let (ev_tx, ev_rx) = mpsc::channel(16);
                let (turn_tx, mut turn_rx) = mpsc::channel::<Turn>(4);
                tokio::spawn(async move {
                    if let Some(turn) = turn_rx.recv().await {
                        if let Some(sock) = spec.mcp_socket.as_ref() {
                            if let Ok(stream) = tokio::net::UnixStream::connect(sock).await {
                                let (rd, mut wr) = stream.into_split();
                                let mut reader = BufReader::new(rd);
                                let init_req = json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "method": "initialize",
                                    "params": {
                                        "protocolVersion": "2024-11-05",
                                        "capabilities": {},
                                        "clientInfo": { "name": "rag-probe", "version": "0.1" }
                                    }
                                });
                                let _ = wr.write_all(format!("{init_req}\n").as_bytes()).await;
                                let mut line = String::new();
                                let _ = reader.read_line(&mut line).await;
                                line.clear();
                                let call_req = json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "method": "tools/call",
                                    "params": {
                                        "name": "search_knowledge",
                                        "arguments": {
                                            "source_id": source,
                                            "query": "session rag check"
                                        }
                                    }
                                });
                                let _ = wr.write_all(format!("{call_req}\n").as_bytes()).await;
                                let _ = reader.read_line(&mut line).await;
                                if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                                    results.lock().unwrap().push(val);
                                }
                            }
                        }
                        let _ = ev_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: StopReason::EndTurn,
                                usage: None,
                                response_text: "done".into(),
                            })
                            .await;
                    }
                    let _ = ev_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
                });
                Ok(Session {
                    control: Arc::new(RagProbeControl { tx: turn_tx }),
                    events: ev_rx,
                    backend: SandboxBackend::External,
                    capabilities: CapabilitySet::default(),
                })
            })
        }
    }

    // Start local HTTPS RAG server with real CA + leaf TLS cert (no wall-clock sleep).
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);
    let mut srv_params =
        rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap();
    srv_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let srv_key = rcgen::KeyPair::generate().unwrap();
    let srv_cert = srv_params.signed_by(&srv_key, &issuer).unwrap();
    let tls_cfg = axum_server::tls_rustls::RustlsConfig::from_pem(
        srv_cert.pem().into_bytes(),
        srv_key.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();
    let app = Router::new().route(
        "/search",
        post(|| async move {
            Json(json!({
                "chunks": [{
                    "id": "c1",
                    "uri": "https://rag.local/doc",
                    "title": "Session RAG Hit",
                    "text": "Matched session RAG content.",
                    "score": 0.95
                }]
            }))
        }),
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = axum_server::Handle::new();
    let srv_handle = handle.clone();
    let srv_task = tokio::spawn(async move {
        let _ = axum_server::from_tcp_rustls(listener, tls_cfg)
            .unwrap()
            .handle(srv_handle)
            .serve(app.into_make_service())
            .await;
    });
    handle.listening().await;

    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "# session rag\n").unwrap();
    // Note: `network.hosts` is intentionally EMPTY (default) — normal nodes MUST still reach declared RAG!
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"version: 1
agent_profiles:
  reader:
    provider: codex
    model: gpt-5.3-codex
"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/rag-ok.yaml"),
        r#"version: 1
description: Normal node declaring corp-rag
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    role: reader
    permissions: read
    knowledge_rag: [corp-rag]
    criteria:
      - expect: 'open("major") == 0'
        proves: "no major findings"
    prompt: "Query corp-rag"
"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".yunta/workflows/rag-net-none.yaml"),
        r#"version: 1
description: Network none node declaring corp-rag
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    role: reader
    permissions: read
    network: none
    knowledge_rag: [corp-rag]
    criteria:
      - expect: 'open("major") == 0'
        proves: "no major findings"
    prompt: "Query corp-rag under network none"
"#,
    )
    .unwrap();
    init_git_repo(&project);

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data,
            forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine
        .rag()
        .set_ca_bundle(
            yunta_sandbox::ca_bundle::CaBundle::from_pem(ca_cert.pem().as_bytes())
                .unwrap()
                .into(),
        )
        .unwrap();
    for sid in ["corp-rag", "secret-rag"] {
        engine
            .rag()
            .register_source(RagSourceConfig {
                source_id: sid.into(),
                transport: RagTransport::Http,
                endpoint: format!("https://127.0.0.1:{}/search", addr.port()),
                trust_level: RagTrustLevel::Curated,
                auth_mode: RagAuthMode::ProjectPrincipal,
                allowed_internal_cidrs: vec!["127.0.0.0/8".into()],
                ..Default::default()
            })
            .unwrap();
    }

    let run_probe = |wf: &'static str, source: &'static str, eng: Arc<Engine>| async move {
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        eng.set_provider_factory(Arc::new(move |kind| {
            Box::new(RagProbeProvider {
                kind,
                source_to_query: source.to_string(),
                results: Arc::clone(&rec_clone),
            })
        }));
        let _ = eng
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: wf.into(),
                    request: None,
                    inputs: BTreeMap::new(),
                    gates: BTreeMap::new(),
                    ask_always: false,
                    agent_profiles: BTreeMap::new(),
                    models: Vec::new(),
                    base: None,
                    with_changes: false,
                    idempotency_key: None,
                    project: None,
                    limit: Default::default(),
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let out = recorded.lock().unwrap().clone();
        out
    };

    // 1. Normal read-only node with empty `config.network_hosts` succeeds querying declared `corp-rag`!
    let ok_res = run_probe("rag-ok", "corp-rag", Arc::clone(&engine)).await;
    assert_eq!(ok_res.len(), 1);
    assert_eq!(
        ok_res[0]["result"]["isError"],
        json!(false),
        "declared RAG source on normal node must succeed even when config.network_hosts is empty: {}",
        ok_res[0]
    );

    // 2. Node with `network: none` MUST refuse session RAG!
    let none_res = run_probe("rag-net-none", "corp-rag", Arc::clone(&engine)).await;
    assert_eq!(none_res.len(), 1);
    assert_eq!(
        none_res[0]["result"]["isError"],
        json!(true),
        "network: none node must refuse RAG search: {}",
        none_res[0]
    );
    let refused = &none_res[0]["result"]["structuredContent"]["refused"];
    assert!(
        refused["why"]
            .as_str()
            .is_some_and(|why| why.contains("corp-rag") && why.contains("network: none")),
        "{refused}"
    );
    assert!(refused["remedy"].as_str().is_some_and(|s| !s.is_empty()));
    assert_ne!(refused["why"], refused["remedy"]);

    // 3. Querying a registered RAG source NOT listed in node's `knowledge_rag` MUST be refused!
    let undecl_res = run_probe("rag-ok", "secret-rag", Arc::clone(&engine)).await;
    assert_eq!(undecl_res.len(), 1);
    assert_eq!(
        undecl_res[0]["result"]["isError"],
        json!(true),
        "undeclared RAG source must be refused even when registered in RagBroker: {}",
        undecl_res[0]
    );

    handle.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
}
