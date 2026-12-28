//! Integration contract tests for durable SQLite server persistence,
//! organization policy runtime enforcement, run snapshots, blob GC,
//! backup/restore integrity, external OIDC JWKS verification (`RS256`,
//! `ES256`, `EdDSA`) + PKCE/Device login flows, asynchronous HTTP webhook
//! delivery with retry/dead-lettering, and five-field UTC cron scheduling.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair as RsaKeyPair, KeySize as RsaKeySize};
use aws_lc_rs::signature::{
    EcdsaKeyPair, Ed25519KeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING, RSA_PKCS1_SHA256,
};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest as Sha2Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use yunta_client::credentials::{load_credential, save_credential, StoredCredential};
use yunta_client::http::HttpClient;
use yunta_client::oidc::{run_oidc_login, OidcLoginOptions};
use yunta_domain::event::{Actor, CapKind, RunStatus, Surface};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{OptionId, RunId, Timestamp};
use yunta_domain::policy::{NetworkCeiling, OrgPolicy};
use yunta_domain::spend::{Measure, SpendLimit, Usd, Used};
use yunta_engine::engine::{verify_sqlite_database_file, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AckResult, AuditExportPage, AuditExportParams, DecisionResolveParams, DecisionResolveResult,
    EventsAckParams, EventsSincePage, EventsSinceParams, PackParams, PolicySaveParams,
    PolicyStatusView, ProjectParams, Role, RunRequest, ScheduleCatchup, ScheduleEntry,
    ScheduleFireParams, ScheduleFireResult, ScheduleOverlap, ScheduleSetParams, TokenCreateParams,
    TokenPurpose, TokenView, WebhookEntry, WebhookSetParams,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{DaemonStatusView, Page, PreflightReport, ProjectView, RunView};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;
use yunta_server::oidc::{JwkKey, OidcConfig, OidcVerifier};
use yunta_server::outbox::{sign_webhook_payload, WebhookWorkerConfig};
use yunta_store::traits::BlobStore;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_testkit::parity::until;

/// `dollars` or `tokens`, whichever is reached first.
fn limit(dollars: f64, tokens: u64) -> SpendLimit {
    SpendLimit {
        cost: Usd::from_dollars(dollars),
        tokens: Some(tokens),
    }
}

fn used(dollars: f64, tokens: u64) -> Used {
    Used {
        cost: Usd::from_dollars(dollars).unwrap(),
        tokens,
        unpriced_tokens: 0,
    }
}

const GATE_WORKFLOW: &str = r#"version: 1
description: Gate workflow for persistence tests
defaults:
  on_failure: { "*": ask }
nodes:
  step-one:
    kind: command
    run: build
  approve:
    kind: gate
    after: [step-one]
    ask: always
    options:
      - { id: go, label: Approve }
  step-two:
    kind: command
    run: build
    after: [approve]
"#;

const FAST_WORKFLOW: &str = r#"version: 1
description: Fast command workflow
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    run: build
"#;

const MULTI_STEP_WORKFLOW: &str = r#"version: 1
description: Multi-step workflow emitting > 16 events
defaults:
  on_failure: { "*": ask }
nodes:
  n1:
    kind: command
    run: build
  n2:
    kind: command
    run: build
    after: [n1]
  n3:
    kind: command
    run: build
    after: [n2]
  n4:
    kind: command
    run: build
    after: [n3]
  n5:
    kind: command
    run: build
    after: [n4]
  n6:
    kind: command
    run: build
    after: [n5]
"#;

const AGENT_WORKFLOW: &str = r#"version: 1
description: One agent step of a permitted runner
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    runner: allowed-r
    prompt: Do the work.
    outputs: { summary: text }
"#;

const CONFIG_YAML: &str = r#"commands:
  build: "true"
"#;

/// Whether a refused `run.start` carries a launch report with an issue under `rule`.
fn refused_by(err: &ProtocolError, rule: &str) -> bool {
    PreflightReport::of_refusal(err)
        .is_some_and(|report| report.issues.iter().any(|issue| issue.kind.rule() == rule))
}

fn init_git_repo(dir: &Path) {
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@yunta.invalid"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-m", "initial"][..],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .expect("git init");
        assert!(status.success(), "git {args:?} failed");
    }
}

fn init_project_dir(root: &Path, extra_workflows: &[(&str, &str)]) {
    std::fs::create_dir_all(root.join(".yunta/workflows")).unwrap();
    std::fs::write(root.join(".yunta/config.yaml"), CONFIG_YAML).unwrap();
    std::fs::write(root.join(".yunta/workflows/gate-flow.yaml"), GATE_WORKFLOW).unwrap();
    std::fs::write(root.join(".yunta/workflows/fast-flow.yaml"), FAST_WORKFLOW).unwrap();
    std::fs::write(
        root.join(".yunta/workflows/multi-step.yaml"),
        MULTI_STEP_WORKFLOW,
    )
    .unwrap();
    for (name, body) in extra_workflows {
        std::fs::write(root.join(".yunta/workflows").join(name), body).unwrap();
    }
    init_git_repo(root);
}

fn open_dispatcher(
    project: &Path,
    person: &Path,
    data: &Path,
    sock: &Path,
    actor: &str,
) -> Arc<Dispatcher> {
    open_dispatcher_with_forge(project, person, data, sock, actor).0
}

fn open_dispatcher_with_forge(
    project: &Path,
    person: &Path,
    data: &Path,
    sock: &Path,
    actor: &str,
) -> (Arc<Dispatcher>, Arc<InMemoryForge>) {
    let forge = Arc::new(InMemoryForge::new());
    let clock: yunta_engine::engine::Clock = Arc::new(|| {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0);
        Timestamp::from_millis(ms)
    });
    let engine = Arc::new(
        Engine::open(
            project.to_path_buf(),
            person.to_path_buf(),
            data.to_path_buf(),
            forge.clone(),
            clock,
            true,
            yunta_testkit::host::host_paths(data.with_file_name("home")),
        )
        .expect("open engine"),
    );
    (
        Arc::new(
            Dispatcher::new(engine, sock.to_path_buf(), actor.into()).expect("open dispatcher"),
        ),
        forge,
    )
}

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> T {
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            auth,
        )
        .await;
    assert!(
        resp.error.is_none(),
        "RPC `{method}` unexpectedly failed: {:?}",
        resp.error
    );
    serde_json::from_value(resp.result.expect("result")).expect("decode result")
}

async fn rpc_err(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> yunta_protocol::error::ProtocolError {
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            auth,
        )
        .await;
    resp.error
        .map(|e| e.data)
        .unwrap_or_else(|| panic!("RPC `{method}` unexpectedly succeeded: {:?}", resp.result))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

#[tokio::test]
async fn sqlite_persistence_survives_daemon_restart_including_no_self_approval_and_spend_rollover()
{
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);

    let alice_admin = AuthContext::local_admin("alice".to_string());
    let bob_approver = AuthContext::remote_principal("bob".into(), Role::Approver, None);

    let (svc_token, run_id, dec_id, ack_cursor);
    {
        let disp = open_dispatcher(&project, &person, &data, &sock, "alice");

        // 1. Create service token.
        let created = disp
            .tokens()
            .create(&TokenCreateParams {
                name: "ci-bot".into(),
                role: Role::Runner,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap();
        svc_token = created.token;

        // 2. Register an extra project, webhook, and schedule.
        let _: AckResult = rpc_ok(
            &disp,
            &alice_admin,
            "project.add",
            json!(ProjectParams {
                name: Some("billing".into()),
                path: Some(project.display().to_string()),
                force: false,
            }),
        )
        .await;
        let _: WebhookEntry = rpc_ok(
            &disp,
            &alice_admin,
            "webhook.set",
            json!(WebhookSetParams {
                name: "ops".into(),
                url: "http://127.0.0.1:9/hook".into(),
                secret: "super-secret-wh".into(),
            }),
        )
        .await;
        let _: ScheduleEntry = rpc_ok(
            &disp,
            &alice_admin,
            "schedule.set",
            json!(ScheduleSetParams {
                name: "hourly-check".into(),
                workflow: "fast-flow".into(),
                cron: "@hourly".into(),
                overlap: ScheduleOverlap::Skip,
                catchup: ScheduleCatchup::Skip,
                project: None,
            }),
        )
        .await;

        // 3. Save signed org policy with no_self_approval + the limits of each project.
        let policy = OrgPolicy {
            no_self_approval: true,
            per_day: limit(5.0, 5_000_000),
            per_month: limit(10.0, 10_000_000),
            ..Default::default()
        };
        let _: PolicyStatusView = rpc_ok(
            &disp,
            &alice_admin,
            "policy.save",
            json!(PolicySaveParams {
                policy,
                ttl_ms: Some(3_600_000),
            }),
        )
        .await;

        // 4. Start a gated run as `alice` so it pauses on `approve`.
        let run: RunView = rpc_ok(
            &disp,
            &alice_admin,
            "run.start",
            json!(RunRequest {
                workspace: None,
                work_item: None,
                workflow: "gate-flow".into(),
                request: Some("verify restart persistence".into()),
                inputs: BTreeMap::new(),
                gates: BTreeMap::new(),
                ask_always: false,
                base: None,
                with_changes: false,
                runners: BTreeMap::new(),
                models: Vec::new(),
                idempotency_key: None,
                project: None,
                limit: Default::default(),
            }),
        )
        .await;
        assert_eq!(run.status, RunStatus::Waiting);
        run_id = run.id;
        dec_id = run.decisions.iter().find(|d| d.open).unwrap().id.clone();

        // 5. Read public events & ack cursor for named reader `bridge-1`.
        let page: EventsSincePage = rpc_ok(
            &disp,
            &alice_admin,
            "events.since",
            json!(EventsSinceParams {
                reader: Some("bridge-1".into()),
                since: None,
                limit: Some(50),
            }),
        )
        .await;
        assert!(
            page.events.iter().any(|e| e.kind == "decision_opened"),
            "public_events must include decision_opened: {:?}",
            page.events
        );
        ack_cursor = page.next_cursor;
        assert!(ack_cursor > 0);
        let _: AckResult = rpc_ok(
            &disp,
            &alice_admin,
            "events.ack",
            json!(EventsAckParams {
                reader: "bridge-1".into(),
                cursor: ack_cursor,
            }),
        )
        .await;

        // 6. Count what project `default` used on 2026-04-15 (day 1).
        let day1_ms = 1_776_211_200_000i64; // 2026-04-15T00:00:00Z
        disp.policy()
            .record_spend("default", &used(4.50, 4_500_000), day1_ms)
            .unwrap();
    }

    // --- Simulate full daemon restart with a brand new Engine + Dispatcher ---
    let restarted = open_dispatcher(&project, &person, &data, &sock, "alice");

    // Token persisted and authenticates cleanly; new token gets a fresh non-colliding id.
    let auth_ctx = restarted
        .tokens()
        .authenticate(&svc_token, now_ms())
        .expect("token survives restart");
    assert_eq!(auth_ctx.role, Role::Runner);
    let tokens: Page<TokenView> = rpc_ok(&restarted, &alice_admin, "token.list", json!({})).await;
    assert_eq!(tokens.items.len(), 1);
    let second_tok = restarted
        .tokens()
        .create(&TokenCreateParams {
            name: "second".into(),
            role: Role::Viewer,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    assert_ne!(second_tok.meta.id, tokens.items[0].id);

    // Projects, webhooks, schedules, audit, and policy all survive restart.
    let proj_get: ProjectView = rpc_ok(
        &restarted,
        &alice_admin,
        "project.get",
        json!(ProjectParams {
            name: Some("billing".into()),
            path: None,
            force: false,
        }),
    )
    .await;
    assert_eq!(proj_get.path.as_deref(), Some(project.to_str().unwrap()));

    let webhooks: Page<WebhookEntry> =
        rpc_ok(&restarted, &alice_admin, "webhook.list", json!({})).await;
    assert_eq!(webhooks.items.len(), 1);
    assert_eq!(webhooks.items[0].name, "ops");

    let schedules: Page<ScheduleEntry> =
        rpc_ok(&restarted, &alice_admin, "schedule.list", json!({})).await;
    assert_eq!(schedules.items.len(), 1);
    assert_eq!(schedules.items[0].name, "hourly-check");

    let audit: AuditExportPage = rpc_ok(
        &restarted,
        &alice_admin,
        "audit.export",
        json!(AuditExportParams {
            since_seq: Some(0),
            limit: Some(100),
        }),
    )
    .await;
    assert!(
        audit.records.iter().any(|e| e.method == "run.start"),
        "audit log must survive restart"
    );

    let pol_status: PolicyStatusView =
        rpc_ok(&restarted, &alice_admin, "policy.status", json!({})).await;
    assert!(pol_status.active, "signed org policy must survive restart");

    // Reader cursor persisted: `events.since` returns empty until new events occur.
    let empty_page: EventsSincePage = rpc_ok(
        &restarted,
        &alice_admin,
        "events.since",
        json!(EventsSinceParams {
            reader: Some("bridge-1".into()),
            since: None,
            limit: Some(50),
        }),
    )
    .await;
    assert!(
        empty_page.events.is_empty(),
        "acknowledged cursor must survive restart"
    );
    assert_eq!(empty_page.next_cursor, ack_cursor);

    // `no_self_approval` STILL refuses `alice` after restart, while `bob` succeeds!
    let self_err = rpc_err(
        &restarted,
        &alice_admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run_id.clone(),
            decision_id: dec_id.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            delegated_actor: None,
            expected_revision: None,
        }),
    )
    .await;
    assert_eq!(self_err.code, ErrorCode::Forbidden);
    assert_eq!(self_err.rule.as_deref(), Some("no_self_approval"));

    let resolved: RunView = rpc_ok::<DecisionResolveResult>(
        &restarted,
        &bob_approver,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run_id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            delegated_actor: None,
            expected_revision: None,
        }),
    )
    .await
    .run;
    assert_eq!(resolved.status, RunStatus::Finished);

    // What it used outlives the restart AND rolls over across UTC midnight and month boundary!
    let day1_ms = 1_776_211_200_000i64; // 2026-04-15T00:00:00Z
    let day2_ms = day1_ms + 86_400_000; // 2026-04-16T00:00:00Z
    let next_month_ms = 1_777_593_600_000i64; // 2026-05-01T00:00:00Z
    let counted = |at_ms| {
        let closest = restarted
            .policy()
            .closest_to_a_limit(BTreeMap::new(), |_| true, at_ms)
            .unwrap();
        closest.map(|usage| usage.map(|of| (of.project, of.meter.spent)))
    };
    // `billing` is the folder the daemon started in, so what `default` used is its own.
    let of_day_one = Some(("billing".to_string(), used(4.50, 4_500_000)));
    assert_eq!(counted(day1_ms), [of_day_one.clone(), of_day_one.clone()]);
    assert_eq!(
        counted(day2_ms),
        [None, of_day_one],
        "the day must roll over at UTC midnight while the month keeps its total"
    );
    assert_eq!(
        counted(next_month_ms),
        [None, None],
        "the month must roll over on UTC month change"
    );
}

#[tokio::test]
async fn org_policy_runtime_ceilings_and_pack_publishers_enforced() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");

    let open_net_wf = r#"version: 1
description: Workflow requesting open network
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: command
    run: build
    network: open
"#;
    let denied_host_wf = r#"version: 1
description: Workflow requesting denied host
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: command
    run: build
    network: [evil.example.com]
"#;
    init_project_dir(
        &project,
        &[
            ("open-net.yaml", open_net_wf),
            ("bad-host.yaml", denied_host_wf),
        ],
    );
    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());

    // Save org policy enforcing network ceiling, host deny, path deny, required guard,
    // ask floor, limit of a run, redaction pattern, and pack publisher allowlist.
    let policy = OrgPolicy {
        network_ceiling: NetworkCeiling::Allowlist,
        network_hosts_deny: vec!["evil.example.com".into()],
        permissions_paths_deny: vec!["secrets/**".into()],
        guards_required: vec!["lint".into()],
        ask_floor: vec!["approve".into()],
        per_run: limit(12.5, 123_456),
        redaction_patterns: vec!["CORP-[0-9]{4}".into()],
        packs_publishers_allow: vec!["trusted-org".into()],
        ..Default::default()
    };
    let _: PolicyStatusView = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy,
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;

    // 1. Config clamping reflects permissions_paths_deny and the limit of a run.
    let effective_cfg = disp.engine().load_config();
    assert!(effective_cfg
        .run
        .permissions
        .paths_deny
        .contains(&"secrets/**".to_string()));
    assert_eq!(effective_cfg.run.limits.run, limit(12.5, 123_456));

    // 2. Redaction patterns apply to daemon logs / redactor.
    disp.append_log("leaked token CORP-9876 in stdout");
    let diag: yunta_protocol::methods::DiagnoseBundle =
        rpc_ok(&disp, &admin, "daemon.diagnose", json!({})).await;
    assert!(
        diag.daemon_log_tail
            .iter()
            .all(|line| !line.contains("CORP-9876")),
        "policy.redaction_patterns must redact matching strings: {:?}",
        diag.daemon_log_tail
    );

    // 3. `guards.required` rejects workflow when `lint` command is not configured.
    let guard_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "fast-flow".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert!(
        refused_by(&guard_err, "policy_guards_required"),
        "{guard_err:?}"
    );

    // Add `lint` to both `commands:` and `guards:` so subsequent checks proceed past `guards.required`.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        "commands:\n  build: \"true\"\n  lint: \"true\"\nguards:\n  - lint\n",
    )
    .unwrap();

    // 4. `network.ceiling: allowlist` rejects `network: open`.
    let net_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "open-net".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert!(
        refused_by(&net_err, "policy_network_ceiling"),
        "{net_err:?}"
    );

    // 5. `network.hosts.deny` rejects `evil.example.com`.
    let host_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "bad-host".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert!(
        refused_by(&host_err, "policy_network_host_denied"),
        "{host_err:?}"
    );

    // 6. `ask.floor` strips pre-given `--gate approve=go` so gate still pauses for human approval.
    let mut pre_gates = BTreeMap::new();
    pre_gates.insert(
        yunta_domain::id::GateId::parse("approve").unwrap(),
        OptionId::parse("go").unwrap(),
    );
    let gated_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "gate-flow".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: pre_gates,
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert_eq!(
        gated_run.status,
        RunStatus::Waiting,
        "policy.ask_floor must prevent bypassing `approve` via pre-given gate"
    );

    // 7. `packs.publishers.allow` refuses untrusted publisher on `pack.add`.
    let untrusted_pack = tmp.path().join("untrusted-pack");
    std::fs::create_dir_all(untrusted_pack.join("workflows")).unwrap();
    std::fs::write(
        untrusted_pack.join("pack.yaml"),
        "name: rogue\npublisher: rogue-corp\nversion: 1.0.0\ndescription: Rogue\nlicense: Apache-2.0\ncontents:\n  workflows: []\n",
    )
    .unwrap();
    let pub_err = rpc_err(
        &disp,
        &admin,
        "pack.add",
        json!(PackParams {
            source: Some(untrusted_pack.display().to_string()),
            global: false,
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        pub_err.rule.as_deref(),
        Some("policy_pack_publisher_denied")
    );

    // 8. `sandbox_external_forbid` refuses runs on an external-sandbox daemon.
    let forbid_policy = OrgPolicy {
        sandbox_external_forbid: true,
        ..Default::default()
    };
    let _: PolicyStatusView = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: forbid_policy,
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let ext_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "fast-flow".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert!(
        refused_by(&ext_err, "policy_sandbox_external"),
        "{ext_err:?}"
    );
}

#[tokio::test]
async fn run_snapshots_blob_gc_and_backup_integrity_check() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);

    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());

    // 1. Multi-step run emits > 16 events -> triggers `run_snapshots` write & incremental replay.
    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "multi-step".into(),
            request: Some("snapshot test".into()),
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert_eq!(run.status, RunStatus::Finished);

    let events = disp.engine().events_for_run(&run.id).unwrap();
    assert!(
        events.len() >= 16,
        "multi-step workflow should emit at least 16 events, got {}",
        events.len()
    );
    let snap = disp
        .engine()
        .store_arc()
        .load_run_snapshot(&run.id)
        .unwrap()
        .expect("run_snapshots row must be persisted");
    let full_replay = events.iter().fold(RunState::default(), fold);
    assert_eq!(snap.last_seq, full_replay.last_seq);
    assert_eq!(snap.status, full_replay.status);
    assert_eq!(snap.receipt, full_replay.receipt);

    // 2. Unreferenced blob reclamation in `daemon.gc` (dry-run == live; referenced blobs kept).
    let blobs = yunta_store::blobs::LocalBlobStore::open(data.join("objects")).unwrap();
    let orphan_digest = blobs.put(b"orphan-blob-payload-for-gc", 1024).unwrap();
    assert!(blobs.get(&orphan_digest).is_ok());
    // Backdate mtime past the 60s unconditional in-flight grace window so `gc` reclaims it.
    blobs
        .set_modified_time(
            &orphan_digest,
            std::time::SystemTime::now() - std::time::Duration::from_secs(120),
        )
        .unwrap();

    let dry_report = disp.engine().gc(true).unwrap();
    assert!(
        dry_report.removed_blobs.contains(&orphan_digest),
        "gc --dry-run must report unreferenced blob"
    );
    assert!(
        blobs.get(&orphan_digest).is_ok(),
        "gc --dry-run must not delete blobs"
    );

    let live_report = disp.engine().gc(false).unwrap();
    assert_eq!(live_report.removed_blobs, dry_report.removed_blobs);
    assert!(
        blobs.get(&orphan_digest).is_err(),
        "gc must remove unreferenced blob"
    );
    // Referenced receipt blob must still exist!
    let receipt_digest = run.receipt.expect("receipt digest");
    assert!(
        blobs.get(&receipt_digest).is_ok(),
        "gc must preserve blobs referenced by object_refs"
    );

    // 3. Backup integrity passes; corrupted DB fails `verify_sqlite_database_file`.
    let backup_dir = tmp.path().join("backup");
    disp.engine().backup(&backup_dir).unwrap();
    let backed_up_db = backup_dir.join("yunta.db");
    assert!(backed_up_db.is_file());
    verify_sqlite_database_file(&backed_up_db).expect("backup DB must pass integrity_check");

    let corrupt_db = tmp.path().join("corrupt.db");
    std::fs::write(&corrupt_db, b"not a valid sqlite database file at all").unwrap();
    assert!(
        verify_sqlite_database_file(&corrupt_db).is_err(),
        "corrupted database must fail integrity_check"
    );
}

#[derive(Clone)]
struct OidcDoubleState {
    issuer: String,
    jwks: Vec<JwkKey>,
    issued_jwt: String,
    expected_code: String,
    expected_challenge: Arc<Mutex<Option<String>>>,
    device_polls: Arc<AtomicUsize>,
}

fn extract_rsa_n_e_from_pkcs1_der(der: &[u8]) -> (Vec<u8>, Vec<u8>) {
    fn read_tlv(input: &[u8], expected_tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(input[0], expected_tag);
        let first_len = input[1];
        let (len, hdr) = if first_len & 0x80 == 0 {
            (usize::from(first_len), 2usize)
        } else {
            let num_bytes = usize::from(first_len & 0x7f);
            let mut l = 0usize;
            for &b in &input[2..2 + num_bytes] {
                l = (l << 8) | usize::from(b);
            }
            (l, 2 + num_bytes)
        };
        (&input[hdr..hdr + len], &input[hdr + len..])
    }
    let (seq_body, _) = read_tlv(der, 0x30);
    let (n_raw, rest) = read_tlv(seq_body, 0x02);
    let (e_raw, _) = read_tlv(rest, 0x02);
    let strip = |b: &[u8]| b.strip_prefix(&[0u8]).unwrap_or(b).to_vec();
    (strip(n_raw), strip(e_raw))
}

fn sign_jwt_raw(header: &Value, claims: &Value, sign_fn: impl FnOnce(&[u8]) -> Vec<u8>) -> String {
    let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
    let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
    let input = format!("{h_b64}.{p_b64}");
    let sig = sign_fn(input.as_bytes());
    let s_b64 = URL_SAFE_NO_PAD.encode(sig);
    format!("{input}.{s_b64}")
}

#[tokio::test]
async fn oidc_jwks_verification_rs256_es256_eddsa_and_real_pkce_device_login() {
    let rng = SystemRandom::new();

    // Generate real RSA-2048 (RS256), ECDSA P-256 (ES256), and Ed25519 (EdDSA) key pairs.
    let rsa_kp = RsaKeyPair::generate(RsaKeySize::Rsa2048).unwrap();
    let (rsa_n, rsa_e) = extract_rsa_n_e_from_pkcs1_der(rsa_kp.public_key().as_ref());
    let rsa_jwk: JwkKey = serde_json::from_value(json!({
        "kty": "RSA",
        "kid": "rsa-1",
        "use": "sig",
        "alg": "RS256",
        "n": URL_SAFE_NO_PAD.encode(&rsa_n),
        "e": URL_SAFE_NO_PAD.encode(&rsa_e),
    }))
    .unwrap();

    let ec_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let ec_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, ec_pkcs8.as_ref()).unwrap();
    let ec_pub = ec_kp.public_key().as_ref();
    assert_eq!(ec_pub.len(), 65);
    let ec_jwk: JwkKey = serde_json::from_value(json!({
        "kty": "EC",
        "kid": "ec-1",
        "use": "sig",
        "alg": "ES256",
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(&ec_pub[1..33]),
        "y": URL_SAFE_NO_PAD.encode(&ec_pub[33..65]),
    }))
    .unwrap();

    let ed_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let ed_kp = Ed25519KeyPair::from_pkcs8(ed_pkcs8.as_ref()).unwrap();
    let ed_jwk: JwkKey = serde_json::from_value(json!({
        "kty": "OKP",
        "kid": "ed-1",
        "use": "sig",
        "alg": "EdDSA",
        "crv": "Ed25519",
        "x": URL_SAFE_NO_PAD.encode(ed_kp.public_key().as_ref()),
    }))
    .unwrap();

    let jwks = vec![rsa_jwk, ec_jwk, ed_jwk];
    let now = now_ms();
    let exp_secs = now / 1_000 + 3_600;

    let (issuer, idp_handle) = {
        let bound = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bound_addr = bound.local_addr().unwrap();
        let bound_iss = format!("http://{bound_addr}");
        let bound_claims = json!({
            "iss": bound_iss,
            "aud": "yunta-prod",
            "sub": "alice@acme.dev",
            "exp": exp_secs,
            "groups": ["eng-runners", "eng-approvers"],
        });
        let bound_jwt = sign_jwt_raw(
            &json!({ "alg": "RS256", "typ": "JWT", "kid": "rsa-1" }),
            &bound_claims,
            |input| {
                let mut sig = vec![0u8; rsa_kp.public_modulus_len()];
                rsa_kp
                    .sign(&RSA_PKCS1_SHA256, &rng, input, &mut sig)
                    .unwrap();
                sig
            },
        );
        let state = OidcDoubleState {
            issuer: bound_iss.clone(),
            jwks: jwks.clone(),
            issued_jwt: bound_jwt,
            expected_code: "auth-code-42".into(),
            expected_challenge: Arc::new(Mutex::new(None)),
            device_polls: Arc::new(AtomicUsize::new(0)),
        };
        let app = build_idp_router(state);
        let h = tokio::spawn(async move {
            // best-effort: serve OIDC double until aborted.
            let _ = axum::serve(bound, app).await;
        });
        (bound_iss, h)
    };

    let mut cfg = OidcConfig::new(&issuer, "yunta-prod");
    cfg.client_id = Some("yunta-cli".into());
    cfg.role_map.insert("eng-runners".into(), Role::Runner);
    cfg.role_map.insert("eng-approvers".into(), Role::Approver);
    cfg.role_map.insert("eng-admins".into(), Role::Admin);

    let verifier =
        Arc::new(OidcVerifier::new(cfg, &yunta_sandbox::ca_bundle::CaBundle::default()).unwrap());

    // 1. Verify RS256, ES256, and EdDSA via live discovery + JWKS fetch!
    let claims_ok = json!({
        "iss": issuer,
        "aud": "yunta-prod",
        "sub": "carol@acme.dev",
        "exp": exp_secs,
        "groups": ["eng-runners", "eng-admins"],
    });
    let rs256_jwt = sign_jwt_raw(
        &json!({ "alg": "RS256", "kid": "rsa-1" }),
        &claims_ok,
        |input| {
            let mut sig = vec![0u8; rsa_kp.public_modulus_len()];
            rsa_kp
                .sign(&RSA_PKCS1_SHA256, &rng, input, &mut sig)
                .unwrap();
            sig
        },
    );
    let es256_jwt = sign_jwt_raw(
        &json!({ "alg": "ES256", "kid": "ec-1" }),
        &claims_ok,
        |input| ec_kp.sign(&rng, input).unwrap().as_ref().to_vec(),
    );
    let eddsa_jwt = sign_jwt_raw(
        &json!({ "alg": "EdDSA", "kid": "ed-1" }),
        &claims_ok,
        |input| ed_kp.sign(input).as_ref().to_vec(),
    );

    for (label, tok) in [
        ("RS256", &rs256_jwt),
        ("ES256", &es256_jwt),
        ("EdDSA", &eddsa_jwt),
    ] {
        let ctx = verifier
            .verify_bearer(tok, now)
            .await
            .unwrap_or_else(|e| panic!("{label} JWT should verify: {e}"));
        assert_eq!(ctx.actor_id, "carol@acme.dev");
        assert_eq!(
            ctx.role,
            Role::Admin,
            "{label} should map highest group role"
        );
        assert!(ctx.remote);
    }

    // 2. Reject alg: none, HS256, wrong aud, wrong iss, expired exp, tampered signature.
    let alg_none = sign_jwt_raw(&json!({ "alg": "none" }), &claims_ok, |_| Vec::new());
    assert_eq!(
        verifier
            .verify_bearer(&alg_none, now)
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("unsupported_jwt_alg")
    );
    let alg_hs = sign_jwt_raw(&json!({ "alg": "HS256" }), &claims_ok, |_| b"hmac".to_vec());
    assert_eq!(
        verifier
            .verify_bearer(&alg_hs, now)
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("unsupported_jwt_alg")
    );
    let bad_aud = sign_jwt_raw(
        &json!({ "alg": "EdDSA", "kid": "ed-1" }),
        &json!({ "iss": issuer, "aud": "wrong-aud", "sub": "u", "exp": exp_secs }),
        |input| ed_kp.sign(input).as_ref().to_vec(),
    );
    assert_eq!(
        verifier
            .verify_bearer(&bad_aud, now)
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("invalid_audience")
    );
    let expired = sign_jwt_raw(
        &json!({ "alg": "EdDSA", "kid": "ed-1" }),
        &json!({ "iss": issuer, "aud": "yunta-prod", "sub": "u", "exp": now / 1_000 - 120 }),
        |input| ed_kp.sign(input).as_ref().to_vec(),
    );
    assert_eq!(
        verifier
            .verify_bearer(&expired, now)
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("token_expired")
    );

    // 3. Attach OidcVerifier to a real RemoteServer and run BOTH PKCE & Device login end-to-end!
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);
    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    disp.set_oidc_verifier(Arc::clone(&verifier));

    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    let server_url = format!("http://{}", remote.local_addr());

    // PKCE Authorization Code Flow (auto-discovering issuer & client_id from `/.well-known/yunta-oidc`).
    let mut pkce_opts = OidcLoginOptions::new(&server_url);
    pkce_opts.callback_timeout = Duration::from_secs(10);
    let pkce_res = run_oidc_login(
        pkce_opts,
        |auth_url| {
            let target = auth_url.to_string();
            tokio::spawn(async move {
                let c = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::limited(5))
                    .no_proxy()
                    .build()
                    .unwrap();
                // best-effort: simulate user browser completing redirect to loopback callback.
                let _ = c.get(target).send().await;
            });
        },
        |_| panic!("PKCE flow must not emit device prompt"),
    )
    .await
    .expect("PKCE login must succeed");
    assert_eq!(pkce_res.issuer, issuer);
    assert_eq!(pkce_res.client_id, "yunta-cli");

    // Persist credential (`0600` on Unix) and reload it.
    let creds_file = tmp.path().join("creds/credentials.json");
    save_credential(
        &creds_file,
        &server_url,
        StoredCredential {
            token: pkce_res.token.clone(),
            issuer: pkce_res.issuer.clone(),
            client_id: pkce_res.client_id.clone(),
            expires_at_ms: pkce_res.expires_at_ms,
            updated_at_ms: now,
        },
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&creds_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credentials.json must have 0600 permissions");
    }
    let loaded = load_credential(&creds_file, &server_url, now).expect("reload stored cred");
    assert_eq!(loaded.token, pkce_res.token);

    // Authenticate real HttpClient RPC calls with the OIDC JWT!
    let http_client = HttpClient::connect(
        &server_url,
        &loaded.token,
        "yunta-test",
        "0.1.0",
        Surface::Cli,
    )
    .await
    .expect("HttpClient must authenticate with OIDC JWT");
    let runs_page: Page<RunView> = http_client
        .call("run.list", &json!({ "all": true }))
        .await
        .expect("OIDC authenticated run.list must succeed");
    assert!(runs_page.items.is_empty());

    // Device Code Flow (`--device`) also completes cleanly after `authorization_pending`!
    let mut dev_opts = OidcLoginOptions::new(&server_url);
    dev_opts.device_flow = true;
    dev_opts.callback_timeout = Duration::from_secs(10);
    let saw_prompt = Arc::new(AtomicUsize::new(0));
    let saw_prompt_cb = Arc::clone(&saw_prompt);
    let dev_res = run_oidc_login(
        dev_opts,
        |_| panic!("device flow must not emit PKCE URL"),
        move |prompt| {
            assert_eq!(prompt.user_code, "ABCD-EFGH");
            saw_prompt_cb.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await
    .expect("device flow login must succeed");
    assert_eq!(saw_prompt.load(Ordering::SeqCst), 1);
    assert_eq!(dev_res.token, pkce_res.token);

    remote.stop().await;
    idp_handle.abort();
}

fn build_idp_router(state: OidcDoubleState) -> Router {
    Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(|State(st): State<OidcDoubleState>| async move {
                Json(json!({
                    "issuer": st.issuer,
                    "jwks_uri": format!("{}/jwks.json", st.issuer),
                    "authorization_endpoint": format!("{}/authorize", st.issuer),
                    "token_endpoint": format!("{}/token", st.issuer),
                    "device_authorization_endpoint": format!("{}/device", st.issuer),
                }))
            }),
        )
        .route(
            "/jwks.json",
            get(|State(st): State<OidcDoubleState>| async move {
                Json(json!({ "keys": st.jwks }))
            }),
        )
        .route(
            "/authorize",
            get(
                |State(st): State<OidcDoubleState>, Query(q): Query<BTreeMap<String, String>>| async move {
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
            "/device",
            post(|State(st): State<OidcDoubleState>| async move {
                Json(json!({
                    "device_code": "dev-code-77",
                    "user_code": "ABCD-EFGH",
                    "verification_uri": format!("{}/verify", st.issuer),
                    "expires_in": 60,
                    "interval": 0,
                }))
            }),
        )
        .route(
            "/token",
            post(|State(st): State<OidcDoubleState>, body: String| async move {
                let mut params = BTreeMap::new();
                for pair in body.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        params.insert(k.to_string(), v.to_string());
                    }
                }
                let grant = params.get("grant_type").map(String::as_str).unwrap_or("");
                if grant == "authorization_code" {
                    let verifier = params.get("code_verifier").cloned().unwrap_or_default();
                    let actual_ch = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                    let expected_ch = st.expected_challenge.lock().unwrap().clone();
                    if expected_ch.as_deref() != Some(actual_ch.as_str()) {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "invalid_grant", "error_description": "pkce mismatch" })),
                        )
                            .into_response();
                    }
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "access_token": st.issued_jwt,
                            "token_type": "Bearer",
                            "expires_in": 3600,
                        })),
                    )
                        .into_response();
                }
                let n = st.device_polls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "authorization_pending" })),
                    )
                        .into_response();
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "access_token": st.issued_jwt,
                        "token_type": "Bearer",
                        "expires_in": 3600,
                    })),
                )
                    .into_response()
            }),
        )
        .with_state(state)
}

#[tokio::test]
async fn background_http_webhook_delivery_hmac_retry_and_dead_letter() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);

    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();

    // Receiver A: fails attempt 1 with 500, verifies HMAC-SHA256 and returns 200 on attempt 2+.
    let secret_a = "webhook-secret-alpha".to_string();
    let attempts_a = Arc::new(AtomicUsize::new(0));
    let (tx_a, mut rx_a) = mpsc::unbounded_channel::<(String, bool)>();
    let app_a = Router::new().route(
        "/hook-a",
        post({
            let secret = secret_a.clone();
            let attempts = Arc::clone(&attempts_a);
            let tx = tx_a.clone();
            move |headers: HeaderMap, body: axum::body::Bytes| {
                let secret = secret.clone();
                let attempts = Arc::clone(&attempts);
                let tx = tx.clone();
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return StatusCode::INTERNAL_SERVER_ERROR;
                    }
                    let ts: i64 = headers
                        .get("x-yunta-timestamp")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let sig = headers
                        .get("x-yunta-signature")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let event_kind = headers
                        .get("x-yunta-event")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let expected = format!("sha256={}", sign_webhook_payload(&secret, ts, &body));
                    let _ = tx.send((event_kind, sig == expected));
                    StatusCode::OK
                }
            }
        }),
    );
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let srv_a = tokio::spawn(async move {
        let _ = axum::serve(listener_a, app_a).await;
    });

    // Receiver B: always returns 503 so retries exhaust and dead-letter.
    let attempts_b = Arc::new(AtomicUsize::new(0));
    let (tx_b, mut rx_b) = mpsc::unbounded_channel::<usize>();
    let app_b = Router::new().route(
        "/hook-b",
        post({
            let attempts = Arc::clone(&attempts_b);
            let tx = tx_b.clone();
            move || {
                let attempts = Arc::clone(&attempts);
                let tx = tx.clone();
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = tx.send(n);
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }),
    );
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let srv_b = tokio::spawn(async move {
        let _ = axum::serve(listener_b, app_b).await;
    });

    // Register both webhooks.
    let _: WebhookEntry = rpc_ok(
        &disp,
        &admin,
        "webhook.set",
        json!(WebhookSetParams {
            name: "alpha".into(),
            url: format!("http://{addr_a}/hook-a"),
            secret: secret_a,
        }),
    )
    .await;
    let _: WebhookEntry = rpc_ok(
        &disp,
        &admin,
        "webhook.set",
        json!(WebhookSetParams {
            name: "beta".into(),
            url: format!("http://{addr_b}/hook-b"),
            secret: "webhook-secret-beta".into(),
        }),
    )
    .await;

    // Spawn real background webhook delivery worker with fast test backoff.
    let worker = disp
        .outbox()
        .spawn_delivery_worker(
            WebhookWorkerConfig {
                base_backoff: Duration::from_millis(20),
                poll_interval: Duration::from_millis(20),
                request_timeout: Duration::from_secs(5),
                max_attempts: 3,
                allow_private_ips: true,
            },
            &yunta_engine::trust::DaemonCaBundle::default(),
            disp.subscribe_shutdown(),
        )
        .unwrap();

    // Emit a single public event via `outbox.record` so exact attempt counts are deterministic.
    disp.outbox().record(
        "run_started",
        RunId::example(),
        json!({ "workflow": "fast-flow" }),
    );

    // Wait for Receiver A to accept on retry #2 with valid HMAC-SHA256!
    let (kind, hmac_ok) = tokio::time::timeout(Duration::from_secs(5), rx_a.recv())
        .await
        .expect("receiver A timed out")
        .expect("receiver A channel closed");
    assert_eq!(kind, "run_started");
    assert!(hmac_ok, "X-Yunta-Signature HMAC-SHA256 must verify");
    assert_eq!(
        attempts_a.load(Ordering::SeqCst),
        2,
        "receiver A should succeed on retry attempt 2 after initial 500"
    );

    // Wait for Receiver B to exhaust all 3 attempts and dead-letter.
    let mut b_count = 0usize;
    while b_count < 3 {
        b_count = tokio::time::timeout(Duration::from_secs(5), rx_b.recv())
            .await
            .expect("receiver B timed out")
            .expect("receiver B channel closed");
    }
    // Wait until SQLite records the dead-letter counter (polled via channel/status without sleep).
    let mut failed_seen = 0u64;
    for _ in 0..200 {
        failed_seen = disp.outbox().total_failed_deliveries();
        if failed_seen >= 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        failed_seen, 1,
        "dead-lettered delivery must increment failed_deliveries"
    );

    // Verify surfaced in both `daemon.status` and `GET /healthz`!
    let status: DaemonStatusView = rpc_ok(&disp, &admin, "daemon.status", json!({})).await;
    assert_eq!(status.failed_deliveries, 1);

    let healthz: Value = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{}/healthz", remote.local_addr()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(healthz["failed_webhooks"], json!(1));

    disp.request_shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(2), worker).await;
    remote.stop().await;
    srv_a.abort();
    srv_b.abort();
}

#[tokio::test]
async fn cron_scheduler_yaml_catchup_and_overlap_queue_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);

    // Declarative `.yunta/schedules.yaml` loaded automatically on startup!
    std::fs::write(
        project.join(".yunta/schedules.yaml"),
        r#"schedules:
  - name: hourly-catchup
    workflow: fast-flow
    cron: "0 * * * *"
    overlap: allow
    catchup: once
  - name: queued-gate
    workflow: gate-flow
    cron: "*/5 * * * *"
    overlap: queue
    catchup: skip
"#,
    )
    .unwrap();

    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());

    // 1. Verify `.yunta/schedules.yaml` entries were loaded into SQLite.
    let listed: Page<ScheduleEntry> = rpc_ok(&disp, &admin, "schedule.list", json!({})).await;
    let names: BTreeSet<String> = listed.items.iter().map(|s| s.name.clone()).collect();
    assert!(names.contains("hourly-catchup"));
    assert!(names.contains("queued-gate"));

    // 2. Verify invalid cron expressions are rejected eagerly.
    let bad_cron = rpc_err(
        &disp,
        &admin,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "broken".into(),
            workflow: "fast-flow".into(),
            cron: "99 * * * *".into(),
            overlap: ScheduleOverlap::Skip,
            catchup: ScheduleCatchup::Skip,
            project: None,
        }),
    )
    .await;
    assert_eq!(bad_cron.rule.as_deref(), Some("invalid_cron"));

    // 3. `catchup: once`: fire at 10:00 UTC, then jump to 13:31 UTC (missed 11:00, 12:00, 13:00;
    //    minute 31 does not match `*/5` so only `hourly-catchup` is due).
    //    `tick_schedules_at` must fire strictly ONCE (for 13:00), not 3 times!
    let t_10_00 = 1_776_247_200_000i64; // 2026-04-15T10:00:00Z
    let first: ScheduleFireResult = rpc_ok(
        &disp,
        &admin,
        "schedule.fire",
        json!(ScheduleFireParams {
            name: "hourly-catchup".into(),
            fire_at_ms: Some(t_10_00),
            project: None,
        }),
    )
    .await;
    assert!(first.fired);

    let t_13_31 = t_10_00 + 3 * 3_600_000 + 31 * 60_000;
    let started_catchup = disp.tick_schedules_at(t_13_31).await;
    assert_eq!(
        started_catchup, 1,
        "catchup: once after 3 missed hourly slots must fire strictly once"
    );
    // Calling tick again at 13:32 must NOT fire again.
    assert_eq!(disp.tick_schedules_at(t_13_31 + 60_000).await, 0);

    // 4. `overlap: queue`: first firing starts a Waiting gated run; second firing queues
    //    instead of starting concurrently; once the first run resolves, next tick drains the queue!
    let slot1 = 1_776_247_500_000i64; // 10:05 UTC
    let slot2 = slot1 + 300_000; // 10:10 UTC
    let q1 = disp
        .fire_schedule_slot("queued-gate", slot1, Actor::engine(), false)
        .await
        .unwrap();
    assert!(q1.fired);
    let run1_id = q1.run_id.expect("first queued-gate run id");
    until("the first run waiting at its gate", || {
        disp.engine().get_run(&run1_id).unwrap().status == RunStatus::Waiting
    })
    .await;

    let q2 = disp
        .fire_schedule_slot("queued-gate", slot2, Actor::engine(), false)
        .await
        .unwrap();
    assert!(!q2.fired);
    assert_eq!(q2.skipped_reason.as_deref(), Some("overlap_queued"));
    assert_eq!(disp.schedules().list_queued_slots().unwrap().len(), 1);

    // While run1 is still Waiting, ticking does NOT drain the queue.
    let runs_before = disp.engine().list_runs().unwrap().len();
    assert_eq!(disp.tick_schedules_at(slot2 + 120_000).await, 0);
    assert_eq!(disp.engine().list_runs().unwrap().len(), runs_before);

    // Resolve run1's gate -> run1 finishes -> next tick drains the queued slot and starts run2!
    let run1 = disp.engine().get_run(&run1_id).unwrap();
    let dec1 = run1.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let _: DecisionResolveResult = rpc_ok(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run1_id,
            decision_id: dec1,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            delegated_actor: None,
            expected_revision: None,
        }),
    )
    .await;

    let drained = disp.tick_schedules_at(slot2 + 180_000).await;
    assert_eq!(
        drained, 1,
        "queued overlap slot must launch once prior run finishes"
    );
    assert!(
        disp.schedules().list_queued_slots().unwrap().is_empty(),
        "schedule_queue must be empty after drain"
    );
    assert_eq!(disp.engine().list_runs().unwrap().len(), runs_before + 1);
}

#[tokio::test]
async fn policy_signature_gc_roots_redaction_egress_and_restore_security_contract() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use yunta_domain::event::{
        CriterionJudgment, CriterionPhase, CriterionVerdict, Event, EventBody,
    };
    use yunta_domain::id::{NodePath, RunnerName, StepId};
    use yunta_domain::policy::{verify_policy_bundle, PolicyVerifyError};
    use yunta_protocol::methods::{
        DiagnoseBundle, DiagnoseParams, MergeQueueEnqueueParams, MergeQueueEvictParams,
        RunResumeParams,
    };
    use yunta_sandbox::confinement::ProxyEndpoint;
    use yunta_sandbox::proxy::{EgressProxy, ProxyConfig};
    use yunta_server::outbox::verify_webhook_signature;
    use yunta_store::traits::EventStore;

    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[("agent-flow.yaml", AGENT_WORKFLOW)]);
    // Configure two runners (one permitted, one disallowed) plus a loud command producing output.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"commands:
  build: "echo delivered-proof-output"
runners:
  allowed-r:
    provider: claude
    model: claude-sonnet-4-6
  denied-r:
    provider: codex
    model: gpt-5.3-codex
"#,
    )
    .unwrap();
    for args in [
        &["add", ".yunta/config.yaml"][..],
        &["commit", "-m", "add runners"][..],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let (disp, forge) = open_dispatcher_with_forge(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());

    // 1. Tampered policy signature must be rejected BEFORE expiry checks, even when
    //    `issued_at_ms == expires_at_ms == i64::MAX`.
    let pol = OrgPolicy {
        providers_allow: vec!["claude".into()],
        redaction_patterns: vec!["SECRET-[0-9]+".into()],
        per_day: SpendLimit {
            cost: Usd::from_dollars(0.05),
            tokens: None,
        },
        ..OrgPolicy::default()
    };
    let saved_pol: PolicyStatusView = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: pol,
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let mut forged = saved_pol.bundle.expect("signed bundle");
    forged.issued_at_ms = i64::MAX;
    forged.expires_at_ms = i64::MAX;
    forged.signature_hex = "00".repeat(64);
    let pub_key = disp.policy().keypair().public_key_bytes();
    assert_eq!(
        verify_policy_bundle(&forged, &pub_key, forged.issued_at_ms),
        Err(PolicyVerifyError::InvalidSignature),
        "expired/forged bundle must fail signature verification before expiry check"
    );

    // 2. Verify `run.start` on a command-only workflow is not blocked by an unrelated disallowed
    //    runner in config.yaml, and `daemon.gc` preserves receipt + judgment output blobs so
    //    `run.verify` stays green.
    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "fast-flow".into(),
            request: Some("gc root check".into()),
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert_eq!(run.status, RunStatus::Finished);

    // Attach a criterion output blob onto an open gated run, run GC, and assert the blob survives.
    let gated: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "gate-flow".into(),
            request: Some("gated blob root check".into()),
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    let blobs = yunta_store::blobs::LocalBlobStore::open(data.join("objects")).unwrap();
    let crit_out = blobs.put(b"criterion-judgment-output", 1024).unwrap();
    let last_seq = disp
        .engine()
        .events_for_run(&gated.id)
        .unwrap()
        .last()
        .unwrap()
        .seq;
    disp.engine()
        .store_arc()
        .append(&Event {
            run: gated.id.clone(),
            seq: last_seq.next(),
            at: Timestamp::from_millis(now_ms()),
            actor: Actor::engine(),
            body: EventBody::CriteriaJudged {
                step: StepId::example(),
                node: NodePath::parse("step-one").unwrap(),
                task: None,
                results: vec![CriterionJudgment {
                    name: "criterion output rooted".into(),
                    verdict: CriterionVerdict::Green,
                    output: Some(crit_out.clone()),
                    duration_ms: 12,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: false,
                }],
            },
        })
        .unwrap();

    // Stop the gated run so GC runs with zero active Running runs, then verify blobs survive.
    let _: RunView = rpc_ok(&disp, &admin, "run.stop", json!({ "run_id": gated.id })).await;
    let _gc = disp.engine().gc(false).unwrap();
    assert!(
        blobs.get(&crit_out).is_ok(),
        "daemon.gc must preserve CriteriaJudged output blobs rooted in object_refs"
    );
    let verified = disp.engine().verify_run(&run.id).unwrap();
    assert!(
        verified.ok,
        "run.verify must remain ok after daemon.gc: {:?}",
        verified.reasons
    );

    // 3. `run.resume` enforces `providers_allow` on `runner_override`, for a run whose step failed
    //    and is there to take, and `project_limit`.
    disp.engine()
        .set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AlwaysQuotaExhausted,
            TestProviderTrace::new(),
        ));
    let failed: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!({ "workflow": "agent-flow" }),
    )
    .await;
    let denied_resume = rpc_err(
        &disp,
        &admin,
        "run.resume",
        json!(RunResumeParams {
            run_id: failed.id,
            runner_override: Some(RunnerName::parse("denied-r").unwrap()),
            model: None,
            grant: None,
            delegated_actor: None,
        }),
    )
    .await;
    assert_eq!(denied_resume.code, ErrorCode::Refused);
    assert_eq!(
        denied_resume.rule.as_deref(),
        Some("policy_provider_denied")
    );

    disp.policy()
        .record_spend("default", &used(0.10, 40_000), now_ms())
        .unwrap();
    let spend_resume = rpc_err(
        &disp,
        &admin,
        "run.resume",
        json!(RunResumeParams {
            run_id: gated.id.clone(),
            runner_override: None,
            model: None,
            grant: None,
            delegated_actor: None,
        }),
    )
    .await;
    assert_eq!(spend_resume.code, ErrorCode::Refused);
    assert_eq!(spend_resume.rule.as_deref(), Some("project_limit"));

    // 4. Webhook delivery redacts `policy.redaction_patterns` AND persisted webhook secrets,
    //    and merge-queue public events atomically enqueue outbox deliveries.
    let wh_secret = "whsec-persisted-999".to_string();
    let (tx_body, mut rx_body) = mpsc::unbounded_channel::<(String, bool)>();
    let wh_app = Router::new().route(
        "/redact-hook",
        post({
            let sec = wh_secret.clone();
            let tx = tx_body.clone();
            move |headers: HeaderMap, body: axum::body::Bytes| {
                let sec = sec.clone();
                let tx = tx.clone();
                async move {
                    let ts: i64 = headers
                        .get("x-yunta-timestamp")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let sig = headers
                        .get("x-yunta-signature")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let ok = verify_webhook_signature(&sec, ts, &body, sig);
                    let _ = tx.send((String::from_utf8_lossy(&body).to_string(), ok));
                    StatusCode::OK
                }
            }
        }),
    );
    let wh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    let wh_srv = tokio::spawn(async move {
        let _ = axum::serve(wh_listener, wh_app).await;
    });
    let _: WebhookEntry = rpc_ok(
        &disp,
        &admin,
        "webhook.set",
        json!(WebhookSetParams {
            name: "redact-wh".into(),
            url: format!("http://{wh_addr}/redact-hook"),
            secret: wh_secret.clone(),
        }),
    )
    .await;
    let worker = disp
        .outbox()
        .spawn_delivery_worker(
            WebhookWorkerConfig {
                base_backoff: Duration::from_millis(20),
                poll_interval: Duration::from_millis(20),
                request_timeout: Duration::from_secs(5),
                max_attempts: 2,
                allow_private_ips: true,
            },
            &yunta_engine::trust::DaemonCaBundle::default(),
            disp.subscribe_shutdown(),
        )
        .unwrap();
    disp.outbox().record(
        "run_started",
        run.id.clone(),
        json!({ "note": format!("leaked SECRET-4242 and {wh_secret}") }),
    );
    let (delivered_body, sig_ok) = tokio::time::timeout(Duration::from_secs(5), rx_body.recv())
        .await
        .expect("redacted webhook timed out")
        .expect("webhook channel closed");
    assert!(
        sig_ok,
        "HMAC signature must verify over redacted webhook body"
    );
    assert!(delivered_body.contains("[REDACTED]"));
    assert!(!delivered_body.contains("SECRET-4242"));
    assert!(!delivered_body.contains(&wh_secret));

    // Merge-queue eviction publishes a public event AND enqueues an outbox delivery atomically.
    forge.seed_pull_request(yunta_forge::port::PullRequestRecord {
        number: 77,
        url: "https://example.invalid/org/repo/pull/77".into(),
        head_branch: "yunta/run-77".into(),
        base_branch: "main".into(),
        head_sha: "abc1234".into(),
        title: "Merge queue outbox test PR".into(),
        body: "seed".into(),
        state: yunta_forge::port::PullRequestState::Open,
        draft: false,
        approved_head_sha: None,
        approved_by: None,
        is_fork: false,
        merge_commit_sha: None,
    });
    let enq: Value = rpc_ok(
        &disp,
        &admin,
        "merge_queue.enqueue",
        json!(MergeQueueEnqueueParams {
            project_id: None,
            run_id: run.id.clone(),
            pr_number: 77,
            branch_name: "yunta/run-77".into(),
            target_branch: "main".into(),
            pr_head_sha: "abc1234".into(),
        }),
    )
    .await;
    let mq_item_id = enq["item_id"].as_str().unwrap().to_string();
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "merge_queue.evict",
        json!(MergeQueueEvictParams {
            item_id: mq_item_id,
            reason: "rebase conflict".into(),
        }),
    )
    .await;
    let (mq_body, mq_sig_ok) = tokio::time::timeout(Duration::from_secs(5), rx_body.recv())
        .await
        .expect("merge-queue webhook timed out")
        .expect("webhook channel closed");
    assert!(mq_sig_ok);
    assert!(mq_body.contains("rebase conflict"));

    disp.request_shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(2), worker).await;
    wh_srv.abort();

    // 5. Backup includes `signing.key` (`0600`), DB/blobs have `0600`, and `verify_sqlite_database_file`
    //    rejects both 0-byte files and empty SQLite files missing Yunta tables.
    let backup_dir = tmp.path().join("backup-with-key");
    disp.engine().backup(&backup_dir).unwrap();
    assert!(
        backup_dir.join("signing.key").is_file(),
        "backup must include signing.key when present"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let db_mode = std::fs::metadata(data.join("yunta.db"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600, "live SQLite DB must be mode 0600");
        let key_mode = std::fs::metadata(backup_dir.join("signing.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600, "backed-up signing.key must be mode 0600");
    }
    let zero_db = tmp.path().join("empty-zero.db");
    std::fs::write(&zero_db, b"").unwrap();
    assert!(
        verify_sqlite_database_file(&zero_db).is_err(),
        "0-byte file must fail verify_sqlite_database_file"
    );

    // 6. EgressProxy strips trailing DNS dots on `denied_hosts` under `allow_open_public: true`.
    let proxy = EgressProxy::bind_tcp(ProxyConfig {
        token: "proxy-test-tok".into(),
        allow_open_public: true,
        denied_hosts: BTreeSet::from(["blocked.example.com".to_string()]),
        ..ProxyConfig::default()
    })
    .await
    .unwrap();
    let proxy_port = match proxy.endpoint() {
        ProxyEndpoint::LoopbackTcp { port, .. } => *port,
        ProxyEndpoint::UnixSocket { .. } => panic!("expected loopback TCP proxy endpoint"),
    };
    let auth_b64 = base64::engine::general_purpose::STANDARD.encode("yunta:proxy-test-tok");
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .unwrap();
    stream
        .write_all(
            format!(
                "CONNECT blocked.example.com.:443 HTTP/1.1\r\nHost: blocked.example.com.:443\r\nProxy-Authorization: Basic {auth_b64}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut resp_buf = vec![0u8; 512];
    let n = stream.read(&mut resp_buf).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
    assert!(
        resp_str.contains("403"),
        "trailing-dot denied host must be rejected with 403, got: {resp_str}"
    );
    proxy.close().await;

    // 7. Reopen Dispatcher: persisted webhook secret is automatically re-registered into redactor.
    drop(disp);
    let disp_reloaded = open_dispatcher(&project, &person, &data, &sock, "alice");
    disp_reloaded.append_log(&format!("diagnostic saw {wh_secret}"));
    let diag: DiagnoseBundle = rpc_ok(
        &disp_reloaded,
        &admin,
        "daemon.diagnose",
        json!(DiagnoseParams { run_id: None }),
    )
    .await;
    assert!(
        diag.daemon_log_tail
            .iter()
            .all(|line| !line.contains(&wh_secret)),
        "reopened dispatcher must still redact persisted webhook secrets"
    );

    // 8. Tampering `policy_state` with `issued_at_ms = expires_at_ms = i64::MAX` & invalid signature
    //    must make Dispatcher::new fail closed with `policy_bundle_invalid`!
    {
        let forged_json = serde_json::to_string(&forged).unwrap();
        disp_reloaded
            .engine()
            .store_arc()
            .save_policy_bundle_json(&forged_json, now_ms())
            .unwrap();
    }
    drop(disp_reloaded);
    let engine_tampered = Arc::new(
        Engine::open(
            project.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(now_ms())),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let reload_err = match Dispatcher::new(engine_tampered, sock.clone(), "alice".into()) {
        Ok(_) => panic!("Dispatcher::new must fail closed on tampered policy_state signature"),
        Err(err) => err,
    };
    assert_eq!(reload_err.code, ErrorCode::Refused);
    assert_eq!(reload_err.rule.as_deref(), Some("policy_bundle_invalid"));
}

#[tokio::test]
async fn oidc_pkce_scheme_favicon_remote_cron_and_restart_resume_contract() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use yunta_domain::event::{ActorKind, EventBody};
    use yunta_domain::policy::ExecutionMode;
    use yunta_store::traits::EventStore;

    // 1. Hostile OIDC discovery advertising `file://` authorization_endpoint is rejected before
    //    opening any browser URL.
    let bad_idp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_idp_addr = bad_idp_listener.local_addr().unwrap();
    let bad_issuer = format!("http://{bad_idp_addr}");
    let bad_issuer_clone = bad_issuer.clone();
    let bad_idp_app = Router::new().route(
        "/.well-known/openid-configuration",
        get(move || {
            let iss = bad_issuer_clone.clone();
            async move {
                Json(json!({
                    "issuer": iss,
                    "authorization_endpoint": "file:///etc/passwd",
                    "token_endpoint": format!("{iss}/token"),
                }))
            }
        }),
    );
    let bad_idp_srv = tokio::spawn(async move {
        let _ = axum::serve(bad_idp_listener, bad_idp_app).await;
    });

    let mut bad_opts = OidcLoginOptions::new("http://127.0.0.1:9999");
    bad_opts.issuer = Some(bad_issuer);
    bad_opts.client_id = Some("yunta-cli".into());
    bad_opts.callback_timeout = Duration::from_secs(5);
    let browser_called = Arc::new(AtomicUsize::new(0));
    let bc = Arc::clone(&browser_called);
    let bad_err = run_oidc_login(
        bad_opts,
        move |_| {
            bc.fetch_add(1, Ordering::SeqCst);
        },
        |_| {},
    )
    .await
    .expect_err("file:// authorization_endpoint must be rejected");
    assert_eq!(bad_err.rule.as_deref(), Some("oidc_invalid_url"));
    assert_eq!(browser_called.load(Ordering::SeqCst), 0);
    bad_idp_srv.abort();

    // 2. PKCE loopback callback ignores speculative empty TCP preconnects and `/favicon.ico` (404)
    //    before accepting `/callback?code=...&state=...`.
    let rng = SystemRandom::new();
    let ed_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let ed_kp = Ed25519KeyPair::from_pkcs8(ed_pkcs8.as_ref()).unwrap();
    let ed_jwk: JwkKey = serde_json::from_value(json!({
        "kty": "OKP",
        "kid": "ed-pkce",
        "use": "sig",
        "alg": "EdDSA",
        "crv": "Ed25519",
        "x": URL_SAFE_NO_PAD.encode(ed_kp.public_key().as_ref()),
    }))
    .unwrap();
    let idp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let idp_addr = idp_listener.local_addr().unwrap();
    let issuer = format!("http://{idp_addr}");
    let exp_secs = now_ms() / 1_000 + 3_600;
    let claims = json!({
        "iss": issuer,
        "aud": "yunta-cli",
        "sub": "carol@example.com",
        "exp": exp_secs,
    });
    let jwt = sign_jwt_raw(
        &json!({ "alg": "EdDSA", "typ": "JWT", "kid": "ed-pkce" }),
        &claims,
        |input| ed_kp.sign(input).as_ref().to_vec(),
    );
    let idp_state = OidcDoubleState {
        issuer: issuer.clone(),
        jwks: vec![ed_jwk],
        issued_jwt: jwt.clone(),
        expected_code: "favicon-ok-code".into(),
        expected_challenge: Arc::new(Mutex::new(None)),
        device_polls: Arc::new(AtomicUsize::new(0)),
    };
    let idp_srv = tokio::spawn(async move {
        let _ = axum::serve(idp_listener, build_idp_router(idp_state)).await;
    });

    let (auth_url_tx, auth_url_rx) = tokio::sync::oneshot::channel::<String>();
    let auth_url_tx = Arc::new(Mutex::new(Some(auth_url_tx)));
    let mut pkce_opts = OidcLoginOptions::new("http://127.0.0.1:9999");
    pkce_opts.issuer = Some(issuer.clone());
    pkce_opts.client_id = Some("yunta-cli".into());
    pkce_opts.callback_timeout = Duration::from_secs(10);
    let pkce_task = tokio::spawn(run_oidc_login(
        pkce_opts,
        move |url| {
            if let Some(tx) = auth_url_tx.lock().unwrap().take() {
                let _ = tx.send(url.to_string());
            }
        },
        |_| {},
    ));

    let auth_url = tokio::time::timeout(Duration::from_secs(5), auth_url_rx)
        .await
        .unwrap()
        .unwrap();
    let parsed_auth = url::Url::parse(&auth_url).unwrap();
    let redirect_uri = parsed_auth
        .query_pairs()
        .find_map(|(k, v)| (k == "redirect_uri").then(|| v.into_owned()))
        .expect("redirect_uri in auth_url");
    let parsed_redir = url::Url::parse(&redirect_uri).unwrap();
    let cb_port = parsed_redir.port().expect("loopback callback port");

    // Preconnect close + /favicon.ico 404 before real OAuth redirect.
    let preconnect = tokio::net::TcpStream::connect(("127.0.0.1", cb_port))
        .await
        .unwrap();
    drop(preconnect);

    let mut fav_stream = tokio::net::TcpStream::connect(("127.0.0.1", cb_port))
        .await
        .unwrap();
    fav_stream
        .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut fav_buf = Vec::new();
    let _ = fav_stream.read_to_end(&mut fav_buf).await;
    assert!(
        String::from_utf8_lossy(&fav_buf).contains("404"),
        "non-/callback path must return 404"
    );

    // Now follow the real /authorize redirect -> /callback -> /token exchange.
    let browser = reqwest::Client::builder().no_proxy().build().unwrap();
    let cb_resp = browser.get(&auth_url).send().await.unwrap();
    assert_eq!(cb_resp.status(), StatusCode::OK);
    let login_res = pkce_task.await.unwrap().expect("PKCE login must succeed");
    assert_eq!(login_res.token, jwt);
    idp_srv.abort();

    // 3. Background `tick_schedules_at` under `execution: remote_only` succeeds on remote servers
    //    and attributes runs to `ActorKind::Schedule`.
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);

    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());
    let remote = RemoteServer::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap(), disp.clone())
        .await
        .unwrap();
    assert!(disp.is_remote_mode());

    let remote_pol = OrgPolicy {
        execution: ExecutionMode::RemoteOnly,
        ..OrgPolicy::default()
    };
    let _: PolicyStatusView = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: remote_pol,
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let _: ScheduleEntry = rpc_ok(
        &disp,
        &admin,
        "schedule.set",
        json!(ScheduleSetParams {
            name: "remote-minutely".into(),
            workflow: "fast-flow".into(),
            cron: "* * * * *".into(),
            overlap: ScheduleOverlap::Allow,
            catchup: ScheduleCatchup::Skip,
            project: None,
        }),
    )
    .await;
    let slot_ms = 1_776_247_200_000i64;
    let started = disp.tick_schedules_at(slot_ms).await;
    assert_eq!(
        started, 1,
        "remote server cron tick must satisfy execution: remote_only"
    );
    let runs = disp.engine().list_runs().unwrap();
    assert_eq!(runs.len(), 1);
    let first_events = disp.engine().events_for_run(&runs[0].id).unwrap();
    assert_eq!(
        first_events[0].actor.kind,
        ActorKind::Schedule,
        "scheduled run must record ActorKind::Schedule"
    );
    until("the scheduled run ending", || {
        disp.engine()
            .get_run(&runs[0].id)
            .is_ok_and(|run| run.status.is_final())
    })
    .await;

    // 4. `daemon.restart` leaves interrupted `Running` runs intact (not `Stopped`), and
    //    reopening a fresh Dispatcher + `resume_interrupted_runs` drives them to `Finished`.
    let wf_src = std::fs::read_to_string(project.join(".yunta/workflows/fast-flow.yaml")).unwrap();
    let blobs = yunta_store::blobs::LocalBlobStore::open(data.join("objects")).unwrap();
    let wf_digest = blobs.put(wf_src.as_bytes(), 64 * 1024).unwrap();
    let interrupted_id = RunId::example();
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
    disp.engine()
        .store_arc()
        .append(&yunta_domain::event::Event {
            run: interrupted_id.clone(),
            seq: yunta_domain::id::Seq::FIRST,
            at: Timestamp::from_millis(now_ms()),
            actor: Actor::person("alice", Surface::Cli),
            body: EventBody::RunCreated {
                target: None,
                workflow: yunta_domain::id::WorkflowName::parse("fast-flow").unwrap(),
                workflow_digest: wf_digest,
                project: yunta_domain::id::ProjectId::example(),
                base_sha: head_sha,
                inputs: BTreeMap::new(),
                config: Box::new(disp.engine().load_config().run),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: None,
                ask_always: false,
                runner_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        })
        .unwrap();

    let _: AckResult = rpc_ok(&disp, &admin, "daemon.restart", json!({})).await;
    assert!(disp.is_shutting_down());
    assert_eq!(
        disp.engine().get_run(&interrupted_id).unwrap().status,
        RunStatus::Running,
        "daemon.restart must leave active runs Running so startup auto-resume picks them up"
    );
    remote.stop().await;
    drop(disp);

    let disp2 = open_dispatcher(&project, &person, &data, &sock, "alice");
    let resumed = disp2.resume_interrupted_runs().await;
    assert!(
        resumed.contains(&interrupted_id),
        "startup auto-resume must resume runs left Running across restart"
    );
    assert_eq!(
        disp2.engine().get_run(&interrupted_id).unwrap().status,
        RunStatus::Finished
    );
}

#[tokio::test]
async fn policy_run_limit_project_spend_isolation_and_oidc_issuer_tls_contract() {
    use yunta_domain::policy::{verify_policy_bundle, PolicyVerifyError};
    use yunta_protocol::methods::{RunGrantParams, RunResumeParams};

    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    let trailing_dot_wf = r#"version: 1
description: Trailing-dot denied host test
defaults:
  on_failure: { "*": ask }
nodes:
  probe:
    kind: command
    run: build
    network: [evil.example.com.]
"#;
    init_project_dir(&project, &[("trailing-dot.yaml", trailing_dot_wf)]);

    // The repo lets a run use more than the organization does, to attempt bypassing its limit.
    std::fs::write(
        project.join(".yunta/config.yaml"),
        r#"commands:
  build: "true"
limits:
  tokens_per_run: 90M
"#,
    )
    .unwrap();
    for args in [
        &["add", ".yunta/config.yaml"][..],
        &["commit", "-m", "a high token limit"][..],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());

    // 1. The organization's limit of a run must hold over a higher `tokens_per_run` and where the
    //    repo sets none, and reject a `run.grant` that would raise the run above it.
    let pol = OrgPolicy {
        per_run: limit(2.0, 50_000),
        network_ceiling: NetworkCeiling::Open,
        network_hosts_deny: vec!["evil.example.com".into()],
        per_day: SpendLimit {
            cost: None,
            tokens: Some(5_000),
        },
        ..OrgPolicy::default()
    };
    let _: PolicyStatusView = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!(PolicySaveParams {
            policy: pol.clone(),
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    assert_eq!(
        disp.engine().load_config().run.limits.run,
        limit(2.0, 50_000),
        "the organization's limit of a run must hold over the repo's"
    );

    // 2. Signed bundle with `issued_at_ms >= expires_at_ms` must be rejected by `verify_policy_bundle`.
    let inverted = disp.policy().keypair().sign_bundle(pol, 2_000, 1_000);
    assert!(matches!(
        verify_policy_bundle(&inverted, &disp.policy().keypair().public_key_bytes(), 500),
        Err(PolicyVerifyError::InvalidWindow { .. })
    ));

    // 3. Trailing-dot host in workflow `network:` must be denied at `run.start`.
    let host_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "trailing-dot".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert_eq!(host_err.code, ErrorCode::Refused);
    assert!(
        refused_by(&host_err, "policy_network_host_denied"),
        "{host_err:?}"
    );

    // 4. Project-scoped token (`proj-acme`) records its spend project durably in `run_starters`,
    //    enforces `run.grant` against the limit of a run, and isolates spend buckets per project.
    let acme = tmp.path().join("acme");
    init_project_dir(&acme, &[]);
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "project.add",
        json!({ "name": "proj-acme", "path": acme.display().to_string() }),
    )
    .await;
    let acme_auth = AuthContext::remote_principal(
        "acme-bot".to_string(),
        Role::Admin,
        Some("proj-acme".to_string()),
    );
    let acme_run: RunView = rpc_ok(
        &disp,
        &acme_auth,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "gate-flow".into(),
            request: Some("acme scoped run".into()),
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert_eq!(
        disp.engine()
            .store_arc()
            .get_run_project(acme_run.id.as_str())
            .unwrap()
            .as_deref(),
        Some("proj-acme"),
        "project-scoped run must persist its spend project in run_starters"
    );

    for (cap, amount, rule) in [
        (CapKind::Tokens, "10000", "policy_max_tokens_per_run"),
        (CapKind::Cost, "$0.01", "policy_max_cost_per_run"),
    ] {
        let grant_err = rpc_err(
            &disp,
            &acme_auth,
            "run.grant",
            json!(RunGrantParams {
                run_id: acme_run.id.clone(),
                cap,
                amount: amount.into(),
                node: None,
                delegated_actor: None,
            }),
        )
        .await;
        assert_eq!(grant_err.code, ErrorCode::Refused);
        assert_eq!(grant_err.rule.as_deref(), Some(rule));
    }

    let _: RunView = rpc_ok(
        &disp,
        &acme_auth,
        "run.stop",
        json!({ "run_id": acme_run.id }),
    )
    .await;

    // Go over the limit of a day on `proj-acme` alone.
    disp.policy()
        .record_spend("proj-acme", &used(0.10, 10_000), now_ms())
        .unwrap();
    let acme_start_err = rpc_err(
        &disp,
        &acme_auth,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "fast-flow".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert!(
        refused_by(&acme_start_err, "project_limit"),
        "{acme_start_err:?}"
    );

    let acme_resume_err = rpc_err(
        &disp,
        &acme_auth,
        "run.resume",
        json!(RunResumeParams {
            run_id: acme_run.id.clone(),
            runner_override: None,
            model: None,
            grant: None,
            delegated_actor: None,
        }),
    )
    .await;
    assert_eq!(acme_resume_err.rule.as_deref(), Some("project_limit"));

    // Unrelated `default` project remains unaffected by `proj-acme` spend!
    let default_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "fast-flow".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    assert_eq!(default_run.status, RunStatus::Finished);

    // 5. HTTPS server must reject a cleartext `http://` OIDC issuer downgrade before contacting IdP.
    let mut downgrade_opts = OidcLoginOptions::new("https://yunta.corp.invalid");
    downgrade_opts.issuer = Some("http://idp.corp.invalid".into());
    downgrade_opts.client_id = Some("yunta-cli".into());
    downgrade_opts.callback_timeout = Duration::from_secs(2);
    let downgrade_err = run_oidc_login(downgrade_opts, |_| {}, |_| {})
        .await
        .expect_err("https:// server must refuse http:// OIDC issuer");
    assert_eq!(downgrade_err.rule.as_deref(), Some("oidc_invalid_url"));
}

#[tokio::test]
async fn delegated_actor_rejects_non_bridge_roles_and_namespaces_replay_after_mapping_check() {
    use yunta_domain::document::Part;
    use yunta_protocol::methods::{DecisionNoteParams, DelegatedActor};
    use yunta_protocol::views::DecisionView;

    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("yunta.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    init_project_dir(&project, &[]);
    let disp = open_dispatcher(&project, &person, &data, &sock, "admin");

    disp.policy()
        .save_policy(
            OrgPolicy {
                trusted_identity_mapping: true,
                no_self_approval: true,
                ..Default::default()
            },
            now_ms(),
            None,
            false,
        )
        .unwrap();
    disp.engine()
        .set_active_policy(disp.policy().active_policy());
    disp.engine()
        .set_identity_mapping("github", "octocat", "oidc:bob@acme.test")
        .unwrap();
    disp.engine()
        .set_identity_mapping("jira", "acct-bob", "oidc:bob@acme.test")
        .unwrap();

    let approver_alice =
        AuthContext::remote_principal("oidc:alice@acme.test".into(), Role::Approver, None);
    let bridge_relay =
        AuthContext::remote_principal("bridge-relay".into(), Role::BridgeRelay, None);

    let run: RunView = rpc_ok(
        &disp,
        &approver_alice,
        "run.start",
        json!(RunRequest {
            workspace: None,
            work_item: None,
            workflow: "gate-flow".into(),
            request: None,
            inputs: BTreeMap::new(),
            gates: BTreeMap::new(),
            ask_always: false,
            base: None,
            with_changes: false,
            runners: BTreeMap::new(),
            models: Vec::new(),
            idempotency_key: None,
            project: None,
            limit: Default::default(),
        }),
    )
    .await;
    let dec_id = run.decisions.iter().find(|d| d.open).unwrap().id.clone();

    // 1. Non-BridgeRelay Approver trying to forge `delegated_actor` to bypass `no_self_approval`
    //    must be rejected with `Forbidden` (`delegated_actor_bridge_only`).
    let spoof_err = rpc_err(
        &disp,
        &approver_alice,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: dec_id.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            delegated_actor: Some(DelegatedActor {
                provider: "github".into(),
                external_account_id: "octocat".into(),
                webhook_event_id: "forged-ev-1".into(),
            }),
            expected_revision: None,
        }),
    )
    .await;
    assert_eq!(spoof_err.code, ErrorCode::Forbidden);
    assert_eq!(
        spoof_err.rule.as_deref(),
        Some("delegated_actor_bridge_only")
    );

    // 2. Unmapped external account on `bridge_relay` fails BEFORE burning `webhook_event_id`.
    let unmapped_err = rpc_err(
        &disp,
        &bridge_relay,
        "decision.note",
        json!(DecisionNoteParams {
            run_id: run.id.clone(),
            decision_id: dec_id.clone(),
            part: Part::Plan,
            passage: None,
            text: "unmapped note".into(),
            delegated_actor: Some(DelegatedActor {
                provider: "github".into(),
                external_account_id: "ghost-unmapped".into(),
                webhook_event_id: "shared-ev-42".into(),
            }),
        }),
    )
    .await;
    assert_eq!(unmapped_err.code, ErrorCode::Forbidden);
    assert_eq!(unmapped_err.rule.as_deref(), Some("unmapped_bridge_actor"));

    // Because `shared-ev-42` was not pre-burned by the unmapped failure, mapped `github` actor succeeds!
    let _: DecisionView = rpc_ok(
        &disp,
        &bridge_relay,
        "decision.note",
        json!(DecisionNoteParams {
            run_id: run.id.clone(),
            decision_id: dec_id.clone(),
            part: Part::Plan,
            passage: None,
            text: "github note".into(),
            delegated_actor: Some(DelegatedActor {
                provider: "github".into(),
                external_account_id: "octocat".into(),
                webhook_event_id: "shared-ev-42".into(),
            }),
        }),
    )
    .await;

    // 3. Same raw `webhook_event_id` (`shared-ev-42`) on a different provider (`jira`) does NOT collide
    //    because replay keys are provider-namespaced, while replaying on `github` fails 409 Conflict.
    let gh_replay = rpc_err(
        &disp,
        &bridge_relay,
        "decision.note",
        json!(DecisionNoteParams {
            run_id: run.id.clone(),
            decision_id: dec_id.clone(),
            part: Part::Plan,
            passage: None,
            text: "duplicate github note".into(),
            delegated_actor: Some(DelegatedActor {
                provider: "github".into(),
                external_account_id: "octocat".into(),
                webhook_event_id: "shared-ev-42".into(),
            }),
        }),
    )
    .await;
    assert_eq!(gh_replay.code, ErrorCode::Conflict);
    assert_eq!(gh_replay.rule.as_deref(), Some("delegated_approval_replay"));

    let _: DecisionResolveResult = rpc_ok(
        &disp,
        &bridge_relay,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            delegated_actor: Some(DelegatedActor {
                provider: "jira".into(),
                external_account_id: "acct-bob".into(),
                webhook_event_id: "shared-ev-42".into(),
            }),
            expected_revision: None,
        }),
    )
    .await;
}

/// A bridge claims a delivery before it tells a person that their command is refused. The server
/// grants it once, to a relay, for a person it knows, and runs no command from it afterwards, also
/// once it starts again.
///
/// Reached by: `crates/client/src/bridge.rs`
#[tokio::test]
async fn a_delivery_is_claimed_once_for_a_person_the_server_knows() {
    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("yunta.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    init_project_dir(&project, &[]);
    let trusts = OrgPolicy {
        trusted_identity_mapping: true,
        ..Default::default()
    };
    let open = || {
        let disp = open_dispatcher(&project, &person, &data, &sock, "admin");
        let policy = disp.policy();
        policy
            .save_policy(trusts.clone(), now_ms(), None, false)
            .unwrap();
        disp.engine().set_active_policy(policy.active_policy());
        disp
    };
    let disp = open();
    disp.engine()
        .set_identity_mapping("github", "octocat", "oidc:bob@acme.test")
        .unwrap();
    let approver = AuthContext::remote_principal("oidc:ana@acme.test".into(), Role::Approver, None);
    let relay = AuthContext::remote_principal("bridge-relay".into(), Role::BridgeRelay, None);
    let from = |account: &str| {
        json!({
            "provider": "github",
            "external_account_id": account,
            "webhook_event_id": "delivery-1",
        })
    };
    let request = json!({ "workflow": "gate-flow" });
    let run: RunView = rpc_ok(&disp, &approver, "run.start", request).await;
    let decision = run.decisions.iter().find(|decision| decision.open).unwrap();
    let answer = json!({
        "run_id": run.id,
        "decision_id": decision.id,
        "option": "go",
        "delegated_actor": from("octocat"),
    });

    let forged = rpc_err(&disp, &approver, "delegation.claim", from("octocat")).await;
    assert_eq!(forged.code, ErrorCode::Forbidden);
    let stranger = rpc_err(&disp, &relay, "delegation.claim", from("ghost")).await;
    assert_eq!(stranger.rule.as_deref(), Some("unmapped_bridge_actor"));

    let claimed: AckResult = rpc_ok(&disp, &relay, "delegation.claim", from("octocat")).await;
    assert!(claimed.ok, "neither of them spent it");
    let logged = disp.engine().events_for_run(&run.id).unwrap().len();

    let spent = Some("delegated_approval_replay");
    let again = rpc_err(&disp, &relay, "delegation.claim", from("octocat")).await;
    assert_eq!(again.rule.as_deref(), spent);
    let answered = rpc_err(&disp, &relay, "decision.resolve", answer.clone()).await;
    assert_eq!(answered.rule.as_deref(), spent);

    drop(disp);
    let disp = open();
    let restarted = rpc_err(&disp, &relay, "delegation.claim", from("octocat")).await;
    assert_eq!(restarted.rule.as_deref(), spent);
    let answered = rpc_err(&disp, &relay, "decision.resolve", answer).await;
    assert_eq!(answered.rule.as_deref(), spent);
    let events = disp.engine().events_for_run(&run.id).unwrap();
    assert_eq!(events.len(), logged, "no command ran from it");
}

#[test]
fn persisted_policy_bundle_rehydrates_across_schema_evolution_formats() {
    fn to_canonical_json_bytes(v: &serde_json::Value) -> Vec<u8> {
        fn sort_value(v: &serde_json::Value) -> serde_json::Value {
            match v {
                serde_json::Value::Object(map) => {
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    let mut out = serde_json::Map::new();
                    for k in keys {
                        out.insert(k.clone(), sort_value(&map[k]));
                    }
                    serde_json::Value::Object(out)
                }
                serde_json::Value::Array(arr) => {
                    serde_json::Value::Array(arr.iter().map(sort_value).collect())
                }
                other => other.clone(),
            }
        }
        serde_json::to_vec(&sort_value(v)).unwrap()
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("yunta.sock");
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    init_project_dir(&project, &[]);

    let disp1 = open_dispatcher(&project, &person, &data, &sock, "admin");
    let kp = disp1.policy().keypair().clone();
    let store = disp1.engine().store_arc();
    let policy = OrgPolicy {
        models_allow: vec!["claude-sonnet-4-6".into()],
        ..OrgPolicy::default()
    };

    // Case 1: Bundles stored before the text that was signed was kept beside them, with the keys a
    // policy had then.
    let of_its_day = |key: &str, value: serde_json::Value| {
        let mut policy = serde_json::to_value(&policy).unwrap();
        policy[key] = value;
        policy
    };
    let fifty_dollars = SpendLimit::only(Measure::Cost, 50_000_000);
    let stored = [
        (serde_json::to_value(&policy).unwrap(), SpendLimit::NONE),
        (
            of_its_day("learning_writable_allow", json!([])),
            SpendLimit::NONE,
        ),
        (
            of_its_day("daily_spend_ceiling_cents", json!(5_000)),
            fifty_dollars,
        ),
    ];
    for (issued_at_ms, (policy, per_day)) in (1_000..).zip(stored) {
        let envelope = json!({
            "domain": "yunta-policy-bundle",
            "key_id": kp.key_id(),
            "issued_at_ms": issued_at_ms,
            "expires_at_ms": 9_999_999_999_999i64,
            "policy": policy,
        });
        let bundle = json!({
            "policy": policy,
            "issued_at_ms": issued_at_ms,
            "expires_at_ms": 9_999_999_999_999i64,
            "key_id": kp.key_id(),
            "signature_hex": kp.sign_hex(&to_canonical_json_bytes(&envelope)),
        });
        store
            .save_policy_bundle_json(&bundle.to_string(), issued_at_ms)
            .unwrap();
        let restarted = open_dispatcher(&project, &person, &data, &sock, "admin");
        let holds = restarted.policy().active_policy().unwrap();
        assert_eq!(holds.models_allow, ["claude-sonnet-4-6"]);
        assert_eq!(holds.per_day, per_day);
    }

    // Case 2: Newly saved bundle stores `signed_payload_json` and reloads cleanly.
    let reloaded = open_dispatcher(&project, &person, &data, &sock, "admin");
    reloaded
        .policy()
        .save_policy(policy, 2_000, Some(60_000), false)
        .unwrap();
    let saved_raw = store.load_policy_bundle_json().unwrap().unwrap();
    assert!(saved_raw.contains("signed_payload_json"));
    let reloaded = open_dispatcher(&project, &person, &data, &sock, "admin");
    assert_eq!(
        reloaded.policy().active_policy().unwrap().models_allow,
        vec!["claude-sonnet-4-6"]
    );
}

#[tokio::test]
async fn a_grant_carried_by_a_resume_cannot_exceed_the_organizations_limit_of_a_run() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    let sock = tmp.path().join("daemon.sock");
    init_project_dir(&project, &[]);

    let disp = open_dispatcher(&project, &person, &data, &sock, "alice");
    let admin = AuthContext::local_admin("alice".to_string());

    // The organization lets a run use a dollar or 5,000 tokens.
    let now_ms = jiff::Timestamp::now().as_millisecond();
    let org_policy = OrgPolicy {
        per_run: limit(1.0, 5_000),
        ..Default::default()
    };
    disp.policy()
        .save_policy(org_policy, now_ms, None, false)
        .unwrap();
    disp.engine()
        .set_active_policy(disp.policy().active_policy());

    // Start a gated run so it waits in `Waiting` status, then try to resume with a grant above it.
    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!({ "workflow": "gate-flow" }),
    )
    .await;
    for (cap, amount, rule) in [
        ("tokens", "10,000", "policy_max_tokens_per_run"),
        ("cost", "$2", "policy_max_cost_per_run"),
    ] {
        let grant = json!({"run_id": run.id, "grant": {"cap": cap, "amount": amount}});
        let err = rpc_err(&disp, &admin, "run.resume", grant).await;
        assert_eq!(err.code, ErrorCode::Refused);
        assert_eq!(err.rule.as_deref(), Some(rule));
    }
}
