//! What `config.check` and `provider.status` say stops a launch is what refuses it: each check
//! reports the launch value's issues in the value's own words (code, message, fix), and a run
//! started anyway fails its launch with those issues. `provider.status` says all of them;
//! `config.check` says the ones an edit to a configuration layer fixes, and passes a
//! configuration that is right on a machine that lacks the CLI. The preflight's half of the same
//! rule is proven by the engine's `enterprise_runtime_contract`, except for the trust store,
//! whose issue all three checks say here. A start a caller requests goes no further: `run.start`
//! is refused by the launch report `run.preflight` gives, and starts no run. Every check the
//! engine's start makes before it writes a run, each rule of its gateway check among them, has
//! its issue in that report, and a refusal speaks for the policy's issue before any other.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_domain::event::{
    Actor, DecisionKind, DecisionResolutionHow, Event, EventBody, RunStatus, Surface,
};
use yunta_domain::id::{GateId, OptionId, RunnerName, Timestamp};
use yunta_domain::policy::{ExecutionMode, OrgPolicy};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    AuditExportPage, AuditExportParams, DecisionResolveParams, PolicySaveParams, PreflightMode,
    RunPreflightParams, RunRequest,
};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    PreflightIssueKind, PreflightReport, ProviderStatusView, RunView, WorkflowCheckView,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_store::traits::EventStore as _;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

/// One issue as a reader sees it: code, message, fix.
type Said = (String, String, String);

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_780_000_000_000))
}

/// A repository whose `launch` workflow waits at a gate, then runs the agent node `work` as
/// `builder` (`claude`), and whose `ship` workflow does the same once it has its request and an
/// integer `count`. At most one run runs at a time.
struct Fixture {
    tmp: TempDir,
    engine: Arc<Engine>,
    disp: Dispatcher,
}

/// The repository's `.yunta/config.yaml`: the runner `builder` on `claude`, one run at a time.
const PROJECT_CONFIG: &str =
    "version: 1\nlimits:\n  parallel_runs: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n";

/// The repository's `launch` workflow: a gate, then the agent node `work` as `builder`.
const LAUNCH_WORKFLOW: &str = r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  entry:
    kind: gate
    options:
      - id: go
        label: Go
  work:
    kind: agent
    after: [entry]
    prompt: Summarize the repository
    outputs:
      summary: text
"#;

/// The repository on a machine whose organization layer points `claude` at a binary that is not
/// installed.
fn fixture() -> Fixture {
    fixture_with("")
}

/// [`fixture`] with `claude_keys`, YAML lines at the indent of a provider's keys, added to the
/// organization layer's `claude` profile.
fn fixture_with(claude_keys: &str) -> Fixture {
    repository(Some(claude_keys))
}

/// The repository on a machine where `claude` launches: no organization layer points it
/// elsewhere.
fn launchable_fixture() -> Fixture {
    repository(None)
}

/// The repository, with the organization layer of [`fixture_with`] when `claude_keys` is given.
fn repository(claude_keys: Option<&str>) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    for dir in [&repo.join(".yunta/workflows"), &person, &data] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(repo.join(".yunta/config.yaml"), PROJECT_CONFIG).unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/ship.yaml"),
        r#"version: 1
defaults:
  runner: builder
  on_failure: { "*": ask }
inputs:
  request: { type: text, required: true }
  count: { type: int, default: 1 }
nodes:
  entry:
    kind: gate
    options:
      - id: go
        label: Go
  work:
    kind: agent
    after: [entry]
    prompt: "Ship ${inputs.count} changes for ${inputs.request}"
    outputs:
      summary: text
"#,
    )
    .unwrap();
    std::fs::write(repo.join(".yunta/workflows/launch.yaml"), LAUNCH_WORKFLOW).unwrap();
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "initial"]).unwrap();
    if let Some(claude_keys) = claude_keys {
        let missing: PathBuf = tmp.path().join("opt/claude");
        std::fs::write(
            data.join("org-config.yaml"),
            format!(
                "version: 1\nproviders:\n  claude:\n    cli: claude\n    command: [\"{}\"]\n{claude_keys}",
                missing.display()
            ),
        )
        .unwrap();
    }

    let engine = Arc::new(
        Engine::open(
            repo,
            person,
            data,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::AutoFulfill,
        TestProviderTrace::new(),
    ));
    let disp = Dispatcher::new(
        Arc::clone(&engine),
        tmp.path().join("yunta.sock"),
        "local-admin".into(),
    )
    .unwrap();
    Fixture { tmp, engine, disp }
}

async fn call_rpc(disp: &Dispatcher, method: &str, params: Value) -> Value {
    rpc(disp, method, params)
        .await
        .unwrap_or_else(|err| panic!("{method}: {err:?}"))
}

async fn rpc(disp: &Dispatcher, method: &str, params: Value) -> Result<Value, ProtocolError> {
    let auth = AuthContext::local_admin("local-admin".to_string());
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            &auth,
        )
        .await;
    match resp.error {
        Some(err) => Err(err.data),
        None => Ok(resp.result.unwrap_or(Value::Null)),
    }
}

/// Starts `launch` anyway, passes its gate, and returns the issues its launch is refused with,
/// as the failure decision shows them.
async fn launch_refusal(engine: &Engine) -> Vec<Said> {
    let actor = || Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "launch".into(),
                ..Default::default()
            },
            actor(),
        )
        .await
        .unwrap();
    let gate = engine
        .fold_run_state(&run.id)
        .unwrap()
        .open_decisions
        .keys()
        .next()
        .cloned()
        .expect("the run waits at its gate");
    engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: gate,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                delegated_actor: None,
                expected_revision: None,
            },
            actor(),
        )
        .await
        .unwrap();
    let view = engine.get_run(&run.id).unwrap();
    let failure = view
        .decisions
        .iter()
        .find(|d| d.open && d.kind == DecisionKind::Failure)
        .unwrap_or_else(|| {
            panic!(
                "the launch is refused into its failure decision: {:#?}",
                engine.events_for_run(&run.id).unwrap()
            )
        });
    let mut refused: Vec<Said> = engine
        .get_decision(&run.id, &failure.id)
        .unwrap()
        .launch_issues
        .into_iter()
        .map(|issue| (issue.code, issue.message, issue.fix))
        .collect();
    refused.sort();
    refused
}

/// `config.check` says, in the launch's own code, message and fix, each issue an edit to a
/// configuration layer fixes, and nothing of what the machine lacks: here a secret no layer
/// declares, on a machine whose CLI is not installed.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`, `crates/domain/src/launch.rs`
#[tokio::test]
async fn config_check_names_what_a_configuration_edit_fixes_as_the_launch_is_refused_with_it() {
    let fx = fixture_with("    secrets:\n      ANTHROPIC_API_KEY: CORP_KEY\n");
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    let refused = launch_refusal(&fx.engine).await;
    assert_eq!(
        refused
            .iter()
            .map(|(code, _, _)| code.as_str())
            .collect::<Vec<_>>(),
        vec!["provider_binary_not_found", "provider_secret_undeclared"]
    );
    assert!(!check.ok, "{check:#?}");
    assert_eq!(
        check
            .diagnostics
            .iter()
            .map(|d| (d.rule.clone(), d.message.clone(), d.fix.clone()))
            .collect::<Vec<Said>>(),
        refused
            .iter()
            .filter(|(code, _, _)| code == "provider_secret_undeclared")
            .cloned()
            .collect::<Vec<Said>>(),
        "config.check says the undeclared secret as the launch does, and not the missing CLI"
    );
}

/// A configuration that is right passes `config.check` on a machine that lacks the CLI. The
/// launch is still refused there, with the issue `provider.status` and the preflight name.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/launch_check.rs`, `crates/domain/src/launch.rs`
#[tokio::test]
async fn config_check_passes_a_right_configuration_on_a_machine_without_the_cli() {
    let fx = fixture();
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    assert!(check.ok, "{check:#?}");
    assert!(check.diagnostics.is_empty(), "{check:#?}");
    assert_eq!(
        launch_refusal(&fx.engine)
            .await
            .iter()
            .map(|(code, _, _)| code.as_str())
            .collect::<Vec<_>>(),
        vec!["provider_binary_not_found"]
    );
}

/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn provider_status_names_the_issues_the_launch_is_refused_with() {
    let fx = fixture();
    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&fx.disp, "provider.status", json!({})).await).unwrap();
    let claude = statuses
        .iter()
        .find(|status| status.id == "claude")
        .expect("claude status");
    assert!(!claude.available, "{claude:#?}");
    let mut said: Vec<Said> = claude
        .issues
        .iter()
        .map(|issue| (issue.code.clone(), issue.message.clone(), issue.fix.clone()))
        .collect();
    said.sort();
    assert!(
        said.iter()
            .any(|(code, _, _)| code == "provider_binary_not_found"),
        "{claude:#?}"
    );
    assert_eq!(
        launch_refusal(&fx.engine).await,
        said,
        "the launch is refused with what provider.status said"
    );
}

/// A CA bundle that does not load stops every launch: `provider.status`, `config.check` and the
/// preflight each say it once, in the trust store's own code, message and fix, as the launch is
/// refused with it.
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/engine/src/trust.rs`
#[tokio::test]
async fn every_check_names_the_trust_store_the_launch_is_refused_with() {
    let fx = fixture();
    let org = fx.tmp.path().join("data/org-config.yaml");
    let layer = std::fs::read_to_string(&org).unwrap();
    std::fs::write(
        &org,
        format!(
            "{layer}network:\n  ca_bundle: \"{}\"\n",
            fx.tmp.path().join("corp-ca.pem").display()
        ),
    )
    .unwrap();
    let is_trust_store = |code: &str| code.starts_with("network_ca_bundle");

    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&fx.disp, "provider.status", json!({})).await).unwrap();
    let claude = statuses
        .iter()
        .find(|status| status.id == "claude")
        .expect("claude status");
    let mut said: Vec<Said> = claude
        .issues
        .iter()
        .map(|issue| (issue.code.clone(), issue.message.clone(), issue.fix.clone()))
        .collect();
    said.sort();
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&fx.disp, "config.check", json!({})).await).unwrap();
    let preflight: PreflightReport = serde_json::from_value(
        call_rpc(&fx.disp, "run.preflight", json!({ "workflow": "launch" })).await,
    )
    .unwrap();
    let refused = launch_refusal(&fx.engine).await;

    assert_eq!(
        said, refused,
        "provider.status says what refuses the launch"
    );
    let trust_store: Vec<&Said> = refused
        .iter()
        .filter(|(code, _, _)| is_trust_store(code))
        .collect();
    assert_eq!(trust_store.len(), 1, "{refused:#?}");
    let (code, message, fix) = trust_store[0];
    assert_eq!(
        check
            .diagnostics
            .iter()
            .filter(|d| is_trust_store(&d.rule))
            .map(|d| (&d.rule, &d.message, &d.fix))
            .collect::<Vec<_>>(),
        vec![(code, message, fix)],
        "config.check says the trust store once: {check:#?}"
    );
    let reported: Vec<_> = preflight
        .issues
        .iter()
        .filter(|issue| {
            matches!(
                &issue.kind,
                PreflightIssueKind::ConfigInvalid { path, .. } if path == "network.ca_bundle"
            )
        })
        .map(|issue| (&issue.message, &issue.fix))
        .collect();
    assert_eq!(
        reported,
        vec![(message, fix)],
        "the preflight says the trust store once: {preflight:#?}"
    );
}

/// The report `run.preflight` gives for `req` in `mode`.
async fn preflight(fx: &Fixture, req: &RunRequest, mode: PreflightMode) -> PreflightReport {
    serde_json::from_value(
        call_rpc(
            &fx.disp,
            "run.preflight",
            json!(RunPreflightParams {
                run: req.clone(),
                mode,
            }),
        )
        .await,
    )
    .unwrap()
}

/// Asks `run.preflight` in launch mode for `req`, then `run.start`, and returns the refusal and
/// the report, after checking that the refusal carries that report and that no run started.
async fn refused_start(fx: &Fixture, req: &RunRequest) -> (ProtocolError, PreflightReport) {
    let report = preflight(fx, req, PreflightMode::Launch).await;
    let runs = fx.engine.list_runs().unwrap().len();
    let err = rpc(&fx.disp, "run.start", json!(req))
        .await
        .expect_err("the launch report blocks the start");
    assert_eq!(
        PreflightReport::of_refusal(&err).as_ref(),
        Some(&report),
        "run.start is refused by the report run.preflight gives: {err:?}"
    );
    assert_eq!(
        fx.engine.list_runs().unwrap().len(),
        runs,
        "a refused start starts no run"
    );
    (err, report)
}

fn ship(inputs: &[(&str, &str)]) -> RunRequest {
    RunRequest {
        workflow: "ship".into(),
        request: Some("the release notes".into()),
        inputs: inputs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect(),
        ..Default::default()
    }
}

fn kinds(report: &PreflightReport) -> Vec<&PreflightIssueKind> {
    report.issues.iter().map(|issue| &issue.kind).collect()
}

/// `run.start` is refused by the launch report `run.preflight` gives for the same request, and
/// starts no run: a required input left out, a value of the wrong type, an answer to a gate the
/// workflow does not have, a provider the machine cannot launch, and a provider and a start the
/// policy denies. The refusal is `Invalid` when the request is what to change and `Refused`
/// otherwise. A request the report passes starts, and a start retried under its idempotency key
/// gets its run back while that run fills `limits.parallel_runs`.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn run_start_is_refused_by_the_launch_report_and_starts_no_run() {
    let fx = launchable_fixture();

    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            request: None,
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::InputMissing {
            input: "request".into()
        }]
    );

    let (err, report) = refused_start(&fx, &ship(&[("count", "many")])).await;
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert!(
        matches!(
            kinds(&report).as_slice(),
            [PreflightIssueKind::InputInvalid { input, .. }] if input == "count"
        ),
        "{report:#?}"
    );

    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            gates: BTreeMap::from([(
                GateId::parse("approval").unwrap(),
                OptionId::parse("go").unwrap(),
            )]),
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::OverrideInvalid {
            rule: "unknown_gate".into()
        }]
    );

    let not_installed = fixture();
    let (err, report) = refused_start(&not_installed, &ship(&[])).await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::Provider {
            provider: "claude".into(),
            issue: "provider_binary_not_found".into()
        }]
    );

    let denied = launchable_fixture();
    call_rpc(
        &denied.disp,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                providers_allow: vec!["codex".into()],
                ..OrgPolicy::default()
            },
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let (err, report) = refused_start(&denied, &ship(&[])).await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::PolicyDenied {
            rule: "policy_provider_denied".into()
        }]
    );
    assert_eq!(report.issues[0].remediation, None, "{report:#?}");
    // A policy that refuses every local start says so in the server's own check, which no
    // launch of the engine sees.
    call_rpc(
        &denied.disp,
        "policy.save",
        json!(PolicySaveParams {
            policy: OrgPolicy {
                execution: ExecutionMode::RemoteOnly,
                ..OrgPolicy::default()
            },
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
    let (err, report) = refused_start(&denied, &ship(&[])).await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::PolicyDenied {
            rule: "policy_remote_only".into()
        }]
    );

    let first = RunRequest {
        idempotency_key: Some("ship-1".into()),
        ..ship(&[("count", "2")])
    };
    let passed: PreflightReport = serde_json::from_value(
        call_rpc(
            &fx.disp,
            "run.preflight",
            json!(RunPreflightParams {
                run: first.clone(),
                mode: PreflightMode::Launch,
            }),
        )
        .await,
    )
    .unwrap();
    assert!(passed.ok(), "{passed:#?}");
    let run: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(first)).await).unwrap();

    // The run passes its gate in the log alone, so it counts as running without a session.
    let gate = fx
        .engine
        .fold_run_state(&run.id)
        .unwrap()
        .open_decisions
        .into_keys()
        .next()
        .expect("the run waits at its gate");
    let next = fx
        .engine
        .events_for_run(&run.id)
        .unwrap()
        .last()
        .unwrap()
        .seq
        .next();
    fx.engine
        .store_arc()
        .append(&Event {
            run: run.id.clone(),
            seq: next,
            at: Timestamp::from_millis(1_780_000_000_001),
            actor: Actor::engine(),
            body: EventBody::DecisionResolved {
                decision: gate,
                option: OptionId::parse("go").unwrap(),
                text: None,
                checked_revision: None,
                how: DecisionResolutionHow::Person,
            },
        })
        .unwrap();
    assert_eq!(
        fx.engine.get_run(&run.id).unwrap().status,
        RunStatus::Running
    );

    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            idempotency_key: Some("ship-2".into()),
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(err.code, ErrorCode::Refused, "{err:?}");
    assert_eq!(
        kinds(&report),
        vec![&PreflightIssueKind::ParallelRunsCap {
            active: 1,
            limit: 1
        }]
    );
    let retried: RunView =
        serde_json::from_value(call_rpc(&fx.disp, "run.start", json!(first)).await).unwrap();
    assert_eq!(retried.id, run.id, "a retried start gets its run back");
    assert_eq!(fx.engine.list_runs().unwrap().len(), 1);
}

/// Where the repository's configuration lives under the fixture's directory.
const PROJECT_CONFIG_PATH: &str = "repo/.yunta/config.yaml";

/// Where the organization layer lives under the fixture's directory.
const ORG_CONFIG_PATH: &str = "data/org-config.yaml";

/// An agent node `work` that edits files under `scope`, as `builder`.
fn edit_workflow(scope: &str) -> String {
    format!(
        "version: 1\ndefaults:\n  runner: builder\n  on_failure: {{ \"*\": ask }}\nnodes:\n  work:\n    kind: agent\n    permissions: edit\n{scope}    prompt: Fix the failing test\n    outputs:\n      summary: text\n"
    )
}

/// Writes `text` at `path` under the fixture's directory.
fn write(fx: &Fixture, path: &str, text: &str) {
    let path = fx.tmp.path().join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

async fn save_policy(fx: &Fixture, policy: OrgPolicy) {
    call_rpc(
        &fx.disp,
        "policy.save",
        json!(PolicySaveParams {
            policy,
            ttl_ms: Some(3_600_000),
        }),
    )
    .await;
}

/// A request to start `workflow` with nothing else.
fn named(workflow: &str) -> RunRequest {
    RunRequest {
        workflow: workflow.into(),
        ..Default::default()
    }
}

/// Starts `req` in the engine alone, as a start no request makes does, and checks that it is
/// refused under `rule`; then checks with [`refused_start`] that `run.start` is refused by the
/// launch report, and that the report holds an issue `says` accepts. Returns the engine's
/// refusal and the report.
async fn refused_alike(
    fx: &Fixture,
    req: &RunRequest,
    rule: &str,
    says: impl Fn(&PreflightIssueKind) -> bool,
) -> (ProtocolError, PreflightReport) {
    let alone = match fx
        .engine
        .start_run_for_project(req, Some("default"), Actor::person("alice", Surface::Cli))
        .await
    {
        Ok(run) => panic!(
            "the start refuses {req:?} under `{rule}`, yet starts {}",
            run.id
        ),
        Err(err) => err,
    };
    assert_eq!(alone.rule.as_deref(), Some(rule), "{alone:?}");
    let (_, report) = refused_start(fx, req).await;
    assert!(
        report.issues.iter().any(|issue| says(&issue.kind)),
        "the launch report says what the start refuses under `{rule}`: {report:#?}"
    );
    (alone, report)
}

/// [`refused_alike`] for `ship` with its inputs, and the readiness report for `ship` with none
/// holds the same issue: what refuses it needs no value from the request.
async fn refused_without_inputs(
    fx: &Fixture,
    rule: &str,
    says: impl Fn(&PreflightIssueKind) -> bool,
) -> (ProtocolError, PreflightReport) {
    let refused = refused_alike(fx, &ship(&[]), rule, &says).await;
    let ready = preflight(fx, &named("ship"), PreflightMode::Readiness).await;
    assert!(
        ready.issues.iter().any(|issue| says(&issue.kind)),
        "the readiness report says what the start refuses under `{rule}`: {ready:#?}"
    );
    refused
}

/// Every check the start makes before it writes a run has its issue in the launch report: a
/// request the engine's start refuses under a rule, as the start of a schedule would be, gets a
/// launch report that blocks it, and `run.start` is refused by that report. In the start's
/// order: the configuration it freezes, the workflow's lookup and file, the request's gates and
/// runners, its inputs, the organization's pack and run policy, the adoption level, the
/// workflow's check, the base commit, and the name the run records its workflow by. The gateway
/// check's rules have their own test. A reserved input, refused before the start looks for a
/// run its idempotency key started, is in the report too.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/workflows.rs`, `crates/engine/src/launch_check.rs`, `crates/server/src/dispatch.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn every_refusal_of_the_start_before_it_writes_a_run_is_in_the_launch_report() {
    let broken = launchable_fixture();
    write(&broken, PROJECT_CONFIG_PATH, "version: 1\nlimits: [\n");
    refused_alike(&broken, &ship(&[]), "config_invalid", |kind| {
        matches!(kind, PreflightIssueKind::ConfigInvalid { .. })
    })
    .await;

    let bare = launchable_fixture();
    std::fs::rename(
        bare.tmp.path().join(PROJECT_CONFIG_PATH),
        bare.tmp.path().join("repo/.yunta/config.yaml.moved"),
    )
    .unwrap();
    refused_alike(&bare, &ship(&[]), "project_not_initialized", |kind| {
        *kind == PreflightIssueKind::ProjectNotInitialized
    })
    .await;

    let fx = launchable_fixture();
    let not_found =
        |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::WorkflowNotFound { .. });
    refused_alike(&fx, &named("absent"), "not_found", not_found).await;
    refused_alike(&fx, &named("../ship"), "workflow_name", not_found).await;
    write(
        &fx,
        "repo/.yunta/workflows/broken.yaml",
        "version: 1\nnodes: [\n",
    );
    refused_alike(&fx, &named("broken"), "workflow_parse", |kind| {
        matches!(kind, PreflightIssueKind::WorkflowInvalid { rule } if rule == "workflow_parse")
    })
    .await;
    std::fs::write(
        fx.tmp.path().join("repo/.yunta/workflows/latin.yaml"),
        b"version: 1\n# \xff\n",
    )
    .unwrap();
    refused_alike(
        &fx,
        &named("latin"),
        "utf8",
        |kind| matches!(kind, PreflightIssueKind::WorkflowInvalid { rule } if rule == "utf8"),
    )
    .await;

    refused_alike(
        &fx,
        &RunRequest {
            gates: BTreeMap::from([(
                GateId::parse("approval").unwrap(),
                OptionId::parse("go").unwrap(),
            )]),
            ..ship(&[])
        },
        "unknown_gate",
        |kind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule } if rule == "unknown_gate"),
    )
    .await;
    refused_alike(
        &fx,
        &RunRequest {
            runners: BTreeMap::from([(
                "work/deep".to_string(),
                RunnerName::parse("builder").unwrap(),
            )]),
            ..ship(&[])
        },
        "unknown_node",
        |kind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule } if rule == "unknown_node"),
    )
    .await;

    refused_alike(
        &fx,
        &RunRequest {
            request: None,
            ..ship(&[])
        },
        "missing_required_input",
        |kind| matches!(kind, PreflightIssueKind::InputMissing { input } if input == "request"),
    )
    .await;
    refused_alike(
        &fx,
        &ship(&[("count", "many")]),
        "invalid_input",
        |kind| matches!(kind, PreflightIssueKind::InputInvalid { input, .. } if input == "count"),
    )
    .await;
    write(
        &fx,
        "repo/.yunta/workflows/counted.yaml",
        &LAUNCH_WORKFLOW.replace(
            "nodes:\n",
            "inputs:\n  count: { type: int, default: many }\nnodes:\n",
        ),
    );
    refused_alike(&fx, &named("counted"), "invalid_input", |kind| {
        matches!(kind, PreflightIssueKind::WorkflowInvalid { rule } if rule == "invalid_input")
    })
    .await;

    let unlocked = launchable_fixture();
    write(
        &unlocked,
        "repo/.yunta/packs/unlocked-pack/pack.yaml",
        "name: unlocked-pack\npublisher: yunta\nversion: 1.0.0\ndescription: Unlocked\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/u.yaml\n",
    );
    write(
        &unlocked,
        "repo/.yunta/packs/unlocked-pack/workflows/u.yaml",
        LAUNCH_WORKFLOW,
    );
    save_policy(
        &unlocked,
        OrgPolicy {
            packs_require_signature: true,
            ..OrgPolicy::default()
        },
    )
    .await;
    refused_alike(&unlocked, &ship(&[]), "packs_require_signature", |kind| {
        matches!(kind, PreflightIssueKind::PolicyDenied { rule } if rule == "packs_require_signature")
    })
    .await;

    let foreign = launchable_fixture();
    write(
        &foreign,
        "repo/packs/repo-unsigned/pack.yaml",
        "name: repo-unsigned\npublisher: untrusted\nversion: 1.0.0\ndescription: Repo pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/rstep.yaml\n",
    );
    write(
        &foreign,
        "repo/packs/repo-unsigned/workflows/rstep.yaml",
        LAUNCH_WORKFLOW,
    );
    save_policy(
        &foreign,
        OrgPolicy {
            packs_publishers_allow: vec!["yunta".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    refused_alike(&foreign, &named("untrusted/rstep"), "packs_publisher_denied", |kind| {
        matches!(kind, PreflightIssueKind::PolicyDenied { rule } if rule == "packs_publisher_denied")
    })
    .await;

    let guarded = launchable_fixture();
    save_policy(
        &guarded,
        OrgPolicy {
            guards_required: vec!["lint".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    refused_alike(&guarded, &ship(&[]), "policy_guards_required", |kind| {
        matches!(kind, PreflightIssueKind::PolicyDenied { rule } if rule == "policy_guards_required")
    })
    .await;

    // Adoption level 0 lets a node edit only the configured test paths. What it refuses needs
    // no input, so the readiness report says it too.
    let repro = launchable_fixture();
    write(
        &repro,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}adoption:\n  level: 0\n"),
    );
    write(
        &repro,
        "repo/.yunta/workflows/edit.yaml",
        &edit_workflow("    scope: test_paths\n"),
    );
    for (rule, names) in [
        (
            "adoption_level_0_test_paths_required",
            "`workspace.test_paths`",
        ),
        ("adoption_level_0_scope_test_paths", "`scope: test_paths`"),
    ] {
        if rule == "adoption_level_0_scope_test_paths" {
            write(
                &repro,
                PROJECT_CONFIG_PATH,
                &format!(
                    "{PROJECT_CONFIG}adoption:\n  level: 0\nworkspace:\n  test_paths: [\"tests/**\"]\n"
                ),
            );
            write(
                &repro,
                "repo/.yunta/workflows/edit.yaml",
                &edit_workflow("    scope: [\"src/**\"]\n"),
            );
        }
        let refused = |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::PolicyDenied { rule: said } if said == rule);
        let (_, report) = refused_alike(&repro, &named("edit"), rule, refused).await;
        let issue = report.issues.iter().find(|i| refused(&i.kind)).unwrap();
        assert!(issue.fix.contains(names), "{issue:#?}");
        let ready = preflight(&repro, &named("edit"), PreflightMode::Readiness).await;
        assert!(ready.issues.contains(issue), "{ready:#?}");
    }

    write(&fx, "repo/.yunta/workflows/edit.yaml", &edit_workflow(""));
    refused_alike(&fx, &named("edit"), "workflow_check", |kind| {
        matches!(kind, PreflightIssueKind::WorkflowInvalid { .. })
    })
    .await;

    let unborn = launchable_fixture();
    yunta_workspace::git::HermeticGit::new(
        unborn.tmp.path().join("git-unborn"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap()
    .run(
        &unborn.tmp.path().join("repo"),
        &["update-ref", "-d", "refs/heads/main"],
    )
    .unwrap();
    refused_alike(&unborn, &ship(&[]), "unborn_repository", |kind| {
        *kind == PreflightIssueKind::BaseRefInvalid
    })
    .await;

    // A file the store finds under a name a run cannot record.
    write(&fx, "repo/.yunta/workflows/Ship_It.yaml", LAUNCH_WORKFLOW);
    refused_alike(&fx, &named("Ship_It"), "workflow_name", not_found).await;

    let reserved = ship(&[("merge-repair-item-id", "item-1")]);
    assert_eq!(
        kinds(&preflight(&fx, &reserved, PreflightMode::Launch).await),
        vec![&PreflightIssueKind::OverrideInvalid {
            rule: "reserved_input".into()
        }]
    );
    let err = rpc(&fx.disp, "run.start", json!(reserved))
        .await
        .expect_err("a reserved input refuses the start");
    assert_eq!(err.rule.as_deref(), Some("reserved_input"), "{err:?}");
    assert!(fx.engine.list_runs().unwrap().is_empty());
}

/// Each rule the start's gateway check refuses a start with is in the launch report, and in the
/// readiness report, since no input changes it: a project entry that rebinds a gateway-bound
/// provider, a runner or a fallback that names no provider, a bare CLI two gateway profiles
/// bind, and a gateway-bound provider that fills a variable from a secret no layer declares.
/// `config.check` says the fallback that names no provider too. The validator's other rules
/// refuse a layer as it is read, so a start is refused for that layer as invalid first, and
/// the report says that.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`
#[tokio::test]
async fn every_gateway_rule_the_start_refuses_with_is_in_the_launch_report() {
    let gateway_claude =
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n";
    let provider = |name: &'static str| move |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == name);

    let rebound = launchable_fixture();
    write(&rebound, ORG_CONFIG_PATH, gateway_claude);
    write(
        &rebound,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}providers:\n  claude:\n    cli: claude\n"),
    );
    refused_without_inputs(
        &rebound,
        "config_project_provider_bypasses_gateway",
        provider("claude"),
    )
    .await;

    let ghost_runner = launchable_fixture();
    write(
        &ghost_runner,
        PROJECT_CONFIG_PATH,
        &PROJECT_CONFIG.replace("provider: claude", "provider: ghost"),
    );
    refused_without_inputs(&ghost_runner, "unknown_provider", provider("ghost")).await;

    let ghost_fallback = launchable_fixture();
    write(
        &ghost_fallback,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}    fallback: [ghost]\n"),
    );
    refused_without_inputs(&ghost_fallback, "unknown_provider", provider("ghost")).await;
    let check: WorkflowCheckView =
        serde_json::from_value(call_rpc(&ghost_fallback.disp, "config.check", json!({})).await)
            .unwrap();
    assert!(
        check
            .diagnostics
            .iter()
            .any(|d| d.rule == "unknown_provider" && d.message.contains("`ghost`")),
        "{check:#?}"
    );

    let two_profiles = launchable_fixture();
    write(
        &two_profiles,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude-us:\n    cli: claude\n    gateway: \"https://us.gw.example.com\"\n  claude-eu:\n    cli: claude\n    gateway: \"https://eu.gw.example.com\"\n",
    );
    refused_without_inputs(
        &two_profiles,
        "ambiguous_cli_gateway_binding",
        provider("claude"),
    )
    .await;

    let undeclared = launchable_fixture();
    write(
        &undeclared,
        ORG_CONFIG_PATH,
        &format!("{gateway_claude}    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n"),
    );
    refused_without_inputs(&undeclared, "unknown_gateway_secret", provider("claude")).await;

    for (org, read_as) in [
        (
            "    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: \"1BAD\"\n",
            "invalid-gateway-env-var",
        ),
        (
            "    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: CUSTOM_BASE_URL\n",
            "gateway_base_url_env_ignored",
        ),
        (
            "    acp: [\"/opt/agent\"]\n    gateway: \"https://gw.example.com\"\n",
            "gateway_base_url_unknown",
        ),
        (
            "    cli: claude\n    gateway: \"ftp://gw.example.com\"\n",
            "invalid-gateway-url",
        ),
        (
            "    cli: claude\n    gateway: \"https://gw.example.com\"\n    secrets:\n      - LD_PRELOAD: ORG_TOK\n",
            "invalid-provider-secret-var",
        ),
    ] {
        let invalid = launchable_fixture();
        write(
            &invalid,
            ORG_CONFIG_PATH,
            &format!("version: 1\nproviders:\n  claude:\n{org}"),
        );
        let (alone, _) = refused_without_inputs(&invalid, "config_invalid", |kind| {
            matches!(kind, PreflightIssueKind::ConfigInvalid { .. })
        })
        .await;
        assert!(alone.fix.contains(read_as), "{alone:?}");
    }
}

/// The start's gateway check covers every runner the request overrides with, whether a session
/// uses it or not, and the launch report says what it refuses once. A `*` override on a
/// workflow whose node names its own runner sets a default no session uses; naming a runner on
/// a provider nothing declares, it refuses the start all the same, and the report says it as the
/// request's override, in readiness too. An override that names no runner is refused for that
/// alone, before its gateways are read. The same runner put on the node is the provider issue
/// the launch check says, alone; and a bare CLI the start checks under the gateway profile it
/// resolves to is said once, under the name the runner gives.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn every_runner_the_request_overrides_with_has_its_gateway_checked_once() {
    let fx = launchable_fixture();
    write(
        &fx,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}  other:\n    provider: ghost\n"),
    );
    write(
        &fx,
        "repo/.yunta/workflows/pinned.yaml",
        "version: 1\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  work:\n    kind: agent\n    runner: builder\n    prompt: Summarize the repository\n    outputs:\n      summary: text\n",
    );
    let overriding = |node: &str| RunRequest {
        runners: BTreeMap::from([(node.to_string(), RunnerName::parse("other").unwrap())]),
        ..named("pinned")
    };
    let unused = overriding("*");
    let override_refused = |kind: &PreflightIssueKind| {
        *kind
            == PreflightIssueKind::OverrideInvalid {
                rule: "unknown_provider".into(),
            }
    };
    let (_, report) = refused_alike(&fx, &unused, "unknown_provider", override_refused).await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");
    assert!(report.issues[0].message.contains("`ghost`"), "{report:#?}");
    let ready = preflight(&fx, &unused, PreflightMode::Readiness).await;
    assert_eq!(ready.issues, report.issues, "{ready:#?}");

    // An override that names no runner refuses the start before its gateways are read.
    let (_, report) = refused_alike(
        &fx,
        &RunRequest {
            runners: BTreeMap::from([("*".to_string(), RunnerName::parse("nobody").unwrap())]),
            ..named("pinned")
        },
        "unknown_runner",
        |kind| matches!(kind, PreflightIssueKind::OverrideInvalid { rule } if rule == "unknown_runner"),
    )
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");

    let (_, report) = refused_alike(
        &fx,
        &overriding("work"),
        "unknown_provider",
        |kind| matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "ghost"),
    )
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");

    let aliased = launchable_fixture();
    write(
        &aliased,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  corp:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n",
    );
    let (_, report) = refused_alike(&aliased, &ship(&[]), "unknown_gateway_secret", |kind| {
        matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "claude")
    })
    .await;
    assert_eq!(report.issues.len(), 1, "{report:#?}");
}

/// Yunta's built-in gateway serving `claude` supersedes the gateway a profile declares for it,
/// so the launch check reads no such block, while the start's gateway check reads it all the
/// same. For a request that overrides nothing, each rule that check refuses with is said as the
/// provider's issue, never as the request's override: a secret no layer declares, a project
/// entry that rebinds the gateway-bound provider, and a bare CLI two gateway profiles bind. A
/// block the layer refuses as it is read is that layer's issue.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launch_check.rs`, `crates/providers/src/launch/resolve.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn a_gateway_the_builtin_gateway_supersedes_is_not_said_as_an_override() {
    let served = || {
        let fx = launchable_fixture();
        fx.engine.set_builtin_gateway_info_hook(Arc::new(|| {
            Some(yunta_providers::launch::BuiltinGateway {
                url: "http://127.0.0.1:43210".to_string(),
                api: yunta_providers::launch::ModelApi::AnthropicMessages,
            })
        }));
        fx
    };
    let provider = |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::Provider { provider, .. } if provider == "claude");
    let no_override = |report: &PreflightReport| {
        assert!(
            !kinds(report)
                .iter()
                .any(|kind| matches!(kind, PreflightIssueKind::OverrideInvalid { .. })),
            "a request that overrides nothing has no override issue: {report:#?}"
        );
    };
    let gateway_claude =
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway: \"https://gw.example.com\"\n";

    let declared = served();
    write(&declared, ORG_CONFIG_PATH, gateway_claude);
    let statuses: Vec<ProviderStatusView> =
        serde_json::from_value(call_rpc(&declared.disp, "provider.status", json!({})).await)
            .unwrap();
    let claude = statuses
        .iter()
        .find(|status| status.id == "claude")
        .unwrap();
    assert!(
        claude
            .gateway
            .as_ref()
            .is_some_and(|gateway| gateway.builtin),
        "the built-in gateway serves claude: {claude:#?}"
    );

    let undeclared = served();
    write(
        &undeclared,
        ORG_CONFIG_PATH,
        &format!("{gateway_claude}    secrets:\n      - ANTHROPIC_AUTH_TOKEN: ORG_TOK\n"),
    );
    let (_, report) = refused_without_inputs(&undeclared, "unknown_gateway_secret", provider).await;
    no_override(&report);

    let rebound = served();
    write(&rebound, ORG_CONFIG_PATH, gateway_claude);
    write(
        &rebound,
        PROJECT_CONFIG_PATH,
        &format!("{PROJECT_CONFIG}providers:\n  claude:\n    cli: claude\n"),
    );
    let (_, report) = refused_without_inputs(
        &rebound,
        "config_project_provider_bypasses_gateway",
        provider,
    )
    .await;
    no_override(&report);

    let two_profiles = served();
    write(
        &two_profiles,
        ORG_CONFIG_PATH,
        "version: 1\nproviders:\n  claude-us:\n    cli: claude\n    gateway: \"https://us.gw.example.com\"\n  claude-eu:\n    cli: claude\n    gateway: \"https://eu.gw.example.com\"\n",
    );
    let (_, report) =
        refused_without_inputs(&two_profiles, "ambiguous_cli_gateway_binding", provider).await;
    no_override(&report);

    for org in [
        "    cli: claude\n    gateway:\n      url: \"https://gw.example.com\"\n      base_url_env: \"1BAD\"\n",
        "    cli: claude\n    gateway: \"ftp://gw.example.com\"\n",
    ] {
        let invalid = served();
        write(
            &invalid,
            ORG_CONFIG_PATH,
            &format!("version: 1\nproviders:\n  claude:\n{org}"),
        );
        let (_, report) = refused_without_inputs(&invalid, "config_invalid", |kind| {
            matches!(kind, PreflightIssueKind::ConfigInvalid { .. })
        })
        .await;
        no_override(&report);
    }
}

/// A start refused for an issue of the policy's and an issue of the request's speaks for the
/// policy's: the refusal's fix is the policy issue's, and the audit records the start under the
/// policy's rule, though the report lists the missing input first.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/protocol/src/views.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_start_the_policy_refuses_is_audited_under_the_policy_rule() {
    let fx = launchable_fixture();
    save_policy(
        &fx,
        OrgPolicy {
            providers_allow: vec!["codex".into()],
            ..OrgPolicy::default()
        },
    )
    .await;
    let (err, report) = refused_start(
        &fx,
        &RunRequest {
            request: None,
            ..ship(&[])
        },
    )
    .await;
    assert_eq!(
        kinds(&report),
        vec![
            &PreflightIssueKind::InputMissing {
                input: "request".into()
            },
            &PreflightIssueKind::PolicyDenied {
                rule: "policy_provider_denied".into()
            },
        ]
    );
    assert_eq!(err.code, ErrorCode::Invalid, "{err:?}");
    assert_eq!(
        refused_start_audited_under(&fx).await.as_deref(),
        Some("policy_provider_denied")
    );
    assert_eq!(err.fix, report.issues[1].fix, "{err:?}");
}

/// The rule the audit records the last `run.start` under, after checking that it records it
/// as refused.
async fn refused_start_audited_under(fx: &Fixture) -> Option<String> {
    let page: AuditExportPage = serde_json::from_value(
        call_rpc(
            &fx.disp,
            "audit.export",
            json!(AuditExportParams {
                since_seq: Some(0),
                limit: Some(100),
            }),
        )
        .await,
    )
    .unwrap();
    let start = page
        .records
        .iter()
        .rev()
        .find(|record| record.method == "run.start")
        .expect("the refused start is audited");
    assert!(!start.allowed, "{start:?}");
    start.rule.clone()
}

/// A `claude` profile in the organization layer whose declared loopback gateway nothing
/// answers at.
fn unanswered_gateway() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!(
        "version: 1\nproviders:\n  claude:\n    cli: claude\n    gateway:\n      url: \"http://127.0.0.1:{port}\"\n      access: private\n"
    )
}

/// Every check that reads the configuration runs whenever the configuration loads, beside an
/// issue of a configuration that loads: the strict token budget no provider enforces, or a CA
/// bundle that does not load. Under a policy the server's run-start check refuses, the report
/// holds the policy's issue too, the refusal speaks for it and the audit records its rule; and
/// the gateway step dials a declared loopback gateway nothing answers at. A layer that does not
/// load asks neither: what it would say is not known while the layer is unread.
///
/// Reached by: `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn a_configuration_that_loads_is_checked_whatever_else_it_says() {
    let strict_budget =
        PROJECT_CONFIG.replace("limits:\n", "limits:\n  strict_token_budget: true\n");
    let remote_only = OrgPolicy {
        execution: ExecutionMode::RemoteOnly,
        ..OrgPolicy::default()
    };
    let is_policy = |kind: &PreflightIssueKind| {
        *kind
            == PreflightIssueKind::PolicyDenied {
                rule: "policy_remote_only".into(),
            }
    };
    let says_key = |key: &'static str| move |kind: &PreflightIssueKind| matches!(kind, PreflightIssueKind::ConfigInvalid { path, .. } if path == key);

    let budget = launchable_fixture();
    write(&budget, PROJECT_CONFIG_PATH, &strict_budget);
    let ca_bundle = launchable_fixture();
    write(
        &ca_bundle,
        ORG_CONFIG_PATH,
        &format!(
            "version: 1\nnetwork:\n  ca_bundle: \"{}\"\n",
            ca_bundle.tmp.path().join("corp-ca.pem").display()
        ),
    );
    for (fx, key) in [
        (&budget, "limits.strict_token_budget"),
        (&ca_bundle, "network.ca_bundle"),
    ] {
        save_policy(fx, remote_only.clone()).await;
        let (err, report) = refused_start(fx, &ship(&[])).await;
        assert_eq!(report.issues.len(), 2, "{report:#?}");
        assert!(kinds(&report).into_iter().any(says_key(key)), "{report:#?}");
        assert!(kinds(&report).into_iter().any(is_policy), "{report:#?}");
        let leading = report.leading_issue().unwrap();
        assert!(is_policy(&leading.kind), "{report:#?}");
        assert_eq!(err.fix, leading.fix, "{err:?}");
        assert_eq!(
            refused_start_audited_under(fx).await.as_deref(),
            Some("policy_remote_only")
        );
    }

    let dialed = launchable_fixture();
    write(&dialed, PROJECT_CONFIG_PATH, &strict_budget);
    write(&dialed, ORG_CONFIG_PATH, &unanswered_gateway());
    let (_, report) = refused_start(&dialed, &ship(&[])).await;
    assert!(
        kinds(&report)
            .into_iter()
            .any(says_key("limits.strict_token_budget")),
        "{report:#?}"
    );
    assert!(
        kinds(&report).contains(&&PreflightIssueKind::GatewayUnavailable {
            provider: "claude".into()
        }),
        "{report:#?}"
    );

    let unread = launchable_fixture();
    write(&unread, ORG_CONFIG_PATH, &unanswered_gateway());
    write(&unread, "person/config.yaml", "version: 1\nlimits: [\n");
    save_policy(&unread, remote_only).await;
    let (_, report) = refused_start(&unread, &ship(&[])).await;
    assert!(
        matches!(
            kinds(&report).as_slice(),
            [PreflightIssueKind::ConfigInvalid { scope, .. }] if scope == "person"
        ),
        "{report:#?}"
    );
    assert_eq!(
        refused_start_audited_under(&unread).await.as_deref(),
        Some("config_invalid")
    );
}
