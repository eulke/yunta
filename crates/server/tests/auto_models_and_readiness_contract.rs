//! End-to-end contract tests for automatic provider models, per-provider effort,
//! concrete resolved-model projections, parked-session resume matching,
//! fail-closed organization policy enforcement across all execution paths,
//! explicit configuration readiness with remote redaction, dry-run project init,
//! RBAC on `config.save`, remote-viewer `provider.models` hygiene, and lossless
//! starter-model configuration migration.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::dbg_macro,
    clippy::indexing_slicing
)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::config::{ConfigScope, HostConfig, KnownCli};
use yunta_domain::event::{Actor, Surface};
use yunta_domain::id::{ProviderId, Timestamp};
use yunta_domain::merge_queue::MergeQueueItemState;
use yunta_domain::model::{models, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{
    load_effective_config, sanitize_config_layer_error, Clock, ConfigLayerLoadState, Engine,
};
use yunta_engine::exec_loop::ProviderFactory;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    MigrationApplyResult, MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity,
    ModelListSource, PreflightIssueKind, PreflightReport, ProjectInitView, ProviderModelsView,
    RemediationAction, WorkflowCheckView,
};
use yunta_providers::declaration::{CapabilitySet, ProviderKind};
use yunta_providers::port::{
    BoxFuture, ModelReport, ProviderError, ProviderRuntime, Session, SessionControl, SessionEnd,
    SessionEvent, SessionSpec, StopReason, Turn, TurnUsage,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

fn fixed_clock() -> Clock {
    Arc::new(Timestamp::example)
}

fn local_admin() -> AuthContext {
    AuthContext::local_admin("local-admin".to_string())
}

fn remote_auth(actor_id: &str, role: Role) -> AuthContext {
    AuthContext::remote_principal(actor_id.to_string(), role, None)
}

fn remote_admin() -> AuthContext {
    remote_auth("remote-admin", Role::Admin)
}

fn remote_runner() -> AuthContext {
    remote_auth("remote-runner", Role::Runner)
}

fn remote_viewer() -> AuthContext {
    remote_auth("remote-viewer", Role::Viewer)
}

async fn call_rpc(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> Result<Value, ProtocolError> {
    let surface = if auth.remote {
        Surface::Web
    } else {
        Surface::Cli
    };
    let req = RpcRequest::new(RpcId::Number(1), method, params);
    let resp = disp.handle_with_auth(req, surface, auth).await;
    if let Some(err) = resp.error {
        Err(err.data)
    } else {
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

fn init_empty_git_repo(tmp: &TempDir, name: &str) -> PathBuf {
    let repo = tmp.path().join(name);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join(format!("git-{name}")),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "initial"]).unwrap();
    repo
}

fn simple_agent_workflow(agent_profile: &str) -> String {
    format!(
        r#"version: 1
description: Simple agent workflow
defaults:
  on_failure: {{ "*": ask }}
nodes:
  work:
    kind: agent
    role: {agent_profile}
    permissions: read
    prompt: Do the work.
    criteria:
      - expect: 'open("major") == 0'
        proves: No major findings remain
"#
    )
}

#[tokio::test]
async fn uninitialized_repo_preflight_start_config_check_and_dry_run_init_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "uninit");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    // Place workflow in person layer so repo `.yunta` stays completely absent before `project.init`.
    std::fs::create_dir_all(person.join("workflows")).unwrap();
    std::fs::write(
        person.join("workflows/demo.yaml"),
        simple_agent_workflow("builder"),
    )
    .unwrap();
    assert!(!repo.join(".yunta").exists());

    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        repo.clone(),
        person,
        data,
        forge,
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
    let disp = Dispatcher::new(
        Arc::new(engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();

    // 1. `config.check` returns Ok(WorkflowCheckView { ok: false, diagnostics: [project_not_initialized] }).
    let cfg_chk_val = call_rpc(&disp, &local_admin(), "config.check", json!({}))
        .await
        .expect("config.check must return Ok diagnostic view instead of Err");
    let cfg_chk: WorkflowCheckView = serde_json::from_value(cfg_chk_val).unwrap();
    assert!(!cfg_chk.ok);
    assert!(
        cfg_chk
            .diagnostics
            .iter()
            .any(|d| d.rule == "project_not_initialized"),
        "expected project_not_initialized diagnostic, got {:?}",
        cfg_chk.diagnostics
    );

    // 2. `run.preflight` returns ProjectNotInitialized + InitProject remediation.
    let pf_val = call_rpc(
        &disp,
        &local_admin(),
        "run.preflight",
        json!({ "workflow": "demo" }),
    )
    .await
    .unwrap();
    let pf: PreflightReport = serde_json::from_value(pf_val).unwrap();
    assert!(!pf.ok());
    assert!(!pf.project_initialized);
    assert!(
        pf.issues.iter().any(|i| {
            i.kind == PreflightIssueKind::ProjectNotInitialized
                && i.remediation == Some(RemediationAction::InitProject)
        }),
        "expected ProjectNotInitialized with InitProject remediation, got {:?}",
        pf.issues
    );

    // 3. `run.start` refuses fail-closed with `project_not_initialized`.
    let start_err = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "demo" }),
    )
    .await
    .expect_err("uninitialized repo run.start must fail closed");
    assert_eq!(start_err.code, ErrorCode::Refused);
    assert_eq!(PreflightReport::of_refusal(&start_err).as_ref(), Some(&pf));

    // 4. `project.init { dry_run: true }` creates ZERO directories/files and emits zero `model:` lines.
    let dry_val = call_rpc(
        &disp,
        &local_admin(),
        "project.init",
        json!({ "force": false, "dry_run": true }),
    )
    .await
    .unwrap();
    let dry: ProjectInitView = serde_json::from_value(dry_val).unwrap();
    assert!(dry.ok);
    assert!(dry.dry_run);
    assert!(!dry.wrote_config);
    assert!(
        !repo.join(".yunta").exists(),
        "dry_run must write nothing to disk"
    );
    assert!(!dry.config_yaml.contains("model:"));
    assert!(!dry.config_yaml.contains("claude-"));
    assert!(!dry.config_yaml.contains("gpt-"));
    assert!(!dry.config_yaml.contains("gemini-"));

    // Remote `project.init { dry_run: true }` never leaks host absolute directory path.
    let remote_dry_val = call_rpc(
        &disp,
        &remote_admin(),
        "project.init",
        json!({ "force": false, "dry_run": true }),
    )
    .await
    .unwrap();
    let remote_dry: ProjectInitView = serde_json::from_value(remote_dry_val).unwrap();
    let host_abs = repo.display().to_string();
    assert!(!remote_dry.project_root.contains(&host_abs));
    assert!(!remote_dry
        .detail
        .as_deref()
        .unwrap_or("")
        .contains(&host_abs));

    // 5. `project.init { dry_run: false }` writes `.yunta/config.yaml` cleanly and unblocks preflight.
    let applied_val = call_rpc(
        &disp,
        &local_admin(),
        "project.init",
        json!({ "force": false, "dry_run": false }),
    )
    .await
    .unwrap();
    let applied: ProjectInitView = serde_json::from_value(applied_val).unwrap();
    assert!(applied.ok);
    assert!(!applied.dry_run);
    assert!(applied.wrote_config);
    assert!(repo.join(".yunta/config.yaml").is_file());

    let pf_after_val = call_rpc(
        &disp,
        &local_admin(),
        "run.preflight",
        json!({ "workflow": "demo" }),
    )
    .await
    .unwrap();
    let pf_after: PreflightReport = serde_json::from_value(pf_after_val).unwrap();
    assert!(
        pf_after.ok(),
        "preflight after init must succeed; issues={:?}",
        pf_after.issues
    );
    assert!(pf_after.project_initialized);
}

#[tokio::test]
async fn corrupt_config_keeps_daemon_bootable_blocks_runs_and_redacts_remote_paths() {
    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "corrupt");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/demo.yaml"),
        simple_agent_workflow("builder"),
    )
    .unwrap();
    // Corrupt project YAML (invalid effort on claude).
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    effort: ultra\n",
    )
    .unwrap();
    // Corrupt person YAML as well.
    std::fs::write(person.join("config.yaml"), "version: 999\n").unwrap();

    // Daemon boot config loading stays tolerant so clients can connect and repair config.
    let boot_cfg = load_effective_config(&repo, &person, &tmp.path().join("home"));
    assert!(boot_cfg.run.agent_profiles.is_empty());

    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        repo.clone(),
        person.clone(),
        data,
        forge,
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
    let disp = Dispatcher::new(
        Arc::new(engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();

    // Local `config.check` reports invalid layers without returning Err.
    let local_chk: WorkflowCheckView = serde_json::from_value(
        call_rpc(&disp, &local_admin(), "config.check", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!local_chk.ok);
    let effort_diag = local_chk
        .diagnostics
        .iter()
        .find(|d| d.rule == "invalid-effort")
        .expect("expected invalid-effort diagnostic");
    for valid_level in ["low", "medium", "high", "xhigh", "max"] {
        assert!(
            effort_diag.fix.contains(valid_level),
            "invalid-effort fix must preserve valid claude effort `{valid_level}`, got: {:?}",
            effort_diag.fix
        );
    }

    // Local `run.preflight` reports ConfigInvalid with preserved fix; `run.start` fails closed.
    let local_pf: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "run.preflight",
            json!({ "workflow": "demo" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!local_pf.ok());
    let proj_issue = local_pf
        .issues
        .iter()
        .find(|i| {
            matches!(
                i.kind,
                PreflightIssueKind::ConfigInvalid { ref scope, .. } if scope == "project"
            )
        })
        .expect("expected project ConfigInvalid issue");
    assert!(
        proj_issue.fix.contains("xhigh") && proj_issue.fix.contains("max"),
        "preflight ConfigInvalid must preserve actionable effort fix, got: {:?}",
        proj_issue.fix
    );

    let start_err = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "demo" }),
    )
    .await
    .expect_err("corrupt config must refuse run.start");
    assert_eq!(start_err.code, ErrorCode::Refused);
    assert_eq!(
        PreflightReport::of_refusal(&start_err).as_ref(),
        Some(&local_pf),
        "run.start is refused by the launch report run.preflight gives"
    );

    // Remote `config.check`, `run.preflight`, and `run.start` NEVER leak host absolute paths!
    let host_abs = repo.display().to_string();
    let person_abs = person.display().to_string();
    let remote_chk: WorkflowCheckView = serde_json::from_value(
        call_rpc(&disp, &remote_admin(), "config.check", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!remote_chk.ok);
    for diag in &remote_chk.diagnostics {
        assert!(
            !diag.message.contains(&host_abs) && !diag.message.contains(&person_abs),
            "remote config.check leaked host path: {:?}",
            diag
        );
    }

    let remote_pf: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &remote_admin(),
            "run.preflight",
            json!({ "workflow": "demo" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!remote_pf.ok());
    let mut saw_project_invalid = false;
    for issue in &remote_pf.issues {
        if let PreflightIssueKind::ConfigInvalid {
            scope,
            path,
            line,
            column,
        } = &issue.kind
        {
            assert!(!path.contains(&host_abs));
            assert!(!path.contains(&person_abs));
            if scope == "project" {
                saw_project_invalid = true;
                assert_eq!(path, ".yunta/config.yaml");
            } else {
                assert_eq!(scope, "server");
                assert_eq!(path, "<redacted>");
                assert_eq!(*line, None);
                assert_eq!(*column, None);
            }
        }
    }
    assert!(
        saw_project_invalid,
        "remote run.preflight must include at least one project ConfigInvalid issue"
    );

    let remote_start_err = call_rpc(
        &disp,
        &remote_admin(),
        "run.start",
        json!({ "workflow": "demo" }),
    )
    .await
    .expect_err("remote corrupt config must refuse run.start");
    assert_eq!(remote_start_err.code, ErrorCode::Refused);
    assert_eq!(
        PreflightReport::of_refusal(&remote_start_err).as_ref(),
        Some(&remote_pf),
        "a remote run.start is refused by the redacted report a remote run.preflight gives"
    );
    let remote_refusal = serde_json::to_string(&remote_start_err).unwrap();
    assert!(!remote_refusal.contains(&host_abs) && !remote_refusal.contains(&person_abs));
}

#[tokio::test]
async fn org_policy_enforces_models_and_providers_across_primary_fallback_call_resume_session_and_merge_repair(
) {
    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "policy");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        r#"version: 1
agent_profiles:
  auto-agent-profile:
    provider: claude
  pinned-ok:
    provider: claude
    model: claude-opus-4-6
  pinned-with-bad-fallback:
    provider: claude
    model: claude-opus-4-6
    fallback: [bad-codex]
  bad-codex:
    provider: codex
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/auto-wf.yaml"),
        simple_agent_workflow("auto-agent-profile"),
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/fallback-wf.yaml"),
        simple_agent_workflow("pinned-with-bad-fallback"),
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/parent-call.yaml"),
        r#"version: 1
description: Calls child workflow with disallowed agent profile
defaults:
  on_failure: { "*": ask }
nodes:
  invoke:
    kind: call
    workflow: auto-wf
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/good-wf.yaml"),
        simple_agent_workflow("pinned-ok"),
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/merge-repair.yaml"),
        simple_agent_workflow("auto-agent-profile"),
    )
    .unwrap();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person,
            data,
            forge.clone(),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let session_opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let opens_clone = Arc::clone(&session_opens);
    let counted: ProviderFactory = Arc::new(move |kind| {
        opens_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (ProtocolTestProvider::auto_fulfill_factory())(kind)
    });
    engine.set_provider_factory(Arc::clone(&counted));
    // Claude Code listed its models and does not say which one it runs by default.
    let cli = Some(KnownCli::Claude);
    let opus = ListedModel {
        id: "claude-opus-4-6".into(),
        ..ListedModel::default()
    };
    engine.record_models(
        &HostConfig::default(),
        &ProviderId::parse("claude").unwrap(),
        ProviderModels {
            cli,
            default_model: None,
            models: models(cli, vec![opus]),
        },
    );
    let disp = Dispatcher::new(
        Arc::clone(&engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();

    let policy = OrgPolicy {
        providers_allow: vec!["claude".to_string()],
        models_allow: vec!["claude-opus-4-6".to_string()],
        ..OrgPolicy::default()
    };
    let now_ms = jiff::Timestamp::now().as_millisecond();
    disp.policy()
        .save_policy(policy.clone(), now_ms, None, false)
        .unwrap();
    engine.set_active_policy(Some(policy));

    // 1. Primary auto agent profile (`model: None`) refused in BOTH `run.preflight` AND `run.start`.
    let pf_auto: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "run.preflight",
            json!({ "workflow": "auto-wf" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!pf_auto.ok());
    assert!(pf_auto.issues.iter().any(|i| matches!(
        &i.kind,
        PreflightIssueKind::PolicyDenied { rule } if rule == "policy_model_pin_required"
    )));
    let start_auto_err = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "auto-wf" }),
    )
    .await
    .expect_err("auto agent profile under models_allow must be refused");
    assert_eq!(start_auto_err.code, ErrorCode::Refused);
    assert_eq!(
        PreflightReport::of_refusal(&start_auto_err).as_ref(),
        Some(&pf_auto)
    );

    // 2. Transitive `AgentProfile.fallback` chain refused in BOTH `run.preflight` AND `run.start`.
    let pf_fb: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "run.preflight",
            json!({ "workflow": "fallback-wf" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!pf_fb.ok());
    // The fallback's provider is the policy's refusal, in the launch value's words.
    assert!(
        pf_fb.issues.iter().any(|i| matches!(
            &i.kind,
            PreflightIssueKind::PolicyDenied { rule } if rule == "policy_provider_denied"
        ) && i.message.contains("`codex`")),
        "{:?}",
        pf_fb.issues
    );
    let start_fb_err = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "fallback-wf" }),
    )
    .await
    .expect_err("disallowed transitive fallback agent profile must be refused");
    assert_eq!(start_fb_err.code, ErrorCode::Refused);
    assert_eq!(
        PreflightReport::of_refusal(&start_fb_err).as_ref(),
        Some(&pf_fb)
    );

    // 3. Transitive `NodeKind::Call` child workflow refused in BOTH `run.preflight` AND `run.start`.
    let pf_call: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "run.preflight",
            json!({ "workflow": "parent-call" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!pf_call.ok());
    assert!(pf_call.issues.iter().any(|i| matches!(
        &i.kind,
        PreflightIssueKind::PolicyDenied { rule } if rule == "policy_model_pin_required"
    )));
    let start_call_err = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "parent-call" }),
    )
    .await
    .expect_err("disallowed called child workflow agent profile must be refused");
    assert_eq!(start_call_err.code, ErrorCode::Refused);
    assert_eq!(
        PreflightReport::of_refusal(&start_call_err).as_ref(),
        Some(&pf_call)
    );

    // 4. Bare-provider `run.resume --agent-profile codex` (not in `config.agent_profiles`) fails closed, for a
    //    run whose step failed and is there to take.
    let quota = ProtocolTestMode::AlwaysQuotaExhausted;
    engine.set_provider_factory(ProtocolTestProvider::factory(
        quota,
        TestProviderTrace::new(),
    ));
    let failed_run = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "good-wf" }),
    )
    .await
    .unwrap();
    engine.set_provider_factory(counted);
    let resume_err = call_rpc(
        &disp,
        &local_admin(),
        "run.resume",
        json!({ "run_id": failed_run["id"], "agent_profile_override": "codex" }),
    )
    .await
    .expect_err("bare-provider run.resume --agent-profile codex must fail closed");
    assert_eq!(resume_err.code, ErrorCode::Refused);
    assert_eq!(resume_err.rule.as_deref(), Some("policy_provider_denied"));

    let good_run_val = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({ "workflow": "good-wf" }),
    )
    .await
    .unwrap();
    let good_run_id = good_run_val["id"].as_str().unwrap().to_string();
    let other_parent = call_rpc(
        &disp,
        &local_admin(),
        "run.start",
        json!({"workflow": "good-wf"}),
    )
    .await
    .unwrap();
    // 5. `merge_queue` repair child run fails closed under `Engine.active_policy`.
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git-head"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    // Exercise policy on a real red check. An unavailable checkout must pause.
    let policy_config = repo.join(".yunta/config.yaml");
    let initial = std::fs::read_to_string(&policy_config).unwrap();
    std::fs::write(
        policy_config,
        format!("{initial}\nguards: [reject]\ncommands:\n  reject:\n    cmd: 'exit 1'\n"),
    )
    .unwrap();
    git.run(&repo, &["add", ".yunta/config.yaml"]).unwrap();
    git.run(&repo, &["commit", "-m", "Require guard on target"])
        .unwrap();
    git.run(&repo, &["branch", "feature"]).unwrap();
    let head_sha = git.rev_parse(&repo, "HEAD").unwrap();
    let mq_cfg = yunta_domain::merge_queue::MergeQueueConfig {
        max_repairs: 2,
        ..yunta_domain::merge_queue::MergeQueueConfig::default()
    };
    let _ = engine.set_merge_queue_config(mq_cfg);
    use yunta_forge::port::{ForgePort, PullRequestSpec};
    let open = |head: &str| {
        forge
            .open_pull_request(
                &PullRequestSpec {
                    head_branch: head.into(),
                    base_branch: "main".into(),
                    title: "Check policy".into(),
                    body: String::new(),
                    draft: false,
                },
                &head_sha,
            )
            .unwrap()
            .number
    };
    let missing = open("missing-branch");
    let existing = open("feature");
    let _enqueued = call_rpc(
        &disp,
        &local_admin(),
        "merge_queue.enqueue",
        json!({
            "project_id": "default",
            "run_id": good_run_id,
            "pr_number": missing,
            "branch_name": "missing-branch",
            "target_branch": "main",
            "pr_head_sha": head_sha,
            "approval_basis_sha": head_sha,
            "priority": "normal"
        }),
    )
    .await
    .unwrap();
    let runs_before_mq = engine.list_runs().unwrap().len();
    let unavailable = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unavailable.state, MergeQueueItemState::Paused);
    assert_eq!(unavailable.repair_count, 0);
    assert_eq!(engine.list_runs().unwrap().len(), runs_before_mq);
    call_rpc(
        &disp,
        &local_admin(),
        "merge_queue.enqueue",
        json!({
            "project_id": "default",
            "run_id": other_parent["id"],
            "pr_number": existing,
            "branch_name": "feature",
            "target_branch": "main",
            "pr_head_sha": head_sha,
            "approval_basis_sha": head_sha,
            "priority": "normal"
        }),
    )
    .await
    .unwrap();
    let mq_evicted = engine
        .merge_queue_reconcile_next(Some("default"))
        .await
        .expect(
            "permanent policy refusal on merge repair must evict cleanly instead of blocking queue",
        )
        .expect("evicted merge queue item");
    assert_eq!(mq_evicted.state, MergeQueueItemState::Evicted);
    assert!(
        mq_evicted
            .eviction_reason
            .as_deref()
            .is_some_and(|r| r.contains("policy_model_pin_required")),
        "eviction reason must record exact policy rule, got: {:?}",
        mq_evicted.eviction_reason
    );
    assert_eq!(engine.list_runs().unwrap().len(), runs_before_mq);
    // Subsequent reconciliation must advance cleanly rather than looping on the refused item.
    assert!(
        engine
            .merge_queue_reconcile_next(Some("default"))
            .await
            .unwrap()
            .is_none(),
        "queue must advance past evicted item instead of retrying forever"
    );

    // 6. Direct `exec_loop/session.rs` authoritative guard: start a run with a gate under permissive
    //    policy, then tighten `Engine.active_policy` before resolving the gate -> 0 new sessions open!
    std::fs::write(
        repo.join(".yunta/workflows/gated-auto.yaml"),
        r#"version: 1
description: Gate then auto agent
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
    role: auto-agent-profile
    permissions: read
    prompt: Execute after approval.
    criteria:
      - expect: 'open("major") == 0'
        proves: No major findings remain
"#,
    )
    .unwrap();
    engine.set_active_policy(None);
    let gated_run = engine
        .start_run(
            &yunta_protocol::methods::RunRequest {
                workflow: "gated-auto".to_string(),
                ..Default::default()
            },
            Actor::engine(),
        )
        .await
        .unwrap();
    let dec_id = gated_run.decisions[0].id.clone();

    // Now install strict policy right before resolving the gate so continuation policy refuses
    // before consuming the gate or opening any provider session.
    engine.set_active_policy(Some(OrgPolicy {
        providers_allow: vec!["claude".to_string()],
        models_allow: vec!["claude-opus-4-6".to_string()],
        ..OrgPolicy::default()
    }));
    let opens_before_session = session_opens.load(std::sync::atomic::Ordering::SeqCst);
    let gate_err = engine
        .resolve_decision(
            &yunta_protocol::methods::DecisionResolveParams {
                run_id: gated_run.id.clone(),
                decision_id: dec_id,
                option: yunta_domain::id::OptionId::parse("go").unwrap(),
                text: None,
                answers: Default::default(),
                model: None,
                expected_revision: None,
                notes: Vec::new(),
                outside_plan: None,
            },
            Actor::person("approver", Surface::Cli),
        )
        .await
        .expect_err(
            "tightened org policy must refuse gate continuation before opening any provider session",
        );
    assert_eq!(gate_err.code, ErrorCode::Refused);
    assert_eq!(gate_err.rule.as_deref(), Some("policy_model_pin_required"));
    let opens_after_session = session_opens.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        opens_after_session, opens_before_session,
        "continuation and session guards must refuse before opening any provider session when active policy denies model"
    );
    let after_gate = engine.get_run(&gated_run.id).unwrap();
    assert_ne!(after_gate.status, yunta_domain::event::RunStatus::Finished);
}

#[cfg(unix)]
type RecordedSpecTuple = (Option<String>, Option<String>, Option<String>);

#[cfg(unix)]
struct ModelAndResumeRecordingDriver {
    resolved_model: String,
    resume_handle: String,
    seen_specs: Arc<Mutex<Vec<RecordedSpecTuple>>>,
    turn_count: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(unix)]
struct RecordingControl {
    resume_handle: String,
    tx: tokio::sync::mpsc::UnboundedSender<Turn>,
}

#[cfg(unix)]
impl SessionControl for RecordingControl {
    fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
        let tx = self.tx.clone();
        Box::pin(async move {
            tx.send(turn)
                .map_err(|e| ProviderError::Protocol(format!("closed: {e}")))
        })
    }
    fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }
    fn resume_handle(&self) -> Option<String> {
        Some(self.resume_handle.clone())
    }
}

#[cfg(unix)]
impl ProviderRuntime for ModelAndResumeRecordingDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn open<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<Session, ProviderError>> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        use tokio::net::UnixStream;

        let resolved_model = self.resolved_model.clone();
        let resume_handle = self.resume_handle.clone();
        let seen_specs = Arc::clone(&self.seen_specs);
        let turn_count = Arc::clone(&self.turn_count);
        Box::pin(async move {
            seen_specs.lock().unwrap().push((
                spec.model.clone(),
                spec.effort.clone(),
                spec.resume_handle.clone(),
            ));
            let (turn_tx, mut turn_rx) = tokio::sync::mpsc::unbounded_channel::<Turn>();
            let (ev_tx, ev_rx) = tokio::sync::mpsc::channel::<SessionEvent>(32);
            let mcp_socket = spec.mcp_socket.clone();
            tokio::spawn(async move {
                // Names the model after the session opened, as the `init` of Claude Code does.
                let named = ModelReport::of(resolved_model);
                let _ = ev_tx
                    .send(SessionEvent::model(spec.policy.as_ref(), named))
                    .await;
                while let Some(turn) = turn_rx.recv().await {
                    let ord = turn_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if ord == 0 {
                        // Park the session via `ask` MCP tool over the run-tool Unix socket.
                        if let Some(sock) = &mcp_socket {
                            let stream = UnixStream::connect(sock)
                                .await
                                .expect("connect run tool socket");
                            let (rd, mut wr) = stream.into_split();
                            let mut reader = BufReader::new(rd);
                            let init = json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "method": "initialize",
                                "params": {
                                    "protocolVersion": "2025-06-18",
                                    "capabilities": {},
                                    "clientInfo": { "name": "auto-model-test", "version": "0.1.0" }
                                }
                            });
                            wr.write_all(format!("{init}\n").as_bytes()).await.unwrap();
                            wr.flush().await.unwrap();
                            let mut line = String::new();
                            let _ = reader.read_line(&mut line).await.unwrap();
                            wr.write_all(
                                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
                            )
                            .await
                            .unwrap();
                            wr.flush().await.unwrap();
                            let ask = json!({
                                "jsonrpc": "2.0",
                                "id": 2,
                                "method": "tools/call",
                                "params": {
                                    "name": "ask",
                                    "arguments": {
                                        "questions": [{
                                            "id": "confirm",
                                            "text": "Proceed?",
                                            "type": "bool",
                                            "required": true
                                        }]
                                    }
                                }
                            });
                            wr.write_all(format!("{ask}\n").as_bytes()).await.unwrap();
                            wr.flush().await.unwrap();
                            line.clear();
                            let _ = reader.read_line(&mut line).await.unwrap();
                        }
                    }
                    let _ = ev_tx
                        .send(SessionEvent::TurnEnded {
                            turn_id: turn.id,
                            stop_reason: StopReason::EndTurn,
                            usage: Some(TurnUsage::default()),
                            response_text: "done".to_string(),
                        })
                        .await;
                }
                let _ = ev_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
            });
            Ok(Session {
                control: Arc::new(RecordingControl {
                    resume_handle,
                    tx: turn_tx,
                }),
                events: ev_rx,
                capabilities: CapabilitySet {
                    resume: true,
                    ..CapabilitySet::default()
                },
                backend: yunta_domain::launch::SandboxBackend::External,
            })
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn async_model_resolved_updates_run_view_and_receipt_and_parked_resume_matches_auto_and_alias(
) {
    for (label, cfg_model_line, expected_spec_model, handle) in [
        ("auto", "", None, "handle-auto-1"),
        (
            "alias",
            "    model: sonnet\n",
            Some("sonnet".to_string()),
            "handle-alias-1",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo = init_empty_git_repo(&tmp, label);
        let person = tmp.path().join("person");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            format!(
                "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n{cfg_model_line}    effort: high\n"
            ),
        )
        .unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/demo.yaml"),
            simple_agent_workflow("builder"),
        )
        .unwrap();

        let forge: Arc<dyn yunta_forge::port::ForgePort> = Arc::new(InMemoryForge::new());
        let engine = Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::clone(&forge),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let seen_specs = Arc::new(Mutex::new(Vec::new()));
        let turn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_factory = || {
            let seen_clone = Arc::clone(&seen_specs);
            let turns_clone = Arc::clone(&turn_count);
            let handle_str = handle.to_string();
            Arc::new(move |_: ProviderKind| -> Box<dyn ProviderRuntime> {
                Box::new(ModelAndResumeRecordingDriver {
                    resolved_model: "claude-sonnet-5-5".to_string(),
                    resume_handle: handle_str.clone(),
                    seen_specs: Arc::clone(&seen_clone),
                    turn_count: Arc::clone(&turns_clone),
                })
            })
        };
        engine.set_provider_factory(make_factory());

        // First run parks on `ask` question; verify async `SessionModelResolved` updated `RunView`.
        let parked = engine
            .start_run(
                &yunta_protocol::methods::RunRequest {
                    workflow: "demo".to_string(),
                    ..Default::default()
                },
                Actor::engine(),
            )
            .await
            .unwrap();
        assert_eq!(
            parked.sessions.first().map(|s| s.model.as_str()),
            Some("claude-sonnet-5-5"),
            "{label}: RunView.sessions[0].model must update to concrete resolved model"
        );
        let dec = parked
            .decisions
            .iter()
            .find(|d| d.open)
            .expect("must have parked question decision")
            .id
            .clone();

        // Simulate a real daemon restart: drop the first Engine and reopen fresh from SQLite.
        drop(engine);
        let restarted = Engine::open(
            repo,
            person,
            data,
            forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        restarted.set_provider_factory(make_factory());

        // Answer question after restart -> session must resume natively with original handle
        // despite resolved concrete model and without spurious handover degradation!
        let mut answers = std::collections::BTreeMap::new();
        answers.insert("confirm".to_string(), json!(true));
        let finished = restarted
            .resolve_decision(
                &yunta_protocol::methods::DecisionResolveParams {
                    run_id: parked.id.clone(),
                    decision_id: dec,
                    option: yunta_domain::id::OptionId::parse("answer").unwrap(),
                    text: None,
                    answers,
                    model: None,
                    expected_revision: None,
                    notes: Vec::new(),
                    outside_plan: None,
                },
                Actor::person("reviewer", Surface::Cli),
            )
            .await
            .unwrap();
        assert_eq!(finished.status, yunta_domain::event::RunStatus::Finished);

        let recorded = seen_specs.lock().unwrap().clone();
        assert_eq!(
            recorded.len(),
            2,
            "{label}: expected initial open + native resume across daemon restart"
        );
        assert_eq!(
            recorded[0],
            (expected_spec_model.clone(), Some("high".to_string()), None)
        );
        assert_eq!(
            recorded[1],
            (
                expected_spec_model,
                Some("high".to_string()),
                Some(handle.to_string())
            ),
            "{label}: parked session must natively resume across restart with saved handle"
        );

        let events = restarted.events_for_run(&parked.id).unwrap();
        assert!(
            !events.iter().any(|e| matches!(
                &e.body,
                yunta_domain::event::EventBody::CapabilityDegraded { capability, .. }
                    if capability == "resume"
            )),
            "{label}: native resume across daemon restart must not emit resume CapabilityDegraded"
        );

        let receipt = restarted.get_receipt(&parked.id).unwrap();
        assert_eq!(
            receipt.sessions.first().map(|s| s.model.as_str()),
            Some("claude-sonnet-5-5"),
            "{label}: Receipt.sessions[0].model must reflect concrete resolved model"
        );
    }
}

/// Provider status carries the agent profile's icon and keeps its instructions private.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn config_save_rbac_remote_viewer_provider_models_and_lossless_config_migration_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "mig");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let project_yaml = r#"# Team config comment
version: 1
providers:
  local: { acp: [/private/path/to/agent, private-argument], hosts: [api.example.com, "https://secret@private.invalid"] }
agent_profiles:
  specialist: { provider: local, model: custom-fixed, icon: fox, personality: Check edge cases. }
  builder:
    # Starter pin to remove
    provider: claude
    model: claude-sonnet-4-6
    effort: high
  pinned-custom:
    provider: claude
    model: claude-custom-pinned-9
    fallback: [builder]
commands:
  test:
    cmd: cargo test
"#;
    std::fs::write(repo.join(".yunta/config.yaml"), project_yaml).unwrap();
    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nagent_profiles:\n  personal:\n    provider: codex\n    model: gpt-5.3-codex\n",
    )
    .unwrap();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        repo.clone(),
        person.clone(),
        data,
        forge,
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    let shadow = yunta_domain::config::parse_config(
        r#"version: 1
providers:
  claude: {acp: [/private/agent, private-argument], hosts: [api.example.com]}
  team: {cli: claude, command: [/private/wrapper, private-argument], hosts: [api.example.com, api.anthropic.com]}
agent_profiles:
  custom: {provider: claude, model: haiku}
  fast: {provider: team, model: haiku}
"#,
        ConfigScope::Project,
    )
    .unwrap()
    .config;
    let statuses = engine.provider_statuses_for(&shadow);
    let custom = statuses.iter().find(|p| p.id == "claude").unwrap();
    assert_eq!(custom.binary, "agent");
    // An agent the profile names has no families: its `haiku` is one model.
    assert_eq!(custom.agent_profile_models["custom"].label, "haiku");
    let team = statuses.iter().find(|p| p.id == "team").unwrap();
    assert_eq!(team.binary, "wrapper");
    assert_eq!(team.agent_profile_models["fast"].label, "Latest Haiku");
    assert_eq!(custom.hosts, ["api.example.com"]);
    assert!(team.hosts.iter().any(|h| h == "api.example.com"));
    assert_eq!(
        team.hosts
            .iter()
            .filter(|h| *h == "api.anthropic.com")
            .count(),
        1
    );
    let disp = Dispatcher::new(
        Arc::new(engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();

    // 1. `Method::ConfigSave` requires Role::Admin; Runner is refused and remote Admin person is forbidden.
    assert_eq!(Method::ConfigSave.min_role(), Role::Admin);
    let forbidden = call_rpc(
        &disp,
        &remote_admin(),
        "config.edit",
        json!({"scope":"person","source":"version: 1\n"}),
    )
    .await
    .unwrap_err();
    assert_eq!(forbidden.code, ErrorCode::Forbidden);
    let preview = call_rpc(
        &disp,
        &remote_viewer(),
        "config.edit",
        json!({"scope":"project","source":"version: 1\n","edits":[{"op":"set","path":["metrics","enabled"],"value":false}]}),
    )
    .await
    .unwrap();
    assert_eq!(preview["values"]["metrics"]["enabled"], false);
    assert!(!preview.to_string().contains("private-argument"));
    assert_eq!(
        std::fs::read_to_string(repo.join(".yunta/config.yaml")).unwrap(),
        project_yaml
    );
    let runner_save_err = call_rpc(
        &disp,
        &remote_runner(),
        "config.save",
        json!({
            "scope": "project",
            "source": "version: 1\n",
            "expected": { "kind": "absent" }
        }),
    )
    .await
    .expect_err("Runner calling config.save must receive Forbidden");
    assert_eq!(runner_save_err.code, ErrorCode::Forbidden);

    let remote_person_err = call_rpc(
        &disp,
        &remote_admin(),
        "config.save",
        json!({
            "scope": "person",
            "source": "version: 1\n",
            "expected": { "kind": "absent" }
        }),
    )
    .await
    .expect_err("remote Admin saving person config must be Forbidden");
    assert_eq!(remote_person_err.code, ErrorCode::Forbidden);
    assert_eq!(
        remote_person_err.rule.as_deref(),
        Some("remote_person_config_forbidden")
    );

    // 2. A remote `Viewer` reads what there is: nothing yet, each provider with why.
    let viewer_models: Vec<ProviderModelsView> = serde_json::from_value(
        call_rpc(&disp, &remote_viewer(), "provider.models", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    let read: Vec<_> = viewer_models
        .iter()
        .map(|view| {
            (
                view.provider_name.as_str(),
                view.source,
                view.note.as_deref(),
            )
        })
        .collect();
    let unavailable = ModelListSource::Unavailable;
    let once = |name: &str| {
        format!("The models of {name} are listed once someone looks for them on the machine that runs Yunta.")
    };
    assert_eq!(
        read,
        [
            (
                "Claude Code",
                unavailable,
                Some(once("Claude Code").as_str())
            ),
            ("Codex", unavailable, Some(once("Codex").as_str())),
            (
                "Antigravity",
                unavailable,
                Some(once("Antigravity").as_str())
            ),
            (
                "local",
                unavailable,
                Some(
                    "local does not list its models, so they appear here as its sessions run them."
                )
            ),
        ]
    );

    // 3. `migration.plan` surfaces both project & person locally, hides person remotely!
    let local_plan: MigrationPlanView = serde_json::from_value(
        call_rpc(&disp, &local_admin(), "migration.plan", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(local_plan.ready);
    assert!(!local_plan.maintenance_mode);
    let proj_item = local_plan
        .items
        .iter()
        .find(|i| i.id == "config.project.auto_models")
        .expect("project auto_models advisory item");
    let status = call_rpc(&disp, &remote_viewer(), "provider.status", json!({}))
        .await
        .unwrap();
    assert!(!status.to_string().contains("personal"));
    assert!(!status.to_string().contains("secret@private"));
    assert!(status.to_string().contains("api.example.com"));
    assert!(status.to_string().contains("pinned-custom"));
    let local = call_rpc(&disp, &local_admin(), "provider.status", json!({}))
        .await
        .unwrap();
    // The binary a provider names is a path only this machine may see: a remote reader gets
    // neither it nor its arguments, while the local reader's launch issue names the path the
    // person wrote, as the launch's refusal does.
    assert!(!status.to_string().contains("/private/path"));
    for report in [local, status] {
        let custom = report
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "local")
            .unwrap();
        let specialist = &custom["agent_profile_models"]["specialist"];
        assert_eq!(specialist["rule"]["id"], "custom-fixed");
        assert_eq!(specialist["icon"], "fox");
        assert!(!report.to_string().contains("Check edge cases."));
        assert_eq!(custom["binary"], "agent");
        assert!(!report.to_string().contains("private-argument"));
    }
    let preflight = call_rpc(
        &disp,
        &local_admin(),
        "run.preflight",
        json!({"workflow":"missing"}),
    )
    .await
    .unwrap();
    let warnings = preflight["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0], proj_item.summary);
    assert!(proj_item.summary.contains("builder (claude-sonnet-4-6)"));
    assert!(
        !proj_item.summary.contains("personal") && !proj_item.summary.contains("pinned-custom")
    );
    assert_eq!(proj_item.domain, MigrationDomain::ConfigYaml);
    assert_eq!(proj_item.severity, MigrationSeverity::Advisory);
    assert_eq!(proj_item.risk, MigrationRisk::UserFileEdit);
    assert!(proj_item.expected_revision.is_some());
    assert!(
        local_plan
            .items
            .iter()
            .any(|i| i.id == "config.person.auto_models"),
        "local plan must include person auto_models item"
    );

    let remote_plan: MigrationPlanView = serde_json::from_value(
        call_rpc(&disp, &remote_admin(), "migration.plan", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        !remote_plan
            .items
            .iter()
            .any(|i| i.id.starts_with("config.person.")),
        "remote plan must hide config.person.* items"
    );
    assert!(remote_plan
        .items
        .iter()
        .any(|i| i.id == "config.project.auto_models" && i.target == ".yunta/config.yaml"));

    // 4. CAS conflict on stale `expected_revisions`, then lossless apply preserving comments & custom pins!
    let conflict_err = call_rpc(
        &disp,
        &local_admin(),
        "migration.apply",
        json!({
            "ids": ["config.project.auto_models"],
            "expected_revisions": { "config.project.auto_models": "0000stale" }
        }),
    )
    .await
    .expect_err("stale expected_revision must conflict");
    assert_eq!(conflict_err.code, ErrorCode::Conflict);

    let expected_rev = proj_item.expected_revision.clone().unwrap();
    let apply_res: MigrationApplyResult = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "migration.apply",
            json!({
                "ids": ["config.project.auto_models"],
                "expected_revisions": { "config.project.auto_models": expected_rev }
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(apply_res.ok);
    assert_eq!(apply_res.applied.len(), 1);
    assert_eq!(apply_res.applied[0].id, "config.project.auto_models");
    assert!(!apply_res
        .remaining
        .iter()
        .any(|i| i.id == "config.project.auto_models"));

    let updated = std::fs::read_to_string(repo.join(".yunta/config.yaml")).unwrap();
    assert!(updated.contains("# Team config comment"));
    assert!(updated.contains("# Starter pin to remove"));
    assert!(!updated.contains("claude-sonnet-4-6"));
    assert!(updated.contains("claude-custom-pinned-9"));
    assert!(updated.contains("effort: high"));
    assert!(updated.contains("fallback: [builder]"));
    assert!(updated.contains("icon: fox"));
    assert!(updated.contains("personality: Check edge cases."));
    assert!(updated.contains("cmd: cargo test"));
}

#[test]
fn sanitize_config_layer_error_redacts_server_layers_and_project_abs_paths_remotely() {
    let project_state = ConfigLayerLoadState::Invalid {
        path: PathBuf::from("/srv/repos/acme/.yunta/config.yaml"),
        rule: "invalid-effort".to_string(),
        message: "error in /srv/repos/acme/.yunta/config.yaml: invalid effort".to_string(),
        fix: Some("edit /srv/repos/acme/.yunta/config.yaml to use low|medium|high".to_string()),
        line: Some(4),
        column: Some(12),
        length: Some(5),
    };
    let local_proj = sanitize_config_layer_error(ConfigScope::Project, &project_state, false)
        .expect("local project error");
    assert_eq!(local_proj.scope, "project");
    assert_eq!(local_proj.path, "/srv/repos/acme/.yunta/config.yaml");
    assert_eq!(local_proj.line, Some(4));

    let remote_proj = sanitize_config_layer_error(ConfigScope::Project, &project_state, true)
        .expect("remote project error");
    assert_eq!(remote_proj.scope, "project");
    assert_eq!(remote_proj.path, ".yunta/config.yaml");
    assert!(!remote_proj.message.contains("/srv/repos/acme"));
    assert!(remote_proj
        .fix
        .as_deref()
        .is_some_and(|f| !f.contains("/srv/repos/acme") && f.contains(".yunta/config.yaml")));

    for server_scope in [
        ConfigScope::Machine,
        ConfigScope::Person,
        ConfigScope::Organization,
    ] {
        let state = ConfigLayerLoadState::Invalid {
            path: PathBuf::from("/etc/yunta/config.yaml"),
            rule: "io".to_string(),
            message: "permission denied on /etc/yunta/config.yaml".to_string(),
            fix: Some("chmod 644 /etc/yunta/config.yaml".to_string()),
            line: Some(1),
            column: Some(1),
            length: Some(3),
        };
        let remote_srv = sanitize_config_layer_error(server_scope, &state, true)
            .expect("remote server layer error");
        assert_eq!(remote_srv.scope, "server");
        assert_eq!(remote_srv.path, "<redacted>");
        assert_eq!(remote_srv.rule, "config_invalid");
        assert_eq!(remote_srv.line, None);
        assert_eq!(remote_srv.column, None);
        assert!(!remote_srv.message.contains("/etc/yunta"));
        assert!(remote_srv
            .fix
            .as_deref()
            .is_some_and(|f| !f.contains("/etc/yunta")));
    }
}

#[tokio::test]
async fn unreadable_config_ingestion_fail_closed_cross_layer_effort_and_missing_agent_profile_errors(
) {
    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "io-and-ingest");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/demo.yaml"),
        simple_agent_workflow("builder"),
    )
    .unwrap();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data,
            forge,
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(
        Arc::clone(&engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();

    // 1. Uninitialized repo refuses `ingestion.submit` fail-closed with `project_not_initialized`.
    let ingest_uninit = call_rpc(
        &disp,
        &local_admin(),
        "ingestion.submit",
        json!({
            "envelope": {
                "source": "tracker",
                "external_id": "acme/repo#1",
                "fingerprint": "fp-uninit",
                "idempotency_key": "k-uninit",
                "target": { "project_id": "default", "workflow": "demo", "priority": "normal" },
                "trigger_actor": { "external_account_id": "alice" },
                "content_trust": "internal",
                "payload": {
                    "title": "Test",
                    "body_markdown": "Body",
                    "labels": [],
                    "artifacts": []
                }
            }
        }),
    )
    .await
    .expect_err("ingestion.submit must fail closed on uninitialized repo");
    assert_eq!(ingest_uninit.code, ErrorCode::Refused);
    assert_eq!(
        ingest_uninit.rule.as_deref(),
        Some("project_not_initialized")
    );

    // 2. Unreadable `.yunta/config.yaml` (directory -> EISDIR) reports `io` / `config_invalid`,
    //    never silently downgraded to `project_not_initialized`.
    std::fs::create_dir_all(repo.join(".yunta/config.yaml")).unwrap();
    let io_chk: WorkflowCheckView = serde_json::from_value(
        call_rpc(&disp, &local_admin(), "config.check", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!io_chk.ok);
    assert!(
        io_chk.diagnostics.iter().any(|d| d.rule == "io"),
        "unreadable config.yaml must report `io`, got: {:?}",
        io_chk.diagnostics
    );
    assert!(
        !io_chk
            .diagnostics
            .iter()
            .any(|d| d.rule == "project_not_initialized"),
        "unreadable config.yaml must not be reported as project_not_initialized"
    );
    let ingest_io = call_rpc(
        &disp,
        &local_admin(),
        "ingestion.submit",
        json!({
            "envelope": {
                "source": "tracker",
                "external_id": "acme/repo#2",
                "fingerprint": "fp-io",
                "idempotency_key": "k-io",
                "target": { "project_id": "default", "workflow": "demo", "priority": "normal" },
                "trigger_actor": { "external_account_id": "alice" },
                "content_trust": "internal",
                "payload": {
                    "title": "Test",
                    "body_markdown": "Body",
                    "labels": [],
                    "artifacts": []
                }
            }
        }),
    )
    .await
    .expect_err("ingestion.submit must fail closed on unreadable config");
    assert_eq!(ingest_io.code, ErrorCode::Refused);
    assert_eq!(ingest_io.rule.as_deref(), Some("config_invalid"));
    std::fs::remove_dir_all(repo.join(".yunta/config.yaml")).unwrap();

    // 3. Cross-layer custom provider `cli: antigravity` in person config + invalid effort `max` on
    //    a fallback-only agent profile, and on a model of a list, in project config is caught by BOTH
    //    `config.check` AND `run.preflight`.
    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nproviders:\n  corp-agy:\n    cli: antigravity\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        r#"version: 1
agent_profiles:
  builder:
    provider: claude
    fallback: [backup, corp-agy/gemini-4-neon:max]
  backup:
    provider: corp-agy
    effort: max
"#,
    )
    .unwrap();
    let cross_chk: WorkflowCheckView = serde_json::from_value(
        call_rpc(&disp, &local_admin(), "config.check", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!cross_chk.ok);
    for agent_profile in ["`backup`", "`builder`"] {
        assert!(
            cross_chk
                .diagnostics
                .iter()
                .any(|d| d.rule == "invalid-effort" && d.message.contains(agent_profile)),
            "config.check must catch the cross-layer invalid effort of {agent_profile}: {:?}",
            cross_chk.diagnostics
        );
    }
    let cross_pf: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "run.preflight",
            json!({ "workflow": "demo" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!cross_pf.ok());
    assert!(
        cross_pf.issues.iter().any(|i| matches!(
            &i.kind,
            PreflightIssueKind::WorkflowInvalid { rule } if rule == "known-names"
        ) && i.message.contains("backup")),
        "run.preflight must not drop cross-layer invalid effort from issues: {:?}",
        cross_pf.issues
    );

    // 4. Preflight populates `errors` alongside `MissingAgentProfiles` and ignores unused `agent_profiles` overrides.
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nagent_profiles:\n  other:\n    provider: claude\n",
    )
    .unwrap();
    let missing_pf: PreflightReport = serde_json::from_value(
        call_rpc(
            &disp,
            &local_admin(),
            "run.preflight",
            json!({ "workflow": "demo" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(!missing_pf.ok());
    assert!(missing_pf
        .issues
        .iter()
        .any(|i| matches!(&i.kind, PreflightIssueKind::MissingAgentProfiles { agent_profiles } if agent_profiles == &vec!["builder".to_string()])));
}

/// The CLIs of the server's machine start for its own people and for an administrator of the whole
/// server. Everyone else reads the lists there are, whatever they ask for, and callers at once
/// share one question.
#[cfg(unix)]
#[tokio::test]
async fn provider_models_asks_the_clis_only_for_who_may_and_once_for_callers_at_once() {
    use yunta_domain::config::KnownCli;
    use yunta_testkit::models::{plant_cli, starts, DoubleModel};

    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "lists");
    std::fs::create_dir_all(repo.join(".yunta")).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    let host_paths = yunta_testkit::host::host_paths(tmp.path().join("home"));
    let bin = host_paths.home.join(".local/bin");
    let astra = DoubleModel::new("gpt-6.3-astra", "GPT 6.3 Astra", &["low", "high"]);
    let sol = DoubleModel::new("gpt-6.1-sol", "GPT 6.1 Sol", &["low"]);
    let codex = plant_cli(&bin, KnownCli::Codex, &[astra, sol.by_default(Some("low"))]);
    let claude = plant_cli(&bin, KnownCli::Claude, &[]);
    let engine = Arc::new(
        Engine::open(
            repo,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            host_paths,
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(
        Arc::clone(&engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();
    let read = |auth: AuthContext, params: Value| {
        let disp = &disp;
        async move {
            let views = call_rpc(disp, &auth, "provider.models", params).await;
            serde_json::from_value::<Vec<ProviderModelsView>>(views.unwrap()).unwrap()
        }
    };

    let scoped_admin =
        AuthContext::remote_principal("scoped-admin".into(), Role::Admin, Some("default".into()));
    for caller in [remote_viewer(), remote_runner(), scoped_admin] {
        for refresh in ["never", "when_old", "now"] {
            let views = read(caller.clone(), json!({ "refresh": refresh })).await;
            assert_eq!(views[1].source, ModelListSource::Unavailable);
        }
    }
    assert_eq!((starts(&codex), starts(&claude)), (0, 0));

    // A list with no `refresh` asks for the ones that are missing.
    let (one, two, three) = tokio::join!(
        read(remote_admin(), json!({})),
        read(remote_admin(), Value::Null),
        read(remote_admin(), json!({ "refresh": "now" })),
    );
    for views in [&one, &two, &three] {
        let order: Vec<_> = views.iter().map(|view| view.provider.as_str()).collect();
        assert_eq!(order, ["claude", "codex", "antigravity"]);
        let codex = &views[1];
        assert_eq!(codex.source, ModelListSource::Live);
        assert_eq!(codex.default_model.as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(codex.checked_at, Some(Timestamp::example()));
        let names: Vec<_> = codex
            .models
            .iter()
            .map(|model| model.name.as_str())
            .collect();
        assert_eq!(names, ["GPT 6.3 Astra", "GPT 6.1 Sol"]);
        assert_eq!(
            views[0].note.as_deref(),
            Some("Claude Code listed no models: check that it is signed in, then look for new models.")
        );
    }
    assert_eq!((starts(&codex), starts(&claude)), (1, 1));

    // The organization's rule marks the models it refuses, and hides none.
    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["gpt-6.3-astra".to_string()],
        ..OrgPolicy::default()
    }));
    let viewed = read(remote_viewer(), json!({})).await;
    assert_eq!(viewed[1].models, one[1].models);
    assert_eq!(viewed[1].refused, ["gpt-6.1-sol"]);
    engine.set_active_policy(None);

    read(remote_admin(), json!({ "refresh": "when_old" })).await;
    read(remote_admin(), json!({ "refresh": "never" })).await;
    assert_eq!(starts(&codex), 1, "the list is from a moment ago");
    read(remote_admin(), json!({ "refresh": "now" })).await;
    assert_eq!(starts(&codex), 2, "an administrator looked for new models");
}

#[cfg(unix)]
#[tokio::test]
async fn remote_viewer_four_method_matrix_leaks_zero_host_paths_person_items_or_spawns() {
    use yunta_domain::config::KnownCli;
    use yunta_testkit::models::{plant_cli, starts};

    let tmp = TempDir::new().unwrap();
    let sentinel = "secret-host-mount-7741";
    let base = tmp.path().join(sentinel);
    let repo = base.join("repo");
    let person = base.join("person-layer");
    let data = base.join("data-store");
    let spy_bin = base.join("spy-bin");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&spy_bin).unwrap();
    std::fs::write(repo.join("README.md"), "viewer matrix\n").unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/demo.yaml"),
        simple_agent_workflow("builder"),
    )
    .unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "t@yunta.invalid"][..],
        &["config", "user.name", "T"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success());
    }

    // Every built-in CLI counts its starts; none may be spawned by remote Viewer!
    let clis = KnownCli::ALL.iter();
    let planted: Vec<_> = clis.map(|cli| plant_cli(&spy_bin, *cli, &[])).collect();
    let spawned = || planted.iter().map(|path| starts(path)).collect::<Vec<_>>();

    let forge = Arc::new(InMemoryForge::new());
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            forge,
            fixed_clock(),
            true,
            yunta_sandbox::host_paths::HostPaths {
                path_var: format!("{}:/usr/bin:/bin", spy_bin.display()),
                ..yunta_testkit::host::host_paths(tmp.path().join("home"))
            },
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(engine, base.join("yunta.sock"), "local-admin".into()).unwrap();

    // Test both:
    // Pass 1: stale pinned project + person configs (exercises `config.project.*` vs hidden `config.person.*`).
    // Pass 2: invalid project + invalid person configs (exercises redaction of error paths/messages).
    let passes = [
        (
            "stale-valid",
            "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: claude-sonnet-4-6\n",
            "version: 1\nagent_profiles:\n  personal:\n    provider: codex\n    model: gpt-5.3-codex\n",
        ),
        (
            "invalid-layers",
            "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    effort: bogus-level\n",
            "version: 1\nunknown_person_top_key: 42\n",
        ),
    ];

    let tmp_root_str = tmp.path().to_string_lossy().to_string();
    let repo_str = repo.to_string_lossy().to_string();
    let person_str = person.to_string_lossy().to_string();
    let data_str = data.to_string_lossy().to_string();

    for (label, proj_yaml, person_yaml) in passes {
        std::fs::write(repo.join(".yunta/config.yaml"), proj_yaml).unwrap();
        std::fs::write(person.join("config.yaml"), person_yaml).unwrap();

        let viewer_ok_calls = [
            ("provider.models", json!({})),
            ("config.check", json!({})),
            ("migration.plan", json!({})),
        ];

        for (method, params) in viewer_ok_calls {
            let val = call_rpc(&disp, &remote_viewer(), method, params)
                .await
                .unwrap_or_else(|e| {
                    panic!("{label}/{method}: expected Ok for remote Viewer, got {e:?}")
                });
            let raw = serde_json::to_string(&val).unwrap();
            for secret_frag in [
                sentinel,
                tmp_root_str.as_str(),
                repo_str.as_str(),
                person_str.as_str(),
                data_str.as_str(),
                "config.person.",
                "person-layer",
                "data-store",
            ] {
                assert!(
                    !raw.contains(secret_frag),
                    "{label}/{method}: remote Viewer leaked forbidden fragment `{secret_frag}` in payload: {raw}"
                );
            }
        }

        // `run.preflight` requires Role::Runner: remote Viewer is denied with zero host path leak,
        // and remote Runner receives a redacted PreflightReport with zero host path leak or spawns!
        let viewer_pf_err = call_rpc(
            &disp,
            &remote_viewer(),
            "run.preflight",
            json!({ "workflow": "demo" }),
        )
        .await
        .expect_err("remote Viewer must be denied run.preflight");
        assert_eq!(viewer_pf_err.code, ErrorCode::Forbidden);
        assert_eq!(viewer_pf_err.rule.as_deref(), Some("role_denied"));
        let err_raw = format!("{viewer_pf_err:?}");
        for secret_frag in [
            sentinel,
            tmp_root_str.as_str(),
            repo_str.as_str(),
            person_str.as_str(),
            data_str.as_str(),
        ] {
            assert!(!err_raw.contains(secret_frag));
        }

        let runner_pf_val = call_rpc(
            &disp,
            &remote_runner(),
            "run.preflight",
            json!({ "workflow": "demo" }),
        )
        .await
        .unwrap_or_else(|e| {
            panic!("{label}/run.preflight: expected Ok for remote Runner, got {e:?}")
        });
        let runner_raw = serde_json::to_string(&runner_pf_val).unwrap();
        for secret_frag in [
            sentinel,
            tmp_root_str.as_str(),
            repo_str.as_str(),
            person_str.as_str(),
            data_str.as_str(),
            "config.person.",
            "person-layer",
            "data-store",
        ] {
            assert!(
                !runner_raw.contains(secret_frag),
                "{label}/run.preflight: remote Runner leaked forbidden fragment `{secret_frag}` in payload: {runner_raw}"
            );
        }
    }

    assert_eq!(
        spawned(),
        vec![0; planted.len()],
        "remote Viewer calls across all 4 methods must trigger ZERO host subprocess spawns"
    );

    // A local Admin `provider.models` call launches no discovery while a layer is broken: it
    // lists the built-in CLIs as unavailable with the layer's diagnostic.
    let broken_models = call_rpc(&disp, &local_admin(), "provider.models", json!({}))
        .await
        .unwrap();
    assert_eq!(
        spawned(),
        vec![0; planted.len()],
        "a broken layer must stop discovery before any spawn"
    );
    let broken_raw = serde_json::to_string(&broken_models).unwrap();
    assert!(broken_raw.contains("is invalid"), "{broken_raw}");

    // Positive control: with valid layers a local Admin `provider.models` call DOES spawn each
    // CLI, proving the zero-spawn check above is non-vacuous.
    std::fs::write(repo.join(".yunta/config.yaml"), passes[0].1).unwrap();
    std::fs::write(person.join("config.yaml"), passes[0].2).unwrap();
    let _local_models = call_rpc(&disp, &local_admin(), "provider.models", json!({}))
        .await
        .unwrap();
    assert_eq!(spawned(), vec![1; planted.len()]);
}

#[tokio::test]
async fn run_preflight_rpc_supports_readiness_and_launch_modes_with_remote_redaction() {
    use yunta_protocol::views::WorkflowInputKind;

    let tmp = TempDir::new().unwrap();
    let repo = init_empty_git_repo(&tmp, "repo");
    let person = tmp.path().join("person-secret-dir");
    let data = tmp.path().join("data-secret-dir");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::create_dir_all(&person).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/fix.yaml"),
        r#"version: 1
inputs:
  request: { type: text, required: true, description: What needs to be fixed }
  dry: { type: bool, default: false, description: Skip writes }
nodes:
  approve:
    kind: gate
    options: [{ id: go, label: Go }]
"#,
    )
    .unwrap();

    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Dispatcher::new(
        Arc::clone(&engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();

    // 1. Omitted `mode` defaults to `Launch` -> blocks with `InputInvalid` for missing `request`.
    let omitted_val = call_rpc(
        &disp,
        &local_admin(),
        "run.preflight",
        json!({ "workflow": "fix" }),
    )
    .await
    .unwrap();
    let omitted: PreflightReport = serde_json::from_value(omitted_val).unwrap();
    assert!(!omitted.ok());
    assert!(omitted.issues.iter().any(|i| {
        i.kind
            == PreflightIssueKind::InputMissing {
                input: "request".into(),
            }
            && i.remediation.is_none()
    }));
    assert_eq!(omitted.inputs.len(), 2);

    // 2. Explicit `"mode": "launch"` behaves identically to omitted mode.
    let launch_val = call_rpc(
        &disp,
        &local_admin(),
        "run.preflight",
        json!({ "workflow": "fix", "mode": "launch" }),
    )
    .await
    .unwrap();
    let launch: PreflightReport = serde_json::from_value(launch_val).unwrap();
    assert_eq!(launch, omitted);

    // 3. Explicit `"mode": "readiness"` passes with declared `inputs` metadata and zero host leaks
    //    even for a remote Runner caller.
    let readiness_val = call_rpc(
        &disp,
        &remote_runner(),
        "run.preflight",
        json!({ "workflow": "fix", "mode": "readiness" }),
    )
    .await
    .unwrap();
    let raw_readiness = serde_json::to_string(&readiness_val).unwrap();
    for secret in [
        tmp.path().to_string_lossy().as_ref(),
        person.to_string_lossy().as_ref(),
        data.to_string_lossy().as_ref(),
    ] {
        assert!(
            !raw_readiness.contains(secret),
            "remote run.preflight leaked host path `{secret}`: {raw_readiness}"
        );
    }
    let readiness: PreflightReport = serde_json::from_value(readiness_val).unwrap();
    assert!(readiness.ok(), "expected readiness ok: {readiness:?}");
    assert!(readiness.issues.is_empty());
    assert_eq!(readiness.inputs.len(), 2);
    assert_eq!(readiness.inputs[0].name, "request");
    assert_eq!(readiness.inputs[0].kind, WorkflowInputKind::Text);
    assert!(readiness.inputs[0].required);
    assert!(readiness.inputs[0].is_request);
    assert_eq!(readiness.inputs[1].name, "dry");
    assert_eq!(readiness.inputs[1].kind, WorkflowInputKind::Bool);
    assert!(!readiness.inputs[1].required);
    assert_eq!(readiness.inputs[1].default.as_deref(), Some("false"));
    assert!(!readiness.inputs[1].is_request);
}
