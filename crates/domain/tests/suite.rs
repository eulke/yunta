//! Integration corpus, pack checks, pure-driver log-cut replay tests, and property tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::dbg_macro,
    clippy::indexing_slicing
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proptest::prelude::*;
use yunta_domain::check::{
    check_pack_contents, check_workflow, simulate_walk, CheckContext, CheckProfile, CheckRule,
    WalkOptions,
};
use yunta_domain::config::{parse_single_config, Config};
use yunta_domain::document::{PackManifest, TasksDocument};
use yunta_domain::event::{
    Actor, DeadlineKind, DecisionKind, DecisionOption, DecisionResolutionHow, Event, EventBody,
    RunStatus,
};
use yunta_domain::expr::{eval_expr, parse_expr, ExprValue, MapValueEnv};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{
    DecisionId, Digest, GateId, NodeId, NodePath, OptionId, RunId, Seq, Timestamp,
};
use yunta_domain::scheduler::{next, run_pure_driver, PureScript, Step};
use yunta_domain::workflow::parse_workflow;
use yunta_domain::yaml::parse_typed_document;

fn fixture_config() -> Config {
    let src = include_str!("fixtures/pack-config.yaml");
    parse_single_config(src).unwrap()
}

fn fragua_src() -> String {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/fragua/workflows/fragua.yaml");
    std::fs::read_to_string(path).unwrap()
}

fn starter_fix_src() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/starter/workflows/fix.yaml");
    std::fs::read_to_string(path).unwrap()
}

fn starter_review_src() -> String {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/starter/workflows/review.yaml");
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn fragua_and_starter_packs_pass_check_and_pack_contents() {
    let cfg = fixture_config();

    for (pack_dir, wf_files) in [
        ("../../packs/fragua", vec!["workflows/fragua.yaml"]),
        (
            "../../packs/starter",
            vec!["workflows/fix.yaml", "workflows/review.yaml"],
        ),
    ] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(pack_dir);
        let manifest_src = std::fs::read_to_string(root.join("pack.yaml")).unwrap();
        let manifest: PackManifest = parse_typed_document(&manifest_src).unwrap();

        let mut actual_files = BTreeSet::new();
        collect_rel_files(&root, &root, &mut actual_files);

        let mut prompt_files = Vec::new();
        for rel_wf in wf_files {
            let wf_src = std::fs::read_to_string(root.join(rel_wf)).unwrap();
            let wf = parse_workflow(&wf_src).unwrap();
            for node in wf.nodes.values() {
                let p = match &node.kind {
                    yunta_domain::workflow::NodeKind::Agent(a) => a.prompt.as_ref(),
                    yunta_domain::workflow::NodeKind::Tasks(t) => t.prompt.as_ref(),
                    _ => None,
                };
                if let Some((_, yunta_domain::workflow::PromptSource::File(f))) = p {
                    prompt_files.push(f.clone());
                }
            }
            let known_prompts: BTreeSet<String> = actual_files
                .iter()
                .filter(|f| f.starts_with("prompts/"))
                .cloned()
                .collect();
            let ctx = CheckContext {
                known_prompt_files: Some(known_prompts),
                ..CheckContext::default()
            };
            check_workflow(wf, &cfg, &ctx).unwrap();
        }

        check_pack_contents(&manifest, &actual_files, &prompt_files).unwrap();
    }
}

fn collect_rel_files(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rel_files(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel);
        }
    }
}

#[test]
fn fragua_walks_cover_all_three_depths_reopenings_findings_invariants_and_menus() {
    let cfg = fixture_config();
    let wf = parse_workflow(&fragua_src()).unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();

    // 1. `quick` walk: `change` runs with `plan: self`, `tests` is under ship delivery judgment,
    //    `ship` does NOT offer `adjust` (only `ship` and `adjust-change`), `sort` is skipped when both gates pinned.
    let mut quick_opts = WalkOptions::default();
    quick_opts.gates.insert(
        NodeId::parse("kind").unwrap(),
        OptionId::parse("bug").unwrap(),
    );
    quick_opts.gates.insert(
        NodeId::parse("depth").unwrap(),
        OptionId::parse("quick").unwrap(),
    );
    let quick_trace = simulate_walk(&checked, &quick_opts);
    let quick_nodes: Vec<&str> = quick_trace
        .entries
        .iter()
        .map(|e| e.node.as_str())
        .collect();
    assert!(quick_nodes.contains(&"change"));
    assert!(!quick_nodes.contains(&"sort"));
    assert!(!quick_nodes.contains(&"plan"));
    assert!(!quick_nodes.contains(&"tests"));
    let ship = quick_trace
        .entries
        .iter()
        .find(|e| e.node.as_str() == "ship")
        .unwrap();
    assert!(ship
        .delivery_invariants
        .iter()
        .any(|i| i.as_str() == "tests"));
    assert!(!ship.offered_options.iter().any(|o| o.as_str() == "adjust"));
    assert!(ship
        .offered_options
        .iter()
        .any(|o| o.as_str() == "adjust-change"));

    // 2. `direct` with 5-task plan reopens to `thorough` without a second visit of `plan`.
    let mut direct_5 = WalkOptions::default();
    direct_5.gates.insert(
        NodeId::parse("kind").unwrap(),
        OptionId::parse("feature").unwrap(),
    );
    direct_5.gates.insert(
        NodeId::parse("depth").unwrap(),
        OptionId::parse("direct").unwrap(),
    );
    direct_5
        .outputs
        .insert("nodes.plan.tasks".to_string(), ExprValue::DocumentCount(5));
    let trace_5 = simulate_walk(&checked, &direct_5);
    let plan_visits = trace_5
        .entries
        .iter()
        .filter(|e| e.node.as_str() == "plan")
        .count();
    assert_eq!(plan_visits, 1, "plan must not be visited twice on reopen");
    assert_eq!(
        trace_5
            .final_gates
            .get(&NodeId::parse("depth").unwrap())
            .map(OptionId::as_str),
        Some("thorough")
    );
    assert!(trace_5.entries.iter().any(|e| e.node.as_str() == "spec"));
    assert!(trace_5
        .entries
        .iter()
        .any(|e| e.node.as_str() == "approve-plan"));
    assert!(trace_5
        .entries
        .iter()
        .any(|e| e.node.as_str() == "review-thorough"));

    // 3. `--gate depth=quick` with 3 files from `sort` reopens to `direct` before `plan` exists.
    let mut quick_3 = WalkOptions::default();
    quick_3.gates.insert(
        NodeId::parse("depth").unwrap(),
        OptionId::parse("quick").unwrap(),
    );
    quick_3
        .outputs
        .insert("nodes.sort.files".to_string(), ExprValue::Int(3));
    let trace_3 = simulate_walk(&checked, &quick_3);
    assert_eq!(
        trace_3
            .final_gates
            .get(&NodeId::parse("depth").unwrap())
            .map(OptionId::as_str),
        Some("direct")
    );
    assert!(trace_3.entries.iter().any(|e| e.node.as_str() == "plan"));
    assert!(trace_3
        .entries
        .iter()
        .any(|e| e.node.as_str() == "review-direct"));

    // 4. Major finding triggers `fix-findings` and re-runs `review-direct`.
    let mut finding_opts = WalkOptions {
        simulate_major_finding: true,
        ..WalkOptions::default()
    };
    finding_opts.gates.insert(
        NodeId::parse("kind").unwrap(),
        OptionId::parse("bug").unwrap(),
    );
    finding_opts.gates.insert(
        NodeId::parse("depth").unwrap(),
        OptionId::parse("direct").unwrap(),
    );
    let trace_f = simulate_walk(&checked, &finding_opts);
    assert!(trace_f
        .entries
        .iter()
        .any(|e| e.node.as_str() == "fix-findings"));
    let rev_runs = trace_f
        .entries
        .iter()
        .filter(|e| e.node.as_str() == "review-direct")
        .count();
    assert_eq!(rev_runs, 2);

    // 5. Copying `fragua` and changing `ship` to route to `implement` fails with `route-target-builds`.
    let bad_fragua = fragua_src().replace("to: plan", "to: implement");
    let bad_wf = parse_workflow(&bad_fragua).unwrap();
    let diags = check_workflow(bad_wf, &cfg, &CheckContext::default()).unwrap_err();
    assert!(
        diags.iter().any(|d| d.rule == CheckRule::RouteTargetBuilds),
        "expected route-target-builds, got: {diags:?}"
    );
}

#[test]
fn review_before_edit_with_invariant_has_no_cycle_and_runs_cleanly() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    shows: [changes]
    options: [{ id: proceed, label: Proceed }]
  edit:
    kind: command
    script: "printf new > output.txt"
    permissions: edit
    scope: ["output.txt"]
    after: [approve]
  verify:
    kind: command
    script: "test -f output.txt"
    invariant: true
"#,
    )
    .unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
    assert_eq!(checked.invariants.len(), 1);
    let mut script = PureScript::default();
    script.committing_nodes.insert("edit".to_string());
    let (events, state) = run_pure_driver(RunId::example(), &checked, BTreeMap::new(), &script);
    assert_eq!(state.status, RunStatus::Finished);
    assert!(events
        .iter()
        .any(|e| matches!(e.body, EventBody::DeliveryJudged { .. })));
}

#[test]
fn standby_repair_depending_on_sender_fails_standby_ready() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  test:
    kind: command
    script: "test -f result.txt"
    on_failure: { command: { to: repair, max: 1 }, "*": ask }
  repair:
    kind: command
    script: "printf ok > result.txt"
    permissions: edit
    scope: ["result.txt"]
    standby: true
    after: [test]
"#,
    )
    .unwrap();
    let diags = check_workflow(wf, &cfg, &CheckContext::default()).unwrap_err();
    assert!(diags.iter().any(|d| d.rule == CheckRule::StandbyReady));
}

#[test]
fn networked_command_without_repeatable_parses_as_non_repeatable() {
    let mut cfg = fixture_config();
    cfg.commands.insert(
        yunta_domain::id::CommandName::parse("publish-archive").unwrap(),
        yunta_domain::config::CommandSpec {
            cmd: "curl https://archive.example".to_string(),
            network: vec!["archive.example".to_string()],
            secrets: Vec::new(),
            repeatable: false,
            flake_sensitive: false,
            report: yunta_domain::config::CommandReportFormat::None,
            environment: None,
        },
    );
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  archive:
    kind: command
    run: publish-archive
    network: [archive.example]
"#,
    )
    .unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
    let archive = &checked.workflow.nodes[&NodeId::parse("archive").unwrap()];
    assert!(!archive.common.repeatable);
}

#[test]
fn invariant_with_if_missing_skip_fails_invariant_standalone() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  verify:
    kind: command
    run: verify
    if_missing: skip
    invariant: true
  ship:
    kind: pull_request
"#,
    )
    .unwrap();
    let diags = check_workflow(wf, &cfg, &CheckContext::default()).unwrap_err();
    assert!(diags
        .iter()
        .any(|d| d.rule == CheckRule::InvariantStandalone));
}

#[test]
fn ordered_reopening_lands_on_direct_when_plan_not_yet_known() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  depth:
    kind: gate
    options:
      - { id: quick, label: Quick, fits: "nodes.measure.count <= 2" }
      - { id: direct, label: Direct, fits: "nodes.plan.count <= 3" }
      - { id: full, label: Full }
  measure:
    kind: command
    when: 'gates.depth == "quick"'
    script: 'printf "%s" "{\"count\":3}" > "$YUNTA_OUTPUTS"'
    outputs: { count: int }
  plan:
    kind: command
    when: 'gates.depth != "quick"'
    script: 'printf "%s" "{\"count\":2}" > "$YUNTA_OUTPUTS"'
    outputs: { count: int }
  next:
    kind: command
    after: [measure, plan]
    script: "true"
"#,
    )
    .unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
    let mut script = PureScript::default();
    let mut m_out = BTreeMap::new();
    m_out.insert(
        yunta_domain::id::OutputName::parse("count").unwrap(),
        serde_json::json!(3),
    );
    script
        .node_outputs
        .insert(("measure".to_string(), 1), m_out);
    let mut p_out = BTreeMap::new();
    p_out.insert(
        yunta_domain::id::OutputName::parse("count").unwrap(),
        serde_json::json!(2),
    );
    script.node_outputs.insert(("plan".to_string(), 1), p_out);

    let mut given = BTreeMap::new();
    given.insert(
        GateId::parse("depth").unwrap(),
        OptionId::parse("quick").unwrap(),
    );
    let (_events, state) = run_pure_driver(RunId::example(), &checked, given, &script);
    assert_eq!(state.status, RunStatus::Finished);
    assert_eq!(
        state
            .gates
            .get(&GateId::parse("depth").unwrap())
            .map(OptionId::as_str),
        Some("direct"),
        "reopening must land on `direct` (unknown fits) rather than skipping to `full`"
    );
}

#[test]
fn reader_waits_for_in_flight_revisit_of_producer() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  source:
    kind: agent
    runner: builder
    prompt: "Submit the current value."
    outputs: { value: text }
  first:
    kind: agent
    runner: builder
    prompt: "Read the value."
    context: [nodes.source.value]
  decide:
    kind: gate
    after: [first]
    shows: [findings]
    options:
      - { id: again, label: Again, to: source }
      - { id: done, label: Done }
"#,
    )
    .unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
    let mut script = PureScript::default();
    script
        .gate_answers
        .insert(("decide".to_string(), 1), OptionId::parse("again").unwrap());
    script
        .gate_answers
        .insert(("decide".to_string(), 2), OptionId::parse("done").unwrap());
    let (events, state) = run_pure_driver(RunId::example(), &checked, BTreeMap::new(), &script);
    assert_eq!(state.status, RunStatus::Finished);

    // Check that while `source@2` is in flight, `next` NEVER schedules `first@2`.
    let mut replay = RunState::default();
    for ev in &events {
        replay = fold(replay, ev);
        if matches!(
            &ev.body,
            EventBody::NodeStarted { node, visit: 2, .. } if node.as_str() == "source"
        ) {
            let steps = next(&replay, &checked);
            assert!(
                !steps
                    .iter()
                    .any(|s| matches!(s, Step::RunAgent { node, .. } if node.as_str() == "first")),
                "first must wait until source@2 finishes, got: {steps:?}"
            );
        }
    }
}

#[test]
fn parked_writer_blocks_parallel_reader_until_decision_resolves() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  edit:
    kind: agent
    runner: builder
    prompt: "Edit a.txt, then ask whether to keep the edit."
    permissions: edit
    scope: ["a.txt"]
  read:
    kind: command
    script: "cat a.txt"
"#,
    )
    .unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
    let run = RunId::example();
    let sess = yunta_domain::id::SessionId::example();
    let dec = DecisionId::example();

    let mut state = RunState::default();
    for (seq_n, body) in [
        (
            1,
            EventBody::RunCreated {
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg),
                base_sha: "base".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
            },
        ),
        (
            2,
            EventBody::NodeStarted {
                node: NodePath::parse("edit").unwrap(),
                visit: 1,
                base_commit: "base".to_string(),
                reads: vec![],
                owed_by_route: None,
                run_changed_digest: None,
            },
        ),
        (
            3,
            EventBody::DecisionOpened {
                decision: dec,
                decision_kind: DecisionKind::Questions,
                node: NodePath::parse("edit").unwrap(),
                menu: vec![],
                commit: None,
                expires_at: None,
                parked_session: Some(sess),
                discarded_auto: None,
            },
        ),
    ] {
        state = fold(
            state,
            &Event {
                run: run.clone(),
                seq: Seq::new(seq_n).unwrap(),
                at: Timestamp::example(),
                actor: Actor::engine(),
                body,
            },
        );
    }
    assert!(state.has_parked_session());
    assert!(
        next(&state, &checked).is_empty(),
        "parked visit must hold the tree lock"
    );
}

#[test]
fn expired_gate_respects_exhausted_menu_cap() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  prep:
    kind: command
    script: "true"
  review:
    kind: gate
    after: [prep]
    expires: 1m
    on_expiry: revise
    options:
      - { id: done, label: Done }
      - { id: revise, label: Revise, to: prep, max: 1 }
"#,
    )
    .unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();

    // Open gate on second visit with `revise` withheld (offered: false) and expire it.
    let run = RunId::example();
    let dec = DecisionId::example();
    let mut state = RunState::default();
    for (seq_n, body) in [
        (
            1,
            EventBody::RunCreated {
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg),
                base_sha: "base".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
            },
        ),
        (
            2,
            EventBody::DecisionOpened {
                decision: dec.clone(),
                decision_kind: DecisionKind::Gate,
                node: NodePath::parse("review").unwrap(),
                menu: vec![
                    DecisionOption {
                        id: OptionId::parse("done").unwrap(),
                        label: "Done".to_string(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    },
                    DecisionOption {
                        id: OptionId::parse("revise").unwrap(),
                        label: "Revise".to_string(),
                        offered: false,
                        withheld_reason: Some("round cap (1) exhausted".to_string()),
                        to: Some(NodePath::parse("prep").unwrap()),
                    },
                ],
                commit: None,
                expires_at: Some(Timestamp::from_millis(60_000)),
                parked_session: None,
                discarded_auto: None,
            },
        ),
        (
            3,
            EventBody::DeadlineReached {
                source_seq: Seq::new(2).unwrap(),
                deadline_kind: DeadlineKind::DecisionExpiry,
            },
        ),
    ] {
        state = fold(
            state,
            &Event {
                run: run.clone(),
                seq: Seq::new(seq_n).unwrap(),
                at: Timestamp::example(),
                actor: Actor::engine(),
                body,
            },
        );
    }
    // Because `revise` is not offered on the menu, expiry does NOT resolve the gate automatically.
    assert!(next(&state, &checked).is_empty());
    assert!(state.open_decisions.contains_key(&dec));
}

#[test]
fn pull_request_without_forge_route_fails_failure_routed() {
    let cfg = fixture_config();
    let wf = parse_workflow(
        r#"
version: 1
nodes:
  publish:
    kind: pull_request
    on_failure: { merge: ask }
"#,
    )
    .unwrap();
    let diags = check_workflow(wf, &cfg, &CheckContext::default()).unwrap_err();
    assert!(
        diags
            .iter()
            .any(|d| d.rule == CheckRule::FailureRouted && d.message.contains("forge")),
        "expected failure-routed for forge, got: {diags:?}"
    );
}

#[test]
fn check_rules_corpus_rejects_every_rule_violation() {
    let cfg = fixture_config();

    // `forward-acyclic`
    let cyc = parse_workflow("version: 1\ndefaults: { on_failure: { '*': ask } }\nnodes:\n  a: { kind: command, script: 'true', after: [b] }\n  b: { kind: command, script: 'true', after: [a] }\n").unwrap();
    assert!(check_workflow(cyc, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::ForwardAcyclic));

    // `writers-have-scope`
    let noscope = parse_workflow("version: 1\ndefaults: { runner: builder, on_failure: { '*': ask } }\nnodes:\n  w: { kind: agent, permissions: edit }\n").unwrap();
    assert!(check_workflow(noscope, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::WritersHaveScope));

    // `fits-has-ceiling`
    let noceil = parse_workflow("version: 1\ndefaults: { on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: a, fits: 'true' }\n      - { id: b, fits: 'true' }\n").unwrap();
    assert!(check_workflow(noceil, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::FitsHasCeiling));

    // `external-options`
    let badext = parse_workflow("version: 1\ndefaults: { on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    external: pull_request\n    ask: always\n    options: [{ id: merged }]\n").unwrap();
    assert!(check_workflow(badext, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::ExternalOptions));

    // `expiry-option-exists`
    let badexp = parse_workflow("version: 1\ndefaults: { on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    expires: 1m\n    on_expiry: missing\n    options: [{ id: ok }]\n").unwrap();
    assert!(check_workflow(badexp, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::ExpiryOptionExists));

    // `findings-are-settled`
    let unsettled = parse_workflow("version: 1\ndefaults: { runner: reviewer, on_failure: { '*': ask } }\nnodes:\n  rev: { kind: agent, prompt: 'review' }\n").unwrap();
    assert!(check_workflow(unsettled, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::FindingsAreSettled));

    // `untrusted-safe`
    let unsafe_wf = parse_workflow(&starter_fix_src()).unwrap();
    let untrusted_ctx = CheckContext {
        profile: CheckProfile::UntrustedSafe,
        ..CheckContext::default()
    };
    assert!(check_workflow(unsafe_wf, &cfg, &untrusted_ctx)
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::UntrustedSafe));

    // `bounded-routes` (gate option with `to` + `on_expiry` without `max`)
    let unbounded = parse_workflow("version: 1\ndefaults: { on_failure: { '*': ask } }\nnodes:\n  a: { kind: command, script: 'true' }\n  g:\n    kind: gate\n    after: [a]\n    expires: 1m\n    on_expiry: back\n    options: [{ id: ok }, { id: back, to: a }]\n").unwrap();
    assert!(check_workflow(unbounded, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::BoundedRoutes));

    // `fits-reads-on-route` soundness: `present(x?) || x <= 2` and `!present(x?) && x <= 2` are NOT sound guards!
    let bad_or_guard = parse_workflow(
        "version: 1\ndefaults: { runner: builder, on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: fast, fits: 'present(nodes.late.n?) || nodes.late.n <= 2' }\n      - { id: slow }\n  late:\n    kind: agent\n    when: 'gates.g == \"slow\"'\n    prompt: 'hi'\n    outputs: { n: int }\n",
    )
    .unwrap();
    assert!(check_workflow(bad_or_guard, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::FitsReadsOnRoute));

    let bad_and_guard = parse_workflow(
        "version: 1\ndefaults: { runner: builder, on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: fast, fits: '!present(nodes.late.n?) && nodes.late.n <= 2' }\n      - { id: slow }\n  late:\n    kind: agent\n    when: 'gates.g == \"slow\"'\n    prompt: 'hi'\n    outputs: { n: int }\n",
    )
    .unwrap();
    assert!(
        check_workflow(bad_and_guard, &cfg, &CheckContext::default())
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::FitsReadsOnRoute)
    );

    // AST `open()` check: string literal `"open(major)"` must NOT bypass `findings-are-settled`!
    let fake_open_str = parse_workflow(
        "version: 1\ninputs: { req: { type: text } }\ndefaults: { runner: reviewer, on_failure: { '*': ask } }\nnodes:\n  rev:\n    kind: agent\n    prompt: 'review'\n    criteria:\n      - { expect: 'inputs.req == \"open(major)\"', proves: fake }\n",
    )
    .unwrap();
    assert!(
        check_workflow(fake_open_str, &cfg, &CheckContext::default())
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::FindingsAreSettled)
    );

    // `when-reads-earlier`: reading a downstream node or standby node in `when` fails specifically with `when-reads-earlier`.
    let when_downstream = parse_workflow(
        "version: 1\ndefaults: { runner: builder, on_failure: { '*': ask } }\nnodes:\n  first:\n    kind: agent\n    when: 'nodes.second.ok == true'\n    prompt: 'first'\n  second:\n    kind: agent\n    after: [first]\n    prompt: 'second'\n    outputs: { ok: bool }\n",
    )
    .unwrap();
    assert!(
        check_workflow(when_downstream, &cfg, &CheckContext::default())
            .unwrap_err()
            .iter()
            .any(|d| d.rule == CheckRule::WhenReadsEarlier)
    );
}

#[test]
fn cut_at_every_seq_replay_yields_identical_final_state() {
    let cfg = fixture_config();
    let wf = parse_workflow(&starter_review_src()).unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();

    let mut script = PureScript::default();
    script.gate_answers.insert(
        ("settle".to_string(), 1),
        OptionId::parse("accept").unwrap(),
    );

    let (full_events, full_state) =
        run_pure_driver(RunId::example(), &checked, BTreeMap::new(), &script);
    assert_eq!(full_state.status, RunStatus::Finished);

    // Cut the event log after every single `seq`, fold the prefix, verify `next` is
    // deterministic on the folded prefix, and finish folding the rest -> identical final state.
    for cut in 1..=full_events.len() {
        let mut prefix_state = RunState::default();
        for ev in &full_events[..cut] {
            prefix_state = fold(prefix_state, ev);
        }
        assert_eq!(next(&prefix_state, &checked), next(&prefix_state, &checked));
        let mut resumed = prefix_state;
        for ev in &full_events[cut..] {
            resumed = fold(resumed, ev);
        }
        assert_eq!(resumed, full_state, "state diverged after cut at seq {cut}");
    }
}

proptest! {
    #[test]
    fn workflow_parser_never_panics_on_arbitrary_input(s in ".*") {
        let _ = parse_workflow(&s);
    }

    #[test]
    fn expression_parser_and_eval_never_panic_on_arbitrary_input(s in ".*") {
        if let Ok(expr) = parse_expr(&s) {
            let env = MapValueEnv::default();
            let _ = eval_expr(&expr, &env);
        }
    }

    #[test]
    fn document_parser_never_panics_on_arbitrary_yaml(s in ".*") {
        let _ = parse_typed_document::<TasksDocument>(&s);
    }

    #[test]
    fn fold_and_next_are_deterministic_for_generated_sequences(
        commit_count in 0usize..5,
        add_decision in any::<bool>(),
    ) {
        let cfg = fixture_config();
        let wf = parse_workflow(&starter_review_src()).unwrap();
        let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();
        let run = RunId::example();

        let mut log = vec![Event {
            run: run.clone(),
            seq: Seq::new(1).unwrap(),
            at: Timestamp::from_millis(1000),
            actor: Actor::engine(),
            body: EventBody::RunCreated {
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg),
                base_sha: "base".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
            },
        }];

        let mut seq = 2u64;
        for i in 0..commit_count {
            log.push(Event {
                run: run.clone(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1000 * (seq as i64)),
                actor: Actor::engine(),
                body: EventBody::CommitRecorded {
                    sha: format!("sha-{i}"),
                    node: NodePath::parse("review").unwrap(),
                    task: None,
                    step: yunta_domain::id::StepId::example(),
                },
            });
            seq += 1;
        }
        if add_decision {
            let dec = DecisionId::example();
            log.push(Event {
                run: run.clone(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1000 * (seq as i64)),
                actor: Actor::engine(),
                body: EventBody::DecisionOpened {
                    decision: dec.clone(),
                    decision_kind: DecisionKind::Gate,
                    node: NodePath::parse("settle").unwrap(),
                    menu: vec![DecisionOption {
                        id: OptionId::parse("accept").unwrap(),
                        label: "Accept".to_string(),
                        offered: true,
                        withheld_reason: None,
                        to: None,
                    }],
                    commit: None,
                    expires_at: None,
                    parked_session: None,
                    discarded_auto: None,
                },
            });
            seq += 1;
            log.push(Event {
                run: run.clone(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1000 * (seq as i64)),
                actor: Actor::engine(),
                body: EventBody::DecisionResolved {
                    decision: dec,
                    option: OptionId::parse("accept").unwrap(),
                    text: None,
                    how: DecisionResolutionHow::Person,
                },
            });
        }

        let s1 = log.iter().fold(RunState::default(), fold);
        let s2 = log.iter().fold(RunState::default(), fold);
        prop_assert_eq!(&s1, &s2);
        prop_assert_eq!(next(&s1, &checked), next(&s2, &checked));
    }
}
