//! What `config.check` and `provider.status` say stops a launch is what refuses it: each check
//! reports the launch value's issues in the value's own words (code, message, fix), and a run
//! started anyway fails its launch with those issues. `provider.status` says all of them;
//! `config.check` says the ones an edit to a configuration layer fixes, and passes a
//! configuration that is right on a machine that lacks the CLI. The preflight's half of the same
//! rule is proven by the engine's `enterprise_runtime_contract`, except for the trust store,
//! whose issue all three checks say here.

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
use yunta_domain::event::{Actor, DecisionKind, Surface};
use yunta_domain::id::{OptionId, Timestamp};
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{DecisionResolveParams, RunRequest};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    PreflightIssueKind, PreflightReport, ProviderStatusView, WorkflowCheckView,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};

/// One issue as a reader sees it: code, message, fix.
type Said = (String, String, String);

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_780_000_000_000))
}

/// A repository whose `launch` workflow waits at a gate, then runs the agent node `work` as
/// `builder` (`claude`), on a machine whose organization layer points `claude` at a binary that
/// is not installed.
struct Fixture {
    tmp: TempDir,
    engine: Arc<Engine>,
    disp: Dispatcher,
}

fn fixture() -> Fixture {
    fixture_with("")
}

/// [`fixture`] with `claude_keys`, YAML lines at the indent of a provider's keys, added to the
/// organization layer's `claude` profile.
fn fixture_with(claude_keys: &str) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let person = tmp.path().join("person");
    let data = tmp.path().join("data");
    for dir in [&repo.join(".yunta/workflows"), &person, &data] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: claude\n    model: sonnet\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/launch.yaml"),
        r#"version: 1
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
"#,
    )
    .unwrap();
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "initial"]).unwrap();
    let missing: PathBuf = tmp.path().join("opt/claude");
    std::fs::write(
        data.join("org-config.yaml"),
        format!(
            "version: 1\nproviders:\n  claude:\n    cli: claude\n    command: [\"{}\"]\n{claude_keys}",
            missing.display()
        ),
    )
    .unwrap();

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
    let auth = AuthContext::local_admin("local-admin".to_string());
    let resp = disp
        .handle_with_auth(
            RpcRequest::new(RpcId::Number(1), method, params),
            Surface::Cli,
            &auth,
        )
        .await;
    if let Some(err) = resp.error {
        panic!("{method}: {:?}", err.data);
    }
    resp.result.unwrap_or(Value::Null)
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
