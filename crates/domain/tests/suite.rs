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
use yunta_domain::document::PackManifest;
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
        (
            "../../packs/fragua",
            vec!["workflows/fragua.yaml", "workflows/fragua-guided.yaml"],
        ),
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

/// Reached by: `crates/domain/src/check.rs`, `crates/domain/src/scheduler.rs`, `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/projection.rs`
#[test]
fn gate_selection_preserves_conditional_document_positions() {
    let config = fixture_config();
    let source = r#"version: 1
defaults: {role: builder, on_failure: {"*": ask}}
inputs: {also: {type: bool, default: false}}
nodes:
  a: {kind: agent, prompt: A, outputs: {doc: tasks}}
  b: {kind: agent, prompt: B, outputs: {doc: tasks}}
  agree:
    kind: gate
    shows: [nodes.a.doc, nodes.b.doc]
    ask: always
    options: [{id: ok, label: Approve}]
"#;
    for kind in ["tasks", "spec"] {
        let source = source.replace("doc: tasks", &format!("doc: {kind}"));
        check_workflow(
            parse_workflow(&source).unwrap(),
            &config,
            &Default::default(),
        )
        .unwrap();
        let conditional = source.replace(
            ", nodes.b.doc]",
            ", {read: nodes.b.doc, when: 'inputs.also'}]",
        );
        let plan = check_workflow(
            parse_workflow(&conditional).unwrap(),
            &config,
            &Default::default(),
        )
        .unwrap();
        for also in [false, true] {
            let mut state = RunState {
                config: config.run.clone(),
                status: RunStatus::Running,
                inputs: BTreeMap::from([("also".into(), also.to_string())]),
                ..Default::default()
            };
            for (offset, name) in [(1, "a"), (2, "b")] {
                let node = state
                    .nodes
                    .entry(NodePath::parse(name).unwrap())
                    .or_default();
                node.last_started_seq = Some(offset);
                node.last_finished_seq = Some(offset);
                node.outputs.insert(
                    yunta_domain::id::OutputName::parse("doc").unwrap(),
                    serde_json::json!({"digest":name}),
                );
            }
            let steps = next(&state, &plan);
            assert!(
                matches!(steps.as_slice(), [Step::OpenGate { .. }]),
                "{steps:?}"
            );
            let env = yunta_domain::scheduler::value_env_from_state(&state, &plan);
            let yunta_domain::workflow::NodeKind::Gate(gate) =
                &plan.workflow.nodes[&NodeId::parse("agree").unwrap()].kind
            else {
                unreachable!()
            };
            let slots = yunta_domain::scheduler::gate_outputs(gate, Some(&env)).unwrap();
            assert!(slots.includes(0));
            assert_eq!(slots.includes(1), also);
            let preview = simulate_walk(
                &plan,
                &WalkOptions {
                    inputs: state.inputs.clone(),
                    ..Default::default()
                },
            );
            assert_eq!(preview.blocked.as_ref().map(NodeId::as_str), None);
        }
    }
}

/// Reached by: `crates/domain/src/check.rs`, `crates/domain/src/scheduler.rs`, `packs/fragua/workflows/fragua.yaml`
#[test]
fn preview_pins_never_replace_a_required_read_from_the_adviser() {
    let source = fragua_src().replace("  depth:\n", "  depth:\n    shows: [nodes.sort.files]\n");
    let plan = check_workflow(
        parse_workflow(&source).unwrap(),
        &fixture_config(),
        &CheckContext::default(),
    )
    .unwrap();
    let sort = NodeId::parse("sort").unwrap();
    let depth = NodeId::parse("depth").unwrap();
    assert!(plan.has_required_read(&depth, &sort));
    let opts = WalkOptions {
        gates: BTreeMap::from([
            (
                NodeId::parse("kind").unwrap(),
                OptionId::parse("bug").unwrap(),
            ),
            (depth, OptionId::parse("quick").unwrap()),
        ]),
        ..WalkOptions::default()
    };
    let preview = simulate_walk(&plan, &opts);
    assert_eq!(preview.blocked, None);
    let steps: Vec<_> = preview
        .entries
        .iter()
        .map(|entry| entry.node.as_str())
        .collect();
    assert_eq!(steps, ["sort", "kind", "depth", "change", "ship", "pr"]);
    assert!(!preview.entries[4].delivery_invariants.is_empty());
}

#[test]
fn fragua_walks_cover_all_three_depths_reopenings_findings_invariants_and_menus() {
    let cfg = fixture_config();
    let wf = parse_workflow(&fragua_src()).unwrap();
    let checked = check_workflow(wf, &cfg, &CheckContext::default()).unwrap();

    // 1. `quick` walk: `change` runs with `plan: self`, `tests` is under ship delivery judgment,
    //    `ship` does NOT offer `adjust` (only `ship` and `adjust-change`), `sort` still supplies the file count when both gates have answers.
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
    assert!(quick_nodes.contains(&"sort"));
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

mod fragua_guided {
    use super::*;
    use yunta_domain::check::CheckedWorkflow;
    use yunta_domain::document::FindingSeverity;
    use yunta_domain::event::{CriterionJudgment, CriterionPhase, CriterionVerdict, Failure};
    use yunta_domain::id::OutputName;
    use yunta_domain::workflow::{NodeCriterion, NodeKind, ReadKind, TaskPlanSource};

    fn workflow() -> CheckedWorkflow {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packs/fragua/workflows/fragua-guided.yaml");
        let wf = parse_workflow(&std::fs::read_to_string(path).unwrap()).unwrap();
        check_workflow(wf, &fixture_config(), &CheckContext::default()).unwrap()
    }

    fn script(counts: &[u32], delivery: &str) -> PureScript {
        let mut script = PureScript::default();
        script
            .inputs
            .insert("request".into(), "Fix broken links".into());
        script.committing_nodes.insert("implement".into());
        script
            .gate_answers
            .insert(("ship".into(), 1), OptionId::parse(delivery).unwrap());
        for (visit, &count) in (1..).zip(counts) {
            let mut ids = Vec::new();
            let mut proofs = BTreeMap::new();
            for n in 1..=count {
                let page = format!("docs/page-{n}.md");
                let id = format!("page-{n}");
                ids.push(id.clone());
                proofs.insert(id, serde_json::json!({
                    "files": [],
                    "tests": [{"cmd": format!("grep -q fixed-link {page}"), "proves": "New link present"}]
                }));
            }
            // The event of a planner that finishes names the steps of its plan and holds no more.
            let plan = serde_json::json!({"tasks": ids});
            let spec = serde_json::json!({"tasks": proofs});
            for (node, key, output) in [("plan", "tasks", plan), ("spec", "spec", spec)] {
                script.node_outputs.insert(
                    (node.into(), visit),
                    BTreeMap::from([(OutputName::parse(key).unwrap(), output)]),
                );
            }
            let answer = if usize::try_from(visit).unwrap() == counts.len() {
                "approve"
            } else {
                "adjust"
            };
            script.gate_answers.insert(
                ("approve-plan".into(), visit),
                OptionId::parse(answer).unwrap(),
            );
        }
        script
    }

    /// Reached by: `packs/fragua/workflows/fragua-guided.yaml`, `crates/domain/src/check.rs`
    #[test]
    fn only_the_implementation_writes_and_reviews_reject_major_findings() {
        let checked = workflow();
        let nodes = &checked.workflow.nodes;
        let plan = NodeId::parse("plan").unwrap();
        let implement = NodeId::parse("implement").unwrap();
        assert!(nodes[&plan].common.when.is_none());
        for reader in ["coordination", "spec", "approve-plan", "implement"] {
            assert!(
                checked.has_required_read(&NodeId::parse(reader).unwrap(), &plan),
                "{reader}"
            );
        }
        assert!(checked
            .workflow
            .inputs
            .iter()
            .all(|(key, input)| key.as_str() == "request" || !input.required));
        assert!(nodes
            .iter()
            .all(|(id, node)| !node.writes_tree() || id == &implement));
        let NodeKind::Tasks(tasks) = &nodes[&implement].kind else {
            panic!("implement must run the tasks in the accepted plan")
        };
        assert_eq!(tasks.plan, TaskPlanSource::Ref("nodes.plan.tasks".into()));
        assert!(
            matches!(&tasks.spec, Some((_, ReadKind::NodeOutput {node, output, optional: true}))
            if node.as_str() == "spec" && output.as_str() == "spec")
        );
        assert!(checked
            .invariants
            .contains(&NodeId::parse("tests").unwrap()));
        for (id, role) in [
            ("coordination", "reviewer"),
            ("review", "reviewer"),
            ("second-review", "reviewer-alt"),
        ] {
            let NodeKind::Agent(agent) = &nodes[&NodeId::parse(id).unwrap()].kind else {
                panic!("{id} must use a read-only reviewer")
            };
            assert_eq!(agent.role.as_ref().unwrap().as_str(), role);
            if id != "coordination" {
                assert!(agent.context.iter().any(|r| r.kind == ReadKind::Changes));
            }
            let mut env = MapValueEnv::default();
            env.findings.push(FindingSeverity::Major);
            assert!(agent.criteria.iter().any(|c| matches!(c, NodeCriterion::Expect { expr, .. }
                if eval_expr(expr, &env).unwrap() == Some(ExprValue::Bool(false))
                    && eval_expr(expr, &MapValueEnv::default()).unwrap() == Some(ExprValue::Bool(true))
            )), "{id} must reject major findings");
        }
    }

    /// Reached by: `packs/fragua/workflows/fragua-guided.yaml`, `crates/domain/src/scheduler.rs`, `crates/domain/src/fold.rs`, `crates/domain/src/check.rs`
    #[test]
    fn independent_controls_join_before_writes_and_delivery() {
        let checked = workflow();
        let pinned = BTreeMap::from([
            (
                GateId::parse("approve-plan").unwrap(),
                OptionId::parse("approve").unwrap(),
            ),
            (
                GateId::parse("ship").unwrap(),
                OptionId::parse("ship").unwrap(),
            ),
        ]);
        let cases: &[(&[u32], &[&str], &str, &str)] = &[
            (&[1], &[], "local", "plan spec approve-plan implement review second-review ship"),
            (&[3], &["consult", "proof", "second"], "local", "plan implement review ship"),
            (&[3], &["proof"], "ship", "plan approve-plan implement review second-review ship pr"),
            (&[4], &["consult"], "local", "plan coordination spec implement review second-review ship"),
            (&[4], &["second"], "local", "plan coordination spec approve-plan implement review ship"),
            (&[28], &["consult", "proof", "second"], "local", "plan coordination implement review ship"),
            (&[3, 4], &["proof"], "local", "plan approve-plan plan coordination approve-plan implement review second-review ship"),
        ];
        for &(counts, disabled, delivery, expected) in cases {
            let mut script = script(counts, delivery);
            for &key in disabled {
                script.inputs.insert(key.into(), "false".into());
            }
            let (events, state) =
                run_pure_driver(RunId::example(), &checked, pinned.clone(), &script);
            let mut replay = RunState::default();
            let mut started = Vec::new();
            for event in &events {
                if let EventBody::NodeStarted { node, .. } = &event.body {
                    let steps = next(&replay, &checked);
                    assert_eq!(
                        steps.len(),
                        1,
                        "unexpected concurrent work at {node}: {steps:?}"
                    );
                    if node.as_str() == "ship" {
                        assert!(replay.delivery_judgments.contains_key(&replay.head_commit));
                    }
                    started.push(node.as_str());
                }
                if let EventBody::DecisionResolved {
                    how,
                    option,
                    decision,
                    ..
                } = &event.body
                {
                    assert_eq!(*how, DecisionResolutionHow::Person);
                    assert!(replay.open_decisions[decision]
                        .menu
                        .iter()
                        .any(|o| o.offered && &o.id == option));
                }
                replay = fold(replay, event);
                if matches!(
                    event.body,
                    EventBody::NodeStarted { .. } | EventBody::DecisionOpened { .. }
                ) {
                    assert!(
                        next(&replay, &checked).is_empty(),
                        "premature progress after {event:?}"
                    );
                }
            }
            assert_eq!(started.join(" "), expected);
            if let [count] = counts {
                let preview = WalkOptions {
                    inputs: script.inputs.clone(),
                    outputs: BTreeMap::from([(
                        "nodes.plan.tasks".into(),
                        ExprValue::DocumentCount(i64::from(*count)),
                    )]),
                    gates: BTreeMap::from([(
                        NodeId::parse("ship").unwrap(),
                        OptionId::parse(delivery).unwrap(),
                    )]),
                    ..WalkOptions::default()
                };
                let trace = simulate_walk(&checked, &preview);
                assert_eq!(trace.blocked, None);
                let simulated: Vec<_> = trace.entries.iter().map(|e| e.node.as_str()).collect();
                assert_eq!(simulated, started);
            }
            assert_eq!(state.status, RunStatus::Finished);
            assert_eq!(replay, state);
        }
    }

    /// Reached by: `packs/fragua/workflows/fragua-guided.yaml`, `crates/domain/src/check.rs`
    #[test]
    fn asking_for_another_plan_is_not_a_forward_approval_in_a_preview() {
        let checked = workflow();
        let approve = NodeId::parse("approve-plan").unwrap();
        for choice in ["adjust", "unknown"] {
            let preview = WalkOptions {
                outputs: BTreeMap::from([("nodes.plan.tasks".into(), ExprValue::DocumentCount(1))]),
                gates: BTreeMap::from([(approve.clone(), OptionId::parse(choice).unwrap())]),
                ..WalkOptions::default()
            };
            let trace = simulate_walk(&checked, &preview);
            assert_eq!(trace.blocked.as_ref(), Some(&approve));
            assert!(!trace.final_gates.contains_key(&approve));
            assert!(!trace
                .entries
                .iter()
                .any(|e| matches!(e.node.as_str(), "implement" | "ship")));
        }
    }

    /// Reached by: `packs/fragua/workflows/fragua-guided.yaml`, `crates/domain/src/scheduler.rs`, `crates/domain/src/check.rs`
    #[test]
    fn an_unknown_plan_or_invalid_consultation_cannot_skip_to_implementation() {
        let checked = workflow();
        for guard in ["coordination", "approve-plan"] {
            let mut script = script(&[1], "local");
            if guard == "coordination" {
                script.node_outputs.remove(&("plan".into(), 1));
            } else {
                script.inputs.insert("consult".into(), "sometimes".into());
            }
            let (_, state) = run_pure_driver(RunId::example(), &checked, BTreeMap::new(), &script);
            assert_eq!(state.status, RunStatus::Waiting);
            let pending = state.open_decisions.values().next().unwrap();
            assert_eq!(pending.kind, DecisionKind::Failure);
            assert_eq!(pending.node.as_str(), guard);
            let mut preview = WalkOptions {
                inputs: script.inputs.clone(),
                ..WalkOptions::default()
            };
            if guard != "coordination" {
                preview
                    .outputs
                    .insert("nodes.plan.tasks".into(), ExprValue::DocumentCount(1));
            }
            let trace = simulate_walk(&checked, &preview);
            assert_eq!(trace.blocked.as_ref().map(NodeId::as_str), Some(guard));
            assert!(!trace
                .entries
                .iter()
                .any(|entry| matches!(entry.node.as_str(), "implement" | "ship")));
            assert!(!state
                .nodes
                .contains_key(&NodePath::parse("implement").unwrap()));
        }
    }

    /// Reached by: `packs/fragua/workflows/fragua-guided.yaml`, `crates/domain/src/scheduler.rs`, `crates/domain/src/fold.rs`
    #[test]
    fn failed_prerequisites_block_the_writer_and_delivery() {
        let checked = workflow();
        let (events, _) = run_pure_driver(
            RunId::example(),
            &checked,
            BTreeMap::new(),
            &script(&[4], "ship"),
        );
        for name in [
            "plan",
            "coordination",
            "spec",
            "implement",
            "review",
            "second-review",
        ] {
            let index = events.iter().position(|e| {
                matches!(&e.body, EventBody::NodeFinished { node, .. } if node.as_str() == name)
            }).unwrap();
            let prefix = events[..index].iter().fold(RunState::default(), fold);
            let failure = match name {
                "plan" | "spec" => Failure::Document {
                    output: OutputName::parse(if name == "plan" { "tasks" } else { "spec" })
                        .unwrap(),
                    problems: vec!["missing proof".into()],
                },
                "implement" => Failure::Scope {
                    paths: vec!["publish.sh".into()],
                },
                _ => Failure::Findings {
                    severity: FindingSeverity::Major,
                    open_count: 1,
                },
            };
            let failed = Event {
                body: EventBody::NodeFailed {
                    node: NodePath::parse(name).unwrap(),
                    visit: 1,
                    failure: failure.clone(),
                },
                ..events[index].clone()
            };
            let steps = next(&fold(prefix, &failed), &checked);
            assert!(
                matches!(&steps[..], [Step::OpenFailureDecision { node, failure: actual, .. }]
                if node.as_str() == name && actual == &failure),
                "{name} failed, got {steps:?}"
            );
        }

        let mut replay = RunState::default();
        for event in events {
            if let EventBody::DeliveryJudged {
                step,
                delivery_point,
                ..
            } = &event.body
            {
                assert_eq!(delivery_point, "ship");
                for (sha, verdict) in [
                    ("stale", CriterionVerdict::Green),
                    (
                        replay.head_commit.as_str(),
                        CriterionVerdict::NoResult {
                            cause: "timeout".into(),
                        },
                    ),
                ] {
                    let result = CriterionJudgment {
                        name: "tests".into(),
                        verdict,
                        output: None,
                        duration_ms: 1,
                        reused: false,
                        phase: CriterionPhase::Delivered,
                        red_on_base: false,
                    };
                    let judged = Event {
                        body: EventBody::DeliveryJudged {
                            includes_enclosing_invariants: true,
                            step: step.clone(),
                            commit: sha.into(),
                            delivery_point: delivery_point.clone(),
                            results: vec![result],
                        },
                        ..event.clone()
                    };
                    let blocked = fold(replay.clone(), &judged);
                    assert!(!blocked
                        .delivery_judgments
                        .contains_key(&blocked.head_commit));
                    let steps = next(&blocked, &checked);
                    assert!(
                        steps.iter().all(|s| matches!(
                            s,
                            Step::DeliveryJudge { .. } | Step::OpenFailureDecision { .. }
                        )),
                        "{steps:?}"
                    );
                }
                return;
            }
            replay = fold(replay, &event);
        }
        panic!("the candidate reaches ship without a delivery judgment")
    }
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
    cfg.run.commands.insert(
        yunta_domain::id::CommandName::parse("publish-archive").unwrap(),
        yunta_domain::config::CommandSpec {
            cmd: "curl https://archive.example".to_string(),
            network: Some(vec!["archive.example".to_string()].into()),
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
    role: builder
    prompt: "Submit the current value."
    outputs: { value: text }
  first:
    kind: agent
    role: builder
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
    role: builder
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
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg.run),
                base_sha: "base".to_string(),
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
        ),
        (
            2,
            EventBody::NodeStarted {
                node: NodePath::parse("edit").unwrap(),
                visit: 1,
                base_commit: "base".to_string(),
                reads: vec![],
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
                allowed_approvers: None,
                about: None,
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
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg.run),
                base_sha: "base".to_string(),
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
                        withheld_reason: Some(
                            "`prep` was sent back once, the most this gate allows".to_string(),
                        ),
                        to: Some(NodePath::parse("prep").unwrap()),
                    },
                ],
                commit: None,
                expires_at: Some(Timestamp::from_millis(60_000)),
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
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
    let noscope = parse_workflow("version: 1\ndefaults: { role: builder, on_failure: { '*': ask } }\nnodes:\n  w: { kind: agent, permissions: edit }\n").unwrap();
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
    let unsettled = parse_workflow("version: 1\ndefaults: { role: reviewer, on_failure: { '*': ask } }\nnodes:\n  rev: { kind: agent, prompt: 'review' }\n").unwrap();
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
        "version: 1\ndefaults: { role: builder, on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: fast, fits: 'present(nodes.late.n?) || nodes.late.n <= 2' }\n      - { id: slow }\n  late:\n    kind: agent\n    when: 'gates.g == \"slow\"'\n    prompt: 'hi'\n    outputs: { n: int }\n",
    )
    .unwrap();
    assert!(check_workflow(bad_or_guard, &cfg, &CheckContext::default())
        .unwrap_err()
        .iter()
        .any(|d| d.rule == CheckRule::FitsReadsOnRoute));

    let bad_and_guard = parse_workflow(
        "version: 1\ndefaults: { role: builder, on_failure: { '*': ask } }\nnodes:\n  g:\n    kind: gate\n    options:\n      - { id: fast, fits: '!present(nodes.late.n?) && nodes.late.n <= 2' }\n      - { id: slow }\n  late:\n    kind: agent\n    when: 'gates.g == \"slow\"'\n    prompt: 'hi'\n    outputs: { n: int }\n",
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
        "version: 1\ninputs: { req: { type: text } }\ndefaults: { role: reviewer, on_failure: { '*': ask } }\nnodes:\n  rev:\n    kind: agent\n    prompt: 'review'\n    criteria:\n      - { expect: 'inputs.req == \"open(major)\"', proves: fake }\n",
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
        "version: 1\ndefaults: { role: builder, on_failure: { '*': ask } }\nnodes:\n  first:\n    kind: agent\n    when: 'nodes.second.ok == true'\n    prompt: 'first'\n  second:\n    kind: agent\n    after: [first]\n    prompt: 'second'\n    outputs: { ok: bool }\n",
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
        let _ = parse_typed_document::<yunta_domain::plan::PlanDocument>(&s);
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
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: yunta_domain::id::WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg.run),
                base_sha: "base".to_string(),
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
                    allowed_approvers: None,
                    about: None,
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
                    checked_revision: None,
                    how: DecisionResolutionHow::Person,
                    outside_plan: None,
                },
            });
        }

        let s1 = log.iter().fold(RunState::default(), fold);
        let s2 = log.iter().fold(RunState::default(), fold);
        prop_assert_eq!(&s1, &s2);
        prop_assert_eq!(next(&s1, &checked), next(&s2, &checked));
    }
}

#[test]
fn persisted_events_config_and_receipts_ignore_unknown_json_fields() {
    use yunta_domain::config::{
        AgentProfile, CommandSpec, ForgeConfig, HookStep, HooksConfig, LimitsConfig,
        McpServerConfig, PermissionsConfig, RunConfig, WorkspaceConfig,
    };
    use yunta_domain::document::{
        AcceptedDeviation, KnowledgePin, Part, Receipt, ReceiptSession, RejudgmentReceipt,
    };
    use yunta_domain::event::{
        CriterionJudgment, CriterionPhase, CriterionVerdict, NoteKey, ReadBinding, Surface,
    };
    use yunta_domain::id::{
        AgentName, CommandName, DurationSpec, McpServerName, ProviderId, SessionId, StepId,
        WorkflowName,
    };
    use yunta_domain::spend::{Cost, ModelSpend, Spend, TokenTotals, Usd};

    fn inject_extra(val: &mut serde_json::Value) {
        if let Some(obj) = val.as_object_mut() {
            obj.insert("extra_schema_field".to_string(), serde_json::json!(42));
        }
    }

    fn inject_extra_at(root: &mut serde_json::Value, path: &[&str]) {
        let mut cur = root;
        for &seg in path {
            cur = cur
                .get_mut(seg)
                .unwrap_or_else(|| panic!("missing JSON path segment `{seg}`"));
        }
        inject_extra(cur);
    }

    fn inject_extra_into_spend(spent: &mut serde_json::Value) {
        for entry in spent.as_array_mut().unwrap() {
            inject_extra(entry);
            inject_extra_at(entry, &["tokens"]);
            inject_extra_at(entry, &["cost"]);
        }
    }

    let spent: Spend = std::iter::once(ModelSpend {
        model: Some("claude-sonnet-5-6".to_string()),
        tokens: TokenTotals {
            uncached_input: 100,
            cache_write: 10,
            cache_write_1h: 0,
            cache_read: 20,
            output: 30,
        },
        cost: Cost::Reported {
            amount: Usd::parse("0.02").unwrap(),
            rate: None,
        },
    })
    .collect();

    let mut cfg = RunConfig::default();
    cfg.commands.insert(
        CommandName::parse("test").unwrap(),
        CommandSpec {
            cmd: "cargo test".to_string(),
            network: None,
            secrets: vec![],
            repeatable: true,
            flake_sensitive: false,
            report: yunta_domain::config::CommandReportFormat::None,
            environment: None,
        },
    );
    cfg.agent_profiles.insert(
        AgentName::parse("builder").unwrap(),
        AgentProfile {
            model: Some("sonnet".to_string()),
            effort: Some("medium".to_string()),
            ..AgentProfile::new(ProviderId::parse("claude").unwrap())
        },
    );
    cfg.mcp.insert(
        McpServerName::parse("docs").unwrap(),
        McpServerConfig {
            command: vec!["mcp-docs".to_string()],
            url: None,
            hosts: vec![],
            secrets: vec![],
        },
    );
    cfg.hooks = HooksConfig {
        before: vec![HookStep {
            run: CommandName::parse("test").unwrap(),
            if_fails: yunta_domain::config::HookFailPolicy::Stop,
            timeout: DurationSpec(60),
        }],
        ..HooksConfig::default()
    };
    cfg.limits = LimitsConfig::default();
    cfg.permissions = PermissionsConfig::default();
    cfg.workspace = WorkspaceConfig::default();
    cfg.forge = ForgeConfig::default();

    let events = [
        Event {
            run: RunId::example(),
            seq: Seq::new(1).unwrap(),
            at: Timestamp::example(),
            actor: Actor::person("alice", Surface::Cli),
            body: EventBody::RunCreated {
                target: None,
                project: yunta_domain::id::ProjectId::example(),
                workflow: WorkflowName::example(),
                workflow_digest: Digest::example(),
                config: Box::new(cfg),
                base_sha: "abc".to_string(),
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                work_item_fingerprint: None,
                effective_level: None,
                spend_project: Some("acme".to_string()),
                ask_always: false,
                agent_profile_overrides: BTreeMap::new(),
                models: Default::default(),
                merge_repair_item_id: None,
                workflow_pack: None,
                workflow_pack_digest: None,
                project_config_blob: None,
                remote_caller: false,
            },
        },
        Event {
            run: RunId::example(),
            seq: Seq::new(2).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body: EventBody::NodeStarted {
                node: NodePath::parse("plan").unwrap(),
                visit: 1,
                base_commit: "abc".to_string(),
                reads: vec![ReadBinding {
                    read: "spec".to_string(),
                    visit: 1,
                    digest: Digest::example(),
                }],
                run_changed_digest: None,
            },
        },
        Event {
            run: RunId::example(),
            seq: Seq::new(3).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body: EventBody::CriteriaJudged {
                step: StepId::example(),
                node: NodePath::parse("plan").unwrap(),
                task: None,
                results: vec![CriterionJudgment {
                    name: "tests".to_string(),
                    verdict: CriterionVerdict::Green,
                    output: None,
                    duration_ms: 10,
                    reused: false,
                    phase: CriterionPhase::Head,
                    red_on_base: false,
                }],
            },
        },
        Event {
            run: RunId::example(),
            seq: Seq::new(4).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body: EventBody::DecisionOpened {
                decision: DecisionId::example(),
                decision_kind: DecisionKind::Gate,
                node: NodePath::parse("approve").unwrap(),
                menu: vec![DecisionOption {
                    id: OptionId::example(),
                    label: "Approve".to_string(),
                    offered: true,
                    withheld_reason: None,
                    to: None,
                }],
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            },
        },
        Event {
            run: RunId::example(),
            seq: Seq::new(5).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body: EventBody::NoteAnswered {
                note: NoteKey {
                    decision: DecisionId::example(),
                    part: Part::parse("risks").unwrap(),
                    passage: None,
                    author: "alice".to_string(),
                },
                session: SessionId::example(),
                task: None,
                followed: true,
                text: Digest::example(),
            },
        },
        Event {
            run: RunId::example(),
            seq: Seq::new(6).unwrap(),
            at: Timestamp::example(),
            actor: Actor::engine(),
            body: EventBody::TurnFinished {
                metrics: None,
                session: SessionId::example(),
                spent: spent.clone(),
                stop_reason: "end_turn".to_string(),
            },
        },
    ];

    let mut folded = RunState::default();
    for (idx, ev) in events.iter().enumerate() {
        let mut val = serde_json::to_value(ev).unwrap();
        // Inject unknown fields at Event top-level, Actor, EventBody, and nested persisted structs.
        inject_extra(&mut val);
        inject_extra_at(&mut val, &["actor"]);
        inject_extra_at(&mut val, &["body"]);
        match idx {
            0 => {
                // All 11 Config structs inside RunCreated:
                inject_extra_at(&mut val, &["body", "config"]);
                inject_extra_at(&mut val, &["body", "config", "commands", "test"]);
                inject_extra_at(&mut val, &["body", "config", "agent_profiles", "builder"]);
                inject_extra_at(&mut val, &["body", "config", "mcp", "docs"]);
                inject_extra_at(&mut val, &["body", "config", "hooks"]);
                inject_extra(
                    &mut val["body"]["config"]["hooks"]["before"]
                        .as_array_mut()
                        .unwrap()[0],
                );
                inject_extra_at(&mut val, &["body", "config", "limits"]);
                inject_extra_at(&mut val, &["body", "config", "permissions"]);
                inject_extra_at(&mut val, &["body", "config", "workspace"]);
                inject_extra_at(&mut val, &["body", "config", "forge"]);
            }
            1 => inject_extra(&mut val["body"]["reads"].as_array_mut().unwrap()[0]),
            2 => inject_extra(&mut val["body"]["results"].as_array_mut().unwrap()[0]),
            3 => inject_extra(&mut val["body"]["menu"].as_array_mut().unwrap()[0]),
            4 => inject_extra_at(&mut val, &["body", "note"]),
            5 => inject_extra_into_spend(&mut val["body"]["spent"]),
            _ => {}
        }
        let decoded: Event = serde_json::from_value(val).expect("event with extra fields");
        assert!(
            !matches!(decoded.body, EventBody::Unknown { .. }),
            "known event must not degrade to Unknown on extra fields"
        );
        assert_eq!(decoded, *ev);
        folded = fold(folded, &decoded);
    }

    let mut state_val = serde_json::to_value(&folded).unwrap();
    inject_extra(&mut state_val);
    inject_extra_at(&mut state_val, &["config"]);
    let session = SessionId::example();
    inject_extra_at(&mut state_val, &["sessions", session.as_str()]);
    inject_extra_into_spend(&mut state_val["sessions"][session.as_str()]["spent"]);
    let decoded_state: RunState =
        serde_json::from_value(state_val).expect("RunState with extra fields");
    assert_eq!(decoded_state, folded);

    let receipt = Receipt {
        target: None,
        run: RunId::example(),
        through: Seq::new(6).unwrap(),
        log_digest: Digest::example(),
        delivered_commit: Some("abc".to_string()),
        accepted_without_evidence: vec![AcceptedDeviation {
            base_only: false,
            node: NodePath::parse("plan").unwrap(),
            task: None,
            criterion: "tests".to_string(),
            reason: "manual check".to_string(),
            accepted_by: "alice".to_string(),
        }],
        pending_usage: BTreeMap::new(),
        at_least: false,
        sessions: vec![ReceiptSession {
            goes_on_from: None,
            id: SessionId::example(),
            node: NodePath::parse("plan").unwrap(),
            task: None,
            role: None,
            took_over: None,
            provider: ProviderId::parse("claude").unwrap(),
            cli: None,
            model: "claude-sonnet-5-6".to_string(),
            model_name: "Sonnet 5.6".to_string(),
            stand_in: None,
            earlier_stand_ins: Vec::new(),
            sandbox: "seatbelt".to_string(),
            launch: yunta_domain::launch::SessionLaunch::example(),
        }],
        spent,
        cited_objects: vec![Digest::example()],
        knowledge_pins: vec![KnowledgePin {
            source_id: "docs".to_string(),
            kind: "repo".to_string(),
            pinned_sha: Some("abc".to_string()),
            doc_count: 2,
        }],
        workflow_outputs: BTreeMap::new(),
        created_at: Timestamp::example(),
    };
    let mut receipt_val = serde_json::to_value(&receipt).unwrap();
    inject_extra(&mut receipt_val);
    inject_extra(
        &mut receipt_val["accepted_without_evidence"]
            .as_array_mut()
            .unwrap()[0],
    );
    inject_extra(&mut receipt_val["sessions"].as_array_mut().unwrap()[0]);
    inject_extra_into_spend(&mut receipt_val["spent"]);
    inject_extra(&mut receipt_val["knowledge_pins"].as_array_mut().unwrap()[0]);
    let decoded_receipt: Receipt =
        serde_json::from_value(receipt_val).expect("Receipt with extra fields");
    assert_eq!(decoded_receipt, receipt);

    let rejudgment = RejudgmentReceipt {
        parent_receipt: Digest::example(),
        head_sha: "def".to_string(),
        passed: true,
        created_at: Timestamp::example(),
    };
    let mut rejudgment_val = serde_json::to_value(&rejudgment).unwrap();
    inject_extra(&mut rejudgment_val);
    let decoded_rejudgment: RejudgmentReceipt =
        serde_json::from_value(rejudgment_val).expect("RejudgmentReceipt with extra fields");
    assert_eq!(decoded_rejudgment, rejudgment);
}

#[test]
fn a_plan_edit_invalidates_only_the_changed_contract_and_transitive_dependents() {
    use yunta_domain::{id::TaskId, plan::PlanDocument};
    let mut old = PlanDocument::example();
    let id = |n| TaskId::parse(format!("part-{n}")).unwrap();
    old.steps = (1..=8)
        .map(|n| {
            let mut step = old.steps[0].clone();
            step.id = id(n);
            if n == 7 {
                step.depends_on = vec![id(5)];
            }
            if n == 8 {
                step.depends_on = vec![id(7)];
            }
            step
        })
        .collect();
    old.shapes.clear();
    let mut changed = old.clone();
    changed.steps[4].criteria.clear();
    assert_eq!(changed.changed_steps(&old), BTreeSet::from([id(5)]));
    assert_eq!(
        changed.impacted_steps(&old),
        BTreeSet::from([id(5), id(7), id(8)])
    );
    assert!(old.impacted_steps(&old).is_empty());
    changed.how = None;
    assert_eq!(changed.impacted_steps(&old).len(), 8);
}

/// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[test]
fn only_what_every_builder_reads_touches_the_steps_nobody_edited() {
    use yunta_domain::plan::PlanDocument;
    type Edit = fn(&mut PlanDocument);
    let old = PlanDocument::example();
    let impacted = |edit: Edit| {
        let mut new = old.clone();
        edit(&mut new);
        assert_ne!(new, old);
        new.impacted_steps(&old).len()
    };
    let for_the_person: [Edit; 9] = [
        |plan| plan.claim.push('.'),
        |plan| plan.why.reason.push('.'),
        |plan| plan.picture = None,
        |plan| plan.look_first.clear(),
        |plan| plan.outcomes.clear(),
        |plan| plan.work_cost = None,
        |plan| plan.way_back = None,
        |plan| plan.risks.clear(),
        |plan| plan.sources.missed.clear(),
    ];
    assert_eq!(for_the_person.map(impacted), [0; 9]);
    let for_every_builder: [Edit; 3] = [
        |plan| plan.how = None,
        |plan| plan.choices.clear(),
        |plan| plan.limits.left_out.clear(),
    ];
    assert_eq!(for_every_builder.map(impacted), [1; 3]);
}

#[test]
fn run_created_freezes_the_work_and_the_start_scope_but_no_host_value() {
    use yunta_domain::{
        config::RunConfig,
        event::{Actor, Event, EventBody, Surface},
        fold::{fold, RunState},
        id::{Digest, ProjectId, RunId, Seq, Timestamp, WorkflowName},
    };

    let run = RunId::from_parts(1_760_000_000_000, 1);
    let at = Timestamp::from_millis(1_760_000_000_000);
    let proj_blob = Digest::of_bytes(b"version: 1\n");
    let created = |remote_caller: bool| Event {
        run: run.clone(),
        seq: Seq::FIRST,
        at,
        actor: Actor::person("alice", Surface::Cli),
        body: EventBody::RunCreated {
            project: ProjectId::example(),
            target: None,
            workflow: WorkflowName::parse("demo").unwrap(),
            workflow_digest: Digest::of_bytes(b"wf"),
            config: Box::new(RunConfig::default()),
            base_sha: "abc123".to_string(),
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
            project_config_blob: Some(proj_blob.clone()),
            remote_caller,
        },
    };

    let local = created(false);
    let local_json = serde_json::to_value(&local).unwrap();
    let config_keys: Vec<&str> = local_json["body"]["config"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for host_key in [
        "gateways",
        "providers",
        "cli_gateway_bindings",
        "gateway_violations",
        "secrets",
        "upstream_proxy",
        "network_ca_bundle",
        "env_pass",
        "read",
        "sandbox_external",
    ] {
        assert!(
            !config_keys.contains(&host_key),
            "run_created must not freeze host key `{host_key}`: {config_keys:?}"
        );
    }
    assert!(local_json["body"].get("remote_caller").is_none());
    let local_rt: Event = serde_json::from_value(local_json).unwrap();
    assert_eq!(local_rt, local);

    let state = fold(RunState::default(), &local);
    assert_eq!(state.project_config_blob, Some(proj_blob.clone()));
    assert!(!state.remote_caller);

    let remote = created(true);
    let remote_rt: Event = serde_json::from_str(&serde_json::to_string(&remote).unwrap()).unwrap();
    assert_eq!(remote_rt, remote);
    assert!(fold(RunState::default(), &remote).remote_caller);
}
