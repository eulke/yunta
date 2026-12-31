//! End-to-end integration tests for `NodeKind::Call` sub-workflow execution:
//! nested typed inputs/outputs, child gates surviving restart replay, static and
//! dynamic cycle refusal, `limits.call_depth` ceiling refusal, and transitive
//! organization policy enforcement at preflight, start, and continuation.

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
use yunta_domain::event::{Event, EventBody, RunStatus, StopReason, Surface};
use yunta_domain::id::{AgentName, OptionId, Timestamp};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{DecisionResolveParams, DecisionResolveResult, RunRequest};
use yunta_protocol::rpc::{RpcId, RpcRequest};
use yunta_protocol::views::{
    DecisionView, Page, PreflightIssueKind, PreflightReport, RunView, WorkflowCheckView,
};
use yunta_server::auth::AuthContext;
use yunta_server::dispatch::Dispatcher;
use yunta_testkit::plans;
use yunta_workspace::git::HermeticGit;

/// Whether a refused `run.start` carries a launch report that finds its workflow broken, in
/// words that name `what`.
fn refused_for_workflow(err: &yunta_protocol::error::ProtocolError, what: &str) -> bool {
    PreflightReport::of_refusal(err).is_some_and(|report| {
        report.issues.iter().any(|issue| {
            matches!(issue.kind, PreflightIssueKind::WorkflowInvalid { .. })
                && issue.message.contains(what)
        })
    })
}

/// Fixed epoch timestamp in milliseconds for deterministic test clocks.
const FIXED_NOW_MS: i64 = 1_765_000_000_000;

/// Policy bundle TTL in milliseconds used when installing test organization policies.
const TEST_POLICY_TTL_MS: u64 = 600_000;

fn fixed_clock_at(ms: i64) -> Clock {
    Arc::new(move || Timestamp::from_millis(ms))
}

fn init_git_repo(dir: &Path, config_yaml: &str, workflows: &[(&str, &str)]) {
    std::fs::create_dir_all(dir.join(".yunta/workflows")).unwrap();
    std::fs::write(dir.join("README.md"), "# subworkflow test repo\n").unwrap();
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

async fn rpc_ok<T: serde::de::DeserializeOwned>(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> T {
    let val = rpc_call(disp, auth, method, params)
        .await
        .unwrap_or_else(|e| panic!("RPC `{method}` failed unexpectedly: {e:?}"));
    serde_json::from_value(val).unwrap_or_else(|e| panic!("RPC `{method}` decode failed: {e}"))
}

async fn rpc_err(
    disp: &Dispatcher,
    auth: &AuthContext,
    method: &str,
    params: Value,
) -> yunta_protocol::error::ProtocolError {
    rpc_call(disp, auth, method, params)
        .await
        .expect_err(&format!("expected RPC `{method}` to fail"))
}

fn build_dispatcher(repo: &Path, data: &Path, person: &Path) -> Arc<Dispatcher> {
    let engine = Arc::new(
        Engine::open(
            repo.to_path_buf(),
            person.to_path_buf(),
            data.to_path_buf(),
            Arc::new(InMemoryForge::new()),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(data.with_file_name("home")),
        )
        .unwrap(),
    );
    Arc::new(Dispatcher::new(engine, data.join("daemon.sock"), "alice".into()).unwrap())
}

#[tokio::test]
async fn nested_call_executes_inputs_gates_and_outputs_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\nlimits:\n  call_depth: 3\n";
    let leaf_wf = r#"version: 1
description: Leaf sub-workflow computing typed outputs
inputs:
  label:
    type: text
    required: true
  repeat:
    type: int
    required: true
  strict:
    type: bool
    default: "true"
outputs:
  ok: nodes.produce.ok
  summary: nodes.produce.summary
defaults:
  on_failure: { "*": ask }
nodes:
  confirm:
    kind: gate
    options:
      - { id: go, label: Go }
      - { id: skip, label: Skip }
  produce:
    kind: command
    after: [confirm]
    when: gates.confirm == "go" && inputs.strict == true && inputs.repeat == 2
    context: [inputs.label]
    outputs:
      ok: bool
      summary: text
    script: |
      python3 -c '
      import json, os
      ctx = open(os.environ["YUNTA_CONTEXT"]).read()
      assert "from-prep" in ctx, f"missing templated input in context: {ctx}"
      with open(os.environ["YUNTA_OUTPUTS"], "w") as f:
          json.dump({"ok": True, "summary": "leaf-ok:from-prep"}, f)
      '
"#;

    let middle_wf = r#"version: 1
description: Middle sub-workflow calling leaf
inputs:
  tag:
    type: text
    required: true
  times:
    type: int
    default: "2"
outputs:
  verdict: nodes.inner.ok
  note: nodes.inner.summary
defaults:
  on_failure: { "*": ask }
nodes:
  inner:
    kind: call
    workflow: leaf
    inputs:
      label: "${inputs.tag}"
      repeat: "${inputs.times}"
    gates:
      confirm: go
"#;

    let root_wf = r#"version: 1
description: Root workflow chaining prep -> middle -> leaf -> verify
outputs:
  final-note: nodes.verify.final-note
defaults:
  on_failure: { "*": ask }
nodes:
  prep:
    kind: command
    outputs:
      summary: text
    script: |
      printf '{"summary":"from-prep"}' > "$YUNTA_OUTPUTS"
  mid:
    kind: call
    after: [prep]
    workflow: middle
    inputs:
      tag: "${nodes.prep.summary}"
  verify:
    kind: command
    after: [mid]
    when: nodes.mid.verdict == true
    context: [nodes.mid.note]
    outputs:
      final-note: text
    script: |
      python3 -c '
      import json, os
      ctx = open(os.environ["YUNTA_CONTEXT"]).read()
      assert "leaf-ok:from-prep" in ctx, f"missing child output in context: {ctx}"
      with open(os.environ["YUNTA_OUTPUTS"], "w") as f:
          json.dump({"final-note": "verified:leaf-ok:from-prep"}, f)
      '
"#;

    init_git_repo(
        &repo,
        cfg,
        &[("leaf", leaf_wf), ("middle", middle_wf), ("root", root_wf)],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let check: WorkflowCheckView =
        rpc_ok(&disp, &admin, "workflow.check", json!({ "name": "root" })).await;
    assert!(
        check.ok,
        "valid nested call workflow must pass static check: {:?}",
        check.diagnostics
    );

    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(run.status, RunStatus::Finished);

    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": run.id })).await;
    let call_paths: Vec<String> = events_page
        .items
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::CallEntered { node, .. } => Some(node.as_str().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(call_paths, vec!["mid", "mid/inner"]);
    assert!(
        events_page.items.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFinished { node, .. } if node.as_str() == "mid/inner/produce"
        )),
        "expected nested child node completion in unified event log"
    );

    let receipt_val: Value =
        rpc_ok(&disp, &admin, "run.receipt", json!({ "run_id": run.id })).await;
    assert_eq!(
        receipt_val["workflow_outputs"]["final-note"],
        json!("verified:leaf-ok:from-prep")
    );
}

#[tokio::test]
async fn gate_inside_called_workflow_pauses_enforces_approvers_and_survives_restart() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child workflow with a human gate
outputs:
  answer: nodes.after-gate.answer
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    approvers: [alice]
    options:
      - { id: ship, label: Ship }
      - { id: cancel, label: Cancel }
  after-gate:
    kind: command
    after: [approve]
    when: gates.approve == "ship"
    outputs:
      answer: text
    script: |
      printf '{"answer":"approved-in-child"}' > "$YUNTA_OUTPUTS"
"#;

    let parent_wf = r#"version: 1
description: Parent invoking gated child workflow
outputs:
  propagated: nodes.wrap.propagated
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child
  wrap:
    kind: command
    after: [sub]
    context: [nodes.sub.answer]
    outputs:
      propagated: text
    script: |
      python3 -c '
      import json, os
      ctx = open(os.environ["YUNTA_CONTEXT"]).read()
      assert "approved-in-child" in ctx
      with open(os.environ["YUNTA_OUTPUTS"], "w") as f:
          json.dump({"propagated": "parent-saw:approved-in-child"}, f)
      '
"#;

    init_git_repo(&repo, cfg, &[("child", child_wf), ("parent", parent_wf)]);
    let disp1 = build_dispatcher(&repo, &data, &person);
    let alice = AuthContext::local_admin("alice".into());
    let bob = AuthContext::local_admin("bob".into());

    let started: RunView = rpc_ok(
        &disp1,
        &alice,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(started.status, RunStatus::Waiting);
    assert_eq!(started.decisions.len(), 1);
    let dec = &started.decisions[0];
    assert_eq!(dec.node.as_str(), "sub/approve");

    let dec_view: DecisionView = rpc_ok(
        &disp1,
        &alice,
        "decision.get",
        json!({ "run_id": started.id, "decision_id": dec.id }),
    )
    .await;
    assert!(dec_view.open);
    assert_eq!(dec_view.node.as_str(), "sub/approve");
    assert!(
        dec_view
            .menu
            .iter()
            .any(|m| m.option.as_str() == "ship" && m.offered),
        "child gate menu must offer `ship`: {:?}",
        dec_view.menu
    );

    // Unauthorized actor must be refused by the child gate's `approvers: [alice]`.
    let denied = rpc_call(
        &disp1,
        &bob,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: started.id.clone(),
            decision_id: dec.id.clone(),
            option: OptionId::parse("ship").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .expect_err("unauthorized actor must be refused on child gate");
    assert_eq!(denied.code, ErrorCode::Forbidden);
    assert_eq!(denied.rule.as_deref(), Some("gate_approver_denied"));

    // Simulate a daemon restart AND delete `child.yaml` from disk to prove immutable
    // replay strictly from persisted `CallEntered.workflow_digest` in the blob store.
    drop(disp1);
    std::fs::remove_file(repo.join(".yunta/workflows/child.yaml")).unwrap();
    let disp2 = build_dispatcher(&repo, &data, &person);

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp2,
        &alice,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: started.id.clone(),
            decision_id: dec.id.clone(),
            option: OptionId::parse("ship").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(finished.status, RunStatus::Finished);

    let receipt_val: Value = rpc_ok(
        &disp2,
        &alice,
        "run.receipt",
        json!({ "run_id": started.id }),
    )
    .await;
    assert_eq!(
        receipt_val["workflow_outputs"]["propagated"],
        json!("parent-saw:approved-in-child")
    );
}

#[tokio::test]
async fn static_and_dynamic_call_cycles_are_rejected() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let self_cycle = r#"version: 1
description: Self recursive workflow
defaults:
  on_failure: { "*": ask }
nodes:
  recurse:
    kind: call
    workflow: self-cycle
"#;
    let cyc_a = r#"version: 1
description: Mutual cycle A
defaults:
  on_failure: { "*": ask }
nodes:
  to-b:
    kind: call
    workflow: cyc-b
"#;
    let cyc_b = r#"version: 1
description: Mutual cycle B
defaults:
  on_failure: { "*": ask }
nodes:
  to-a:
    kind: call
    workflow: cyc-a
"#;
    let dyn_parent = r#"version: 1
description: Pauses before call so disk edit can introduce a dynamic cycle
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: gate
    ask: always
    options:
      - { id: proceed, label: Proceed }
  sub:
    kind: call
    after: [hold]
    workflow: dyn-child
"#;
    let dyn_child_safe = r#"version: 1
description: Initially acyclic child
defaults:
  on_failure: { "*": ask }
nodes:
  ok:
    kind: command
    script: "true"
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("self-cycle", self_cycle),
            ("cyc-a", cyc_a),
            ("cyc-b", cyc_b),
            ("dyn-parent", dyn_parent),
            ("dyn-child", dyn_child_safe),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // 1. Static self-cycle and mutual cycle fail both `workflow.check` and `run.start`.
    for name in ["self-cycle", "cyc-a"] {
        let chk: WorkflowCheckView =
            rpc_ok(&disp, &admin, "workflow.check", json!({ "name": name })).await;
        assert!(!chk.ok, "{name} must fail static check");
        assert!(
            chk.diagnostics.iter().any(|d| d.message.contains("cycle")),
            "expected cycle diagnostic for {name}, got {:?}",
            chk.diagnostics
        );
        let start_err = rpc_call(
            &disp,
            &admin,
            "run.start",
            json!(RunRequest {
                workflow: name.into(),
                ..Default::default()
            }),
        )
        .await
        .expect_err("cyclic workflow must fail run.start");
        // A broken workflow is not the caller's to fix by changing the request.
        assert_eq!(start_err.code, ErrorCode::Refused);
        assert!(
            refused_for_workflow(&start_err, "cycle"),
            "{name}: {start_err:?}"
        );
    }

    // 2. Dynamic cycle introduced on disk while paused before the `call` node is refused at runtime.
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "dyn-parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused.decisions[0].id.clone();

    std::fs::write(
        repo.join(".yunta/workflows/dyn-child.yaml"),
        r#"version: 1
description: Mutated to call back into dyn-parent
defaults:
  on_failure: { "*": ask }
nodes:
  boom:
    kind: call
    workflow: dyn-parent
"#,
    )
    .unwrap();

    let err = rpc_call(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("proceed").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .expect_err("dynamic call cycle must be rejected at runtime");
    assert!(
        err.problem.contains("cycle"),
        "expected cycle rejection message, got {err:?}"
    );
    let stopped: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": paused.id })).await;
    assert_eq!(
        stopped.status,
        RunStatus::Stopped,
        "dynamic call cycle refusal must transition run to Stopped instead of stranding Running"
    );
}

#[tokio::test]
async fn call_depth_ceiling_rejects_static_and_dynamic_overflow() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\nlimits:\n  call_depth: 1\n";
    let leaf = r#"version: 1
description: Leaf
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: command
    script: "true"
"#;
    let one_deep = r#"version: 1
description: Depth 1 caller
defaults:
  on_failure: { "*": ask }
nodes:
  c1:
    kind: call
    workflow: leaf
"#;
    let two_deep = r#"version: 1
description: Depth 2 caller exceeding limits.call_depth=1
defaults:
  on_failure: { "*": ask }
nodes:
  c0:
    kind: call
    workflow: one-deep
"#;
    let dyn_root = r#"version: 1
description: Pauses before calling mutable mid workflow
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: gate
    ask: always
    options:
      - { id: go, label: Go }
  c0:
    kind: call
    after: [hold]
    workflow: mutable-mid
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("leaf", leaf),
            ("one-deep", one_deep),
            ("two-deep", two_deep),
            ("dyn-root", dyn_root),
            ("mutable-mid", leaf),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // Depth 1 passes check and executes cleanly.
    let ok_chk: WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "one-deep" }),
    )
    .await;
    assert!(ok_chk.ok, "depth 1 must pass: {:?}", ok_chk.diagnostics);
    let ok_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "one-deep".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(ok_run.status, RunStatus::Finished);

    // Depth 2 fails static check and run.start against limits.call_depth=1.
    let bad_chk: WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "two-deep" }),
    )
    .await;
    assert!(!bad_chk.ok);
    assert!(
        bad_chk
            .diagnostics
            .iter()
            .any(|d| d.message.contains("call_depth")),
        "expected call_depth diagnostic, got {:?}",
        bad_chk.diagnostics
    );
    let bad_start = rpc_call(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "two-deep".into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("depth 2 must fail run.start");
    assert_eq!(bad_start.code, ErrorCode::Refused);
    assert!(
        refused_for_workflow(&bad_start, "call_depth"),
        "{bad_start:?}"
    );

    // Dynamic depth overflow introduced on disk while paused before entering `mutable-mid`.
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "dyn-root".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused.decisions[0].id.clone();

    std::fs::write(repo.join(".yunta/workflows/mutable-mid.yaml"), one_deep).unwrap();

    let err = rpc_call(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .expect_err("dynamic call_depth overflow must fail closed");
    assert!(
        err.problem.contains("call_depth"),
        "expected call_depth refusal, got {err:?}"
    );
    let stopped: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": paused.id })).await;
    assert_eq!(
        stopped.status,
        RunStatus::Stopped,
        "dynamic call_depth refusal must transition run to Stopped instead of stranding Running"
    );
}

#[tokio::test]
async fn org_policy_denies_called_workflow_agent_profile_at_preflight_start_and_continuation() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = r#"version: 1
agent_profiles:
  allowed-claude:
    provider: claude
    model: claude-sonnet-4-6
  denied-codex:
    provider: codex
    model: gpt-5-codex
"#;
    let sub_denied = r#"version: 1
description: Child workflow using a policy-denied provider agent profile
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    role: denied-codex
    permissions: read
    prompt: "inspect"
  settle:
    kind: gate
    after: [work]
    shows: [findings]
    options:
      - { id: ok, label: Ok }
"#;
    let caller_denied = r#"version: 1
description: Caller referencing sub-denied
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: sub-denied
"#;
    let sub_gated = r#"version: 1
description: Child workflow pausing at gate before using denied-codex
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
    role: denied-codex
    permissions: read
    prompt: "inspect"
  settle:
    kind: gate
    after: [work]
    shows: [findings]
    options:
      - { id: ok, label: Ok }
"#;
    let caller_gated = r#"version: 1
description: Caller referencing sub-gated
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: sub-gated
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("sub-denied", sub_denied),
            ("caller-denied", caller_denied),
            ("sub-gated", sub_gated),
            ("caller-gated", caller_gated),
        ],
    );

    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let strict_policy = OrgPolicy {
        providers_allow: vec!["claude".to_string()],
        models_allow: vec!["claude-sonnet-4-6".to_string()],
        ..Default::default()
    };
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!({ "policy": strict_policy, "ttl_ms": TEST_POLICY_TTL_MS }),
    )
    .await;

    // 1. Preflight and run.start both refuse the called workflow's disallowed agent profile.
    let preflight: PreflightReport = rpc_ok(
        &disp,
        &admin,
        "run.preflight",
        json!(RunRequest {
            workflow: "caller-denied".into(),
            ..Default::default()
        }),
    )
    .await;
    assert!(
        !preflight.ok(),
        "preflight must reject denied child agent profile"
    );

    let start_err = rpc_call(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "caller-denied".into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("run.start must reject denied child agent profile");
    assert_eq!(start_err.code, ErrorCode::Refused);

    // 2. Policy tightened while paused inside a called workflow gate blocks continuation.
    let open_policy = OrgPolicy::default();
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!({ "policy": open_policy, "ttl_ms": TEST_POLICY_TTL_MS }),
    )
    .await;

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "caller-gated".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    assert_eq!(paused.decisions[0].node.as_str(), "sub/approve");

    // Tighten policy before resolving child gate and verify continuation fails closed.
    let _: Value = rpc_ok(
        &disp,
        &admin,
        "policy.save",
        json!({ "policy": strict_policy, "ttl_ms": TEST_POLICY_TTL_MS }),
    )
    .await;

    let cont_err = rpc_call(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: paused.decisions[0].id.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .expect_err("tightened org policy must refuse continuing into denied child agent profile");
    assert_eq!(cont_err.code, ErrorCode::Refused);
}

#[tokio::test]
async fn called_workflow_supports_internal_gate_route_loopback_and_failure_retry() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child workflow with gate loop-back route
outputs:
  result: nodes.draft.val
defaults:
  on_failure: { "*": ask }
nodes:
  draft:
    kind: command
    outputs:
      val: text
    script: |
      printf '{"val":"drafted"}' > "$YUNTA_OUTPUTS"
  review:
    kind: gate
    after: [draft]
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: draft, max: 2 }
"#;
    let parent_wf = r#"version: 1
description: Parent calling child with internal route
outputs:
  final-val: nodes.sub.result
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child
"#;

    init_git_repo(&repo, cfg, &[("child", child_wf), ("parent", parent_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let r1: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(r1.status, RunStatus::Waiting);
    assert_eq!(r1.decisions[0].node.as_str(), "sub/review");

    // First choose `revise` (loop-back `to: draft` inside `sub`), which must route
    // `sub/review -> sub/draft`, re-run `sub/draft` visit 2, and re-open `sub/review`.
    let r2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: r1.id.clone(),
            decision_id: r1.decisions[0].id.clone(),
            option: OptionId::parse("revise").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(r2.status, RunStatus::Waiting);
    let open_r2 = r2
        .decisions
        .iter()
        .find(|d| d.open)
        .expect("expected reopened open decision on sub/review");
    assert_eq!(open_r2.node.as_str(), "sub/review");
    assert_ne!(open_r2.id, r1.decisions[0].id);

    // Now approve; parent must finish with mapped child output.
    let r3: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: r1.id.clone(),
            decision_id: open_r2.id.clone(),
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(r3.status, RunStatus::Finished);

    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": r1.id })).await;
    assert!(
        events_page.items.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeRouted { from, to, round: 1, .. }
                if from.as_str() == "sub/review" && to.as_str() == "sub/draft"
        )),
        "expected qualified child NodeRouted event"
    );
    assert!(
        events_page.items.iter().any(|e| matches!(
            &e.body,
            EventBody::NodeFinished { node, visit: 2, .. } if node.as_str() == "sub/draft"
        )),
        "expected visit 2 of child node after loop-back"
    );
}

#[tokio::test]
async fn child_delivery_judgment_cannot_bypass_root_invariant() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child edits tree and has its own passing invariant
defaults:
  on_failure: { "*": ask }
nodes:
  child-inv:
    kind: command
    invariant: true
    script: "true"
  mutate:
    kind: command
    permissions: edit
    scope: ["child.txt"]
    script: |
      printf 'changed\n' > child.txt
"#;
    let parent_wf = r#"version: 1
description: Parent has a failing invariant that must still run after child judgment
defaults:
  on_failure: { "*": ask }
nodes:
  root-inv:
    kind: command
    invariant: true
    script: "false"
  sub:
    kind: call
    workflow: child
"#;

    init_git_repo(&repo, cfg, &[("child", child_wf), ("parent", parent_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_ne!(
        run.status,
        RunStatus::Finished,
        "child delivery judgment must not allow parent to finish while root invariant fails"
    );

    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": run.id })).await;
    assert!(
        events_page.items.iter().any(|e| matches!(
            &e.body,
            EventBody::DeliveryJudged { delivery_point, .. } if delivery_point == "sub/end"
        )),
        "expected child delivery judgment at sub/end"
    );
    assert!(
        events_page.items.iter().any(|e| matches!(
            &e.body,
            EventBody::DeliveryJudged { delivery_point, results, .. }
                if delivery_point == "end"
                    && results.iter().any(|r| r.name == "invariant:root-inv")
        )),
        "root invariant must still be evaluated at root `end` after child judgment"
    );
}

#[tokio::test]
async fn child_gate_expiry_uses_owning_workflow_even_with_colliding_root_gate() {
    /// Two minutes in milliseconds to advance past the child gate's 1m expiry.
    const TWO_MINUTES_MS: i64 = 120_000;

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child with colliding gate name and 1m expiry
outputs:
  picked: gates.confirm
defaults:
  on_failure: { "*": ask }
nodes:
  confirm:
    kind: gate
    ask: always
    expires: 1m
    on_expiry: child-proceed
    options:
      - { id: child-proceed, label: Child proceed }
      - { id: child-stop, label: Child stop }
"#;
    let parent_wf = r#"version: 1
description: Parent with same-named gate and different on_expiry
outputs:
  child-choice: nodes.sub.picked
defaults:
  on_failure: { "*": ask }
nodes:
  confirm:
    kind: gate
    ask: always
    expires: 10m
    on_expiry: root-fallback
    options:
      - { id: root-go, label: Root go }
      - { id: root-fallback, label: Root fallback }
  sub:
    kind: call
    after: [confirm]
    workflow: child
"#;

    init_git_repo(&repo, cfg, &[("child", child_wf), ("parent", parent_wf)]);
    let engine = Arc::new(
        Engine::open(
            repo.clone(),
            person.clone(),
            data.clone(),
            Arc::new(InMemoryForge::new()),
            fixed_clock_at(FIXED_NOW_MS),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap(),
    );
    let disp = Arc::new(
        Dispatcher::new(engine.clone(), data.join("daemon.sock"), "alice".into()).unwrap(),
    );
    let admin = AuthContext::local_admin("alice".into());

    let r1: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(r1.decisions[0].node.as_str(), "confirm");

    let r2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: r1.id.clone(),
            decision_id: r1.decisions[0].id.clone(),
            option: OptionId::parse("root-go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(r2.status, RunStatus::Waiting);
    let child_dec = r2.decisions.iter().find(|d| d.open).unwrap();
    assert_eq!(child_dec.node.as_str(), "sub/confirm");

    let processed = engine
        .tick_expired_decisions_at(FIXED_NOW_MS + TWO_MINUTES_MS, None)
        .await
        .unwrap();
    assert_eq!(processed, 1);

    let finished: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": r1.id })).await;
    assert_eq!(finished.status, RunStatus::Finished);
    let receipt_val: Value = rpc_ok(&disp, &admin, "run.receipt", json!({ "run_id": r1.id })).await;
    assert_eq!(
        receipt_val["workflow_outputs"]["child-choice"],
        json!("child-proceed")
    );
}

#[tokio::test]
async fn nested_restart_replay_survives_deleted_leaf_corrupted_mid_and_active_policy() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\nlimits:\n  call_depth: 3\n";
    let leaf_wf = r#"version: 1
description: Leaf with gate
outputs:
  done: nodes.work.done
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: ok, label: Ok }
  work:
    kind: command
    after: [approve]
    outputs:
      done: text
    script: |
      printf '{"done":"nested-replayed"}' > "$YUNTA_OUTPUTS"
"#;
    let mid_wf = r#"version: 1
description: Middle calling leaf
outputs:
  val: nodes.inner.done
defaults:
  on_failure: { "*": ask }
nodes:
  inner:
    kind: call
    workflow: leaf
"#;
    let root_wf = r#"version: 1
description: Root calling mid
outputs:
  final-val: nodes.mid.val
defaults:
  on_failure: { "*": ask }
nodes:
  mid:
    kind: call
    workflow: mid
"#;

    init_git_repo(
        &repo,
        cfg,
        &[("leaf", leaf_wf), ("mid", mid_wf), ("root", root_wf)],
    );
    let disp1 = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());
    let policy = OrgPolicy {
        providers_allow: vec!["claude".to_string()],
        ..Default::default()
    };
    let _: Value = rpc_ok(
        &disp1,
        &admin,
        "policy.save",
        json!({ "policy": policy, "ttl_ms": TEST_POLICY_TTL_MS }),
    )
    .await;

    let paused: RunView = rpc_ok(
        &disp1,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    assert_eq!(paused.decisions[0].node.as_str(), "mid/inner/approve");

    // Restart, delete `leaf.yaml`, and corrupt `mid.yaml` on disk.
    drop(disp1);
    std::fs::remove_file(repo.join(".yunta/workflows/leaf.yaml")).unwrap();
    std::fs::write(repo.join(".yunta/workflows/mid.yaml"), ":::broken yaml[[[").unwrap();

    let disp2 = build_dispatcher(&repo, &data, &person);
    let _: Value = rpc_ok(
        &disp2,
        &admin,
        "policy.save",
        json!({ "policy": policy, "ttl_ms": TEST_POLICY_TTL_MS }),
    )
    .await;

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp2,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: paused.decisions[0].id.clone(),
            option: OptionId::parse("ok").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(finished.status, RunStatus::Finished);
    let receipt_val: Value = rpc_ok(
        &disp2,
        &admin,
        "run.receipt",
        json!({ "run_id": paused.id }),
    )
    .await;
    assert_eq!(
        receipt_val["workflow_outputs"]["final-val"],
        json!("nested-replayed")
    );
}

#[tokio::test]
async fn call_gate_template_orders_after_gate_and_rejects_invalid_workflow_outputs() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Echoes choice input
inputs:
  choice:
    type: text
    required: true
outputs:
  echoed: inputs.choice
defaults:
  on_failure: { "*": ask }
nodes:
  ok:
    kind: command
    script: "true"
"#;
    let parent_wf = r#"version: 1
description: Forwards gate choice into call.inputs without explicit after
outputs:
  forwarded: nodes.sub.echoed
defaults:
  on_failure: { "*": ask }
nodes:
  mode:
    kind: gate
    ask: always
    options:
      - { id: fast, label: Fast }
      - { id: deep, label: Deep }
  sub:
    kind: call
    workflow: child
    inputs:
      choice: "${gates.mode}"
"#;
    let bad_outputs_wf = r#"version: 1
description: Invalid workflow output reference
outputs:
  broken: nodes.missing.out
defaults:
  on_failure: { "*": ask }
nodes:
  ok:
    kind: command
    script: "true"
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("child", child_wf),
            ("parent", parent_wf),
            ("bad-outputs", bad_outputs_wf),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // 1. Invalid workflow.outputs fails static check.
    let bad_chk: WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "bad-outputs" }),
    )
    .await;
    assert!(
        !bad_chk.ok
            && bad_chk
                .diagnostics
                .iter()
                .any(|d| d.message.contains("unknown node output")),
        "expected invalid workflow output diagnostic, got {:?}",
        bad_chk.diagnostics
    );

    // 2. `${gates.mode}` implicitly orders `sub` after `mode`, pausing at `mode` first.
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    assert_eq!(paused.decisions[0].node.as_str(), "mode");

    let done: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: paused.decisions[0].id.clone(),
            option: OptionId::parse("deep").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(done.status, RunStatus::Finished);
    let receipt_val: Value =
        rpc_ok(&disp, &admin, "run.receipt", json!({ "run_id": paused.id })).await;
    assert_eq!(receipt_val["workflow_outputs"]["forwarded"], json!("deep"));
}

#[tokio::test]
async fn child_command_failure_opens_failure_decision_and_recovers_on_retry() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child command fails once on first visit and succeeds on retry
defaults:
  on_failure: { "*": ask }
nodes:
  flaky:
    kind: command
    script: |
      if [ ! -f ready.flag ]; then
        touch ready.flag
        exit 1
      fi
"#;
    let parent_wf = r#"version: 1
description: Parent invoking flaky child
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child
"#;

    init_git_repo(&repo, cfg, &[("child", child_wf), ("parent", parent_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let fail_dec = paused.decisions.iter().find(|d| d.open).unwrap();
    assert_eq!(fail_dec.node.as_str(), "sub/flaky");

    let done: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: fail_dec.id.clone(),
            option: OptionId::parse("retry").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(done.status, RunStatus::Finished);
}

#[tokio::test]
async fn child_changes_gate_before_pr_enforces_colliding_root_invariant() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child has passing invariant with same name as root invariant, a changes gate, and a PR
defaults:
  on_failure: { "*": ask }
nodes:
  verify:
    kind: command
    invariant: true
    script: "true"
  mutate:
    kind: command
    permissions: edit
    scope: ["child-pr.txt"]
    script: |
      printf 'pr change\n' > child-pr.txt
  review:
    kind: gate
    after: [mutate]
    shows: [changes]
    ask: always
    options:
      - { id: ship, label: "Open PR" }
  pr:
    kind: pull_request
    after: [review]
    title: "Child PR"
"#;
    let parent_wf = r#"version: 1
description: Root declares colliding invariant that fails and must block child PR
defaults:
  on_failure: { "*": ask }
nodes:
  verify:
    kind: command
    invariant: true
    script: "false"
  sub:
    kind: call
    workflow: child
"#;

    init_git_repo(&repo, cfg, &[("child", child_wf), ("parent", parent_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // First pause is at `sub/review` AFTER child's own `verify` invariant passed at `sub/review`.
    let r1: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(r1.status, RunStatus::Waiting);
    let review_dec = r1.decisions.iter().find(|d| d.open).unwrap();
    assert_eq!(review_dec.node.as_str(), "sub/review");

    // Approving `sub/review` advances to `sub/pr`, which MUST re-run delivery judgment with
    // enclosing invariants (`invariant:verify` alongside `invariant:sub/verify`) and block PR.
    let r2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: r1.id.clone(),
            decision_id: review_dec.id.clone(),
            option: OptionId::parse("ship").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(r2.status, RunStatus::Waiting);
    let pr_fail_dec = r2.decisions.iter().find(|d| d.open).unwrap();
    assert_eq!(pr_fail_dec.node.as_str(), "sub/pr");

    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": r1.id })).await;
    assert!(
        !events_page
            .items
            .iter()
            .any(|e| matches!(&e.body, EventBody::PullRequestOpened { .. })),
        "pull request must not open while colliding root invariant fails"
    );
    let pr_judgment = events_page.items.iter().find_map(|e| match &e.body {
        EventBody::DeliveryJudged {
            delivery_point,
            results,
            includes_enclosing_invariants,
            ..
        } if delivery_point == "sub/pr" => Some((results, *includes_enclosing_invariants)),
        _ => None,
    });
    let (results, includes_enclosing) = pr_judgment.expect("expected DeliveryJudged at sub/pr");
    assert!(includes_enclosing);
    assert!(
        results.iter().any(|r| r.name == "invariant:sub/verify"),
        "expected child invariant `invariant:sub/verify` in {results:?}"
    );
    assert!(
        results.iter().any(|r| r.name == "invariant:verify"),
        "expected root invariant `invariant:verify` alongside colliding child invariant in {results:?}"
    );
}

#[tokio::test]
async fn hierarchical_agent_profile_overrides_apply_per_call_path_and_enforce_org_policy() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = r#"version: 1
agent_profiles:
  allowed-claude:
    provider: claude
    model: claude-sonnet-4-6
  denied-codex:
    provider: codex
    model: gpt-5.3-codex
"#;
    let worker_wf = r#"version: 1
description: Worker with undeclared agent profile that must be overridden per call path
defaults:
  on_failure: { "*": ask }
nodes:
  gate:
    kind: gate
    ask: always
    options:
      - { id: go, label: "Go" }
  build:
    kind: agent
    after: [gate]
    role: missing-agent-profile
    permissions: edit
    scope: ["*"]
    prompt: "noop"
"#;
    let parent_wf = r#"version: 1
description: Parent invoking worker twice with independent overrides
defaults:
  on_failure: { "*": ask }
nodes:
  sub-a:
    kind: call
    workflow: worker
  sub-b:
    kind: call
    after: [sub-a]
    workflow: worker
"#;

    init_git_repo(&repo, cfg, &[("worker", worker_wf), ("parent", parent_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // Without overrides, preflight rejects `missing-agent-profile` in called workflow.
    let raw_pre: PreflightReport = rpc_ok(
        &disp,
        &admin,
        "run.preflight",
        json!(RunRequest {
            workflow: "parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert!(!raw_pre.ok());

    // Overriding both call paths to `allowed-claude` resolves the undeclared agent profile at preflight.
    let mut good_agent_profiles = BTreeMap::new();
    good_agent_profiles.insert(
        "sub-a/build".to_string(),
        AgentName::parse("allowed-claude").unwrap(),
    );
    good_agent_profiles.insert(
        "sub-b/build".to_string(),
        AgentName::parse("allowed-claude").unwrap(),
    );
    let good_pre: PreflightReport = rpc_ok(
        &disp,
        &admin,
        "run.preflight",
        json!(RunRequest {
            workflow: "parent".into(),
            agent_profiles: good_agent_profiles,
            ..Default::default()
        }),
    )
    .await;
    assert!(
        !good_pre
            .issues
            .iter()
            .any(|issue| matches!(issue.kind, PreflightIssueKind::MissingAgentProfiles { .. })),
        "per-call-path agent profile overrides should replace undeclared child agent profile, got: {:?}",
        good_pre.issues
    );

    // Start a run with `--agent-profile sub-a/build=denied-codex --agent-profile sub-b/build=allowed-claude`
    // before tightening org policy; it pauses at `sub-a/gate`.
    let mut mixed_agent_profiles = BTreeMap::new();
    mixed_agent_profiles.insert(
        "sub-a/build".to_string(),
        AgentName::parse("denied-codex").unwrap(),
    );
    mixed_agent_profiles.insert(
        "sub-b/build".to_string(),
        AgentName::parse("allowed-claude").unwrap(),
    );
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            agent_profiles: mixed_agent_profiles.clone(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let gate_dec = paused.decisions.iter().find(|d| d.open).unwrap();
    assert_eq!(gate_dec.node.as_str(), "sub-a/gate");

    // Tighten org policy to allow only `claude`.
    let pol = OrgPolicy {
        providers_allow: vec!["claude".to_string()],
        ..OrgPolicy::default()
    };
    disp.engine().set_active_policy(Some(pol));

    // Preflight and start must reject the hierarchical override to `denied-codex`.
    let denied_pre: PreflightReport = rpc_ok(
        &disp,
        &admin,
        "run.preflight",
        json!(RunRequest {
            workflow: "parent".into(),
            agent_profiles: mixed_agent_profiles.clone(),
            ..Default::default()
        }),
    )
    .await;
    assert!(!denied_pre.ok());
    let start_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent".into(),
            agent_profiles: mixed_agent_profiles,
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(start_err.code, ErrorCode::Refused);

    // Continuation of the paused run must also reject the hierarchical `denied-codex` override.
    let cont_err = rpc_err(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: gate_dec.id.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await;
    assert_eq!(cont_err.code, ErrorCode::Refused);
}

#[tokio::test]
async fn excluded_branch_outputs_and_unaccepted_document_inputs_cannot_be_exported() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let unaccepted_doc_child = r#"version: 1
description: Attempts to export raw unaccepted tasks input as an accepted document output
inputs:
  plan:
    type: tasks
    required: true
outputs:
  plan: inputs.plan
defaults:
  on_failure: { "*": ask }
nodes:
  noop:
    kind: command
    script: "true"
"#;
    let forge_parent = r#"version: 1
description: Passes raw literal JSON tasks string into child
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: unaccepted-doc
    inputs:
      plan: '{"claim":"Fake plan","why":{"reason":"None","from":[]},"steps":[],"limits":{"same":[]},"sources":{"read":[]}}'
"#;
    let computed_child = r#"version: 1
description: Exports a computed integer output, boolean expression, and optional excluded branch output
outputs:
  total: "3"
  is-skip: 'gates.pick == "skip"'
  maybe: nodes.skipped-branch.val?
defaults:
  on_failure: { "*": ask }
nodes:
  pick:
    kind: gate
    ask: when_needed
    options:
      - { id: skip, label: "Skip" }
      - { id: run, label: "Run" }
  skipped-branch:
    kind: command
    when: gates.pick == "run"
    outputs:
      val: text
    script: |
      printf '{"val":"never"}\n' > "$YUNTA_OUTPUTS_FILE"
"#;
    let computed_parent = r#"version: 1
description: Consumes computed integer and boolean outputs in typed expressions
outputs:
  matched: nodes.sub.total == 3 && nodes.sub.is-skip
  saw-missing: "!present(nodes.sub.maybe?)"
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: computed-child
    gates:
      pick: skip
  verify-int:
    kind: command
    when: nodes.sub.total == 3 && nodes.sub.is-skip && !present(nodes.sub.maybe?)
    script: "true"
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("unaccepted-doc", unaccepted_doc_child),
            ("forge-parent", forge_parent),
            ("computed-child", computed_child),
            ("computed-parent", computed_parent),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // Exporting an unaccepted `tasks` input must NOT emit `DocumentAccepted` and must fail the call.
    let forged_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "forge-parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(forged_run.status, RunStatus::Waiting);
    let events_page: Page<Event> = rpc_ok(
        &disp,
        &admin,
        "run.events",
        json!({ "run_id": forged_run.id }),
    )
    .await;
    assert!(
        !events_page
            .items
            .iter()
            .any(|e| matches!(&e.body, EventBody::DocumentAccepted { .. })),
        "raw tasks input must never forge DocumentAccepted"
    );
    assert!(
        events_page.items.iter().any(
            |e| matches!(&e.body, EventBody::NodeFailed { node, .. } if node.as_str() == "sub")
        ),
        "unaccepted required document export must emit NodeFailed on call node"
    );

    // Computed integer output type is inferred as Int and evaluates in parent expressions.
    let ok_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "computed-parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(ok_run.status, RunStatus::Finished);
    let receipt: Value = rpc_ok(&disp, &admin, "run.receipt", json!({ "run_id": ok_run.id })).await;
    assert_eq!(receipt["workflow_outputs"]["matched"], json!(true));
    assert_eq!(receipt["workflow_outputs"]["saw-missing"], json!(true));
}

#[tokio::test]
async fn child_end_delivery_failure_preserves_call_path_and_root_rehydration_fault_stops_run() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let failing_child = r#"version: 1
description: Child whose own invariant fails at sub/end
defaults:
  on_failure: { "*": ask }
nodes:
  bad-inv:
    kind: command
    invariant: true
    script: "false"
  mutate:
    kind: command
    permissions: edit
    scope: ["end-fail.txt"]
    script: |
      printf 'x\n' > end-fail.txt
"#;
    let failing_parent = r#"version: 1
description: Parent invoking child with failing invariant
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: failing-child
"#;
    let unentered_child = r#"version: 1
description: Child deleted before it is entered
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: command
    script: "true"
"#;
    let gated_parent = r#"version: 1
description: Parent with gate before unentered call
defaults:
  on_failure: { "*": ask }
nodes:
  gate:
    kind: gate
    ask: always
    options:
      - { id: go, label: "Go" }
  sub:
    kind: call
    after: [gate]
    workflow: unentered-child
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("failing-child", failing_child),
            ("failing-parent", failing_parent),
            ("unentered-child", unentered_child),
            ("gated-parent", gated_parent),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // 1. Failing child end-of-workflow delivery opens failure decision on `sub` (not root `delivery`).
    let fail_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "failing-parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(fail_run.status, RunStatus::Waiting);
    let dec = fail_run.decisions.iter().find(|d| d.open).unwrap();
    assert_eq!(
        dec.node.as_str(),
        "sub",
        "child end delivery failure must preserve call path identity"
    );

    // 2. Delete unentered child after pausing at root gate, restart daemon, resolve gate ->
    //    run must durably stop with `workflow_rehydration` instead of stranding in `Running`.
    let gated_run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "gated-parent".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(gated_run.status, RunStatus::Waiting);
    let root_gate = gated_run.decisions.iter().find(|d| d.open).unwrap();
    drop(disp);

    std::fs::remove_file(repo.join(".yunta/workflows/unentered-child.yaml")).unwrap();

    let disp2 = build_dispatcher(&repo, &data, &person);
    let err = rpc_err(
        &disp2,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: gated_run.id.clone(),
            decision_id: root_gate.id.clone(),
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await;
    assert_eq!(err.code, ErrorCode::Internal);

    let after: RunView = rpc_ok(&disp2, &admin, "run.get", json!({ "run_id": gated_run.id })).await;
    assert_eq!(
        after.status,
        RunStatus::Stopped,
        "root workflow rehydration failure must stop run durably instead of stranding Running"
    );
    let events_page: Page<Event> = rpc_ok(
        &disp2,
        &admin,
        "run.events",
        json!({ "run_id": gated_run.id }),
    )
    .await;
    assert!(
        events_page.items.iter().any(|e| matches!(
            &e.body,
            EventBody::RunStopped {
                reason: StopReason::EngineFault { fault_id }
            } if fault_id == "workflow_rehydration"
        )),
        "expected durable EngineFault(workflow_rehydration) stop event"
    );
}

#[tokio::test]
async fn recursive_call_outputs_doc_expressions_and_adoption_level_call_tasks_hold() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = r#"version: 1
agent_profiles:
  dev:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let self_rec = r#"version: 1
description: Self-recursive workflow whose output references its own call output
outputs:
  val: "(nodes.again.val)"
defaults:
  on_failure: { "*": ask }
nodes:
  again:
    kind: call
    workflow: self-rec
"#;
    let mut_a = r#"version: 1
description: Mutual recursion A with expression output
outputs:
  val: "(nodes.to-b.val)"
defaults:
  on_failure: { "*": ask }
nodes:
  to-b:
    kind: call
    workflow: mut-b
"#;
    let mut_b = r#"version: 1
description: Mutual recursion B with expression output
outputs:
  val: "(nodes.to-a.val)"
defaults:
  on_failure: { "*": ask }
nodes:
  to-a:
    kind: call
    workflow: mut-a
"#;
    let doc_expr_bad = r#"version: 1
description: Document-typed expression loses provenance and must fail static check
outputs:
  bad-plan: "(nodes.planner.tasks)"
defaults:
  on_failure: { "*": ask }
nodes:
  planner:
    kind: agent
    role: dev
    outputs:
      tasks: tasks
    prompt: "plan"
"#;
    let plan_child = r#"version: 1
description: Child exporting a tasks document under a custom output name
outputs:
  plan: nodes.planner.tasks
defaults:
  on_failure: { "*": ask }
nodes:
  planner:
    kind: agent
    role: dev
    outputs:
      tasks: tasks
    prompt: "plan"
  review-child:
    kind: gate
    after: [planner]
    shows: [nodes.planner.tasks]
    ask: when_needed
    options:
      - { id: ok, label: "OK" }
"#;
    let adoption_parent = r#"version: 1
description: Root gate showing call-exported tasks under non-tasks output name
defaults:
  on_failure: { "*": ask }
nodes:
  start-gate:
    kind: gate
    ask: always
    options:
      - { id: begin, label: "Begin" }
  sub:
    kind: call
    after: [start-gate]
    workflow: plan-child
  approve-plan:
    kind: gate
    after: [sub]
    shows: [nodes.sub.plan]
    ask: when_needed
    options:
      - { id: approve, label: "Approve" }
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("self-rec", self_rec),
            ("mut-a", mut_a),
            ("mut-b", mut_b),
            ("doc-expr-bad", doc_expr_bad),
            ("plan-child", plan_child),
            ("adoption-parent", adoption_parent),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    // 1. Self-recursive & mutually recursive workflows with exported outputs return a clean
    //    static cycle diagnostic instead of recursing indefinitely.
    let self_chk: WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "self-rec" }),
    )
    .await;
    assert!(!self_chk.ok);
    assert!(
        self_chk
            .diagnostics
            .iter()
            .any(|d| d.message.contains("cycle")),
        "expected cycle diagnostic for self-rec, got: {:?}",
        self_chk.diagnostics
    );

    let mut_chk: WorkflowCheckView =
        rpc_ok(&disp, &admin, "workflow.check", json!({ "name": "mut-a" })).await;
    assert!(!mut_chk.ok);
    assert!(
        mut_chk
            .diagnostics
            .iter()
            .any(|d| d.message.contains("cycle")),
        "expected cycle diagnostic for mut-a, got: {:?}",
        mut_chk.diagnostics
    );

    // 2. Document-valued parenthesized expression must fail static check.
    let doc_chk: WorkflowCheckView = rpc_ok(
        &disp,
        &admin,
        "workflow.check",
        json!({ "name": "doc-expr-bad" }),
    )
    .await;
    assert!(!doc_chk.ok);
    assert!(
        doc_chk
            .diagnostics
            .iter()
            .any(|d| d.message.contains("provenance")),
        "expected provenance diagnostic for doc-expr-bad, got: {:?}",
        doc_chk.diagnostics
    );

    // 3. Adoption Level 1 raises `ask: always` on `approve-plan` (showing `nodes.sub.plan`
    //    whose resolved call output type is `Document(Tasks)`), stripping pre-given gate answers.
    disp.engine().set_active_policy(Some(OrgPolicy {
        adoption_max_level: 1,
        ..OrgPolicy::default()
    }));
    let mut given = BTreeMap::new();
    given.insert(
        yunta_domain::id::GateId::parse("approve-plan").unwrap(),
        OptionId::parse("approve").unwrap(),
    );
    let started: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "adoption-parent".into(),
            gates: given,
            ..Default::default()
        }),
    )
    .await;
    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": started.id })).await;
    let created_gates = events_page.items.iter().find_map(|e| match &e.body {
        EventBody::RunCreated { given_gates, .. } => Some(given_gates),
        _ => None,
    });
    assert!(
        created_gates.is_some_and(|g| g.is_empty()),
        "Adoption Level 1 must strip pre-given answer for gate showing call-exported tasks, got: {created_gates:?}"
    );
}

#[tokio::test]
async fn parent_edit_breaking_completed_child_invariant_fails_root_delivery() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let child_wf = r#"version: 1
description: Child establishes file and declares an invariant
defaults:
  on_failure: { "*": ask }
nodes:
  create-flag:
    kind: command
    permissions: edit
    scope: tree
    script: |
      printf "ok\n" > child.flag
  check-flag:
    kind: command
    invariant: true
    script: "test -f child.flag"
"#;
    let parent_wf = r#"version: 1
description: Parent runs child then deletes the child invariant file before delivery
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child-inv
  break-child:
    kind: command
    permissions: edit
    scope: tree
    after: [sub]
    script: |
      rm -f child.flag
      printf "parent-edit\n" > parent.txt
"#;
    init_git_repo(
        &repo,
        cfg,
        &[("child-inv", child_wf), ("parent-break", parent_wf)],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "parent-break".into(),
            ..Default::default()
        }),
    )
    .await;

    assert_eq!(
        run.status,
        RunStatus::Waiting,
        "root delivery must fail and open a decision when parent breaks completed child invariant, got: {:?}",
        run.status
    );
    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": run.id })).await;
    let child_inv_red = events_page.items.iter().any(|e| match &e.body {
        EventBody::DeliveryJudged { results, .. } => results.iter().any(|r| {
            r.name == "invariant:sub/check-flag"
                && matches!(r.verdict, yunta_domain::event::CriterionVerdict::Red { .. })
        }),
        _ => false,
    });
    assert!(
        child_inv_red,
        "expected DeliveryJudged RED for `invariant:sub/check-flag`, events: {:#?}",
        events_page.items
    );
}

#[tokio::test]
async fn nested_pr_in_active_parent_enforces_gate_selected_completed_child_invariant() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");

    let cfg = "version: 1\n";
    let leaf_wf = r#"version: 1
description: Leaf writes flag and enforces invariant
defaults:
  on_failure: { "*": ask }
nodes:
  create-flag:
    kind: command
    permissions: edit
    scope: tree
    script: |
      printf "leaf-ok\n" > leaf.flag
  check-leaf:
    kind: command
    invariant: true
    script: "test -f leaf.flag"
"#;
    let outer_wf = r#"version: 1
description: Active enclosing workflow with gate-selected inner call followed by edit and PR
defaults:
  on_failure: { "*": ask }
nodes:
  pick:
    kind: gate
    ask: always
    options:
      - { id: go, label: Run inner }
      - { id: skip, label: Skip inner }
  inner:
    kind: call
    workflow: leaf-inv
    when: "gates.pick == 'go'"
  break-leaf:
    kind: command
    permissions: edit
    scope: tree
    after: [inner]
    script: |
      rm -f leaf.flag
      printf "outer-edit\n" > outer.txt
  open-pr:
    kind: pull_request
    after: [break-leaf]
    title: "Outer PR"
"#;
    let root_wf = r#"version: 1
description: Root calls outer
defaults:
  on_failure: { "*": ask }
nodes:
  outer:
    kind: call
    workflow: outer-pr
"#;
    init_git_repo(
        &repo,
        cfg,
        &[
            ("leaf-inv", leaf_wf),
            ("outer-pr", outer_wf),
            ("root-pr", root_wf),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-pr".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let gate_dec = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "outer/pick")
        .expect("expected open gate `outer/pick`")
        .id
        .clone();

    let after: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: gate_dec,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(
        after.status,
        RunStatus::Waiting,
        "PR delivery inside active `outer` must block when `outer/inner` invariant fails"
    );
    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let inner_inv_red = events_page.items.iter().any(|e| match &e.body {
        EventBody::DeliveryJudged { results, .. } => results.iter().any(|r| {
            r.name == "invariant:outer/inner/check-leaf"
                && matches!(r.verdict, yunta_domain::event::CriterionVerdict::Red { .. })
        }),
        _ => false,
    });
    assert!(
        inner_inv_red,
        "expected DeliveryJudged RED for `invariant:outer/inner/check-leaf`, events: {:#?}",
        events_page.items
    );
    let pr_opened = events_page
        .items
        .iter()
        .any(|e| matches!(e.body, EventBody::PullRequestOpened { .. }));
    assert!(
        !pr_opened,
        "PR must never open when a completed gate-selected child invariant is RED"
    );
}

#[tokio::test]
async fn adoption_level_0_enforces_test_paths_on_forwarded_plan_at_consuming_child_tasks_node() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
workspace:
  test_paths:
    - "tests/**"
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let exec_wf = r#"version: 1
description: Child executor consuming forwarded tasks plan
defaults:
  on_failure: { "*": ask }
inputs:
  plan:
    type: tasks
nodes:
  run-tasks:
    kind: tasks
    role: coder
    plan: inputs.plan
"#;
    let root_wf = r#"version: 1
description: Planning-only parent forwarding plan to child executor under Adoption Level 0
defaults:
  on_failure: { "*": ask }
nodes:
  planner:
    kind: agent
    role: coder
    permissions: read
    prompt: "Produce a plan"
    outputs:
      plan: tasks
  exec:
    kind: call
    workflow: exec-child
    inputs:
      plan: "${nodes.planner.plan}"
"#;
    init_git_repo(&repo, cfg, &[("exec-child", exec_wf), ("root-l0", root_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let admin = AuthContext::local_admin("alice".into());

    // Enforce Adoption Level 0 (`repro_only`) via active org policy ceiling.
    disp.engine().set_active_policy(Some(OrgPolicy {
        adoption_max_level: 0,
        ..OrgPolicy::default()
    }));

    let run: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-l0".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        run.status,
        RunStatus::Waiting,
        "child tasks node must fail and pause on failure decision when forwarded plan violates Level 0 test_paths"
    );
    let events_page: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": run.id })).await;
    let rejected_at_child_tasks = events_page.items.iter().any(|e| match &e.body {
        EventBody::NodeFailed {
            node,
            failure: yunta_domain::event::Failure::Document { output, problems },
            ..
        } => {
            node.as_str() == "exec/run-tasks"
                && output.as_str() == "tasks"
                && problems
                    .iter()
                    .any(|p| p.contains("workspace.test_paths") || p.contains("Adoption Level 0"))
        }
        _ => false,
    });
    assert!(
        rejected_at_child_tasks,
        "expected NodeFailed(Failure::Document) at `exec/run-tasks` enforcing Level 0 test_paths, events: {:#?}",
        events_page.items
    );
    let task_started = events_page
        .items
        .iter()
        .any(|e| matches!(e.body, EventBody::TaskStarted { .. }));
    assert!(
        !task_started,
        "child tasks node must reject invalid Level 0 plan before starting tasks or materializing proofs"
    );
}

#[tokio::test]
async fn agent_evidence_error_stops_run_durably_without_dangling_node_started() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let wf = r#"version: 1
description: Planner followed by gate then agent so corrupt plan blob faults durably
defaults:
  on_failure: { "*": ask }
nodes:
  planner:
    kind: agent
    role: coder
    permissions: read
    prompt: "Produce a plan"
    outputs:
      plan: tasks
  pause:
    kind: gate
    ask: always
    after: [planner]
    options:
      - { id: go, label: Continue }
  worker:
    kind: agent
    role: coder
    permissions: read
    after: [pause]
    prompt: "Review work"
    outputs:
      summary: text
  done:
    kind: gate
    ask: always
    after: [worker]
    shows: [findings]
    options:
      - { id: ok, label: Done }
"#;
    init_git_repo(&repo, cfg, &[("fault-wf", wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "fault-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "pause")
        .expect("open pause gate")
        .id
        .clone();

    // Delete the accepted `tasks` document blob before resuming into `worker`.
    let events_before: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let plan_digest = events_before
        .items
        .iter()
        .find_map(|e| match &e.body {
            EventBody::DocumentAccepted {
                doc_kind: yunta_domain::document::DocumentKind::Tasks,
                digest,
                ..
            } => Some(digest.clone()),
            _ => None,
        })
        .expect("accepted tasks digest");
    let hex = plan_digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(plan_digest.as_str());
    let blob_path = data.join("objects").join(&hex[..2]).join(hex);
    std::fs::remove_file(&blob_path).expect("remove accepted plan blob");

    let err = rpc_err(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await;
    assert_eq!(err.rule.as_deref(), Some("evidence_error"));

    let after: RunView = rpc_ok(&disp, &admin, "run.get", json!({ "run_id": paused.id })).await;
    assert_eq!(
        after.status,
        RunStatus::Stopped,
        "agent evidence error must durably stop the run instead of wedging in Running"
    );
    let events_after: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let worker_started = events_after.items.iter().any(|e| {
        matches!(
            &e.body,
            EventBody::NodeStarted { node, .. } if node.as_str() == "worker"
        )
    });
    assert!(
        !worker_started,
        "pre-session evidence failure must not append a dangling NodeStarted for `worker`"
    );
}

#[tokio::test]
async fn restored_middle_call_discovers_unentered_leaf_after_middle_deleted_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let leaf_wf = r#"version: 1
description: Leaf workflow exporting text
defaults:
  on_failure: { "*": ask }
outputs:
  result: nodes.echo.out
nodes:
  echo:
    kind: command
    outputs:
      out: text
    script: |
      printf '{"out":"leaf-ok"}' > "$YUNTA_OUTPUTS"
"#;
    let mid_wf = r#"version: 1
description: Middle workflow pausing before calling leaf
defaults:
  on_failure: { "*": ask }
outputs:
  result: nodes.leaf.result
nodes:
  pause:
    kind: gate
    ask: always
    options:
      - { id: go, label: Continue }
  leaf:
    kind: call
    after: [pause]
    workflow: leaf-wf
"#;
    let root_wf = r#"version: 1
description: Root calling middle workflow
defaults:
  on_failure: { "*": ask }
outputs:
  final-out: nodes.mid.result
nodes:
  mid:
    kind: call
    workflow: mid-wf
"#;
    init_git_repo(
        &repo,
        cfg,
        &[
            ("leaf-wf", leaf_wf),
            ("mid-wf", mid_wf),
            ("root-wf", root_wf),
        ],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "mid/pause")
        .expect("open mid/pause gate")
        .id
        .clone();

    // Remove the entered middle workflow from disk while keeping the unentered leaf on disk,
    // then restart the daemon (fresh dispatcher) and resume the run.
    drop(disp);
    std::fs::remove_file(repo.join(".yunta/workflows/mid-wf.yaml")).expect("delete mid-wf");
    let restarted = build_dispatcher(&repo, &data, &person);

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &restarted,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(
        finished.status,
        RunStatus::Finished,
        "restored middle workflow must discover its unentered leaf on disk across restart"
    );
}

#[tokio::test]
async fn byte_identical_sibling_plans_deliver_notes_only_to_reviewed_producer() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let planner_wf = r#"version: 1
description: Child workflow exporting a tasks plan
defaults:
  on_failure: { "*": ask }
outputs:
  tasks: nodes.plan.tasks
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "Produce plan"
    outputs:
      tasks: tasks
"#;
    let root_wf = r#"version: 1
description: Two sibling calls exporting byte-identical plans, gate reviews call-b only
defaults:
  on_failure: { "*": ask }
nodes:
  call-a:
    kind: call
    workflow: planner-wf
  call-b:
    kind: call
    after: [call-a]
    workflow: planner-wf
  review-b:
    kind: gate
    ask: always
    after: [call-b]
    shows: [nodes.call-b.tasks]
    options:
      - { id: approve, label: Approve }
  exec-a:
    kind: tasks
    role: coder
    after: [review-b]
    plan: nodes.call-a.tasks
  exec-b:
    kind: tasks
    role: coder
    after: [exec-a]
    plan: nodes.call-b.tasks
"#;
    init_git_repo(
        &repo,
        cfg,
        &[("planner-wf", planner_wf), ("root-wf", root_wf)],
    );
    let disp = build_dispatcher(&repo, &data, &person);

    let trace = yunta_testkit::agent_double::TestProviderTrace::new();
    disp.engine()
        .set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill,
            Arc::clone(&trace),
        ));

    let admin = AuthContext::local_admin("alice".into());
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-b")
        .expect("open review-b gate")
        .id
        .clone();

    let note_marker = "UNIQUE_NOTE_FOR_CALL_B_ONLY";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": { "kind": "step", "step": "implement-change" },
            "text": note_marker,
        }),
    )
    .await;

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(finished.status, RunStatus::Finished);

    // Prompts 0 & 1 are the two planner calls; prompt 2 is `exec-a` (call-a), prompt 3 is `exec-b` (call-b).
    let prompts = trace.received_prompts.lock().unwrap();
    assert!(
        prompts.len() >= 4,
        "expected at least 4 session prompts (2 planners + exec-a + exec-b), got {}",
        prompts.len()
    );
    assert!(
        !prompts[2].contains(note_marker),
        "`exec-a` (consuming call-a's byte-identical plan) must NOT receive review-b's note"
    );
    assert!(
        prompts[3].contains(note_marker),
        "`exec-b` (consuming call-b's reviewed plan) MUST receive review-b's note"
    );
}

#[tokio::test]
async fn policy_enabled_interrupted_run_recovery_stops_on_missing_call_blob() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
commands:
  noop: "true"
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let child_wf = r#"version: 1
description: Child pausing at gate
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: gate
    ask: always
    options:
      - { id: go, label: Continue }
  finish:
    kind: command
    after: [hold]
    run: noop
"#;
    let root_wf = r#"version: 1
description: Root calling child
nodes:
  sub:
    kind: call
    workflow: child-wf
"#;
    init_git_repo(&repo, cfg, &[("child-wf", child_wf), ("root-wf", root_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);

    // Find recorded `CallEntered.workflow_digest` and simulate a crash while `Running`
    // by appending `RunResumed` directly after resolving isn't needed: append `DecisionResolved`
    // directly into the store? Even simpler: resolve the gate via store or append `RunResumed`
    // while keeping status `Running`, then delete the call workflow blob and run crash recovery
    // with an active OrgPolicy.
    let events_before: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let (call_wf_digest, open_dec_id, last_seq) = {
        let mut wf_d = None;
        let mut dec = None;
        let mut seq = yunta_domain::id::Seq::FIRST;
        for ev in &events_before.items {
            seq = ev.seq;
            if let EventBody::CallEntered {
                workflow_digest, ..
            } = &ev.body
            {
                wf_d = Some(workflow_digest.clone());
            }
            if let EventBody::DecisionOpened { decision, .. } = &ev.body {
                dec = Some(decision.clone());
            }
        }
        (
            wf_d.expect("CallEntered digest"),
            dec.expect("open decision"),
            seq,
        )
    };

    // Drop `disp` so the DB lock is released, then simulate a daemon crash right after
    // `DecisionResolved` persisted (run is durably `Running`).
    drop(disp);
    {
        let store = yunta_store::sqlite::SqliteStore::open(data.join("yunta.db")).unwrap();
        store
            .append_checked_batch(
                &paused.id,
                last_seq.get(),
                yunta_domain::id::Timestamp::from_millis(FIXED_NOW_MS + 1000),
                vec![(
                    yunta_domain::event::Actor::engine(),
                    EventBody::DecisionResolved {
                        checked_revision: None,
                        decision: open_dec_id,
                        option: OptionId::parse("go").unwrap(),
                        text: None,
                        how: yunta_domain::event::DecisionResolutionHow::Person,
                        outside_plan: None,
                    },
                )],
            )
            .expect("append simulated pre-crash DecisionResolved");
    }

    // Delete the recorded child workflow blob.
    let hex = call_wf_digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(call_wf_digest.as_str());
    let blob_path = data.join("objects").join(&hex[..2]).join(hex);
    std::fs::remove_file(&blob_path).expect("remove recorded child workflow blob");

    // Fresh restarted daemon with an active OrgPolicy runs `resume_interrupted_run`.
    let restarted = build_dispatcher(&repo, &data, &person);
    restarted
        .engine()
        .set_active_policy(Some(OrgPolicy::default()));
    let _ = restarted
        .engine()
        .resume_interrupted_run(&paused.id, yunta_domain::event::Actor::engine())
        .await;

    let after: RunView = rpc_ok(
        &restarted,
        &admin,
        "run.get",
        json!({ "run_id": paused.id }),
    )
    .await;
    assert_eq!(
        after.status,
        RunStatus::Stopped,
        "policy-enabled crash recovery with missing call evidence must durably stop the run"
    );
}

#[tokio::test]
async fn child_prompt_file_is_cited_in_receipt_and_fails_run_verify_when_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let child_wf = r#"version: 1
description: Child workflow using prompt_file
defaults:
  on_failure: { "*": ask }
nodes:
  worker:
    kind: agent
    role: coder
    permissions: read
    prompt: { file: prompts/child.md }
    outputs:
      summary: text
  done:
    kind: gate
    ask: when_needed
    after: [worker]
    shows: [findings]
    options:
      - { id: ok, label: Done }
"#;
    let root_wf = r#"version: 1
description: Root invoking child with prompt_file
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child-wf
"#;
    std::fs::create_dir_all(repo.join(".yunta/prompts")).unwrap();
    std::fs::write(
        repo.join(".yunta/prompts/child.md"),
        "Immutable child prompt content",
    )
    .unwrap();
    init_git_repo(&repo, cfg, &[("child-wf", child_wf), ("root-wf", root_wf)]);

    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let admin = AuthContext::local_admin("alice".into());

    let mut finished: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    if finished.status == RunStatus::Waiting {
        let dec_id = finished
            .decisions
            .iter()
            .find(|d| d.open)
            .expect("open done gate")
            .id
            .clone();
        finished = rpc_ok::<DecisionResolveResult>(
            &disp,
            &admin,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: finished.id.clone(),
                decision_id: dec_id,
                option: OptionId::parse("ok").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            }),
        )
        .await
        .run;
    }
    assert_eq!(finished.status, RunStatus::Finished);

    let report_ok: yunta_protocol::views::VerifyReport = rpc_ok(
        &disp,
        &admin,
        "run.verify",
        json!({ "run_id": finished.id }),
    )
    .await;
    assert!(
        report_ok.ok,
        "receipt verification should succeed while prompt blob exists: {:?}",
        report_ok.reasons
    );

    let events: Page<Event> = rpc_ok(
        &disp,
        &admin,
        "run.events",
        json!({ "run_id": finished.id }),
    )
    .await;
    let prompt_digest = events
        .items
        .iter()
        .find_map(|e| match &e.body {
            EventBody::CallEntered { prompt_files, .. } => prompt_files.values().next().cloned(),
            _ => None,
        })
        .expect("CallEntered must record child prompt_file digest");

    // Delete the cited prompt blob and confirm `run.verify` fails.
    let hex = prompt_digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(prompt_digest.as_str());
    let blob_path = data.join("objects").join(&hex[..2]).join(hex);
    std::fs::remove_file(&blob_path).expect("remove cited child prompt blob");

    let report_missing: yunta_protocol::views::VerifyReport = rpc_ok(
        &disp,
        &admin,
        "run.verify",
        json!({ "run_id": finished.id }),
    )
    .await;
    assert!(
        !report_missing.ok,
        "deleting a cited `CallEntered.prompt_files` blob must fail `run.verify`"
    );
}

#[tokio::test]
async fn qualified_shown_notes_route_per_slot_across_byte_identical_sibling_plans() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let planner_wf = r#"version: 1
description: Child workflow exporting a tasks plan
defaults:
  on_failure: { "*": ask }
outputs:
  tasks: nodes.plan.tasks
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "Produce plan"
    outputs:
      tasks: tasks
"#;
    let root_wf = r#"version: 1
description: Single gate showing both byte-identical sibling plans
defaults:
  on_failure: { "*": ask }
nodes:
  call-a:
    kind: call
    workflow: planner-wf
  call-b:
    kind: call
    after: [call-a]
    workflow: planner-wf
  review-both:
    kind: gate
    ask: always
    after: [call-b]
    shows: [nodes.call-a.tasks, {read: nodes.call-b.tasks, when: 'count(nodes.call-b.tasks) > 0'}]
    options:
      - { id: approve, label: Approve }
  exec-a:
    kind: tasks
    role: coder
    after: [review-both]
    plan: nodes.call-a.tasks
  exec-b:
    kind: tasks
    role: coder
    after: [exec-a]
    plan: nodes.call-b.tasks
"#;
    init_git_repo(
        &repo,
        cfg,
        &[("planner-wf", planner_wf), ("root-wf", root_wf)],
    );
    let disp = build_dispatcher(&repo, &data, &person);
    let trace = yunta_testkit::agent_double::TestProviderTrace::new();
    disp.engine()
        .set_provider_factory(yunta_testkit::agent_double::ProtocolTestProvider::factory(
            yunta_testkit::agent_double::ProtocolTestMode::AutoFulfill,
            Arc::clone(&trace),
        ));
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-both")
        .expect("open review-both gate")
        .id
        .clone();

    let shown = disp
        .engine()
        .get_decision(&paused.id, &dec_id)
        .expect("conditional reads use recorded call outputs");
    for position in [1, 2] {
        assert!(
            shown.base_criteria.iter().any(|item| item
                .criterion_id
                .starts_with(&format!("shown:{position}/task:"))),
            "{:?}",
            shown.base_criteria
        );
    }
    let note_a = "QUALIFIED_SLOT_1_ONLY_MARKER";
    let note_b = "QUALIFIED_SLOT_2_ONLY_MARKER";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": { "kind": "qualified_shown", "index": 1, "inner": { "kind": "step", "step": "implement-change" } },
            "text": note_a,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": { "kind": "qualified_shown", "index": 2, "inner": { "kind": "step", "step": "implement-change" } },
            "text": note_b,
        }),
    )
    .await;

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(finished.status, RunStatus::Finished);

    // Prompts 0 & 1 are the two planners; prompt 2 is `exec-a` (slot 1), prompt 3 is `exec-b` (slot 2).
    let prompts = trace.received_prompts.lock().unwrap();
    assert!(
        prompts.len() >= 4,
        "expected at least 4 session prompts, got {}",
        prompts.len()
    );
    assert!(
        prompts[2].contains(note_a) && !prompts[2].contains(note_b),
        "`exec-a` must receive ONLY shown:1 note and NOT shown:2 note"
    );
    assert!(
        prompts[3].contains(note_b) && !prompts[3].contains(note_a),
        "`exec-b` must receive ONLY shown:2 note and NOT shown:1 note"
    );
}

#[tokio::test]
async fn policy_enabled_interrupted_recovery_stops_when_root_blob_and_disk_file_both_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
commands:
  noop: "true"
"#;
    let root_wf = r#"version: 1
description: Root pausing at gate
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: gate
    ask: always
    options:
      - { id: go, label: Continue }
  finish:
    kind: command
    after: [hold]
    run: noop
"#;
    init_git_repo(&repo, cfg, &[("root-wf", root_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);

    let events_before: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let (root_wf_digest, open_dec_id, last_seq) = {
        let mut wf_d = None;
        let mut dec = None;
        let mut seq = yunta_domain::id::Seq::FIRST;
        for ev in &events_before.items {
            seq = ev.seq;
            if let EventBody::RunCreated {
                workflow_digest, ..
            } = &ev.body
            {
                wf_d = Some(workflow_digest.clone());
            }
            if let EventBody::DecisionOpened { decision, .. } = &ev.body {
                dec = Some(decision.clone());
            }
        }
        (
            wf_d.expect("RunCreated digest"),
            dec.expect("open decision"),
            seq,
        )
    };

    drop(disp);
    {
        let store = yunta_store::sqlite::SqliteStore::open(data.join("yunta.db")).unwrap();
        store
            .append_checked_batch(
                &paused.id,
                last_seq.get(),
                yunta_domain::id::Timestamp::from_millis(FIXED_NOW_MS + 1000),
                vec![(
                    yunta_domain::event::Actor::engine(),
                    EventBody::DecisionResolved {
                        checked_revision: None,
                        decision: open_dec_id,
                        option: OptionId::parse("go").unwrap(),
                        text: None,
                        how: yunta_domain::event::DecisionResolutionHow::Person,
                        outside_plan: None,
                    },
                )],
            )
            .expect("append simulated pre-crash DecisionResolved");
    }

    // Delete BOTH the recorded root workflow blob AND the on-disk workflow YAML file.
    let hex = root_wf_digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(root_wf_digest.as_str());
    let blob_path = data.join("objects").join(&hex[..2]).join(hex);
    std::fs::remove_file(&blob_path).expect("remove recorded root workflow blob");
    std::fs::remove_file(repo.join(".yunta/workflows/root-wf.yaml"))
        .expect("remove on-disk root workflow file");

    // Policy-enabled interrupted-run recovery must preserve the blob evidence error and
    // durably transition the run out of `Running` into `Stopped`.
    let restarted = build_dispatcher(&repo, &data, &person);
    restarted
        .engine()
        .set_active_policy(Some(OrgPolicy::default()));
    let _ = restarted
        .engine()
        .resume_interrupted_run(&paused.id, yunta_domain::event::Actor::engine())
        .await;

    let after: RunView = rpc_ok(
        &restarted,
        &admin,
        "run.get",
        json!({ "run_id": paused.id }),
    )
    .await;
    assert_eq!(
        after.status,
        RunStatus::Stopped,
        "policy-enabled crash recovery with both root blob and disk file missing must durably stop the run"
    );
}

#[tokio::test]
async fn queued_drive_after_shutdown_emits_no_engine_fault() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = "version: 1\n";
    let root_wf = r#"version: 1
description: Root pausing at gate
defaults:
  on_failure: { "*": ask }
nodes:
  hold:
    kind: gate
    ask: always
    options:
      - { id: go, label: Continue }
"#;
    init_git_repo(&repo, cfg, &[("root-wf", root_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    let events_before: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let (root_wf_digest, open_dec_id, last_seq) = {
        let mut wf_d = None;
        let mut dec = None;
        let mut seq = yunta_domain::id::Seq::FIRST;
        for ev in &events_before.items {
            seq = ev.seq;
            if let EventBody::RunCreated {
                workflow_digest, ..
            } = &ev.body
            {
                wf_d = Some(workflow_digest.clone());
            }
            if let EventBody::DecisionOpened { decision, .. } = &ev.body {
                dec = Some(decision.clone());
            }
        }
        (
            wf_d.expect("RunCreated digest"),
            dec.expect("open decision"),
            seq,
        )
    };
    drop(disp);
    {
        let store = yunta_store::sqlite::SqliteStore::open(data.join("yunta.db")).unwrap();
        store
            .append_checked_batch(
                &paused.id,
                last_seq.get(),
                yunta_domain::id::Timestamp::from_millis(FIXED_NOW_MS + 1000),
                vec![(
                    yunta_domain::event::Actor::engine(),
                    EventBody::DecisionResolved {
                        checked_revision: None,
                        decision: open_dec_id,
                        option: OptionId::parse("go").unwrap(),
                        text: None,
                        how: yunta_domain::event::DecisionResolutionHow::Person,
                        outside_plan: None,
                    },
                )],
            )
            .expect("append DecisionResolved");
    }
    // Delete the root workflow blob so `checked_workflow_for_run` returns `None` on entry.
    let hex = root_wf_digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(root_wf_digest.as_str());
    std::fs::remove_file(data.join("objects").join(&hex[..2]).join(hex))
        .expect("remove root workflow blob");

    let restarted = build_dispatcher(&repo, &data, &person);
    // Begin daemon shutdown BEFORE the queued `drive_run` enters `drive_run_inner`.
    restarted.engine().let_go_of_the_runs().await;
    restarted
        .engine()
        .drive_run(&paused.id, yunta_domain::event::Actor::engine())
        .await
        .expect("drive_run after shutdown must exit cleanly without error");

    let events_after: Page<Event> = rpc_ok(
        &restarted,
        &admin,
        "run.events",
        json!({ "run_id": paused.id }),
    )
    .await;
    assert!(
        !events_after
            .items
            .iter()
            .any(|e| matches!(e.body, EventBody::RunStopped { .. })),
        "a queued drive entering after shutdown begins must NOT emit RunStopped(EngineFault): {:#?}",
        events_after.items
    );
}

#[tokio::test]
async fn policy_enabled_root_agent_profile_override_survives_first_drive_and_continuation() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  denied-agent-profile:
    provider: codex
    model: gpt-5.3-codex
  allowed-agent-profile:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let root_wf = r#"version: 1
description: Root workflow declaring a policy-denied agent profile overridden at start
defaults:
  role: denied-agent-profile
  on_failure: { "*": ask }
nodes:
  work-a:
    kind: agent
    role: denied-agent-profile
    permissions: read
    prompt: "First step"
    outputs:
      note: text
  pause:
    kind: gate
    ask: always
    after: [work-a]
    options:
      - { id: go, label: Continue }
  work-b:
    kind: agent
    permissions: read
    after: [pause]
    prompt: "Second step"
    outputs:
      summary: text
"#;
    init_git_repo(&repo, cfg, &[("root-wf", root_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let pol = OrgPolicy {
        providers_allow: vec!["claude".into()],
        ..Default::default()
    };
    disp.engine().set_active_policy(Some(pol));
    let admin = AuthContext::local_admin("alice".into());

    let mut agent_profiles = BTreeMap::new();
    agent_profiles.insert(
        "*".to_string(),
        yunta_domain::id::AgentName::parse("allowed-agent-profile").unwrap(),
    );
    agent_profiles.insert(
        "work-a".to_string(),
        yunta_domain::id::AgentName::parse("allowed-agent-profile").unwrap(),
    );
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            agent_profiles,
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        paused.status,
        RunStatus::Waiting,
        "root workflow with allowed agent profile override must pass start and first drive under policy"
    );
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "pause")
        .expect("open pause gate")
        .id
        .clone();

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(
        finished.status,
        RunStatus::Finished,
        "policy-enabled continuation must preserve root agent profile overrides and finish cleanly"
    );
}

#[cfg(unix)]
mod scripted_note_provider {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::mpsc;
    use yunta_domain::launch::SandboxBackend;
    use yunta_providers::declaration::{CapabilitySet, ProviderKind};
    use yunta_providers::port::{
        BoxFuture, ProviderError, ProviderRuntime, RequestUsage, Session, SessionControl,
        SessionEnd, SessionEvent, SessionSpec, StopReason, Turn,
    };

    pub type TurnSubmitFn = Arc<dyn Fn(&Path, &str) -> Vec<(String, Value)> + Send + Sync>;

    struct ScriptedControl {
        turns_tx: mpsc::Sender<Turn>,
    }

    impl SessionControl for ScriptedControl {
        fn send(&self, turn: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
            let tx = self.turns_tx.clone();
            Box::pin(async move {
                tx.send(turn)
                    .await
                    .map_err(|e| ProviderError::Protocol(format!("send turn: {e}")))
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

    pub struct ScriptedProvider {
        kind: ProviderKind,
        prompts: Arc<Mutex<Vec<String>>>,
        on_turn: TurnSubmitFn,
    }

    impl ScriptedProvider {
        pub fn factory(
            prompts: Arc<Mutex<Vec<String>>>,
            on_turn: TurnSubmitFn,
        ) -> Arc<dyn Fn(ProviderKind) -> Box<dyn ProviderRuntime> + Send + Sync> {
            Arc::new(move |kind| {
                Box::new(Self {
                    kind,
                    prompts: Arc::clone(&prompts),
                    on_turn: Arc::clone(&on_turn),
                })
            })
        }
    }

    impl ProviderRuntime for ScriptedProvider {
        fn kind(&self) -> ProviderKind {
            self.kind
        }

        fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
            let prompts = Arc::clone(&self.prompts);
            let on_turn = Arc::clone(&self.on_turn);
            Box::pin(async move {
                let (turns_tx, mut turns_rx) = mpsc::channel::<Turn>(8);
                let (events_tx, events_rx) = mpsc::channel::<SessionEvent>(32);
                let ctrl: Arc<dyn SessionControl> = Arc::new(ScriptedControl { turns_tx });
                tokio::spawn(async move {
                    while let Some(turn) = turns_rx.recv().await {
                        prompts.lock().unwrap().push(turn.prompt.clone());
                        let submissions = (on_turn)(&spec.tree, &turn.prompt);
                        if let Some(sock) = &spec.mcp_socket {
                            if let Ok(stream) = tokio::net::UnixStream::connect(sock).await {
                                let (rd, mut wr) = stream.into_split();
                                let mut reader = BufReader::new(rd);
                                let mut id = 1u64;
                                let mut call = |method: &str, params: Value| {
                                    let req_id = id;
                                    id += 1;
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "method": method,
                                        "params": params,
                                    })
                                };
                                async fn send_rpc(
                                    wr: &mut tokio::net::unix::OwnedWriteHalf,
                                    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
                                    req: Value,
                                ) {
                                    let line = format!("{req}\n");
                                    let _ = wr.write_all(line.as_bytes()).await;
                                    let _ = wr.flush().await;
                                    let mut resp = String::new();
                                    let _ = reader.read_line(&mut resp).await;
                                }
                                let init_req = call(
                                    "initialize",
                                    json!({
                                        "protocolVersion": "2025-06-18",
                                        "capabilities": {},
                                        "clientInfo": { "name": "scripted", "version": "0.1.0" }
                                    }),
                                );
                                send_rpc(&mut wr, &mut reader, init_req).await;
                                let _ = wr
                                    .write_all(
                                        b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
                                    )
                                    .await;
                                let _ = wr.flush().await;

                                // Answer every carried note listed in the prompt.
                                for line in turn.prompt.lines() {
                                    if let Some(rest) = line.trim().strip_prefix("- Note #") {
                                        let digits: String = rest
                                            .chars()
                                            .take_while(|c| c.is_ascii_digit())
                                            .collect();
                                        if let Ok(n) = digits.parse::<usize>() {
                                            if n > 0 {
                                                let req = call(
                                                    "tools/call",
                                                    json!({
                                                        "name": "answer_note",
                                                        "arguments": {
                                                            "note": n,
                                                            "followed": true,
                                                            "answer": "Addressed."
                                                        }
                                                    }),
                                                );
                                                send_rpc(&mut wr, &mut reader, req).await;
                                            }
                                        }
                                    }
                                }
                                for (out_name, val) in submissions {
                                    let req = call(
                                        "tools/call",
                                        json!({
                                            "name": "submit",
                                            "arguments": {
                                                "output": out_name,
                                                "value": val
                                            }
                                        }),
                                    );
                                    send_rpc(&mut wr, &mut reader, req).await;
                                }
                            }
                        }
                        let _ = events_tx
                            .send(SessionEvent::Usage(RequestUsage {
                                tokens: yunta_domain::spend::TokenTotals {
                                    uncached_input: 10,
                                    output: 10,
                                    ..Default::default()
                                },
                                ..Default::default()
                            }))
                            .await;
                        let _ = events_tx
                            .send(SessionEvent::TurnEnded {
                                turn_id: turn.id,
                                stop_reason: StopReason::EndTurn,
                                usage: None,
                                response_text: "done".to_string(),
                            })
                            .await;
                    }
                    let _ = events_tx.send(SessionEvent::Ended(SessionEnd::Clean)).await;
                });
                Ok(Session {
                    control: ctrl,
                    events: events_rx,
                    backend: SandboxBackend::External,
                    capabilities: CapabilitySet::default(),
                })
            })
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn qualified_shown_notes_validate_quote_and_route_disjoint_sibling_plans() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let planner_a = r#"version: 1
description: Child workflow A exporting plan with task alpha
defaults:
  on_failure: { "*": ask }
outputs:
  tasks: nodes.plan.tasks
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "PLAN_ALPHA"
    outputs:
      tasks: tasks
"#;
    let planner_b = r#"version: 1
description: Child workflow B exporting plan with task beta
defaults:
  on_failure: { "*": ask }
outputs:
  tasks: nodes.plan.tasks
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "PLAN_BETA"
    outputs:
      tasks: tasks
"#;
    let root_wf = r#"version: 1
description: Two sibling calls exporting disjoint task plans reviewed at one gate
defaults:
  on_failure: { "*": ask }
nodes:
  call-a:
    kind: call
    workflow: planner-a
  call-b:
    kind: call
    after: [call-a]
    workflow: planner-b
  review-both:
    kind: gate
    ask: always
    after: [call-b]
    shows: [nodes.call-a.tasks, nodes.call-b.tasks]
    options:
      - { id: approve, label: Approve }
  exec-a:
    kind: tasks
    role: coder
    after: [review-both]
    plan: nodes.call-a.tasks
  exec-b:
    kind: tasks
    role: coder
    after: [exec-a]
    plan: nodes.call-b.tasks
"#;
    init_git_repo(
        &repo,
        cfg,
        &[
            ("planner-a", planner_a),
            ("planner-b", planner_b),
            ("root-wf", root_wf),
        ],
    );

    let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine()
        .set_provider_factory(scripted_note_provider::ScriptedProvider::factory(
            Arc::clone(&prompts),
            Arc::new(|_tree, prompt| {
                let make_plan = |tid: &str, code: &str| {
                    plans::filled(json!({
                        "claim": format!("Plan for {tid}"),
                        "steps": [{
                            "id": tid,
                            "title": format!("Work {tid}"),
                            "scope": ["**"],
                            "criteria": [{ "cmd": "true", "proves": "ok", "guard": true }],
                            "changes": [{ "at": "README.md", "what": "edit", "code": code }],
                            "unproven": "test guard"
                        }],
                    }))
                };
                if prompt.contains("PLAN_ALPHA") {
                    vec![(
                        "tasks".into(),
                        make_plan("alpha", "alpha-line-1\nalpha-line-2"),
                    )]
                } else if prompt.contains("PLAN_BETA") {
                    vec![(
                        "tasks".into(),
                        make_plan("beta", "beta-line-1\nbeta-line-2"),
                    )]
                } else {
                    Vec::new()
                }
            }),
        ));
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-both")
        .expect("open review-both gate")
        .id
        .clone();

    // Slot 1 (`call-a`) owns `alpha` (not `beta`); cross-slot `shown:1#task:beta` must be rejected.
    let cross_err = rpc_err(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": { "kind": "qualified_shown", "index": 1, "inner": { "kind": "step", "step": "beta" } },
            "text": "should fail",
        }),
    )
    .await;
    assert_eq!(cross_err.code, yunta_protocol::error::ErrorCode::NotFound);

    // Valid slot-1 passage note on `alpha` (even though slot 2 supplied the projected plan!)
    // and valid slot-2 note on `beta`.
    let note_alpha = "SLOT_1_ALPHA_PASSAGE_NOTE";
    let note_beta = "SLOT_2_BETA_NOTE";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 1,
                "inner": { "kind": "change", "step": "alpha", "path": "README.md" }
            },
            "passage": { "start": 2, "end": 2 },
            "text": note_alpha,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 2,
                "inner": { "kind": "step", "step": "beta" }
            },
            "text": note_beta,
        }),
    )
    .await;

    // Decision projection must quote line 2 of slot 1's `alpha` change AND route both notes
    // to their respective unstarted tasks under `approve`.
    let view: yunta_protocol::views::DecisionView = rpc_ok(
        &disp,
        &admin,
        "decision.get",
        json!({ "run_id": paused.id, "decision_id": dec_id }),
    )
    .await;
    let alpha_view = view
        .notes
        .iter()
        .find(|n| n.text == note_alpha)
        .expect("alpha note present in DecisionView");
    assert_eq!(
        alpha_view.quoted_lines,
        vec![(2usize, "alpha-line-2".to_string())],
        "slot 1 passage must quote lines from slot 1's plan rather than slot 2's"
    );
    let approve_entry = view
        .menu
        .iter()
        .find(|m| m.option.as_str() == "approve")
        .expect("approve menu entry");
    assert!(
        approve_entry
            .note_routing
            .iter()
            .any(|r| r.target_kind == "task" && r.target_name.as_deref() == Some("alpha")),
        "slot 1 alpha note must route to task `alpha`: {:?}",
        approve_entry.note_routing
    );
    assert!(
        approve_entry
            .note_routing
            .iter()
            .any(|r| r.target_kind == "task" && r.target_name.as_deref() == Some("beta")),
        "slot 2 beta note must route to task `beta`: {:?}",
        approve_entry.note_routing
    );

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(finished.status, RunStatus::Finished);

    let recorded = prompts.lock().unwrap();
    assert!(recorded.len() >= 4);
    assert!(
        recorded[2].contains(note_alpha) && !recorded[2].contains(note_beta),
        "`exec-a` (alpha) must receive only slot 1 note"
    );
    assert!(
        recorded[3].contains(note_beta) && !recorded[3].contains(note_alpha),
        "`exec-b` (beta) must receive only slot 2 note"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn byte_identical_sibling_specs_isolate_qualified_proof_file_notes() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let spec_wf = r#"version: 1
description: Child workflow exporting a spec for a shared plan
defaults:
  on_failure: { "*": ask }
inputs:
  plan:
    type: tasks
outputs:
  spec: nodes.write-spec.spec
nodes:
  write-spec:
    kind: agent
    role: coder
    permissions: read
    prompt: "WRITE_SPEC"
    outputs:
      spec: spec
"#;
    let root_wf = r#"version: 1
description: Two sibling calls exporting byte-identical specs bound to one shared plan
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "WRITE_SHARED_PLAN"
    outputs:
      tasks: tasks
  spec-a:
    kind: call
    after: [plan]
    workflow: spec-wf
    inputs:
      plan: "${nodes.plan.tasks}"
  spec-b:
    kind: call
    after: [spec-a]
    workflow: spec-wf
    inputs:
      plan: "${nodes.plan.tasks}"
  review-specs:
    kind: gate
    ask: always
    after: [spec-b]
    shows: [nodes.spec-a.spec, nodes.spec-b.spec]
    options:
      - { id: approve-a, label: Approve A }
      - { id: approve-b, label: Approve B }
  exec-a:
    kind: tasks
    role: coder
    after: [review-specs]
    when: gates.review-specs == "approve-a"
    plan: nodes.plan.tasks
    spec: nodes.spec-a.spec
  exec-b:
    kind: tasks
    role: coder
    after: [review-specs]
    when: gates.review-specs == "approve-b"
    plan: nodes.plan.tasks
    spec: nodes.spec-b.spec
"#;
    init_git_repo(&repo, cfg, &[("spec-wf", spec_wf), ("root-wf", root_wf)]);

    let note_spec_a = "SPEC_SLOT_1_ONLY_NOTE";
    let note_spec_b = "SPEC_SLOT_2_ONLY_NOTE";
    for (chosen_opt, expected_note, forbidden_note) in [
        ("approve-a", note_spec_a, note_spec_b),
        ("approve-b", note_spec_b, note_spec_a),
    ] {
        let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let disp = build_dispatcher(&repo, &data, &person);
        disp.engine()
            .set_provider_factory(scripted_note_provider::ScriptedProvider::factory(
                Arc::clone(&prompts),
                Arc::new(|tree, prompt| {
                    if prompt.contains("WRITE_SHARED_PLAN") {
                        vec![(
                            "tasks".into(),
                            plans::filled(json!({
                                "claim": "Shared plan",
                                "steps": [{
                                    "id": "edit",
                                    "title": "Edit marker",
                                    "scope": ["**"],
                                    "criteria": [{ "cmd": "true", "proves": "baseline", "guard": true }],
                                    "changes": [{ "at": "README.md", "what": "touch" }],
                                    "unproven": "covered by spec"
                                }],
                            })),
                        )]
                    } else if prompt.contains("WRITE_SPEC") {
                        vec![(
                            "spec".into(),
                            json!({
                                "tasks": {
                                    "edit": {
                                        "files": [{
                                            "path": "tests/proof.txt",
                                            "content": "proof-line-1\nproof-line-2\n"
                                        }],
                                        "tests": [{
                                            "cmd": "test -f done.marker",
                                            "proves": "done marker created"
                                        }]
                                    }
                                }
                            }),
                        )]
                    } else {
                        // Task session: satisfy the spec's red-on-base proof criterion.
                        let _ = std::fs::write(tree.join("done.marker"), "ok\n");
                        Vec::new()
                    }
                }),
            ));
        let admin = AuthContext::local_admin("alice".into());

        let paused: RunView = rpc_ok(
            &disp,
            &admin,
            "run.start",
            json!(RunRequest {
                workflow: "root-wf".into(),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(paused.status, RunStatus::Waiting);
        let dec_id = paused
            .decisions
            .iter()
            .find(|d| d.open && d.node.as_str() == "review-specs")
            .expect("open review-specs gate")
            .id
            .clone();

        let _: serde_json::Value = rpc_ok(
            &disp,
            &admin,
            "decision.note",
            json!({
                "run_id": paused.id,
                "decision_id": dec_id,
                "part": {
                    "kind": "qualified_shown",
                    "index": 1,
                    "inner": { "kind": "proof_file", "step": "edit", "path": "tests/proof.txt" }
                },
                "passage": { "start": 1, "end": 1 },
                "text": note_spec_a,
            }),
        )
        .await;
        let _: serde_json::Value = rpc_ok(
            &disp,
            &admin,
            "decision.note",
            json!({
                "run_id": paused.id,
                "decision_id": dec_id,
                "part": {
                    "kind": "qualified_shown",
                    "index": 2,
                    "inner": { "kind": "proof_file", "step": "edit", "path": "tests/proof.txt" }
                },
                "passage": { "start": 2, "end": 2 },
                "text": note_spec_b,
            }),
        )
        .await;

        let finished: RunView = rpc_ok::<DecisionResolveResult>(
            &disp,
            &admin,
            "decision.resolve",
            json!(DecisionResolveParams {
                run_id: paused.id.clone(),
                decision_id: dec_id,
                option: OptionId::parse(chosen_opt).unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                expected_revision: None,
                outside_plan: None,
            }),
        )
        .await
        .run;
        assert_eq!(
            finished.status,
            RunStatus::Finished,
            "run for {chosen_opt} must finish cleanly"
        );

        // Prompts: 0=plan, 1=spec-a/write-spec, 2=spec-b/write-spec, 3=exec-{a|b}.
        let recorded = prompts.lock().unwrap();
        assert!(
            recorded.len() >= 4,
            "expected at least 4 session prompts for {chosen_opt}, got {}",
            recorded.len()
        );
        assert!(
            recorded[3].contains(expected_note) && !recorded[3].contains(forbidden_note),
            "under {chosen_opt}, task session must receive ONLY `{expected_note}` and NOT `{forbidden_note}`"
        );
        drop(recorded);
        drop(disp);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_revision_route_delivers_qualified_proof_file_notes_only_to_owning_spec_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let spec_wf = r#"version: 1
description: Child workflow exporting a spec
defaults:
  on_failure: { "*": ask }
inputs:
  plan:
    type: tasks
  tag:
    type: text
outputs:
  spec: nodes.write-spec.spec
nodes:
  write-spec:
    kind: agent
    role: coder
    permissions: read
    prompt: "WRITE_SPEC ${inputs.tag}"
    outputs:
      spec: spec
"#;
    let root_wf = r#"version: 1
description: Explicit revision route to spec-a must keep spec-a and spec-b proof-file notes isolated
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "WRITE_PLAN"
    outputs:
      tasks: tasks
  spec-a:
    kind: call
    after: [plan]
    workflow: spec-wf
    inputs:
      plan: "${nodes.plan.tasks}"
      tag: "TAG_SPEC_A"
  spec-b:
    kind: call
    after: [spec-a]
    workflow: spec-wf
    inputs:
      plan: "${nodes.plan.tasks}"
      tag: "TAG_SPEC_B"
  review-specs:
    kind: gate
    ask: always
    after: [spec-b]
    shows: [nodes.spec-a.spec, nodes.spec-b.spec]
    options:
      - { id: revise-a, label: Revise A, to: spec-a }
      - { id: approve, label: Approve }
"#;
    init_git_repo(&repo, cfg, &[("spec-wf", spec_wf), ("root-wf", root_wf)]);

    let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine()
        .set_provider_factory(scripted_note_provider::ScriptedProvider::factory(
            Arc::clone(&prompts),
            Arc::new(|_tree, prompt| {
                if prompt.contains("WRITE_PLAN") {
                    vec![(
                        "tasks".into(),
                        plans::filled(json!({
                            "claim": "Plan",
                            "steps": [{
                                "id": "edit",
                                "title": "Edit",
                                "scope": ["**"],
                                "criteria": [{ "cmd": "true", "proves": "ok", "guard": true }],
                                "changes": [{ "at": "README.md", "what": "touch" }],
                                "unproven": "test"
                            }],
                        })),
                    )]
                } else if prompt.contains("WRITE_SPEC") {
                    vec![(
                        "spec".into(),
                        json!({
                            "tasks": {
                                "edit": {
                                    "files": [{
                                        "path": "tests/proof.txt",
                                        "content": "proof-line-1\nproof-line-2\n"
                                    }],
                                    "tests": [{
                                        "cmd": "test -f done.marker",
                                        "proves": "marker"
                                    }]
                                }
                            }
                        }),
                    )]
                } else {
                    Vec::new()
                }
            }),
        ));
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-specs")
        .unwrap_or_else(|| {
            panic!(
                "expected open review-specs gate, got: {:#?}",
                paused.decisions
            )
        })
        .id
        .clone();

    let note_a = "REVISE_SPEC_A_ONLY_NOTE";
    let note_b = "REVISE_SPEC_B_ONLY_NOTE";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 1,
                "inner": { "kind": "proof_file", "step": "edit", "path": "tests/proof.txt" }
            },
            "text": note_a,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 2,
                "inner": { "kind": "proof_file", "step": "edit", "path": "tests/proof.txt" }
            },
            "text": note_b,
        }),
    )
    .await;

    let paused_round_2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("revise-a").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_round_2.status, RunStatus::Waiting);

    // Prompts: 0=plan, 1=spec-a(visit 1), 2=spec-b(visit 1), 3=spec-a(visit 2), 4=spec-b(visit 2).
    let recorded = prompts.lock().unwrap();
    assert!(
        recorded.len() >= 5,
        "expected at least 5 prompts, got {}",
        recorded.len()
    );
    assert!(
        recorded[3].contains("TAG_SPEC_A")
            && recorded[3].contains(note_a)
            && !recorded[3].contains(note_b),
        "`spec-a` revision must receive ONLY slot 1 note and NOT slot 2 note"
    );
    assert!(
        recorded[4].contains("TAG_SPEC_B")
            && recorded[4].contains(note_b)
            && !recorded[4].contains(note_a),
        "`spec-b` revision must receive ONLY slot 2 note and NOT slot 1 note"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn spec_only_gate_with_distinct_plans_delivers_continuing_proof_file_notes_same_scope_and_across_call(
) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let plan_spec_wf = r#"version: 1
description: Child workflow producing a plan and matching spec
defaults:
  on_failure: { "*": ask }
inputs:
  tag:
    type: text
outputs:
  tasks: nodes.plan.tasks
  spec: nodes.write-spec.spec
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "PLAN_${inputs.tag}"
    outputs:
      tasks: tasks
  write-spec:
    kind: agent
    role: coder
    after: [plan]
    permissions: read
    prompt: "SPEC_${inputs.tag}"
    outputs:
      spec: spec
"#;
    let exec_child_wf = r#"version: 1
description: Child workflow executing forwarded plan and spec
defaults:
  on_failure: { "*": ask }
inputs:
  plan:
    type: tasks
  spec:
    type: spec
nodes:
  work:
    kind: tasks
    role: coder
    plan: inputs.plan
    spec: inputs.spec
"#;
    let root_wf = r#"version: 1
description: Two distinct plans and two specs reviewed on a spec-only gate
defaults:
  on_failure: { "*": ask }
nodes:
  call-a:
    kind: call
    workflow: plan-spec-wf
    inputs:
      tag: "ALPHA"
  call-b:
    kind: call
    after: [call-a]
    workflow: plan-spec-wf
    inputs:
      tag: "BETA"
  review-specs:
    kind: gate
    ask: always
    after: [call-b]
    shows: [nodes.call-a.spec, nodes.call-b.spec]
    options:
      - { id: approve, label: Approve }
  exec-a:
    kind: tasks
    role: coder
    after: [review-specs]
    plan: nodes.call-a.tasks
    spec: nodes.call-a.spec
  exec-b:
    kind: call
    after: [exec-a]
    workflow: exec-child-wf
    inputs:
      plan: "${nodes.call-b.tasks}"
      spec: "${nodes.call-b.spec}"
"#;
    init_git_repo(
        &repo,
        cfg,
        &[
            ("plan-spec-wf", plan_spec_wf),
            ("exec-child-wf", exec_child_wf),
            ("root-wf", root_wf),
        ],
    );

    let prompts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine()
        .set_provider_factory(scripted_note_provider::ScriptedProvider::factory(
            Arc::clone(&prompts),
            Arc::new(|tree, prompt| {
                let mk_plan = |tid: &str| {
                    plans::filled(json!({
                        "claim": format!("Plan {tid}"),
                        "steps": [{
                            "id": tid,
                            "title": format!("Work {tid}"),
                            "scope": ["**"],
                            "criteria": [{ "cmd": "true", "proves": "baseline", "guard": true }],
                            "changes": [{ "at": "README.md", "what": "touch" }],
                            "unproven": "covered by spec"
                        }],
                    }))
                };
                if prompt.contains("PLAN_ALPHA") {
                    vec![("tasks".into(), mk_plan("alpha"))]
                } else if prompt.contains("SPEC_ALPHA") {
                    vec![(
                        "spec".into(),
                        json!({
                            "tasks": {
                                "alpha": {
                                    "files": [{ "path": "tests/alpha.txt", "content": "alpha-proof\n" }],
                                    "tests": [{ "cmd": "test -f alpha.done", "proves": "alpha done" }]
                                }
                            }
                        }),
                    )]
                } else if prompt.contains("PLAN_BETA") {
                    vec![("tasks".into(), mk_plan("beta"))]
                } else if prompt.contains("SPEC_BETA") {
                    vec![(
                        "spec".into(),
                        json!({
                            "tasks": {
                                "beta": {
                                    "files": [{ "path": "tests/beta.txt", "content": "beta-proof\n" }],
                                    "tests": [{ "cmd": "test -f beta.done", "proves": "beta done" }]
                                }
                            }
                        }),
                    )]
                } else {
                    if prompt.contains("alpha") {
                        let _ = std::fs::write(tree.join("alpha.done"), "ok\n");
                    }
                    if prompt.contains("beta") {
                        let _ = std::fs::write(tree.join("beta.done"), "ok\n");
                    }
                    Vec::new()
                }
            }),
        ));
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-specs")
        .unwrap_or_else(|| {
            panic!(
                "expected open review-specs gate, got: {:#?}",
                paused.decisions
            )
        })
        .id
        .clone();

    let note_a = "DISTINCT_PLAN_SPEC_A_NOTE";
    let note_b = "DISTINCT_PLAN_SPEC_B_NOTE";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 1,
                "inner": { "kind": "proof_file", "step": "alpha", "path": "tests/alpha.txt" }
            },
            "text": note_a,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 2,
                "inner": { "kind": "proof_file", "step": "beta", "path": "tests/beta.txt" }
            },
            "text": note_b,
        }),
    )
    .await;

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id,
            option: OptionId::parse("approve").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(finished.status, RunStatus::Finished);

    // Prompts: 0=plan-a, 1=spec-a, 2=plan-b, 3=spec-b, 4=exec-a(alpha), 5=exec-b/work(beta).
    let recorded = prompts.lock().unwrap();
    assert!(
        recorded.len() >= 6,
        "expected at least 6 session prompts, got {}",
        recorded.len()
    );
    assert!(
        recorded[4].contains(note_a) && !recorded[4].contains(note_b),
        "`exec-a` (same-scope earlier plan + spec-a) must receive ONLY note A even though plan-b was accepted later"
    );
    assert!(
        recorded[5].contains(note_b) && !recorded[5].contains(note_a),
        "`exec-b/work` (forwarded across call boundary) must receive ONLY note B"
    );
}

#[tokio::test]
async fn continuation_policy_resolves_distinct_recorded_definitions_per_call_path_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  denied-agent-profile:
    provider: codex
    model: gpt-5.3-codex
  allowed-agent-profile:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let worker_allowed = r#"version: 1
description: Worker using allowed agent profile
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: agent
    role: allowed-agent-profile
    permissions: read
    prompt: "Run allowed step"
    outputs:
      note: text
"#;
    let worker_denied = r#"version: 1
description: Worker changed to denied agent profile
defaults:
  on_failure: { "*": ask }
nodes:
  step:
    kind: agent
    role: denied-agent-profile
    permissions: read
    prompt: "Run denied step"
    outputs:
      note: text
"#;
    let root_wf = r#"version: 1
description: Sibling calls to same workflow name capturing distinct recorded definitions
defaults:
  on_failure: { "*": ask }
nodes:
  call-a:
    kind: call
    workflow: worker-wf
  between:
    kind: gate
    ask: always
    after: [call-a]
    options:
      - { id: go, label: Continue }
  call-b:
    kind: call
    after: [between]
    workflow: worker-wf
  final-gate:
    kind: gate
    ask: always
    after: [call-b]
    options:
      - { id: done, label: Done }
  finish:
    kind: agent
    role: allowed-agent-profile
    permissions: read
    after: [final-gate]
    prompt: "Finish"
    outputs:
      summary: text
"#;
    init_git_repo(
        &repo,
        cfg,
        &[("worker-wf", worker_allowed), ("root-wf", root_wf)],
    );

    let pol = OrgPolicy {
        providers_allow: vec!["claude".into()],
        ..Default::default()
    };

    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    disp.engine().set_active_policy(Some(pol.clone()));
    let admin = AuthContext::local_admin("alice".into());

    // Override ONLY `call-b/step` (NOT `call-a/step`).
    let mut agent_profiles = BTreeMap::new();
    agent_profiles.insert(
        "call-b/step".to_string(),
        yunta_domain::id::AgentName::parse("allowed-agent-profile").unwrap(),
    );
    let paused_1: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            agent_profiles,
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused_1.status, RunStatus::Waiting);
    let dec_between = paused_1
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "between")
        .expect("open between gate")
        .id
        .clone();

    // While paused between `call-a` and `call-b`, update `worker-wf.yaml` on disk to declare
    // `denied-agent-profile`. `call-a` already recorded the allowed definition; `call-b` has an override.
    std::fs::write(repo.join(".yunta/workflows/worker-wf.yaml"), worker_denied)
        .expect("update worker-wf on disk");

    let paused_2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_1.id.clone(),
            decision_id: dec_between,
            option: OptionId::parse("go").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_2.status, RunStatus::Waiting);
    let dec_final = paused_2
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "final-gate")
        .expect("open final-gate")
        .id
        .clone();

    // Restart daemon and resolve `final-gate`: continuation policy must evaluate `call-a` against
    // its recorded allowed definition rather than overwriting it with `call-b`'s denied definition.
    drop(disp);
    let restarted = build_dispatcher(&repo, &data, &person);
    restarted.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    restarted.engine().set_active_policy(Some(pol));

    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &restarted,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_1.id.clone(),
            decision_id: dec_final,
            option: OptionId::parse("done").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(
        finished.status,
        RunStatus::Finished,
        "continuation policy must evaluate each recorded call path using its own recorded definition across restart"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_revision_of_call_with_two_spec_writers_isolates_notes_and_quotes_unqualified_passages(
) {
    use std::sync::{Arc, Mutex};

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let specs_call_wf = r#"version: 1
description: Child call with two distinct spec writers exported separately
defaults:
  on_failure: { "*": ask }
inputs:
  plan:
    type: tasks
outputs:
  spec-a: nodes.writer-a.spec
  spec-b: nodes.writer-b.spec
nodes:
  writer-a:
    kind: agent
    role: coder
    permissions: read
    prompt: "TAG_WRITER_A"
    outputs:
      spec: spec
  writer-b:
    kind: agent
    role: coder
    after: [writer-a]
    permissions: read
    prompt: "TAG_WRITER_B"
    outputs:
      spec: spec
"#;
    let single_spec_wf = r#"version: 1
description: Child call with a single spec writer for unqualified passage revision testing
defaults:
  on_failure: { "*": ask }
inputs:
  plan:
    type: tasks
outputs:
  spec: nodes.solo-writer.spec
nodes:
  solo-writer:
    kind: agent
    role: coder
    permissions: read
    prompt: "TAG_SOLO_WRITER"
    outputs:
      spec: spec
"#;
    let root_wf = r#"version: 1
description: Root workflow exercising two-writer call revision and unqualified proof-file quotation
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "TAG_PLAN"
    outputs:
      tasks: tasks
  specs-call:
    kind: call
    after: [plan]
    workflow: specs-call-wf
    inputs:
      plan: "${nodes.plan.tasks}"
  review-dual:
    kind: gate
    ask: always
    after: [specs-call]
    shows: [nodes.specs-call.spec-a, nodes.specs-call.spec-b]
    options:
      - { id: revise, label: Revise both, to: specs-call }
      - { id: next, label: Next }
  solo-call:
    kind: call
    after: [review-dual]
    workflow: single-spec-wf
    inputs:
      plan: "${nodes.plan.tasks}"
  review-solo:
    kind: gate
    ask: always
    after: [solo-call]
    shows: [nodes.solo-call.spec]
    options:
      - { id: revise, label: Revise solo, to: solo-call }
      - { id: done, label: Done }
"#;
    init_git_repo(
        &repo,
        cfg,
        &[
            ("specs-call-wf", specs_call_wf),
            ("single-spec-wf", single_spec_wf),
            ("root-wf", root_wf),
        ],
    );

    let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let on_turn: scripted_note_provider::TurnSubmitFn = Arc::new(|_tree, prompt| {
        if prompt.contains("TAG_PLAN") {
            let doc = plans::filled(json!({
                "claim": "two-task plan",
                "steps": [
                    {
                        "id": "alpha",
                        "title": "Alpha",
                        "scope": ["src/alpha.rs", "tests/a.txt"],
                        "criteria": [{ "cmd": "true", "proves": "alpha", "guard": true }],
                        "unproven": "test"
                    },
                    {
                        "id": "beta",
                        "title": "Beta",
                        "scope": ["src/beta.rs", "tests/b.txt"],
                        "criteria": [{ "cmd": "true", "proves": "beta", "guard": true }],
                        "unproven": "test"
                    }
                ],
            }));
            vec![("tasks".into(), doc)]
        } else if prompt.contains("TAG_WRITER_A") {
            let doc = json!({
                "tasks": {
                    "alpha": {
                        "files": [{ "path": "tests/a.txt", "content": "alpha-line-1\nALPHA_QUOTED_LINE_2\n" }],
                        "tests": [{ "cmd": "test -f alpha.marker", "proves": "alpha spec" }]
                    }
                }
            });
            vec![("spec".into(), doc)]
        } else if prompt.contains("TAG_WRITER_B") {
            let doc = json!({
                "tasks": {
                    "beta": {
                        "files": [{ "path": "tests/b.txt", "content": "beta-line-1\nBETA_QUOTED_LINE_2\n" }],
                        "tests": [{ "cmd": "test -f beta.marker", "proves": "beta spec" }]
                    }
                }
            });
            vec![("spec".into(), doc)]
        } else if prompt.contains("TAG_SOLO_WRITER") {
            let doc = json!({
                "tasks": {
                    "alpha": {
                        "files": [{ "path": "tests/a.txt", "content": "solo-line-1\nSOLO_UNQUALIFIED_EXACT_LINE_2\n" }],
                        "tests": [{ "cmd": "test -f solo.marker", "proves": "solo spec" }]
                    }
                }
            });
            vec![("spec".into(), doc)]
        } else {
            vec![]
        }
    });

    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine()
        .set_provider_factory(scripted_note_provider::ScriptedProvider::factory(
            Arc::clone(&prompts),
            on_turn,
        ));
    let admin = AuthContext::local_admin("alice".into());

    // 1. Start run -> pauses at `review-dual`.
    let paused_dual: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused_dual.status, RunStatus::Waiting);
    let dec_dual = paused_dual
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-dual")
        .expect("open review-dual")
        .id
        .clone();

    let note_a = "REVISE_ONLY_WRITER_A_NOTE";
    let note_b = "REVISE_ONLY_WRITER_B_NOTE";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused_dual.id,
            "decision_id": dec_dual,
            "part": {
                "kind": "qualified_shown",
                "index": 1,
                "inner": { "kind": "proof_file", "step": "alpha", "path": "tests/a.txt" }
            },
            "passage": { "start": 2, "end": 2 },
            "text": note_a,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused_dual.id,
            "decision_id": dec_dual,
            "part": {
                "kind": "qualified_shown",
                "index": 2,
                "inner": { "kind": "proof_file", "step": "beta", "path": "tests/b.txt" }
            },
            "passage": { "start": 2, "end": 2 },
            "text": note_b,
        }),
    )
    .await;

    let paused_dual_2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_dual.id.clone(),
            decision_id: dec_dual,
            option: OptionId::parse("revise").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_dual_2.status, RunStatus::Waiting);

    {
        let recorded = prompts.lock().unwrap();
        // Prompts: 0=plan, 1=writer-a(visit 1), 2=writer-b(visit 1), 3=writer-a(visit 2), 4=writer-b(visit 2).
        assert!(
            recorded.len() >= 5,
            "expected 5 prompts, got {}",
            recorded.len()
        );
        assert!(
            recorded[3].contains("TAG_WRITER_A")
                && recorded[3].contains(note_a)
                && recorded[3].contains("ALPHA_QUOTED_LINE_2")
                && !recorded[3].contains(note_b),
            "writer-a must receive ONLY slot 1 note with exact quoted passage"
        );
        assert!(
            recorded[4].contains("TAG_WRITER_B")
                && recorded[4].contains(note_b)
                && recorded[4].contains("BETA_QUOTED_LINE_2")
                && !recorded[4].contains(note_a),
            "writer-b must receive ONLY slot 2 note with exact quoted passage"
        );
    }

    // 2. Continue past `review-dual` to `review-solo`, attach an UNQUALIFIED `proof_file` note
    //    with a passage, resolve `revise`, and assert the re-entered `solo-writer` receives the
    //    exact quoted passage from the decision-time spec.
    let dec_dual_2 = paused_dual_2
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-dual")
        .expect("open review-dual round 2")
        .id
        .clone();
    let paused_solo: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_dual.id.clone(),
            decision_id: dec_dual_2,
            option: OptionId::parse("next").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_solo.status, RunStatus::Waiting);
    let dec_solo = paused_solo
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-solo")
        .expect("open review-solo")
        .id
        .clone();
    let note_solo = "REVISE_UNQUALIFIED_SOLO_NOTE";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused_dual.id,
            "decision_id": dec_solo,
            "part": { "kind": "proof_file", "step": "alpha", "path": "tests/a.txt" },
            "passage": { "start": 2, "end": 2 },
            "text": note_solo,
        }),
    )
    .await;
    let paused_solo_2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_dual.id.clone(),
            decision_id: dec_solo,
            option: OptionId::parse("revise").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_solo_2.status, RunStatus::Waiting);

    let recorded = prompts.lock().unwrap();
    let last_prompt = recorded.last().expect("re-entered solo-writer prompt");
    assert!(
        last_prompt.contains("TAG_SOLO_WRITER")
            && last_prompt.contains(note_solo)
            && last_prompt.contains("SOLO_UNQUALIFIED_EXACT_LINE_2"),
        "unqualified proof-file revision note must quote the exact line from decision-time spec:\n{last_prompt}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_revision_traces_forwarded_input_exports_and_plan_section_notes_to_exact_writer() {
    use std::sync::{Arc, Mutex};

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
commands:
  ok: { cmd: "true" }
"#;
    // Nested pass-through workflow that simply re-exports its forwarded plan input.
    let fwd_wf = r#"version: 1
description: Nested pass-through call re-exporting forwarded tasks input
defaults:
  on_failure: { "*": ask }
inputs:
  plan-in:
    type: tasks
outputs:
  tasks: inputs.plan-in
nodes:
  noop:
    kind: command
    run: ok
"#;
    // Outer call with TWO planners + an externally forwarded parent plan re-exported on `ext-plan`:
    // `planner-a` passes through `fwd` before export, `planner-b` exports directly, and
    // `ext-plan` re-exports `inputs.ext-in` (originating outside `outer`, so qualified notes on
    // `ext-plan` must NOT be broadcast to `planner-a` or `planner-b`).
    let outer_wf = r#"version: 1
description: Outer call exporting forwarded local plan, direct local plan, and re-exported external plan
defaults:
  on_failure: { "*": ask }
inputs:
  ext-in:
    type: tasks
outputs:
  plan-a: nodes.fwd.tasks
  plan-b: nodes.planner-b.tasks
  ext-plan: inputs.ext-in
nodes:
  planner-a:
    kind: agent
    role: coder
    permissions: read
    prompt: "TAG_PLANNER_A"
    outputs:
      tasks: tasks
  fwd:
    kind: call
    after: [planner-a]
    workflow: fwd-wf
    inputs:
      plan-in: "${nodes.planner-a.tasks}"
  planner-b:
    kind: agent
    role: coder
    after: [fwd]
    permissions: read
    prompt: "TAG_PLANNER_B"
    outputs:
      tasks: tasks
"#;
    let root_wf = r#"version: 1
description: Root gate revising dual-planner call with Risks, LeftOut, and external-export notes
defaults:
  on_failure: { "*": ask }
nodes:
  ext-planner:
    kind: agent
    role: coder
    permissions: read
    prompt: "TAG_EXT_PLANNER"
    outputs:
      tasks: tasks
  outer:
    kind: call
    after: [ext-planner]
    workflow: outer-wf
    inputs:
      ext-in: "${nodes.ext-planner.tasks}"
  review-plans:
    kind: gate
    ask: always
    after: [outer]
    shows: [nodes.outer.plan-a, nodes.outer.plan-b, nodes.outer.ext-plan]
    options:
      - { id: revise, label: Revise, to: outer }
      - { id: done, label: Done }
"#;
    init_git_repo(
        &repo,
        cfg,
        &[
            ("fwd-wf", fwd_wf),
            ("outer-wf", outer_wf),
            ("root-wf", root_wf),
        ],
    );

    let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let on_turn: scripted_note_provider::TurnSubmitFn = Arc::new(|_tree, prompt| {
        if prompt.contains("TAG_EXT_PLANNER") {
            vec![(
                "tasks".into(),
                plans::filled(json!({
                    "claim": "External Plan",
                    "risks": [plans::risk("GAMMA_EXTERNAL_RISK")],
                    "steps": [{
                        "id": "gamma",
                        "title": "Gamma",
                        "scope": ["src/gamma.rs"],
                        "criteria": [{ "cmd": "true", "proves": "ok", "guard": true }],
                        "unproven": "test"
                    }],
                })),
            )]
        } else if prompt.contains("TAG_PLANNER_A") {
            vec![(
                "tasks".into(),
                plans::filled(json!({
                    "claim": "Plan A",
                    "risks": [plans::risk("ALPHA_RISK_LINE_1")],
                    "steps": [{
                        "id": "alpha",
                        "title": "Alpha",
                        "scope": ["src/alpha.rs"],
                        "criteria": [{ "cmd": "true", "proves": "ok", "guard": true }],
                        "unproven": "test"
                    }],
                })),
            )]
        } else if prompt.contains("TAG_PLANNER_B") {
            vec![(
                "tasks".into(),
                plans::filled(json!({
                    "claim": "Plan B",
                    "limits": plans::leaving_out(&["BETA_OOS_LINE_1"]),
                    "steps": [{
                        "id": "beta",
                        "title": "Beta",
                        "scope": ["src/beta.rs"],
                        "criteria": [{ "cmd": "true", "proves": "ok", "guard": true }],
                        "unproven": "test"
                    }],
                })),
            )]
        } else {
            vec![]
        }
    });

    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine()
        .set_provider_factory(scripted_note_provider::ScriptedProvider::factory(
            Arc::clone(&prompts),
            on_turn,
        ));
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "review-plans")
        .expect("open review-plans gate")
        .id
        .clone();

    let note_a = "REVISE_PLANNER_A_RISKS_NOTE";
    let note_b = "REVISE_PLANNER_B_OOS_NOTE";
    let note_ext = "EXTERNAL_PLAN_NOTE_MUST_NOT_BROADCAST_INTO_OUTER";
    let note_ext_whole = "EXTERNAL_WHOLE_SHOWN_NOTE_MUST_NOT_BROADCAST_INTO_OUTER";
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 1,
                "inner": { "kind": "risks" }
            },
            "passage": { "start": 1, "end": 1 },
            "text": note_a,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 2,
                "inner": { "kind": "left_out" }
            },
            "passage": { "start": 1, "end": 1 },
            "text": note_b,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "qualified_shown",
                "index": 3,
                "inner": { "kind": "risks" }
            },
            "passage": { "start": 1, "end": 1 },
            "text": note_ext,
        }),
    )
    .await;
    let _: serde_json::Value = rpc_ok(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": {
                "kind": "shown",
                "index": 3
            },
            "text": note_ext_whole,
        }),
    )
    .await;

    // Verify decision projection advertises `no_session` for BOTH `shown:3#risks` and whole-doc
    // `shown:3` targeting the externally forwarded export `nodes.outer.ext-plan`, while keeping
    // `target_kind: "node"` for the locally authored exports `shown:1#risks` and `shown:2#left_out`.
    let pre_resolve_view: yunta_protocol::views::DecisionView = rpc_ok(
        &disp,
        &admin,
        "decision.get",
        json!({ "run_id": paused.id, "decision_id": dec_id }),
    )
    .await;
    let revise_entry = pre_resolve_view
        .menu
        .iter()
        .find(|m| m.option.as_str() == "revise")
        .expect("revise menu entry");
    for (part_str, expected_kind) in [
        ("shown:1#risks", "node"),
        ("shown:2#left_out", "node"),
        ("shown:3#risks", "no_session"),
        ("shown:3", "no_session"),
    ] {
        let route = revise_entry
            .note_routing
            .iter()
            .find(|r| r.part.to_string() == part_str)
            .unwrap_or_else(|| panic!("missing note_routing entry for {part_str}"));
        assert_eq!(
            route.target_kind, expected_kind,
            "projection routing for {part_str} must match runtime delivery"
        );
    }

    // Mutate `outer-wf.yaml` on disk BEFORE revision so `ext-plan` points to `nodes.planner-b.tasks`.
    // Decision-time export tracing (`cutoff_seq = dec_opened_seq`) must STILL suppress the earlier
    // `shown:3` and `shown:3#risks` review notes instead of redirecting them to `planner-b`!
    let mutated_outer_wf =
        outer_wf.replace("ext-plan: inputs.ext-in", "ext-plan: nodes.planner-b.tasks");
    std::fs::write(
        repo.join(".yunta/workflows/outer-wf.yaml"),
        mutated_outer_wf,
    )
    .expect("mutate outer-wf on disk before revision");

    let paused_round_2: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused.id.clone(),
            decision_id: dec_id.clone(),
            option: OptionId::parse("revise").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_round_2.status, RunStatus::Waiting);

    // After resolving `revise` while the run is still open, `decision.get` on the resolved gate
    // must report `ReachedNoSession` (never `Carried`) for both external-export notes!
    let post_resolve_view: yunta_protocol::views::DecisionView = rpc_ok(
        &disp,
        &admin,
        "decision.get",
        json!({ "run_id": paused.id, "decision_id": dec_id }),
    )
    .await;
    for part_str in ["shown:3#risks", "shown:3"] {
        let nv = post_resolve_view
            .notes
            .iter()
            .find(|n| n.part.to_string() == part_str)
            .unwrap_or_else(|| panic!("missing note {part_str}"));
        assert_eq!(
            nv.state,
            yunta_protocol::views::NoteState::ReachedNoSession,
            "external-export note {part_str} must report ReachedNoSession while run is open"
        );
    }

    // Prompts: 0=ext-planner, 1=planner-a(visit 1), 2=planner-b(visit 1), 3=planner-a(visit 2), 4=planner-b(visit 2).
    let recorded = prompts.lock().unwrap();
    assert!(
        recorded.len() >= 5,
        "expected 5 prompts, got {}",
        recorded.len()
    );
    assert!(
        recorded[3].contains("TAG_PLANNER_A")
            && recorded[3].contains(note_a)
            && recorded[3].contains("ALPHA_RISK_LINE_1")
            && !recorded[3].contains(note_b)
            && !recorded[3].contains(note_ext)
            && !recorded[3].contains(note_ext_whole),
        "planner-a (behind forwarded nested call export) must receive ONLY slot 1 risks note:\n{}",
        recorded[3]
    );
    assert!(
        recorded[4].contains("TAG_PLANNER_B")
            && recorded[4].contains(note_b)
            && recorded[4].contains("BETA_OOS_LINE_1")
            && !recorded[4].contains(note_a)
            && !recorded[4].contains(note_ext)
            && !recorded[4].contains(note_ext_whole),
        "planner-b must receive ONLY slot 2 left_out note and NOT mutated post-decision ext-plan notes:\n{}",
        recorded[4]
    );
}

#[tokio::test]
async fn missing_child_workflow_blob_refuses_notes_and_isolates_colliding_root_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    let cfg = r#"version: 1
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let child_wf = r#"version: 1
description: Child workflow with gate colliding with root gate name
defaults:
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    role: coder
    permissions: read
    prompt: "child work"
    outputs:
      summary: text
  review:
    kind: gate
    ask: always
    after: [work]
    options:
      - { id: approve, label: Approve }
"#;
    let root_wf = r#"version: 1
description: Root workflow with colliding gate name
defaults:
  on_failure: { "*": ask }
nodes:
  sub:
    kind: call
    workflow: child-wf
  review:
    kind: gate
    ask: always
    after: [sub]
    options:
      - { id: done, label: Done }
"#;
    init_git_repo(&repo, cfg, &[("child-wf", child_wf), ("root-wf", root_wf)]);
    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let admin = AuthContext::local_admin("alice".into());

    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-wf".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused.status, RunStatus::Waiting);
    let dec_id = paused
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "sub/review")
        .expect("open child gate sub/review")
        .id
        .clone();

    // Remove the recorded child workflow blob from the content-addressed object store.
    let events: Page<Event> =
        rpc_ok(&disp, &admin, "run.events", json!({ "run_id": paused.id })).await;
    let child_wf_digest = events
        .items
        .iter()
        .find_map(|e| match &e.body {
            EventBody::CallEntered {
                node,
                workflow_digest,
                ..
            } if node.as_str() == "sub" => Some(workflow_digest.clone()),
            _ => None,
        })
        .expect("recorded CallEntered for sub");
    let hex = child_wf_digest
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(child_wf_digest.as_str());
    std::fs::remove_file(data.join("objects").join(&hex[..2]).join(hex))
        .expect("remove child workflow blob");

    // Leaving a note on `sub/review` must fail closed (`Unavailable` / `missing_call_workflow`)
    // instead of skipping external-gate validation or falling back to root's colliding `review`.
    let err = rpc_err(
        &disp,
        &admin,
        "decision.note",
        json!({
            "run_id": paused.id,
            "decision_id": dec_id,
            "part": { "kind": "plan" },
            "text": "should be refused",
        }),
    )
    .await;
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::Unavailable);
    assert_eq!(err.rule.as_deref(), Some("missing_call_workflow"));
}

#[tokio::test]
async fn adoption_level_1_honors_configured_call_depth_above_default_and_policy_bounds_diamond_calls(
) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    // Part 1: Trusted `limits.call_depth: 5` with `adoption.level: 1` (GuardedUnproven) and a
    // 5-level chain forwarding a `tasks` document under custom output name `plan-doc`.
    // Adoption Level 1 MUST infer the Tasks document type across all 5 hops and strip the
    // pre-given gate answer instead of auto-approving `review`.
    let cfg = r#"version: 1
adoption:
  level: 1
limits:
  call_depth: 5
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let l5 = r#"version: 1
description: Level 5 leaf planner
defaults:
  on_failure: { "*": ask }
outputs:
  plan-doc: nodes.make-plan.tasks
nodes:
  make-plan:
    kind: agent
    role: coder
    permissions: read
    prompt: "plan"
    outputs:
      tasks: tasks
"#;
    let mk_hop = |next: &str| {
        format!(
            r#"version: 1
description: Hop forwarding plan-doc
defaults:
  on_failure: {{ "*": ask }}
outputs:
  plan-doc: nodes.hop.plan-doc
nodes:
  hop:
    kind: call
    workflow: {next}
"#
        )
    };
    let root_five = r#"version: 1
description: Root gate showing 5-hop forwarded tasks doc under custom output name
defaults:
  on_failure: { "*": ask }
nodes:
  hop:
    kind: call
    workflow: l1
  review:
    kind: gate
    ask: when_needed
    after: [hop]
    shows: [nodes.hop.plan-doc]
    options:
      - { id: approve, label: Approve }
"#;

    // Part 2: 6-level diamond call DAG (2 calls per level -> 64 paths if unmemoized) exceeding
    // `limits.call_depth: 5` under active `OrgPolicy` must fail fast with `call_depth_exceeded`.
    let mk_diamond = |next: &str| {
        format!(
            r#"version: 1
description: Diamond hop
defaults:
  on_failure: {{ "*": ask }}
nodes:
  left:
    kind: call
    workflow: {next}
  right:
    kind: call
    after: [left]
    workflow: {next}
"#
        )
    };
    // Depth-6 leaf is intentionally invalid YAML: bounded policy traversal, preflight, and
    // check-context discovery MUST stop at `limits.call_depth: 5` without loading depth 6.
    let d_leaf = "version: [\n:::invalid-yaml-beyond-call-depth:::\n";

    let l4 = mk_hop("l5");
    let l3 = mk_hop("l4");
    let l2 = mk_hop("l3");
    let l1 = mk_hop("l2");
    let d5 = mk_diamond("d-leaf");
    let d4 = mk_diamond("d5");
    let d3 = mk_diamond("d4");
    let d2 = mk_diamond("d3");
    let d1 = mk_diamond("d2");
    let d_root = mk_diamond("d1");

    init_git_repo(
        &repo,
        cfg,
        &[
            ("l5", l5),
            ("l4", &l4),
            ("l3", &l3),
            ("l2", &l2),
            ("l1", &l1),
            ("root-five", root_five),
            ("d-leaf", d_leaf),
            ("d5", &d5),
            ("d4", &d4),
            ("d3", &d3),
            ("d2", &d2),
            ("d1", &d1),
            ("d-root", &d_root),
        ],
    );
    // Raise `limits.call_depth` to 5 in the trusted person layer (repo config can only shrink ceilings).
    std::fs::write(
        person.join("config.yaml"),
        "version: 1\nlimits:\n  call_depth: 5\n",
    )
    .unwrap();

    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let pol = OrgPolicy {
        providers_allow: vec!["claude".into()],
        ..Default::default()
    };
    disp.engine().set_active_policy(Some(pol.clone()));
    let admin = AuthContext::local_admin("alice".into());

    // Promote `project/root-five` in storage so effective adoption level is genuinely 1 (not default 0).
    let promoted = disp
        .engine()
        .adoption_promote(
            &yunta_protocol::methods::AdoptionPromoteParams {
                project_id: Some("default".into()),
                pack_ref: "project/root-five".into(),
                target_level: 1,
            },
            Some(&pol),
        )
        .unwrap();
    assert_eq!(
        promoted.effective_level.as_u8(),
        1,
        "effective adoption level for project/root-five must be 1 after promotion"
    );

    // Part 1: Pre-given `review: approve` MUST be stripped at effective Adoption Level 1 across 5 hops!
    let mut gates = BTreeMap::new();
    gates.insert(
        yunta_domain::id::GateId::parse("review").unwrap(),
        OptionId::parse("approve").unwrap(),
    );
    let paused: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root-five".into(),
            gates,
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(
        paused.status,
        RunStatus::Waiting,
        "Adoption Level 1 must infer forwarded Tasks document across 5 hops (limits.call_depth=5) and require human confirmation"
    );
    assert!(
        paused
            .decisions
            .iter()
            .any(|d| d.open && d.node.as_str() == "review"),
        "review gate must remain open despite pre-given answer"
    );
    let root_events = disp.engine().events_for_run(&paused.id).unwrap();
    let recorded_level = root_events.iter().find_map(|ev| match &ev.body {
        yunta_domain::event::EventBody::RunCreated {
            effective_level, ..
        } => *effective_level,
        _ => None,
    });
    assert_eq!(
        recorded_level,
        Some(1),
        "RunCreated must record effective Adoption Level 1 (not Level 0)"
    );

    // Part 2: Policy traversal on the 6-level diamond DAG must bound depth before expanding.
    let err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "d-root".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(err.code, ErrorCode::Refused);
    let refused = PreflightReport::of_refusal(&err).expect("run.start is refused by its report");
    assert!(
        refused
            .issues
            .iter()
            .any(|issue| issue.kind.rule() == "call_depth_exceeded"),
        "{refused:?}"
    );

    // Part 3: Preflight (including `build_check_context_for_workflow` discovery and `check_workflow`)
    // must bound discovery at `limits.call_depth: 5` and never load depth-6 `d-leaf`.
    disp.engine().set_active_policy(None);
    let preflight: yunta_protocol::views::PreflightReport = rpc_ok(
        &disp,
        &admin,
        "run.preflight",
        json!(RunRequest {
            workflow: "d-root".into(),
            ..Default::default()
        }),
    )
    .await;
    assert!(
        !preflight.ok(),
        "6-level diamond preflight must fail depth check"
    );
    assert!(
        preflight
            .issues
            .iter()
            .any(|i| i.message.contains("call_depth")),
        "preflight must report call_depth diagnostic, got: {:?}",
        preflight.issues
    );
    assert!(
        !preflight
            .issues
            .iter()
            .any(|i| i.message.contains("failed to parse") || i.message.contains("d-leaf")),
        "preflight must NOT load depth-6 workflow `d-leaf`, got: {:?}",
        preflight.issues
    );

    // Part 4: Hierarchical `--agent-profile` override exceeding `limits.call_depth` must fail fast with
    // `call_depth_exceeded` in both `run.start` and `run.preflight` before loading depth 6.
    let mut deep_agent_profiles = BTreeMap::new();
    deep_agent_profiles.insert(
        "left/left/left/left/left/left/done".to_string(),
        yunta_domain::id::AgentName::parse("coder").unwrap(),
    );
    let override_err = rpc_err(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "d-root".into(),
            agent_profiles: deep_agent_profiles.clone(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(override_err.code, ErrorCode::Invalid);

    let override_pf: yunta_protocol::views::PreflightReport = rpc_ok(
        &disp,
        &admin,
        "run.preflight",
        json!(RunRequest {
            workflow: "d-root".into(),
            agent_profiles: deep_agent_profiles,
            ..Default::default()
        }),
    )
    .await;
    assert!(!override_pf.ok());
    assert!(
        override_pf.issues.iter().any(|i| {
            matches!(
                &i.kind,
                PreflightIssueKind::OverrideInvalid { rule } if rule == "call_depth_exceeded"
            )
        }),
        "preflight must report call_depth_exceeded for deep agent profile override, got: {:?}",
        override_pf.issues
    );
    assert_eq!(
        PreflightReport::of_refusal(&override_err),
        Some(override_pf),
        "run.start is refused by the launch report run.preflight gives"
    );
}

#[tokio::test]
async fn continuation_pack_policy_isolates_recorded_call_definitions_by_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let data = tmp.path().join("data");
    let person = tmp.path().join("person");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&person).unwrap();

    // `limits.call_depth: 2` with active `packs_publishers_allow`:
    // 1. `outer` (depth 1) calls `sub` (depth 2) while `sub` is a leaf.
    // 2. `mid` gate pauses so `sub` is updated on disk to call `leaf` (valid at depth 1 -> 2,
    //    invalid if wrongly replayed at depth 2 -> 3!).
    // 3. `second` (depth 1) enters the updated `sub` -> `leaf` (depth 2) and pauses at `leaf`'s gate.
    // 4. Resolving `leaf`'s gate triggers continuation pack-policy verification, which MUST
    //    keep `outer/inner` pinned to its recorded depth-2 leaf and NOT conflate it with `second`.
    let cfg = r#"version: 1
limits:
  call_depth: 2
agent_profiles:
  coder:
    provider: claude
    model: claude-sonnet-4-6
"#;
    let leaf_wf = r#"version: 1
description: Leaf with gate
defaults:
  on_failure: { "*": ask }
nodes:
  final-gate:
    kind: gate
    ask: always
    options:
      - { id: ok, label: Ok }
"#;
    let sub_initial = r#"version: 1
description: Initial leaf sub-workflow
defaults:
  on_failure: { "*": ask }
nodes:
  done:
    kind: agent
    role: coder
    permissions: read
    prompt: "initial sub"
    outputs:
      note: text
"#;
    let sub_revised = r#"version: 1
description: Revised sub-workflow calling leaf
defaults:
  on_failure: { "*": ask }
nodes:
  child:
    kind: call
    workflow: leaf
"#;
    let outer_wf = r#"version: 1
description: Outer depth-1 caller
defaults:
  on_failure: { "*": ask }
nodes:
  inner:
    kind: call
    workflow: sub
"#;
    let root_wf = r#"version: 1
description: Root exercising same workflow name at depth 2 then revised at depth 1
defaults:
  on_failure: { "*": ask }
nodes:
  outer:
    kind: call
    workflow: outer
  mid:
    kind: gate
    ask: always
    after: [outer]
    options:
      - { id: proceed, label: Proceed }
  second:
    kind: call
    after: [mid]
    workflow: sub
"#;

    init_git_repo(
        &repo,
        cfg,
        &[
            ("leaf", leaf_wf),
            ("sub", sub_initial),
            ("outer", outer_wf),
            ("root", root_wf),
        ],
    );

    let disp = build_dispatcher(&repo, &data, &person);
    disp.engine().set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    let pol = OrgPolicy {
        packs_publishers_allow: vec!["acme".into()],
        ..Default::default()
    };
    disp.engine().set_active_policy(Some(pol));
    let admin = AuthContext::local_admin("alice".into());

    let paused_mid: RunView = rpc_ok(
        &disp,
        &admin,
        "run.start",
        json!(RunRequest {
            workflow: "root".into(),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(paused_mid.status, RunStatus::Waiting);
    let mid_dec = paused_mid
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "mid")
        .expect("mid gate must open after depth-2 outer/inner completes");

    // Revise `sub` on disk to call `leaf`, then continue into `second` (depth 1 -> leaf depth 2).
    std::fs::write(repo.join(".yunta/workflows/sub.yaml"), sub_revised).unwrap();
    let paused_leaf: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_mid.id.clone(),
            decision_id: mid_dec.id.clone(),
            option: OptionId::parse("proceed").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(paused_leaf.status, RunStatus::Waiting);
    let leaf_dec = paused_leaf
        .decisions
        .iter()
        .find(|d| d.open && d.node.as_str() == "second/child/final-gate")
        .expect("second/child/final-gate must open at depth 2");

    // Resolving `second/child/final-gate` triggers continuation policy validation with BOTH
    // `outer/inner` (depth-2 leaf) and `second` (depth-1 caller of `leaf`) in history.
    let finished: RunView = rpc_ok::<DecisionResolveResult>(
        &disp,
        &admin,
        "decision.resolve",
        json!(DecisionResolveParams {
            run_id: paused_mid.id.clone(),
            decision_id: leaf_dec.id.clone(),
            option: OptionId::parse("ok").unwrap(),
            text: None,
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            expected_revision: None,
            outside_plan: None,
        }),
    )
    .await
    .run;
    assert_eq!(
        finished.status,
        RunStatus::Finished,
        "continuation pack-policy check must isolate recorded definitions by path and succeed"
    );
}
