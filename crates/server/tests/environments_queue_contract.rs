//! Ephemeral environments, JUnit flakiness diagnosis, and PR-only Merge Queue contract suite:
//! - `EphemeralEnvContract` (registry allowlist + `@sha256:` pin before pull, `internal: true` Compose network, `limits.parallel_environments`, `environment_provisioned`/`released`, `< 10 s` zero-leak teardown)
//! - `FlakyJunitContract` (vacuous-subset rejection on compile/harness crash `F_head == empty`, 3-pass `F_base` union, `flake_diagnosed` + `flaky_tests`, `stability_runs: 3`, `yunta/test-coverage` `scope: test_paths`)
//! - `MergeQueueContract` (PR-only `pr_api_strict` serializing 2 concurrent PRs with zero direct push to `main`, `RejudgmentReceipt` + `yunta verify --queue-item`, `rebuild_projections` GC preservation, `yunta/merge-repair` mandatory human re-approval & `max_repairs` eviction, Adoption Level 2 enforcement).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_client::http::HttpClient;
use yunta_domain::document::{TaskItem, TasksDocument};
use yunta_domain::environment::{
    env_vars_for_endpoints, EnvResetStrategy, EnvServiceReadiness, EnvServiceResources,
    EnvServiceSpec, EnvironmentSpec, DEFAULT_ENV_MAX_TTL_SECS, ENV_TEARDOWN_BUDGET_MS,
};
use yunta_domain::event::{EventBody, FlakeClass, RunStatus, Surface};
use yunta_domain::flakiness::{diagnose_stability_runs, FlakeDiagnosis};
use yunta_domain::id::{OptionId, TaskId, Timestamp};
use yunta_domain::ingestion::{validate_adoption_level_2_tasks, AdoptionLevel};
use yunta_domain::merge_queue::{
    verify_direct_push_allowed, MergeQueueConfig, MergeQueueItem, MergeQueueItemState,
    MergeQueueMode, MergeRepairSpec,
};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::{ForgePort, InMemoryForge, PullRequestSpec};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{
    AdoptionPromoteParams, AdoptionStatusView, Capability, DecisionResolveParams,
    DecisionResolveResult, MergeQueueEnqueueParams, MergeQueueItemIdParams, MergeQueueStatusParams,
    MergeQueueStatusView, MergeQueueVerifyResult, Role, RunRequest, TokenCreateParams,
    TokenPurpose,
};
use yunta_protocol::views::RunView;
use yunta_server::dispatch::Dispatcher;
use yunta_server::http::RemoteServer;

const SIMPLE_CFG: &str = r#"version: 1
runners:
  builder: { provider: claude, model: sonnet }
"#;

const OPEN_GATE_WF: &str = r#"version: 1
description: Simple gate workflow
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
"#;

async fn setup_server() -> (
    TempDir,
    Arc<InMemoryForge>,
    Arc<Dispatcher>,
    RemoteServer,
    String,
    String,
) {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
    std::fs::write(project.join(".yunta/config.yaml"), SIMPLE_CFG).unwrap();
    std::fs::write(project.join(".yunta/workflows/gate.yaml"), OPEN_GATE_WF).unwrap();
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();

    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "t@e.com"][..],
        &["config", "user.name", "T"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
        &["branch", "yunta/feat-1"][..],
        &["branch", "yunta/feat-2"][..],
        &["branch", "yunta/feat-3"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(&project)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    let forge = Arc::new(InMemoryForge::new());
    let clock: Clock = Arc::new(|| Timestamp::from_millis(1_730_000_000_000));
    let sock = data.join("daemon.sock");
    let engine = Arc::new(
        Engine::open(
            project,
            person,
            data,
            forge.clone(),
            clock,
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let dispatcher = Arc::new(Dispatcher::new(engine, sock, "0.1.0".into()).unwrap());
    let created = dispatcher
        .tokens()
        .create(&TokenCreateParams {
            name: "admin".into(),
            role: Role::Admin,
            project: None,
            purpose: TokenPurpose::Service,
            expires_at_ms: None,
        })
        .unwrap();
    let server = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), dispatcher.clone())
        .await
        .unwrap();
    let endpoint = server.local_addr().to_string();
    (tmp, forge, dispatcher, server, endpoint, created.token)
}

fn make_pg_env_spec(name: &str, image: &str) -> EnvironmentSpec {
    let mut services = BTreeMap::new();
    let mut env = BTreeMap::new();
    env.insert("POSTGRES_DB".into(), "app_test".into());
    env.insert("POSTGRES_PASSWORD".into(), "test".into());
    services.insert(
        "postgres".into(),
        EnvServiceSpec {
            image: image.into(),
            port: 5432,
            env,
            readiness: Some(EnvServiceReadiness {
                tcp_port: 5432,
                timeout_secs: 30,
            }),
            resources: EnvServiceResources::default(),
        },
    );
    services.insert(
        "redis".into(),
        EnvServiceSpec {
            image: image.into(),
            port: 6379,
            env: BTreeMap::new(),
            readiness: None,
            resources: EnvServiceResources::default(),
        },
    );
    EnvironmentSpec {
        name: name.into(),
        max_total_ttl_secs: DEFAULT_ENV_MAX_TTL_SECS,
        reset_strategy: EnvResetStrategy::Recreate,
        seed_command: Some("db-seed".into()),
        services,
    }
}

#[tokio::test]
async fn ephemeral_env_contract_enforces_registries_internal_network_cap_and_fast_teardown() {
    let (_tmp, _forge, dispatcher, _server, endpoint, token) = setup_server().await;
    let client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert!(client.capabilities().contains(&Capability::Environments));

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

    let policy = OrgPolicy {
        environments_registries_allow: vec!["ghcr.io".into()],
        ..Default::default()
    };
    let digest = "c".repeat(64);

    // 1. Unapproved registry refused BEFORE pull.
    let bad_reg = make_pg_env_spec(
        "bad-reg",
        &format!("docker.io/library/postgres@sha256:{digest}"),
    );
    assert!(dispatcher
        .engine()
        .provision_environment(&run.id, &bad_reg, Some(&policy))
        .is_err());
    assert_eq!(dispatcher.engine().active_environment_count(), 0);

    // 2. Unpinned tag refused BEFORE pull.
    let unpinned = make_pg_env_spec("unpinned", "ghcr.io/org/postgres:16");
    assert!(dispatcher
        .engine()
        .provision_environment(&run.id, &unpinned, Some(&policy))
        .is_err());

    // 3. Valid 2-service stack provisions with `internal: true`, forwarder env vars, and event log entry.
    let valid1 = make_pg_env_spec("pg-1", &format!("ghcr.io/org/postgres@sha256:{digest}"));
    let prov1 = dispatcher
        .engine()
        .provision_environment(&run.id, &valid1, Some(&policy))
        .unwrap();
    assert!(prov1.compose_yaml.contains("internal: true"));
    assert!(prov1.compose_yaml.contains("no-new-privileges:true"));
    let vars = env_vars_for_endpoints(&prov1.endpoints);
    assert_eq!(
        vars.get("YUNTA_ENV_POSTGRES_HOST").map(String::as_str),
        Some("127.0.0.1")
    );
    assert!(vars.contains_key("YUNTA_ENV_POSTGRES_PORT"));
    assert!(vars.contains_key("YUNTA_ENV_REDIS_PORT"));

    // 4. Parallel environment cap (default 2) blocks 3rd concurrent stack.
    let valid2 = make_pg_env_spec("pg-2", &format!("ghcr.io/org/postgres@sha256:{digest}"));
    let prov2 = dispatcher
        .engine()
        .provision_environment(&run.id, &valid2, Some(&policy))
        .unwrap();
    let valid3 = make_pg_env_spec("pg-3", &format!("ghcr.io/org/postgres@sha256:{digest}"));
    assert!(dispatcher
        .engine()
        .provision_environment(&run.id, &valid3, Some(&policy))
        .is_err());

    // 5. Teardown removes all stacks cleanly within `< 10 s` budget with zero leaks.
    let r1 = dispatcher
        .engine()
        .release_environment(&run.id, "pg-1", &prov1.stack_id, "step_finished")
        .unwrap();
    let r2 = dispatcher
        .engine()
        .release_environment(&run.id, "pg-2", &prov2.stack_id, "step_finished")
        .unwrap();
    assert!(r1.elapsed_ms < ENV_TEARDOWN_BUDGET_MS);
    assert!(r2.elapsed_ms < ENV_TEARDOWN_BUDGET_MS);
    assert_eq!(r2.remaining_stacks, 0);
    assert_eq!(dispatcher.engine().active_environment_count(), 0);

    let events = dispatcher.engine().events_for_run(&run.id).unwrap();
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::EnvironmentProvisioned { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::EnvironmentReleased { .. })));
}

#[tokio::test]
async fn flaky_junit_contract_rejects_vacuous_subset_and_records_base_flakes() {
    let (_tmp, _forge, dispatcher, _server, endpoint, token) = setup_server().await;
    let client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();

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

    let base_pass_1 = r#"
<testsuite name="api">
  <testcase classname="api::auth" name="flaky_clock">
    <failure message="clock skew"/>
  </testcase>
  <testcase classname="api::auth" name="validates_sig"/>
</testsuite>
"#;
    let base_pass_2 = r#"
<testsuite name="api">
  <testcase classname="api::auth" name="flaky_clock"/>
  <testcase classname="api::auth" name="validates_sig"/>
</testsuite>
"#;

    // 1. Compile crash (empty XML -> F_head == empty) NEVER bypasses red guard.
    let crash_diag = dispatcher
        .engine()
        .diagnose_guard_flakiness(
            &run.id,
            "default",
            "test",
            false,
            "",
            &[base_pass_1, base_pass_2, base_pass_2],
        )
        .unwrap();
    assert!(matches!(
        crash_diag,
        FlakeDiagnosis::HarnessOrCompileCrash { .. }
    ));

    // 2. Non-zero exit with zero failing testcases (vacuous subset) NEVER bypasses red guard.
    let vacuous_diag = dispatcher
        .engine()
        .diagnose_guard_flakiness(
            &run.id,
            "default",
            "test",
            false,
            base_pass_2,
            &[base_pass_1, base_pass_2, base_pass_2],
        )
        .unwrap();
    assert!(matches!(
        vacuous_diag,
        FlakeDiagnosis::HarnessOrCompileCrash { .. }
    ));

    // 3. Real failure where F_head != empty AND F_head <= F_base -> PreexistingBaseFlake + flake_diagnosed + flaky_tests!
    let base_flake = dispatcher
        .engine()
        .diagnose_guard_flakiness(
            &run.id,
            "default",
            "test",
            false,
            base_pass_1,
            &[base_pass_2, base_pass_1, base_pass_2],
        )
        .unwrap();
    assert!(matches!(
        base_flake,
        FlakeDiagnosis::PreexistingBaseFlake { .. }
    ));

    let events = dispatcher.engine().events_for_run(&run.id).unwrap();
    assert!(events.iter().any(|e| matches!(
        e.body,
        EventBody::FlakeDiagnosed {
            classification: FlakeClass::PreexistingBaseFlake,
            ..
        }
    )));
    let flaky_rows = dispatcher.engine().metrics_flaky(None).unwrap();
    assert!(flaky_rows
        .tests
        .iter()
        .any(|f| f.test_id == "api::api::auth::flaky_clock"));

    // 4. Single new failure in F_head \ F_base blocks red.
    let head_new_fail = r#"
<testsuite name="api">
  <testcase classname="api::auth" name="flaky_clock"><failure message="skew"/></testcase>
  <testcase classname="api::auth" name="validates_sig"><failure message="broken"/></testcase>
</testsuite>
"#;
    let new_fail = dispatcher
        .engine()
        .diagnose_guard_flakiness(
            &run.id,
            "default",
            "test",
            false,
            head_new_fail,
            &[base_pass_1, base_pass_2, base_pass_2],
        )
        .unwrap();
    assert_eq!(
        new_fail,
        FlakeDiagnosis::NewFailure {
            new_failures: vec!["api::api::auth::validates_sig".into()]
        }
    );

    // 5. Opt-in `stability_runs: 3` fails on any single failing pass.
    assert!(matches!(
        diagnose_stability_runs(&[true, true, false]),
        FlakeDiagnosis::NewCriterionFlake {
            failed_pass: 3,
            total_passes: 3
        }
    ));
}

#[tokio::test]
async fn merge_queue_contract_serializes_pr_only_verifies_rejudgment_and_enforces_reapproval_and_level2(
) {
    let (_tmp, forge, dispatcher, _server, endpoint, token) = setup_server().await;
    let client = HttpClient::connect(&endpoint, &token, "cli", "0.1.0", Surface::Cli)
        .await
        .unwrap();
    assert!(client.capabilities().contains(&Capability::MergeQueue));

    // Direct push to protected branches is blocked by default.
    assert!(verify_direct_push_allowed("main", false).is_err());
    assert!(verify_direct_push_allowed("release/2.0", false).is_err());

    // Start and finish two runs, then open two PRs against `main`.
    let run1: RunView = client
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let run1_dec = run1
        .decisions
        .first()
        .expect("gate workflow opens a decision")
        .id
        .clone();
    let run1: RunView = client
        .call::<_, DecisionResolveResult>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run1.id.clone(),
                decision_id: run1_dec,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
        )
        .await
        .unwrap()
        .run;
    assert_eq!(run1.status, RunStatus::Finished);

    let run2: RunView = client
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let run2_dec = run2
        .decisions
        .first()
        .expect("gate workflow opens a decision")
        .id
        .clone();
    let run2: RunView = client
        .call::<_, DecisionResolveResult>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run2.id.clone(),
                decision_id: run2_dec,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
        )
        .await
        .unwrap()
        .run;
    assert_eq!(run2.status, RunStatus::Finished);

    let pr1 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/feat-1".into(),
                base_branch: "main".into(),
                title: "Feature 1".into(),
                body: "Body 1".into(),
                draft: false,
            },
            "sha-pr1",
        )
        .unwrap();
    let pr2 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/feat-2".into(),
                base_branch: "main".into(),
                title: "Feature 2".into(),
                body: "Body 2".into(),
                draft: false,
            },
            "sha-pr2",
        )
        .unwrap();

    // Enqueue both PRs via RPC (`merge_queue.enqueue`).
    let item1: MergeQueueItem = client
        .call(
            "merge_queue.enqueue",
            &MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                pr_number: pr1.number,
                run_id: run1.id.clone(),
                branch_name: pr1.head_branch.clone(),
                target_branch: "main".into(),
                pr_head_sha: pr1.head_sha.clone(),
            },
        )
        .await
        .unwrap();
    let item2: MergeQueueItem = client
        .call(
            "merge_queue.enqueue",
            &MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                pr_number: pr2.number,
                run_id: run2.id.clone(),
                branch_name: pr2.head_branch.clone(),
                target_branch: "main".into(),
                pr_head_sha: pr2.head_sha.clone(),
            },
        )
        .await
        .unwrap();

    // Pause + Resume PR #2 via RPC.
    let paused: MergeQueueItem = client
        .call(
            "merge_queue.pause",
            &MergeQueueItemIdParams {
                item_id: item2.item_id.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(paused.state, MergeQueueItemState::Paused);
    let resumed: MergeQueueItem = client
        .call(
            "merge_queue.resume",
            &MergeQueueItemIdParams {
                item_id: item2.item_id.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(resumed.state, MergeQueueItemState::Queued);

    // Reconcile PR #1 and PR #2 sequentially via `pr_api_strict` with ZERO direct pushes to `main`!
    let m1 = dispatcher
        .engine()
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m1.item_id, item1.item_id);
    assert_eq!(m1.state, MergeQueueItemState::Merged);
    assert!(m1.rejudgment_receipt.is_some());

    // Confirm `yunta/verified` check published tied to `RejudgmentReceipt` on synced `pr_head_sha`.
    let checks1 = forge.checks_for(pr1.number);
    assert!(checks1
        .iter()
        .any(|c| c.context == "yunta/verified" && c.state == "success" && c.sha == m1.pr_head_sha));

    // Reconcile PR #2: syncs against the NEW `main` head produced by PR #1's merge, rejudges, and merges!
    let m2 = dispatcher
        .engine()
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m2.item_id, item2.item_id);
    assert_eq!(m2.state, MergeQueueItemState::Merged);
    assert!(
        m2.pr_head_sha.contains(m1.merge_sha.as_deref().unwrap()),
        "PR #2 must sync onto PR #1's merged main head before merging"
    );
    assert_eq!(
        forge.direct_push_count(),
        0,
        "PR-only merge queue must NEVER directly push to main"
    );

    // Rebuild projections and verify `RejudgmentReceipt` GC root (`ObjectRefOwner::MergeQueue`) survives!
    dispatcher.engine().rebuild_projections().unwrap();
    let verify1: MergeQueueVerifyResult = client
        .call(
            "merge_queue.verify",
            &MergeQueueItemIdParams {
                item_id: item1.item_id.clone(),
            },
        )
        .await
        .unwrap();
    assert!(
        verify1.ok,
        "yunta verify --queue-item must pass: {:?}",
        verify1.problems
    );
    assert!(verify1.rejudgment_receipt.is_some());

    // Verify `yunta/merge-repair` modifying code CANNOT auto-merge without fresh human approval!
    let run3: RunView = client
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..RunRequest::default()
            },
        )
        .await
        .unwrap();
    let run3_dec = run3
        .decisions
        .first()
        .expect("gate workflow opens a decision")
        .id
        .clone();
    let run3: RunView = client
        .call::<_, DecisionResolveResult>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run3.id.clone(),
                decision_id: run3_dec,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
        )
        .await
        .unwrap()
        .run;
    assert_eq!(run3.status, RunStatus::Finished);

    let pr3 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/feat-3".into(),
                base_branch: "main".into(),
                title: "Feature 3".into(),
                body: "Body 3".into(),
                draft: false,
            },
            "sha-pr3",
        )
        .unwrap();
    let item3: MergeQueueItem = client
        .call(
            "merge_queue.enqueue",
            &MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                pr_number: pr3.number,
                run_id: run3.id.clone(),
                branch_name: pr3.head_branch.clone(),
                target_branch: "main".into(),
                pr_head_sha: pr3.head_sha.clone(),
            },
        )
        .await
        .unwrap();

    let repair_spec = MergeRepairSpec {
        parent_run_id: run3.id.as_str().to_string(),
        pr_number: pr3.number,
        branch_name: pr3.head_branch.clone(),
        guard_baseline_sha: forge.branch_head("main"),
        inherited_criteria: vec!["cargo test".into()],
        modified_code_files: vec!["src/lib.rs".into()],
    };
    forge
        .update_pull_request(pr3.number, None, None, Some("sha-pr3-repaired-1"))
        .unwrap();
    let repaired = dispatcher
        .engine()
        .merge_queue_record_repair(&item3.item_id, &repair_spec, "sha-pr3-repaired-1")
        .await
        .unwrap();
    assert_eq!(repaired.state, MergeQueueItemState::AwaitingReapproval);
    assert!(repaired.requires_human_reapproval);

    // Direct `merge_queue.resume` on `AwaitingReapproval` must fail with Conflict, and
    // pausing + resuming must restore `AwaitingReapproval` without bypassing fresh human approval!
    let resume_err = client
        .call::<_, MergeQueueItem>(
            "merge_queue.resume",
            &MergeQueueItemIdParams {
                item_id: item3.item_id.clone(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(resume_err.code, ErrorCode::Conflict);
    assert_eq!(
        resume_err.rule.as_deref(),
        Some("merge_queue_invalid_state")
    );
    let paused_reapproval: MergeQueueItem = client
        .call(
            "merge_queue.pause",
            &MergeQueueItemIdParams {
                item_id: item3.item_id.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(paused_reapproval.state, MergeQueueItemState::Paused);
    let still_waiting: MergeQueueItem = client
        .call(
            "merge_queue.resume",
            &MergeQueueItemIdParams {
                item_id: item3.item_id.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(still_waiting.state, MergeQueueItemState::AwaitingReapproval);

    // Record fresh human approval on the exact repaired SHA. Syncing PR #3 against the updated
    // `main` produces a new head SHA, so mandatory repair re-approval holds until the human
    // approves the exact synced SHA; once approved, reconciliation merges cleanly!
    let approved = dispatcher
        .engine()
        .merge_queue_record_human_approval(&item3.item_id, "sha-pr3-repaired-1", "alice")
        .unwrap();
    assert_eq!(approved.state, MergeQueueItemState::Queued);
    let synced3 = dispatcher
        .engine()
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(synced3.state, MergeQueueItemState::AwaitingReapproval);
    assert_ne!(synced3.pr_head_sha, "sha-pr3-repaired-1");
    let approved_synced = dispatcher
        .engine()
        .merge_queue_record_human_approval(&item3.item_id, &synced3.pr_head_sha, "alice")
        .unwrap();
    assert_eq!(approved_synced.state, MergeQueueItemState::Queued);
    let merged3 = dispatcher
        .engine()
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged3.state, MergeQueueItemState::Merged);

    // Exhausting `max_repairs` (default 2) evicts cleanly and comments diagnostics on the PR.
    dispatcher
        .engine()
        .set_merge_queue_config(MergeQueueConfig {
            mode: MergeQueueMode::PrApiStrict,
            max_repairs: 1,
            ..Default::default()
        })
        .unwrap();
    let run4: RunView = client
        .call(
            "run.start",
            &RunRequest {
                workflow: "gate".into(),
                ..RunRequest::default()
            },
        )
        .await
        .unwrap();
    let run4_dec = run4
        .decisions
        .first()
        .expect("gate workflow opens a decision")
        .id
        .clone();
    let run4: RunView = client
        .call::<_, DecisionResolveResult>(
            "decision.resolve",
            &DecisionResolveParams {
                run_id: run4.id.clone(),
                decision_id: run4_dec,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
        )
        .await
        .unwrap()
        .run;
    assert_eq!(run4.status, RunStatus::Finished);
    let pr4 = forge
        .open_pull_request(
            &PullRequestSpec {
                head_branch: "yunta/feat-4".into(),
                base_branch: "main".into(),
                title: "Feature 4".into(),
                body: "Body 4".into(),
                draft: false,
            },
            "sha-pr4",
        )
        .unwrap();
    let item4: MergeQueueItem = client
        .call(
            "merge_queue.enqueue",
            &MergeQueueEnqueueParams {
                project_id: Some("default".into()),
                pr_number: pr4.number,
                run_id: run4.id.clone(),
                branch_name: pr4.head_branch.clone(),
                target_branch: "main".into(),
                pr_head_sha: pr4.head_sha.clone(),
            },
        )
        .await
        .unwrap();
    let _ = dispatcher
        .engine()
        .merge_queue_record_repair(&item4.item_id, &repair_spec, "sha-pr4-r1")
        .await
        .unwrap();
    let evicted = dispatcher
        .engine()
        .merge_queue_record_repair(&item4.item_id, &repair_spec, "sha-pr4-r2")
        .await
        .unwrap();
    assert_eq!(evicted.state, MergeQueueItemState::Evicted);
    assert!(dispatcher
        .engine()
        .merge_queue_record_repair(&item4.item_id, &repair_spec, "late")
        .await
        .is_err());
    assert!(!forge.comments_for(pr4.number).is_empty());

    let status: MergeQueueStatusView = client
        .call("merge_queue.status", &MergeQueueStatusParams::default())
        .await
        .unwrap();
    assert_eq!(status.items.len(), 4);

    // Adoption Level 2 promotion & `unproven` prohibition on non-doc tasks!
    let promoted: AdoptionStatusView = client
        .call(
            "adoption.promote",
            &AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "yunta/bugfix-repro".into(),
                target_level: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(promoted.effective_level, AdoptionLevel::FullEvidence);

    let mut code_unproven = TasksDocument::example();
    code_unproven.tasks = vec![TaskItem {
        id: TaskId::parse("edit-src").unwrap(),
        title: "Edit code".into(),
        scope: vec!["src/main.rs".into()],
        criteria: Vec::new(),
        changes: Vec::new(),
        uses: Vec::new(),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        notes: None,
        unproven: Some("manual check".into()),
    }];
    assert!(
        validate_adoption_level_2_tasks(AdoptionLevel::FullEvidence, &code_unproven, false)
            .is_err()
    );
    // Allowed for merge_repair inherited criteria.
    assert!(
        validate_adoption_level_2_tasks(AdoptionLevel::FullEvidence, &code_unproven, true).is_ok()
    );

    let mut docs_unproven = TasksDocument::example();
    docs_unproven.tasks = vec![TaskItem {
        id: TaskId::parse("edit-docs").unwrap(),
        title: "Update docs".into(),
        scope: vec!["docs/index.md".into()],
        criteria: Vec::new(),
        changes: Vec::new(),
        uses: Vec::new(),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        notes: None,
        unproven: Some("prose only".into()),
    }];
    assert!(
        validate_adoption_level_2_tasks(AdoptionLevel::FullEvidence, &docs_unproven, false).is_ok()
    );

    // Confirm invalid queue item verification returns NotFound.
    let missing = client
        .call::<_, MergeQueueVerifyResult>(
            "merge_queue.verify",
            &MergeQueueItemIdParams {
                item_id: "mq-nonexistent".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
}
