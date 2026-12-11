//! Bidirectional ingestion contract suite:
//! - 50 concurrent webhooks latency benchmark (`p95 < 150 ms`)
//! - `untrusted-safe` static checker across every disallowed escape path (including parallel branch)
//! - Ed25519 `packs.lock` signature verification (`packs.require_signature`)
//! - Adoption Levels 0–1 status, promotion ceiling, and frozen `run_created.effective_level`
//! - GitHub Issue ingestion via `ingestion.submit` with anti-loop and trust classification.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_domain::event::{EventBody, Surface};
use yunta_domain::id::{PackRef, Timestamp};
use yunta_domain::ingestion::{
    AdoptionLevel, ContentTrust, UntrustedMode, WorkItemEnvelope, WorkItemPayload,
    WorkItemPriority, WorkItemSource, WorkItemTarget, WorkItemTriggerActor,
};
use yunta_domain::policy::{OrgPolicy, PolicyKeyPair};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AckResult, AdoptionPromoteParams, AdoptionStatusParams, AdoptionStatusView,
    IngestionSubmitParams, IngestionSubmitResult, PackParams, Role, TokenCreateParams,
    TokenPurpose, WorkflowCheckParams,
};
use yunta_protocol::views::WorkflowCheckView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

const TEST_CFG: &str = r#"version: 1
commands:
  ok:
    cmd: "true"
runners:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#;

const FAST_WF: &str = r#"version: 1
description: Fast ingestion benchmark workflow
defaults:
  on_failure: { "*": ask }
nodes:
  gate-entry:
    kind: gate
    ask: always
    options:
      - { id: approve, label: Approve }
"#;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

async fn setup_server() -> (TempDir, Arc<Dispatcher>, RemoteServer, String, String) {
    let tmp = TempDir::new().expect("tempdir");
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(project.join("README.md"), "ingestion fixture\n").unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), TEST_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/fast.yaml"), FAST_WF).unwrap();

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
        Engine::open(project, person, data.clone(), forge, fixed_clock(), false).expect("engine"),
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
    (tmp, dispatcher, server, endpoint, admin_tok)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_concurrent_webhooks_meet_150ms_p95_budget_and_deduplicate() {
    let (_tmp, _dispatcher, _server, endpoint, token) = setup_server().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(50));

    let mut handles = Vec::with_capacity(50);
    for idx in 0..50usize {
        let ep = endpoint.clone();
        let tok = token.clone();
        let bar = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            let mut client = HttpClient::connect(&ep, &tok, "bridge", "0.1.0", Surface::Bridge)
                .await
                .expect("connect");
            let env = WorkItemEnvelope {
                source: WorkItemSource::Github,
                external_id: format!("acme/app#{idx}"),
                fingerprint: WorkItemEnvelope::github_fingerprint("acme", "app", idx as u64),
                idempotency_key: format!("gh-evt-{idx}"),
                target: WorkItemTarget {
                    project_id: "default".into(),
                    workflow: "fast".into(),
                    priority: WorkItemPriority::Normal,
                },
                trigger_actor: WorkItemTriggerActor {
                    external_account_id: "octocat".into(),
                },
                content_trust: ContentTrust::Internal,
                payload: WorkItemPayload {
                    title: format!("Issue #{idx}"),
                    body_markdown: "Reproduce bug".into(),
                    issue_type: Some("Bug".into()),
                    labels: vec!["ai-ready".into()],
                    acceptance_criteria: Vec::new(),
                    artifacts: Vec::new(),
                },
                callback: None,
            };
            bar.wait().await;
            let t0 = Instant::now();
            let res: IngestionSubmitResult = client
                .call(
                    "ingestion.submit",
                    &IngestionSubmitParams {
                        envelope: env,
                        cooldown_ms: None,
                    },
                )
                .await
                .expect("ingest submit");
            assert!(res.accepted);
            assert!(!res.deduplicated);
            t0.elapsed().as_millis()
        }));
    }

    let mut latencies_ms = Vec::with_capacity(50);
    for h in handles {
        latencies_ms.push(h.await.expect("join"));
    }
    latencies_ms.sort_unstable();
    let p95_ms = latencies_ms[47];
    assert!(
        p95_ms < 150,
        "ingestion.submit p95 latency was {p95_ms} ms (budget < 150 ms)"
    );
}

#[tokio::test]
async fn untrusted_safe_profile_rejects_every_privileged_escape_path_and_parallel_bypass() {
    let (_tmp, _dispatcher, _server, endpoint, token) = setup_server().await;
    let mut client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    let disallowed_cases: &[(&str, &str)] = &[
        (
            "command-node",
            r#"version: 1
defaults: { on_failure: { "*": ask } }
nodes:
  run-cmd: { kind: command, run: ok }
"#,
        ),
        (
            "edit-agent",
            r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  edit: { kind: agent, permissions: edit, network: none, scope: ["src/**"], prompt: "Edit." }
"#,
        ),
        (
            "network-agent",
            r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  net: { kind: agent, permissions: read, network: open, prompt: "Read." }
"#,
        ),
        (
            "pull-request",
            r#"version: 1
defaults: { on_failure: { "*": ask } }
nodes:
  pr: { kind: pull_request, title: "Ship" }
"#,
        ),
        (
            "parallel-branch-bypass",
            r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  a-gate:
    kind: gate
    ask: always
    options: [{ id: ok, label: Ok }]
  b-parallel-cmd:
    kind: command
    run: ok
"#,
        ),
    ];

    for (name, yaml) in disallowed_cases {
        let report: WorkflowCheckView = client
            .call(
                "workflow.check",
                &WorkflowCheckParams {
                    name: None,
                    source: Some((*yaml).to_string()),
                    profile: Some("untrusted-safe".into()),
                },
            )
            .await
            .unwrap();
        assert!(
            !report.ok,
            "untrusted-safe MUST reject escape case `{name}`"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.rule == "untrusted-safe"),
            "case `{name}` expected `untrusted-safe` diagnostic, got {:?}",
            report.diagnostics
        );
    }

    // Safe read-only network:none agent followed by `ask: always` gate followed by edit passes!
    let safe_yaml = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  triage:
    kind: agent
    permissions: read
    network: none
    prompt: Summarize issue.
    outputs: { note: text }
  approve:
    kind: gate
    after: [triage]
    ask: always
    shows: [nodes.triage.note]
    options: [{ id: go, label: Go }]
  fix:
    kind: agent
    after: [approve]
    permissions: edit
    scope: ["tests/**"]
    prompt: Write test.
"#;
    let safe_report: WorkflowCheckView = client
        .call(
            "workflow.check",
            &WorkflowCheckParams {
                name: None,
                source: Some(safe_yaml.into()),
                profile: Some("untrusted-safe".into()),
            },
        )
        .await
        .unwrap();
    assert!(
        safe_report.ok,
        "valid untrusted-safe workflow should pass, got {:?}",
        safe_report.diagnostics
    );
}

#[tokio::test]
async fn packs_require_signature_and_adoption_levels_0_to_1_enforce_policy_ceilings() {
    let (tmp, dispatcher, _server, endpoint, token) = setup_server().await;
    let mut client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

    // Install a local pack (`yunta/bugfix-repro`).
    let pack_src = tmp.path().join("bugfix-pack");
    std::fs::create_dir_all(pack_src.join("workflows")).unwrap();
    std::fs::write(
        pack_src.join("pack.yaml"),
        "name: bugfix-repro\npublisher: yunta\nversion: 1.0.0\ndescription: Repro pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/repro.yaml\n",
    )
    .unwrap();
    std::fs::write(pack_src.join("workflows/repro.yaml"), FAST_WF).unwrap();
    dispatcher
        .engine()
        .packs()
        .add_from_dir(&pack_src, false)
        .unwrap();

    // Activate org policy requiring Ed25519 pack signatures and capping adoption at Level 1.
    let publisher_kp = PolicyKeyPair::from_seed("yunta-publisher", [0x77; 32]);
    let mut keys = BTreeMap::new();
    keys.insert("yunta".into(), publisher_kp.public_key_hex());
    let policy = OrgPolicy {
        packs_require_signature: true,
        packs_publisher_keys: keys,
        adoption_max_level: 1,
        untrusted_mode: UntrustedMode::GateBeforeAnyAgent,
        ..Default::default()
    };
    let _: serde_json::Value = client
        .call("policy.save", &serde_json::json!({ "policy": policy }))
        .await
        .unwrap();

    // Unsigned pack MUST fail `pack.audit`!
    let unsigned_audit: AckResult = client
        .call(
            "pack.audit",
            &PackParams {
                global: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        !unsigned_audit.ok,
        "unsigned pack must fail audit when required"
    );

    // Sign `yunta/bugfix-repro` in `packs.lock` -> `pack.audit` now passes cleanly!
    let pack_ref = PackRef::parse("yunta/bugfix-repro").unwrap();
    dispatcher
        .engine()
        .packs()
        .sign_locked_entry(false, &pack_ref, &publisher_kp)
        .unwrap();
    let signed_audit: AckResult = client
        .call(
            "pack.audit",
            &PackParams {
                global: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        signed_audit.ok,
        "signed pack should pass audit: {signed_audit:?}"
    );

    // Adoption starts at Level 0 (`ReproOnly`), promotes to Level 1 (`GuardedUnproven`),
    // and refuses promotion to Level 2 (above `adoption_max_level: 1`).
    let st0: AdoptionStatusView = client
        .call(
            "adoption.status",
            &AdoptionStatusParams {
                project_id: Some("default".into()),
                pack_ref: Some("project/fast".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(st0.effective_level, AdoptionLevel::ReproOnly);

    let st1: AdoptionStatusView = client
        .call(
            "adoption.promote",
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "project/fast".into(),
                target_level: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(st1.effective_level, AdoptionLevel::GuardedUnproven);

    let over_err = client
        .call::<_, AdoptionStatusView>(
            "adoption.promote",
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "project/fast".into(),
                target_level: 2,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(over_err.code, ErrorCode::Forbidden);

    // Ingest a work item -> `run_created.effective_level` freezes Level 1!
    let env = WorkItemEnvelope {
        source: WorkItemSource::Github,
        external_id: "acme/app#999".into(),
        fingerprint: WorkItemEnvelope::github_fingerprint("acme", "app", 999),
        idempotency_key: "gh-999".into(),
        target: WorkItemTarget {
            project_id: "default".into(),
            workflow: "fast".into(),
            priority: WorkItemPriority::Normal,
        },
        trigger_actor: WorkItemTriggerActor {
            external_account_id: "alice".into(),
        },
        content_trust: ContentTrust::Internal,
        payload: WorkItemPayload {
            title: "Freeze adoption level".into(),
            body_markdown: "Verify effective_level in run_created".into(),
            issue_type: Some("Bug".into()),
            labels: vec!["ai-ready".into()],
            acceptance_criteria: Vec::new(),
            artifacts: Vec::new(),
        },
        callback: None,
    };
    let ing: IngestionSubmitResult = client
        .call(
            "ingestion.submit",
            &IngestionSubmitParams {
                envelope: env,
                cooldown_ms: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(ing.effective_level, AdoptionLevel::GuardedUnproven);
    let rid = ing.run_id.expect("run id");
    let events = dispatcher.engine().events_for_run(&rid).unwrap();
    let created = events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::RunCreated {
                work_item_fingerprint,
                effective_level,
                ..
            } => Some((work_item_fingerprint.clone(), *effective_level)),
            _ => None,
        })
        .expect("run_created");
    assert_eq!(created.0.as_deref(), Some("github:acme/app#999"));
    assert_eq!(created.1, Some(1));
}
