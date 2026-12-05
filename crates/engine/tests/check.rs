//! `yunta check`: everything a workflow and its config can be refused
//! for before a run exists.
//!
//! Each case builds the smallest workflow that breaks one rule and
//! asserts the error that names it — a cycle, an undefined runner, a
//! gate with no forge, an artifact nobody produces, a template variable
//! nothing binds — so a refusal a person reads is tied to the shape that
//! earns it.

use std::collections::BTreeMap;

use yunta_core::caution::Caution;
use yunta_core::check::AdapterFacts;
use yunta_core::check::{CheckError, Composition, Unanswerable, UntakenRoute};
use yunta_core::workflow::{reads::ReadSite, Place};
use yunta_core::{
    ArtifactSpec, ConfigLayer, JoinPolicy, Node, NodeKind, OnFailure, PromptSource,
    RunnerCandidate, Workflow,
};
use yunta_engine::{check as check_against, check_warnings as warnings_against};

#[path = "check/confinement.rs"]
mod confinement;

#[path = "check/denied_command.rs"]
mod denied_command;

#[path = "check/unkept.rs"]
mod unkept;

/// The rules under test here are about the workflow, not about which
/// adapter would run it: these check against a binary that builds none,
/// so a capability nothing declares is a capability nothing can refuse.
fn check(workflow: &yunta_core::Workflow, config: &yunta_core::ConfigLayer) -> Vec<CheckError> {
    check_against(workflow, config, &|_| None)
}

/// The warnings of [`check`]'s binary: the same adapter-free view.
fn check_warnings(
    workflow: &yunta_core::Workflow,
    config: &yunta_core::ConfigLayer,
) -> Vec<Caution> {
    warnings_against(workflow, config, &|_| None)
}

fn bash(id: &str, run: &str, depends_on: &[&str]) -> Node {
    Node {
        id: id.into(),
        kind: NodeKind::Bash { run: run.into() },
        depends_on: depends_on.iter().map(|&d| d.into()).collect(),
        scope: yunta_core::NodeScope::Unscoped,
        runner: None,
        artifacts: None,
        hooks: None,
        on_failure: None,
        on_interrupt: None,
        description: None,
        permissions: None,
        network: None,
        context: Vec::new(),
        invariant: false,
        optional: false,
        skills: Vec::new(),
        runners: Vec::new(),
        agent: None,
        effort: None,
        ask: None,
        cli_config: None,
    }
}

fn prompt(id: &str, runner: &str, depends_on: &[&str]) -> Node {
    Node {
        effort: None,
        id: id.into(),
        kind: NodeKind::Prompt {
            prompt: PromptSource::Inline("do the thing".to_string()),
        },
        depends_on: depends_on.iter().map(|&d| d.into()).collect(),
        scope: yunta_core::NodeScope::Unscoped,
        runner: Some(runner.into()),
        artifacts: None,
        hooks: None,
        on_failure: None,
        on_interrupt: None,
        description: None,
        permissions: None,
        network: None,
        context: Vec::new(),
        invariant: false,
        optional: false,
        skills: Vec::new(),
        runners: Vec::new(),
        agent: None,
        ask: None,
        cli_config: None,
    }
}

fn bash_with_scope(id: &str, run: &str, scope: &[&str]) -> Node {
    let mut node = bash(id, run, &[]);
    node.scope = scope.iter().map(|s| (*s).into()).collect();
    node
}

fn parallel(id: &str, join: JoinPolicy, nodes: Vec<Node>) -> Node {
    Node {
        effort: None,
        id: id.into(),
        kind: NodeKind::Parallel {
            join,
            coordination: yunta_core::Coordination::Independent,
            nodes,
        },
        depends_on: Vec::new(),
        scope: yunta_core::NodeScope::Unscoped,
        runner: None,
        artifacts: None,
        hooks: None,
        on_failure: None,
        on_interrupt: None,
        description: None,
        permissions: None,
        network: None,
        context: Vec::new(),
        invariant: false,
        optional: false,
        skills: Vec::new(),
        runners: Vec::new(),
        agent: None,
        ask: None,
        cli_config: None,
    }
}

fn gate(id: &str, depends_on: &[&str]) -> Node {
    Node {
        effort: None,
        id: id.into(),
        kind: NodeKind::Gate {
            assignee: "reviewer".to_string(),
            message: None,
            options: Vec::new(),
            on: Default::default(),
            shows: Vec::new(),
            external: Some(yunta_core::ExternalGate {
                kind: yunta_core::ForgeKind::PullRequest,
                artifacts: Vec::new(),
                branch: format!("review/{id}"),
            }),
        },
        depends_on: depends_on.iter().map(|&d| d.into()).collect(),
        scope: yunta_core::NodeScope::Unscoped,
        runner: None,
        artifacts: None,
        hooks: None,
        on_failure: None,
        on_interrupt: None,
        description: None,
        permissions: None,
        network: None,
        context: Vec::new(),
        invariant: false,
        optional: false,
        skills: Vec::new(),
        runners: Vec::new(),
        agent: None,
        ask: None,
        cli_config: None,
    }
}

fn config_with_forge() -> ConfigLayer {
    ConfigLayer {
        forge: Some(yunta_core::ForgeConfig {
            github: Some(yunta_core::GitHubForgeConfig {
                repo: "acme/demo".parse().unwrap(),
                token_env: "GITHUB_TOKEN".to_string(),
                remote: None,
            }),
        }),
        ..Default::default()
    }
}

fn workflow(nodes: Vec<Node>) -> Workflow {
    Workflow {
        name: "fixture".into(),
        modes: None,
        description: None,
        inputs: Default::default(),
        node_defaults: None,
        nodes,
        yunta_schema: None,
        on_finish: Vec::new(),
    }
}

fn workflow_with_inputs(
    nodes: Vec<Node>,
    inputs: std::collections::BTreeMap<yunta_core::InputName, yunta_core::InputSpec>,
) -> Workflow {
    Workflow {
        name: "fixture".into(),
        modes: None,
        description: None,
        inputs,
        node_defaults: None,
        nodes,
        yunta_schema: None,
        on_finish: Vec::new(),
    }
}

fn input_spec(yaml: &str) -> yunta_core::InputSpec {
    yunta_core::yaml::parse(yaml).unwrap()
}

fn config_with_runner(runner: &str, candidates: usize) -> ConfigLayer {
    let list = (0..candidates)
        .map(|_| RunnerCandidate {
            adapter: "mock".into(),
            model: Some("mock-model".into()),
            agent: None,
            effort: None,
        })
        .collect();
    ConfigLayer {
        runners: Some(BTreeMap::from([(runner.into(), list)])),
        ..Default::default()
    }
}

#[test]
fn a_well_formed_workflow_has_no_errors() {
    let wf = workflow(vec![
        prompt("plan", "planner", &[]),
        bash("lint", "cargo clippy", &["plan"]),
    ]);
    let errors = check(&wf, &config_with_runner("planner", 1));
    assert_eq!(errors, Vec::new());
}

#[test]
fn depends_on_cycle_is_reported() {
    let wf = workflow(vec![bash("a", "true", &["b"]), bash("b", "true", &["a"])]);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, CheckError::DependsOnCycle { .. })),
        "expected a DependsOnCycle error, got {errors:?}"
    );
}

#[test]
fn on_failure_goto_never_counts_as_a_depends_on_cycle() {
    // lint depends_on implement; on failure it reroutes to fix-lint,
    // which itself depends_on lint. That is a cycle if goto edges were
    // folded into depends_on — but reroute edges are a
    // separate set that never relaxes depends_on's acyclicity, so this
    // must check clean.
    let mut lint = bash("lint", "cargo clippy", &["implement"]);
    lint.on_failure = Some(OnFailure {
        goto: "fix-lint".into(),
        max_reroutes: 2,
    });
    let fix_lint = prompt("fix-lint", "mechanical", &["lint"]);
    let implement = prompt("implement", "executor", &[]);

    let mut config = config_with_runner("executor", 1);
    config
        .runners
        .as_mut()
        .unwrap()
        .insert("mechanical".into(), vec![]);
    // give mechanical a real candidate too, so this test isolates the
    // cycle question rather than tripping the runner checks.
    config.runners.as_mut().unwrap().insert(
        "mechanical".into(),
        vec![RunnerCandidate {
            adapter: "mock".into(),
            model: Some("mock-model".into()),
            agent: None,
            effort: None,
        }],
    );

    let errors = check(&workflow(vec![implement, lint, fix_lint]), &config);
    assert_eq!(errors, Vec::new());
}

#[test]
fn runner_not_declared_in_config_is_reported() {
    let wf = workflow(vec![prompt("plan", "planner", &[])]);
    let errors = check(&wf, &ConfigLayer::default());
    assert_eq!(
        errors,
        vec![CheckError::UnknownRunner {
            node: "plan".into(),
            runner: "planner".into(),
            near: None,
        }]
    );
}

#[test]
fn runner_declared_with_zero_candidates_is_reported() {
    let wf = workflow(vec![prompt("plan", "planner", &[])]);
    let errors = check(&wf, &config_with_runner("planner", 0));
    assert_eq!(
        errors,
        vec![CheckError::RunnerHasNoCandidates {
            node: "plan".into(),
            runner: "planner".into(),
        }]
    );
}

#[test]
fn external_gate_without_forge_configured_is_rejected() {
    let wf = workflow(vec![gate("approve", &[])]);
    let errors = check(&wf, &ConfigLayer::default());
    assert_eq!(
        errors,
        vec![CheckError::ExternalGateWithoutForge {
            node: "approve".into(),
        }]
    );
}

#[test]
fn external_gate_with_forge_configured_is_accepted() {
    let wf = workflow(vec![gate("approve", &[])]);
    let errors = check(&wf, &config_with_forge());
    assert!(
        !errors
            .iter()
            .any(|e| matches!(e, CheckError::ExternalGateWithoutForge { .. })),
        "got: {errors:?}"
    );
}

fn internal_gate(id: &str, options: &[&str], on: &[(&str, &str)]) -> Node {
    let mut node = gate(id, &[]);
    let NodeKind::Gate {
        options: node_options,
        on: node_on,
        external,
        ..
    } = &mut node.kind
    else {
        unreachable!()
    };
    *external = None;
    *node_options = options.iter().map(|o| (*o).into()).collect();
    *node_on = on
        .iter()
        .map(|(option, target)| ((*option).into(), (*target).into()))
        .collect();
    node
}

#[test]
fn an_internal_gate_never_requires_a_forge() {
    let wf = workflow(vec![internal_gate("approve", &["proceed"], &[])]);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        !errors
            .iter()
            .any(|e| matches!(e, CheckError::ExternalGateWithoutForge { .. })),
        "got: {errors:?}"
    );
}

#[test]
fn a_gate_on_mapping_an_undeclared_option_is_reported() {
    let wf = workflow(vec![
        bash("plan", "true", &[]),
        internal_gate("approve", &["proceed"], &[("revise", "plan")]),
    ]);
    let errors = check(&wf, &ConfigLayer::default());
    assert_eq!(
        errors,
        vec![CheckError::GateRouteNeverTaken {
            node: "approve".into(),
            route: UntakenRoute::Undeclared("revise".into()),
        }]
    );
}

#[test]
fn a_gate_that_routes_abort_somewhere_is_reported() {
    let wf = workflow(vec![
        bash("plan", "true", &[]),
        internal_gate("approve", &["proceed", "abort"], &[("abort", "plan")]),
    ]);
    let errors = check(&wf, &ConfigLayer::default());
    assert_eq!(
        errors,
        vec![CheckError::GateRouteNeverTaken {
            node: "approve".into(),
            route: UntakenRoute::Abort,
        }]
    );
}

#[test]
fn a_gate_that_declares_abort_without_a_route_is_accepted() {
    let wf = workflow(vec![
        bash("plan", "true", &[]),
        internal_gate("approve", &["proceed", "abort"], &[]),
    ]);
    assert_eq!(check(&wf, &ConfigLayer::default()), vec![]);
}

/// A node that asks ends when it asks: whatever depended on the answers
/// belongs to a node that follows it and mounts them as context.
#[test]
fn a_node_that_asks_questions_declares_nothing_else() {
    let mut node = prompt("grill", "planner", &[]);
    node.artifacts = Some(yunta_core::Artifacts {
        produces: vec![
            ArtifactSpec::Interpreted(yunta_core::ArtifactKind::Questions),
            ArtifactSpec::Opaque("brief.md".to_string()),
        ],
    });
    let errors = check(&workflow(vec![node]), &config_with_runner("planner", 1));
    assert_eq!(
        errors,
        vec![CheckError::QuestionsAlongsideOtherArtifacts {
            node: "grill".into(),
            others: vec![ArtifactSpec::Opaque("brief.md".to_string())],
        }]
    );
}

#[test]
fn a_node_cannot_owe_the_answers_the_engine_writes() {
    // The answers arrive when a person replies, so a node that declared
    // them would end owing a document nobody can hand it.
    let mut node = bash("a", "true", &[]);
    node.artifacts = Some(yunta_core::Artifacts {
        produces: vec![yunta_core::ArtifactSpec::Interpreted(
            yunta_core::ArtifactKind::Answers,
        )],
    });
    let errors = check(&workflow(vec![node]), &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::AnswersDeclaredAsProduced { node } if node.as_str() == "a"
        )),
        "`answers` is not a node's to produce, got {errors:?}"
    );
}

#[test]
fn answers_are_read_from_the_node_that_asks() {
    // A node that never produced a `questions` document has no answers,
    // so a source that reads them resolves to nothing — said here rather
    // than at run time.
    let asking = r#"
name: answers-source
nodes:
  - id: grill
    kind: prompt
    runner: planner
    prompt: "ask"
    artifacts: { produces: [questions] }
  - id: build
    kind: bash
    depends_on: [grill]
    run: "true"
  - id: use
    kind: bash
    depends_on: [build]
    run: "true"
    context:
      - artifact: { node: build, kind: answers }
"#;
    let wf: Workflow = yunta_core::yaml::parse(asking).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::AnswersFromNodeThatNeverAsks { node, .. } if node.as_str() == "build"
        )),
        "`build` asks nothing, so it leaves no answers: {errors:?}"
    );

    // The same source aimed at the node that does ask is fine.
    let wf: Workflow = yunta_core::yaml::parse(
        &asking.replace("node: build, kind: answers", "node: grill, kind: answers"),
    )
    .unwrap();
    assert!(
        !check(&wf, &ConfigLayer::default())
            .iter()
            .any(|e| matches!(e, CheckError::AnswersFromNodeThatNeverAsks { .. })),
        "`grill` asks, so its answers are there to read"
    );
}

/// Only a `prompt` node holds the session that hands questions over and
/// the close that waits on them.
#[test]
fn only_a_prompt_node_asks() {
    let mut node = bash("ask", "echo hi", &[]);
    node.artifacts = Some(yunta_core::Artifacts {
        produces: vec![ArtifactSpec::Interpreted(
            yunta_core::ArtifactKind::Questions,
        )],
    });
    let errors = check(&workflow(vec![node]), &ConfigLayer::default());
    assert_eq!(
        errors,
        vec![CheckError::QuestionsOnKind {
            node: "ask".into(),
            kind: "bash",
        }]
    );
}

/// The scheduler asks one top-level node at a time, so a group's child
/// would wait forever.
#[test]
fn a_node_that_asks_is_refused_inside_a_parallel_group() {
    let mut child = prompt("grill", "planner", &[]);
    child.artifacts = Some(yunta_core::Artifacts {
        produces: vec![ArtifactSpec::Interpreted(
            yunta_core::ArtifactKind::Questions,
        )],
    });
    let wf = workflow(vec![parallel("group", JoinPolicy::All, vec![child])]);
    let errors = check(&wf, &config_with_runner("planner", 1));
    assert_eq!(
        errors,
        vec![CheckError::QuestionsInsideParallel {
            node: "grill".into(),
            group: "group".into(),
        }]
    );
}

#[test]
fn a_gate_cannot_be_a_parallel_child() {
    let wf = workflow(vec![parallel(
        "group",
        JoinPolicy::All,
        vec![gate("approve", &[])],
    )]);
    let errors = check(&wf, &config_with_forge());
    assert_eq!(
        errors,
        vec![CheckError::GateInsideParallel {
            node: "approve".into(),
            group: "group".into(),
        }]
    );
}

#[test]
fn two_children_with_disjoint_declared_scope_has_no_error_or_warning() {
    let wf = workflow(vec![parallel(
        "group",
        JoinPolicy::All,
        vec![
            bash_with_scope("a", "true", &["src/a.rs"]),
            bash_with_scope("b", "true", &["src/b.rs"]),
        ],
    )]);
    assert_eq!(check(&wf, &ConfigLayer::default()), Vec::new());
    assert_eq!(check_warnings(&wf, &ConfigLayer::default()), Vec::new());
}

#[test]
fn two_children_without_declared_scope_produce_a_warning_not_an_error() {
    let wf = workflow(vec![parallel(
        "group",
        JoinPolicy::All,
        vec![bash("a", "true", &[]), bash("b", "true", &[])],
    )]);
    assert_eq!(check(&wf, &ConfigLayer::default()), Vec::new());
    let warnings = check_warnings(&wf, &ConfigLayer::default());
    assert!(
        warnings.iter().any(|w| matches!(
            w,
            Caution::UndeclaredParallelScope { group } if group.as_str() == "group"
        )),
        "expected an UndeclaredParallelScope warning, got {warnings:?}"
    );
}

#[test]
fn a_single_child_group_never_warns_about_collision() {
    let wf = workflow(vec![parallel(
        "group",
        JoinPolicy::Any,
        vec![bash("a", "true", &[])],
    )]);
    assert_eq!(check(&wf, &ConfigLayer::default()), Vec::new());
    assert_eq!(check_warnings(&wf, &ConfigLayer::default()), Vec::new());
}

fn config_with_denied(patterns: &[&str]) -> ConfigLayer {
    ConfigLayer {
        permissions: Some(yunta_core::PermissionsConfig {
            commands: Some(yunta_core::CommandPermissions {
                deny: patterns.iter().map(|s| s.to_string()).collect(),
                allow: vec![],
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn a_hook_command_matching_a_denied_pattern_is_a_check_error() {
    let mut node = bash("build", "cargo build", &[]);
    node.hooks = Some(yunta_core::Hooks {
        before: vec![yunta_core::HookStep {
            run: "sudo sysctl -w net.core.x=1".into(),
            timeout_seconds: None,
            on_failure: Default::default(),
        }],
        after: vec![],
    });
    let errors = check(&workflow(vec![node]), &config_with_denied(&["sudo *"]));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CommandDenied { node, .. } if node.as_str() == "build"
        )),
        "expected a CommandDenied error, got {errors:?}"
    );
}

#[test]
fn a_denied_command_inside_a_parallel_child_is_found_by_the_static_scan() {
    let wf = workflow(vec![parallel(
        "group",
        JoinPolicy::All,
        vec![bash("child", "sudo true", &[])],
    )]);
    let errors = check(&wf, &config_with_denied(&["sudo *"]));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CommandDenied { node, .. } if node.as_str() == "child"
        )),
        "expected the scan to recurse into the group, got {errors:?}"
    );
}

#[test]
fn a_command_built_from_a_template_is_not_a_static_error() {
    // The static scan sees the literal YAML text; `{{run.worktree}}` only
    // becomes a real path at runtime — which is exactly where the second
    // enforcement moment (runtime command validation) catches it.
    let wf = workflow(vec![bash("templated", "ls {{run.worktree}}", &[])]);
    let errors = check(&wf, &config_with_denied(&["sudo *"]));
    assert_eq!(errors, Vec::new());
}

#[test]
fn a_read_only_parallel_child_does_not_count_toward_the_write_collision_warning() {
    // The real condition is "two or more children WITH WRITE
    // permissions" — now that `permissions: read-only` exists, a
    // read-only child is out of the collision count by declaration.
    let mut reader = bash("reader", "cat notes.md", &[]);
    reader.permissions = Some(yunta_core::NodePermissions::ReadOnly);
    let writer = bash("writer", "touch out.txt", &[]);

    let wf = workflow(vec![parallel(
        "group",
        JoinPolicy::All,
        vec![reader, writer],
    )]);
    let warnings = check_warnings(&wf, &ConfigLayer::default());
    assert!(
        warnings.is_empty(),
        "one writer alone cannot collide: {warnings:?}"
    );
}

// --- context: -----------------------------------------------------------------

#[test]
fn context_on_a_bash_node_is_a_check_error() {
    let mut node = bash("build", "true", &[]);
    node.context = vec![yunta_core::ContextSpec::Command {
        command: "git log".to_string(),
    }];
    let wf = workflow(vec![node]);
    let errors = check(&wf, &ConfigLayer::default());
    match &errors[..] {
        [CheckError::ContextOnUnsupportedNode { node }] => assert_eq!(node.as_str(), "build"),
        other => panic!("expected one ContextOnUnsupportedNode error, got {other:?}"),
    }
}

#[test]
fn context_on_a_prompt_node_is_never_an_error() {
    let mut node = prompt("plan", "planner", &[]);
    node.context = vec![yunta_core::ContextSpec::Tasks {
        tasks: yunta_core::TasksParams::default(),
    }];
    let wf = workflow(vec![node]);
    let errors = check(
        &wf,
        &ConfigLayer {
            runners: Some(BTreeMap::from([(
                "planner".into(),
                vec![RunnerCandidate {
                    adapter: "mock".into(),
                    model: Some("mock-model".into()),
                    agent: None,
                    effort: None,
                }],
            )])),
            ..Default::default()
        },
    );
    assert_eq!(errors, Vec::new());
}

#[test]
fn a_context_artifact_reference_creates_an_implicit_dependency_cycle_check() {
    // Two nodes that reference each other's artifact purely through
    // `context:` — no explicit `depends_on` at all — must still be
    // caught as a cycle: the implicit edge is exactly as real as a
    // declared one.
    let mut a = prompt("a", "planner", &[]);
    a.context = vec![yunta_core::ContextSpec::Artifact {
        artifact: yunta_core::ArtifactContextRef {
            node: Some("b".into()),
            id: yunta_core::ArtifactRefId::Name {
                name: "b.md".into(),
            },
        },
    }];
    let mut b = prompt("b", "planner", &[]);
    b.context = vec![yunta_core::ContextSpec::Artifact {
        artifact: yunta_core::ArtifactContextRef {
            node: Some("a".into()),
            id: yunta_core::ArtifactRefId::Name {
                name: "a.md".into(),
            },
        },
    }];
    let wf = workflow(vec![a, b]);
    let errors = check(
        &wf,
        &ConfigLayer {
            runners: Some(BTreeMap::from([(
                "planner".into(),
                vec![RunnerCandidate {
                    adapter: "mock".into(),
                    model: Some("mock-model".into()),
                    agent: None,
                    effort: None,
                }],
            )])),
            ..Default::default()
        },
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, CheckError::DependsOnCycle { .. })),
        "a cycle formed purely through context-artifact references must be caught: {errors:?}"
    );
}

// --- inputs: --------------------------------------------------------------

#[test]
fn an_enum_input_with_no_values_is_a_check_error() {
    let inputs = std::collections::BTreeMap::from([(
        "severity".into(),
        input_spec("type: enum\nvalues: []\ndefault: x\n"),
    )]);
    let wf = workflow_with_inputs(vec![bash("plan", "true", &[])], inputs);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(errors
        .iter()
        .any(|e| matches!(e, CheckError::InputEmptyEnumValues { name } if name == "severity")));
}

#[test]
fn a_number_input_with_min_above_max_is_a_check_error() {
    let inputs = std::collections::BTreeMap::from([(
        "n".into(),
        input_spec("type: number\nmin: 10\nmax: 1\ndefault: 5\n"),
    )]);
    let wf = workflow_with_inputs(vec![bash("plan", "true", &[])], inputs);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(errors
        .iter()
        .any(|e| matches!(e, CheckError::InputMinExceedsMax { name, .. } if name == "n")));
}

#[test]
fn a_workflow_whose_request_is_two_inputs_is_a_check_error() {
    let inputs = std::collections::BTreeMap::from([
        ("idea".into(), input_spec("type: string\nrequest: true\n")),
        ("issue".into(), input_spec("type: string\nrequest: true\n")),
    ]);
    let wf = workflow_with_inputs(vec![bash("plan", "true", &[])], inputs);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::MoreThanOneRequest { names } if names.len() == 2
        )),
        "{errors:?}"
    );
    let one = std::collections::BTreeMap::from([(
        "idea".into(),
        input_spec("type: string\nrequest: true\n"),
    )]);
    let wf = workflow_with_inputs(vec![bash("plan", "true", &[])], one);
    assert!(!check(&wf, &ConfigLayer::default())
        .iter()
        .any(|e| matches!(e, CheckError::MoreThanOneRequest { .. })));
    let unsaid = std::collections::BTreeMap::from([
        ("idea".into(), input_spec("type: string\n")),
        ("issue".into(), input_spec("type: string\n")),
    ]);
    let wf = workflow_with_inputs(vec![bash("plan", "true", &[])], unsaid);
    assert!(
        !check(&wf, &ConfigLayer::default())
            .iter()
            .any(|e| matches!(e, CheckError::MoreThanOneRequest { .. })),
        "two inputs that say nothing of the request are not two requests"
    );
}

#[test]
fn a_string_input_with_an_invalid_regex_pattern_is_a_check_error() {
    let inputs = std::collections::BTreeMap::from([(
        "branch".into(),
        input_spec("type: string\npattern: \"[\"\ndefault: main\n"),
    )]);
    let wf = workflow_with_inputs(vec![bash("plan", "true", &[])], inputs);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(errors
        .iter()
        .any(|e| matches!(e, CheckError::InputInvalidPattern { name, .. } if name == "branch")));
}

#[test]
fn a_template_referencing_an_undeclared_input_is_a_check_error() {
    let mut node = bash("plan", "echo {{inputs.idea}}", &[]);
    node.hooks = None;
    let wf = workflow_with_inputs(vec![node], std::collections::BTreeMap::new());
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(
            |e| matches!(e, CheckError::UndeclaredInput { node, name } if node.as_str() == "plan" && name == "idea")
        ),
        "{errors:?}"
    );
}

#[test]
fn a_template_referencing_a_declared_input_passes_check() {
    let inputs = std::collections::BTreeMap::from([(
        "idea".into(),
        input_spec("type: string\nrequired: true\n"),
    )]);
    let node = bash("plan", "echo {{inputs.idea}}", &[]);
    let wf = workflow_with_inputs(vec![node], inputs);
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        !errors
            .iter()
            .any(|e| matches!(e, CheckError::UndeclaredInput { .. })),
        "{errors:?}"
    );
}

#[test]
fn an_undeclared_input_reference_inside_a_files_context_pattern_is_caught() {
    let mut node = prompt("plan", "planner", &[]);
    node.context = vec![yunta_core::ContextSpec::Files {
        files: vec![yunta_core::ContextFile::required("{{inputs.changelog}}")],
    }];
    let wf = workflow_with_inputs(vec![node], std::collections::BTreeMap::new());
    let errors = check(&wf, &ConfigLayer::default());
    assert!(errors
        .iter()
        .any(|e| matches!(e, CheckError::UndeclaredInput { name, .. } if name == "changelog")));
}

// --- top-level fan-out write collision ---------------------------------------

fn config_with_fanout(max_parallel_nodes: u32) -> ConfigLayer {
    yunta_core::yaml::parse(&format!(
        "defaults:\n  max_parallel_nodes: {max_parallel_nodes}\n"
    ))
    .unwrap()
}

fn scoped(id: &str, scope: &[&str], depends_on: &[&str]) -> Node {
    let mut node = bash(id, "true", depends_on);
    node.scope = scope.iter().map(|s| (*s).into()).collect();
    node
}

#[test]
fn independent_nodes_with_overlapping_scope_error_under_parallel_fanout() {
    let wf = workflow(vec![
        scoped("a", &["src/shared.rs"], &[]),
        scoped("b", &["src/shared.rs"], &[]),
    ]);
    let errors = check(&wf, &config_with_fanout(2));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::OverlappingFanOutScope { a, b, .. }
                if a.as_str() == "a" && b.as_str() == "b"
        )),
        "the error must cite both nodes: {errors:?}"
    );
}

#[test]
fn sequential_execution_makes_the_same_overlap_legitimate() {
    let wf = workflow(vec![
        scoped("a", &["src/shared.rs"], &[]),
        scoped("b", &["src/shared.rs"], &[]),
    ]);
    assert_eq!(
        check(&wf, &config_with_fanout(1)),
        Vec::new(),
        "with max_parallel_nodes 1, successive writes to one worktree are legitimate"
    );
}

#[test]
fn a_depends_on_chain_is_never_a_fanout_collision() {
    let wf = workflow(vec![
        scoped("a", &["src/shared.rs"], &[]),
        scoped("b", &["src/shared.rs"], &["a"]),
        scoped("c", &["src/shared.rs"], &["b"]),
    ]);
    assert_eq!(
        check(&wf, &config_with_fanout(4)),
        Vec::new(),
        "a dependency path orders the writes — transitively too"
    );
}

#[test]
fn scopeless_independent_writers_warn_once_per_component() {
    let wf = workflow(vec![
        bash("a", "true", &[]),
        bash("b", "true", &[]),
        bash("c", "true", &[]),
    ]);
    assert_eq!(check(&wf, &config_with_fanout(2)), Vec::new());
    let warnings = check_warnings(&wf, &config_with_fanout(2));
    assert_eq!(
        warnings.len(),
        1,
        "one warning per connected component, never per pair: {warnings:?}"
    );
    assert_eq!(
        warnings[0],
        Caution::UndeclaredFanOutScope {
            nodes: vec!["a".into(), "b".into(), "c".into()]
        }
    );

    // Sequential execution: nothing to warn about.
    assert_eq!(check_warnings(&wf, &config_with_fanout(1)), Vec::new());
}

// --- yunta_schema ------------------------------------------------------------

#[test]
fn a_yunta_schema_range_covering_this_binary_passes_and_one_outside_fails() {
    let mut wf = workflow(vec![bash("a", "true", &[])]);
    wf.yunta_schema = Some(">=1 <2".into());
    assert_eq!(check(&wf, &ConfigLayer::default()), Vec::new());

    wf.yunta_schema = Some(">=2".into());
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(
            |e| matches!(e, CheckError::YuntaSchemaOutside { range, .. } if range.as_str() == ">=2")
        ),
        "an out-of-range requirement must fail check: {errors:?}"
    );
}

/// A range nobody can read never reaches `check`: it is refused where
/// the workflow is read, naming the comparator that stopped it.
#[test]
fn a_yunta_schema_range_that_does_not_parse_is_refused_at_read() {
    let error = "not-a-range"
        .parse::<yunta_core::SchemaRange>()
        .expect_err("a range with no version number should not parse");
    assert_eq!(
        error,
        yunta_core::SchemaRangeError::NoVersion {
            comparator: "not-a-range".to_string()
        }
    );
}

// --- distill paths must be declared artifacts ---------------------------------

#[test]
fn a_distill_path_no_node_declares_producing_fails_check() {
    let yaml = r#"
name: distiller
nodes:
  - id: plan
    kind: bash
    run: "true"
    artifacts:
      produces: [plan.md]
on_finish:
  - distill: [{ node: plan, name: plan.md }, { node: plan, name: ghost.md }]
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    let refused = errors.iter().find_map(|e| match e {
        CheckError::DistillUnknownArtifact { artifact } => Some(artifact),
        _ => None,
    });
    assert!(
        refused.is_some_and(|artifact| {
            artifact.node.as_str() == "plan"
                && artifact.id
                    == yunta_core::ArtifactRefId::Name {
                        name: "ghost.md".into(),
                    }
        }),
        "got: {errors:?}"
    );

    let yaml_ok = yaml.replace(", { node: plan, name: ghost.md }", "");
    let wf: Workflow = yunta_core::yaml::parse(&yaml_ok).unwrap();
    assert_eq!(check(&wf, &ConfigLayer::default()), Vec::new());
}

// --- fan-out declaration rules -------------------------------------------------

#[test]
fn a_node_with_both_runner_and_runners_is_refused() {
    let yaml = r#"
name: conflicted
nodes:
  - id: review
    kind: prompt
    runner: reviewer
    runners: [reviewer, reviewer-alt]
    prompt: "Audit."
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::BothRunnerAndRunners { node } if node.as_str() == "review"
        )),
        "got: {errors:?}"
    );
}

#[test]
fn a_reroute_targeting_a_fanout_node_is_refused() {
    let yaml = r#"
name: ambiguous
nodes:
  - id: lint
    kind: bash
    run: "true"
    on_failure: { goto: review, max_reroutes: 1 }
  - id: review
    kind: prompt
    runners: [reviewer, reviewer-alt]
    prompt: "Audit."
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::FanOutTarget { target, .. } if target.as_str() == "review"
        )),
        "got: {errors:?}"
    );
}

// --- `kind: workflow` static rules ----------------------------------------------

#[test]
fn runner_bindings_on_a_workflow_node_are_refused() {
    let yaml = r#"
name: composed
nodes:
  - id: qa
    kind: workflow
    use: qa-review
    runner: executor
  - id: qa-fanout
    kind: workflow
    use: qa-review
    runners: [reviewer, reviewer-alt]
  - id: qa-agent
    kind: workflow
    use: qa-review
    agent: benito
  - id: qa-effort
    kind: workflow
    use: qa-review
    effort: high
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    for (node, field) in [
        ("qa", "runner"),
        ("qa-fanout", "runners"),
        ("qa-agent", "agent"),
        ("qa-effort", "effort"),
    ] {
        assert!(
            errors.iter().any(|e| matches!(
                e,
                CheckError::WorkflowNodeRunnerBinding { node: n, field: f }
                    if n.as_str() == node && *f == field
            )),
            "expected a `{field}` refusal on `{node}`, got: {errors:?}"
        );
    }
}

#[test]
fn tree_sharing_children_of_a_parallel_group_must_declare_scope() {
    let yaml = r#"
name: composed
nodes:
  - id: build
    kind: parallel
    nodes:
      - { id: feat-a, kind: workflow, use: build-feature, isolation: none }
      - { id: feat-b, kind: workflow, use: build-feature, isolation: none, scope: ["src/b/**"] }
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    // `feat-a` shares the parent's tree with a concurrent sibling and
    // declares nothing — disjointness is unverifiable, so it is refused.
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::InheritChildWithoutScope { node, .. } if node.as_str() == "feat-a"
        )),
        "got: {errors:?}"
    );
    assert!(
        !errors.iter().any(|e| matches!(
            e,
            CheckError::InheritChildWithoutScope { node, .. } if node.as_str() == "feat-b"
        )),
        "feat-b declared its scope, got: {errors:?}"
    );
}

#[test]
fn tree_sharing_children_with_disjoint_scopes_pass_and_overlapping_fail() {
    let disjoint = r#"
name: composed
nodes:
  - id: build
    kind: parallel
    nodes:
      - { id: feat-a, kind: workflow, use: build-feature, isolation: none, scope: ["src/a/**"] }
      - { id: feat-b, kind: workflow, use: build-feature, isolation: none, scope: ["src/b/**"] }
"#;
    let wf: Workflow = yunta_core::yaml::parse(disjoint).unwrap();
    assert!(
        check(&wf, &ConfigLayer::default()).is_empty(),
        "disjoint siblings sharing one tree must pass"
    );

    let overlapping = r#"
name: composed
nodes:
  - id: build
    kind: parallel
    nodes:
      - { id: feat-a, kind: workflow, use: build-feature, isolation: none, scope: ["src/**"] }
      - { id: feat-b, kind: workflow, use: build-feature, isolation: none, scope: ["src/b/**"] }
"#;
    assert!(
        yunta_core::workflow::read::read(overlapping, std::path::Path::new("wf.yaml")).is_err(),
        "overlapping siblings sharing one tree must be refused"
    );
}

// --- the composition reference graph (`check_workflow_refs`) -----------------

fn catalog_root(files: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let catalog = root.path().join(".yunta/workflows");
    std::fs::create_dir_all(&catalog).unwrap();
    for (name, yaml) in files {
        std::fs::write(catalog.join(format!("{name}.yaml")), yaml).unwrap();
    }
    root
}

const LEAF: &str = "name: leaf\nnodes:\n  - { id: work, kind: bash, run: \"true\" }\n";

fn uses(name: &str, child: &str) -> String {
    format!("name: {name}\nnodes:\n  - {{ id: sub, kind: workflow, use: {child} }}\n")
}

#[test]
fn a_missing_composition_reference_is_a_check_error() {
    let root = catalog_root(&[]);
    let wf: Workflow = yunta_core::yaml::parse(&uses("parent", "ghost")).unwrap();
    let errors = yunta_engine::check_workflow_refs(
        &wf,
        &ConfigLayer::default(),
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None,
    )
    .errors;
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::Composition(Composition::Missing { node, name, .. })
                if node.as_str() == "sub" && name == "ghost"
        )),
        "got: {errors:?}"
    );
}

#[test]
fn a_composition_cycle_is_a_check_error_naming_the_chain() {
    let root = catalog_root(&[
        ("a", uses("a", "b").as_str()),
        ("b", uses("b", "a").as_str()),
    ]);
    let wf: Workflow = yunta_core::yaml::parse(&uses("parent", "a")).unwrap();
    let errors = yunta_engine::check_workflow_refs(
        &wf,
        &ConfigLayer::default(),
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None,
    )
    .errors;
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::Composition(Composition::Cycle { chain }) if chain == "a -> b -> a"
        )),
        "got: {errors:?}"
    );
}

#[test]
fn composition_deeper_than_the_limit_is_a_check_error() {
    let root = catalog_root(&[
        ("a", uses("a", "b").as_str()),
        ("b", uses("b", "c").as_str()),
        ("c", LEAF),
    ]);
    let wf: Workflow = yunta_core::yaml::parse(&uses("parent", "a")).unwrap();
    let config: ConfigLayer = yunta_core::yaml::parse("limits: { max_workflow_depth: 2 }").unwrap();
    let errors = yunta_engine::check_workflow_refs(
        &wf,
        &config,
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None,
    )
    .errors;
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::Composition(Composition::TooDeep {
                depth: 3,
                max: 2,
                ..
            })
        )),
        "got: {errors:?}"
    );

    // The same graph passes under the reference default (4).
    assert!(yunta_engine::check_workflow_refs(
        &wf,
        &ConfigLayer::default(),
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None
    )
    .errors
    .is_empty());
}

#[test]
fn a_healthy_composition_graph_passes_check_workflow_refs() {
    let root = catalog_root(&[("a", uses("a", "b").as_str()), ("b", LEAF)]);
    let wf: Workflow = yunta_core::yaml::parse(&uses("parent", "a")).unwrap();
    assert!(yunta_engine::check_workflow_refs(
        &wf,
        &ConfigLayer::default(),
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None
    )
    .errors
    .is_empty());
}

/// A workflow that composes others measures the suite, since a run it
/// gives birth to may compare against it. When none of them compares and
/// it has no loop of its own, it pays for a measurement nothing reads, and
/// only the walk can say so — `check` reads no files, so it cannot see
/// what the composed workflows do.
#[test]
fn a_suite_nothing_compares_is_a_warning() {
    let root = catalog_root(&[("a", LEAF)]);
    let wf: Workflow = yunta_core::yaml::parse(&uses("parent", "a")).unwrap();
    let config: ConfigLayer =
        yunta_core::yaml::parse("baseline: { suite: \"make test\" }").unwrap();
    let warnings = yunta_engine::check_workflow_refs(
        &wf,
        &config,
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None,
    )
    .warnings;
    assert!(
        warnings.iter().any(|w| matches!(
            w,
            Caution::BaselineNeverCompared { suite } if suite == "make test"
        )),
        "got: {warnings:?}"
    );

    // No suite, nothing to read: no warning either way.
    assert!(yunta_engine::check_workflow_refs(
        &wf,
        &ConfigLayer::default(),
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None
    )
    .warnings
    .is_empty());
}

/// The measurement is the lineage's, so a comparison anywhere in the
/// composition reads it — including one the entry workflow only reaches
/// through a `use:`.
#[test]
fn a_suite_a_composed_workflow_compares_is_not() {
    let root = catalog_root(&[(
        "a",
        "name: a\nnodes:\n  - { id: no-regressions, kind: check, builtin: baseline_compare }\n",
    )]);
    let wf: Workflow = yunta_core::yaml::parse(&uses("parent", "a")).unwrap();
    let config: ConfigLayer =
        yunta_core::yaml::parse("baseline: { suite: \"make test\" }").unwrap();
    assert!(
        yunta_engine::check_workflow_refs(
            &wf,
            &config,
            root.path(),
            None,
            &yunta_engine::WorkflowOrigin::Repo,
            &|_| None,
        )
        .warnings
        .is_empty(),
        "the child compares against the measurement its parent's run took"
    );
}

// --- `context:` allowed on loops ------------------------------------------------

#[test]
fn context_on_a_loop_node_is_accepted_and_on_bash_still_refused() {
    let looped = r#"
name: ctx
nodes:
  - id: implement
    kind: loop
    until: all_tasks_complete
    prompt: "work"
    context:
      - files: ["notes.md"]
"#;
    let wf: Workflow = yunta_core::yaml::parse(looped).unwrap();
    assert!(
        !check(&wf, &ConfigLayer::default())
            .iter()
            .any(|e| matches!(e, CheckError::ContextOnUnsupportedNode { .. })),
        "a loop's context is resolved into every task brief — no refusal"
    );

    let bash = r#"
name: ctx
nodes:
  - id: build
    kind: bash
    run: "true"
    context:
      - files: ["notes.md"]
"#;
    let wf: Workflow = yunta_core::yaml::parse(bash).unwrap();
    assert!(check(&wf, &ConfigLayer::default())
        .iter()
        .any(|e| matches!(e, CheckError::ContextOnUnsupportedNode { .. })));
}

// --- minor check rules ----------------------------------------------------------

#[test]
fn max_parallel_nodes_zero_is_a_check_error() {
    let wf: Workflow =
        yunta_core::yaml::parse("name: x\nnodes:\n  - { id: a, kind: bash, run: \"true\" }\n")
            .unwrap();
    let config: ConfigLayer =
        yunta_core::yaml::parse("defaults: { max_parallel_nodes: 0 }").unwrap();
    assert!(
        check(&wf, &config)
            .iter()
            .any(|e| matches!(e, CheckError::MaxParallelNodesZero)),
        "a 0 would starve every node forever — refused, not clamped silently"
    );
    assert!(!check(&wf, &ConfigLayer::default())
        .iter()
        .any(|e| matches!(e, CheckError::MaxParallelNodesZero)));
}

#[test]
fn a_push_to_the_base_branch_without_a_prior_gate_warns() {
    let config: ConfigLayer = yunta_core::yaml::parse("project: { base_branch: main }").unwrap();

    // Direct push to the configured base, no gate anywhere upstream.
    let ungated = r#"
name: pushy
nodes:
  - id: build
    kind: bash
    run: "cargo build"
  - id: pr
    kind: bash
    depends_on: [build]
    run: "git push origin main"
"#;
    let wf: Workflow = yunta_core::yaml::parse(ungated).unwrap();
    assert!(
        check_warnings(&wf, &config).iter().any(
            |w| matches!(w, Caution::PushToBaseWithoutGate { node, .. } if node.as_str() == "pr")
        ),
        "got: {:?}",
        check_warnings(&wf, &config)
    );
    let warned = check_warnings(&wf, &config)
        .into_iter()
        .find(|w| matches!(w, Caution::PushToBaseWithoutGate { .. }))
        .expect("the ungated push warns");
    assert!(
        matches!(&warned, Caution::PushToBaseWithoutGate { branch, .. } if branch == "main"),
        "{warned:?}"
    );

    // The same push behind a gate is deliberate — no warning: a gate
    // upstream is the carve-out.
    let gated = r#"
name: pushy
nodes:
  - id: build
    kind: bash
    run: "cargo build"
  - id: ship
    kind: gate
    depends_on: [build]
    assignee: lead
  - id: pr
    kind: bash
    depends_on: [ship]
    run: "git push origin main"
"#;
    let wf: Workflow = yunta_core::yaml::parse(gated).unwrap();
    assert!(check_warnings(&wf, &config)
        .iter()
        .all(|w| !matches!(w, Caution::PushToBaseWithoutGate { .. })));

    // A push referencing the template form counts the same.
    let templated = r#"
name: pushy
nodes:
  - id: pr
    kind: bash
    run: "git push origin {{project.base_branch}}"
"#;
    let wf: Workflow = yunta_core::yaml::parse(templated).unwrap();
    assert!(check_warnings(&wf, &config)
        .iter()
        .any(|w| matches!(w, Caution::PushToBaseWithoutGate { .. })));

    // The reference workflow's own `pr` node pushes to {{run.branch}} —
    // clean.
    let run_branch = r#"
name: pushy
nodes:
  - id: pr
    kind: bash
    run: "git push -u origin {{run.branch}}"
"#;
    let wf: Workflow = yunta_core::yaml::parse(run_branch).unwrap();
    assert!(check_warnings(&wf, &config)
        .iter()
        .all(|w| !matches!(w, Caution::PushToBaseWithoutGate { .. })));
}

// --- scope_expansion ceiling in check --------------------------------------------

#[test]
fn a_loop_mode_over_the_scope_expansion_ceiling_is_refused() {
    let workflow = r#"
name: expansive
nodes:
  - id: implement
    kind: loop
    until: all_tasks_complete
    prompt: "work"
    scope_expansion:
      mode: rules
"#;
    let wf: Workflow = yunta_core::yaml::parse(workflow).unwrap();
    let ceiling: ConfigLayer =
        yunta_core::yaml::parse("permissions: { scope_expansion: { max_mode: ask } }").unwrap();
    assert!(
        check(&wf, &ceiling).iter().any(
            |e| matches!(e, CheckError::ScopeExpansionModeOverCeiling { node, .. }
                if node.as_str() == "implement")
        ),
        "got: {:?}",
        check(&wf, &ceiling)
    );

    // Harder than the ceiling is fine; so is everything with no ceiling.
    let deny_node = workflow.replace("mode: rules", "mode: deny");
    let wf_deny: Workflow = yunta_core::yaml::parse(&deny_node).unwrap();
    assert!(!check(&wf_deny, &ceiling)
        .iter()
        .any(|e| matches!(e, CheckError::ScopeExpansionModeOverCeiling { .. })));
    assert!(!check(&wf, &ConfigLayer::default())
        .iter()
        .any(|e| matches!(e, CheckError::ScopeExpansionModeOverCeiling { .. })));
}

// --- ask only where a node asks --------------------------------------------------

#[test]
fn check_refuses_ask_on_a_node_that_asks_nothing() {
    let yaml = r#"
name: x
modes:
  alpha: { include: all, ask: required }
nodes:
  - id: grill
    kind: prompt
    prompt: "ask"
    ask: required
    artifacts:
      produces: [questions]
  - id: build
    kind: prompt
    prompt: "go"
    depends_on: [grill]
    ask: always
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let refused: Vec<String> = check(&wf, &ConfigLayer::default())
        .iter()
        .filter_map(|e| match e {
            CheckError::AskOnANodeThatAsksNothing { node } => Some(node.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(refused, ["build"]);
}

#[test]
fn a_closed_network_on_a_full_node_is_refused() {
    let yaml = r#"
name: w
nodes:
  - id: open
    kind: prompt
    prompt: "go"
    permissions: full
  - id: closed
    kind: prompt
    prompt: "go"
    permissions: full
    network: false
  - id: confined
    kind: prompt
    prompt: "go"
    network: false
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    let refused: Vec<String> = check(&wf, &ConfigLayer::default())
        .iter()
        .filter_map(|e| match e {
            CheckError::ClosedNetworkUnconfined { node } => Some(node.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(refused, ["closed"]);
}

// --- resume_session only where a session exists ----------------------------------

#[test]
fn resume_session_on_a_non_prompt_node_is_refused() {
    let yaml = r#"
name: x
nodes:
  - id: build
    kind: bash
    run: "true"
    on_interrupt: resume_session
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).unwrap();
    assert!(
        check(&wf, &ConfigLayer::default()).iter().any(
            |e| matches!(e, CheckError::ResumeSessionOnSessionlessNode { node }
                if node.as_str() == "build")
        ),
        "got: {:?}",
        check(&wf, &ConfigLayer::default())
    );

    let prompt = r#"
name: x
nodes:
  - id: work
    kind: prompt
    prompt: "go"
    on_interrupt: resume_session
"#;
    let wf: Workflow = yunta_core::yaml::parse(prompt).unwrap();
    assert!(!check(&wf, &ConfigLayer::default())
        .iter()
        .any(|e| matches!(e, CheckError::ResumeSessionOnSessionlessNode { .. })));
}

// --- mount declaration rules -------------------------------------------------

fn parsed(yaml: &str) -> Workflow {
    yunta_core::yaml::parse(yaml).unwrap()
}

#[test]
fn a_mount_on_the_node_itself_is_refused() {
    let wf = parsed(
        r#"
name: parent
nodes:
  - id: cons
    kind: workflow
    use: consumer
    mounts:
      - artifact: { node: cons, name: report.md }
"#,
    );
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::MountOnSelf { node } if node.as_str() == "cons"
        )),
        "got: {errors:?}"
    );
}

#[test]
fn a_mount_targeting_a_fanned_out_node_is_refused() {
    // Once `review` is review@a + review@b there is no "the" sibling to
    // mount from — same reasoning as goto/gate-on onto a fan-out.
    let wf = parsed(
        r#"
name: parent
nodes:
  - id: review
    kind: prompt
    prompt: "review"
    runners: [a, b]
  - id: cons
    kind: workflow
    use: consumer
    mounts:
      - artifact: { node: review, name: findings.yaml }
"#,
    );
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::MountOnFanOut { node, target }
                if node.as_str() == "cons" && target.as_str() == "review"
        )),
        "got: {errors:?}"
    );
}

#[test]
fn a_mount_inside_a_parallel_group_is_refused() {
    // Parallel children run concurrently — there is no DAG order inside
    // the group, so "siblings have finished" cannot hold there.
    let wf = parsed(
        r#"
name: parent
nodes:
  - id: prod
    kind: bash
    run: "true"
  - id: group
    kind: parallel
    nodes:
      - id: cons
        kind: workflow
        use: consumer
        mounts:
          - artifact: { node: prod, name: report.md }
"#,
    );
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::MountInsideParallel { group, node }
                if group.as_str() == "group" && node.as_str() == "cons"
        )),
        "got: {errors:?}"
    );
}

#[test]
fn a_cycle_formed_only_through_a_mount_is_caught() {
    // The mount implies depends_on — check's own expansion must
    // see the edge, or this deadlocks a real run instead of failing
    // statically.
    let wf = parsed(
        r#"
name: parent
nodes:
  - id: a
    kind: workflow
    use: child-a
    mounts:
      - artifact: { node: b, name: out.md }
  - id: b
    kind: bash
    run: "true"
    depends_on: [a]
"#,
    );
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, CheckError::DependsOnCycle { .. })),
        "got: {errors:?}"
    );
}

// --- artifact names stay under run.dir/artifacts/ ------------------------------

/// The identity of an interpreted artifact is `(node, kind)`, so there
/// is no second one of a kind for a node to declare.
#[test]
fn a_node_declaring_the_same_kind_twice_is_refused() {
    let yaml = r#"
name: twice
nodes:
  - id: plan
    kind: prompt
    runner: planner
    prompt: "plan it"
    artifacts:
      produces: [tasks, tasks]
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).expect("the fixture parses");
    let errors = check(&wf, &config_with_runner("planner", 1));
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::DuplicateArtifactKind { node, kind }
                if node.as_str() == "plan" && *kind == yunta_core::ArtifactKind::Tasks
        )),
        "got: {errors:?}"
    );
}

/// A document that enters as an input and a node that produces the same
/// kind are two producers of one identity, with nothing to order them.
#[test]
fn an_input_document_and_a_node_producing_its_kind_are_refused_together() {
    let yaml = r#"
name: two-producers
inputs:
  plan:
    type: document
    kind: tasks
nodes:
  - id: plan-it
    kind: prompt
    prompt: "plan it"
    artifacts:
      produces: [tasks]
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).expect("the fixture parses");
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::InputDocumentAlsoProduced { input, node, kind }
                if input.as_str() == "plan"
                    && node.as_str() == "plan-it"
                    && *kind == yunta_core::ArtifactKind::Tasks
        )),
        "got: {errors:?}"
    );
}

/// A document input whose kind no node produces is exactly what the
/// input is for.
#[test]
fn an_input_document_of_a_kind_nobody_produces_is_accepted() {
    let yaml = r#"
name: one-producer
inputs:
  plan:
    type: document
    kind: tasks
nodes:
  - id: work
    kind: loop
    until: all_tasks_complete
    prompt: "do the task"
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).expect("the fixture parses");
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        !errors
            .iter()
            .any(|e| matches!(e, CheckError::InputDocumentAlsoProduced { .. })),
        "got: {errors:?}"
    );
}

/// `tasks`, `findings` and `questions` name the documents the engine
/// reads, so none of them is available as a file name.
#[test]
fn a_reference_naming_a_kind_as_a_file_name_is_refused() {
    let yaml = r#"
name: reserved
nodes:
  - id: review
    kind: prompt
    prompt: "review it"
    artifacts:
      produces: [findings]
  - id: fix
    kind: prompt
    prompt: "fix it"
    context:
      - artifact: { node: review, name: findings }
"#;
    let wf: Workflow = yunta_core::yaml::parse(yaml).expect("the fixture parses");
    let errors = check(&wf, &ConfigLayer::default());
    let reserved = errors
        .iter()
        .find(|e| matches!(e, CheckError::ReservedArtifactName { name, .. } if name == "findings"))
        .unwrap_or_else(|| panic!("got: {errors:?}"));
    assert!(
        matches!(
            reserved,
            CheckError::ReservedArtifactName {
                place: Place::Read { node, read: ReadSite::Context },
                ..
            } if node.as_str() == "fix"
        ),
        "the refusal points at the reference it was written in: {reserved:?}"
    );
}

#[test]
fn an_artifact_name_the_run_could_not_take_is_refused() {
    use yunta_core::events::NameProblem;
    use yunta_core::{ArtifactKind, ReservedIdentity};

    for (name, problem) in [
        ("../escape.md", NameProblem::OutsideRun),
        ("/tmp/escape.md", NameProblem::OutsideRun),
        ("notes/../../escape.md", NameProblem::OutsideRun),
        (
            "tasks.yaml",
            NameProblem::Reserved {
                identity: ReservedIdentity::Kind(ArtifactKind::Tasks),
            },
        ),
        (
            "answers.yaml",
            NameProblem::Reserved {
                identity: ReservedIdentity::Kind(ArtifactKind::Answers),
            },
        ),
    ] {
        let mut node = bash("a", "true", &[]);
        node.artifacts = Some(yunta_core::Artifacts {
            produces: vec![yunta_core::ArtifactSpec::Opaque(name.to_string())],
        });
        let errors = check(&workflow(vec![node]), &ConfigLayer::default());
        assert!(
            errors.iter().any(|e| matches!(
                e,
                CheckError::ArtifactNameRefused { node, name: written, problem: refused }
                    if node.as_str() == "a" && written == name && *refused == problem
            )),
            "`{name}` must be refused for {problem:?}, got {errors:?}"
        );
    }

    let mut node = bash("a", "true", &[]);
    node.artifacts = Some(yunta_core::Artifacts {
        produces: vec![yunta_core::ArtifactSpec::Opaque(
            "reports/report-{{runner.name}}.md".to_string(),
        )],
    });
    assert!(
        !check(&workflow(vec![node]), &ConfigLayer::default())
            .iter()
            .any(|e| matches!(e, CheckError::ArtifactNameRefused { .. })),
        "a relative name, subdirectory and template included, is fine"
    );
}

#[test]
fn unknown_filter_is_a_check_error() {
    // `run-events: { filter: ... }` is a closed vocabulary. An unknown
    // value is rejected when `yunta check` reads the workflow — naming
    // the bad value — rather than reaching the resolver as a string it
    // must reject at runtime.
    let yaml = r#"
name: bad-filter
nodes:
  - id: read
    kind: prompt
    runner: executor
    prompt: "x"
    context:
      - run-events: { filter: bogus }
"#;
    let err = yunta_core::yaml::parse::<Workflow>(yaml).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("bogus") || msg.contains("failed"),
        "the rejection names the bad filter or the valid vocabulary: {msg}"
    );
}

// --- any node may declare an interpreted artifact -----------------------------

/// A workflow whose single node `plan` produces a tasks document, with the
/// node's own kind lines spliced in.
fn producing_tasks(node_kind: &str) -> Workflow {
    let yaml = format!(
        r#"
name: tasks
nodes:
  - id: plan
{node_kind}
    artifacts:
      produces: [tasks]
"#
    );
    yunta_core::yaml::parse(&yaml).expect("the fixture parses")
}

#[test]
fn every_node_kind_may_declare_an_interpreted_artifact() {
    // A session hands its document to the run tools; a command writes
    // the file, as `run-tasks` does when it stages a tasks document a person
    // wrote. Both end at the same close, reading the same file through
    // the same door, so neither is a kind of node the declaration is
    // wrong on.
    for node_kind in [
        "    kind: prompt\n    runner: planner\n    prompt: \"plan it\"",
        "    kind: workflow\n    use: planner",
        "    kind: bash\n    run: \"cp tasks.yaml {{node.artifacts}}/tasks.yaml\"",
    ] {
        assert_eq!(
            check(
                &producing_tasks(node_kind),
                &config_with_runner("planner", 1)
            ),
            Vec::new(),
            "`{node_kind}` may declare a tasks document"
        );
    }
}

// --- what a workflow asks of its adapters ------------------------------

/// A capability set with one flag on and everything else off.
fn only(capability: yunta_core::Capability) -> yunta_core::Capabilities {
    let mut declared = yunta_core::Capabilities::default();
    match capability {
        yunta_core::Capability::PermissionProfiles => declared.permission_profiles = true,
        yunta_core::Capability::CustomAgents => declared.custom_agents = true,
        yunta_core::Capability::ResumeSession => declared.resume_session = true,
        yunta_core::Capability::Fence => declared.fence = yunta_core::FenceLevel::ToolCalls,
        yunta_core::Capability::UsageReporting => declared.usage_reporting = true,
        yunta_core::Capability::Skills => declared.skills = true,
        yunta_core::Capability::RunTools => declared.run_tools = true,
        yunta_core::Capability::NetworkIsolation => declared.network_isolation = true,
        yunta_core::Capability::StopRefusals => declared.stop_refusals = true,
        yunta_core::Capability::MidSessionTokenCap => declared.mid_session_token_cap = true,
    }
    declared
}

/// What `check` is told of an adapter that declares `capabilities` and keeps
/// its edits in the default sandbox.
fn facts(capabilities: yunta_core::Capabilities) -> Option<AdapterFacts> {
    Some(AdapterFacts {
        capabilities,
        edit_sandbox: yunta_core::EditSandbox::default(),
    })
}

/// A `bash`-free node on runner `planner`, declaring `permissions:` or
/// `agent:` as the caller asks.
fn asking_node(yaml: &str) -> Workflow {
    workflow(vec![yunta_core::yaml::parse(yaml).expect("the node parses")])
}

#[test]
fn check_refuses_read_only_on_an_adapter_without_permission_profiles() {
    let wf = asking_node(
        "{ id: audit, kind: prompt, runner: planner, prompt: \"look\", permissions: read-only }",
    );
    let config = config_with_runner("planner", 1);

    let errors = check_against(
        &wf,
        &config,
        &|_| facts(yunta_core::Capabilities::default()),
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CapabilityUnsupported { capability, .. }
                if *capability == yunta_core::Capability::PermissionProfiles
        )),
        "a profile the adapter cannot distinguish is refused before a run: {errors:?}"
    );

    let allowed = check_against(&wf, &config, &|_| {
        facts(yunta_core::Capabilities {
            stop_refusals: true,
            ..only(yunta_core::Capability::PermissionProfiles)
        })
    });
    assert!(
        allowed.is_empty(),
        "an adapter that has it runs the same workflow: {allowed:?}"
    );
}

#[test]
fn check_refuses_an_agent_on_an_adapter_without_custom_agents() {
    let wf = asking_node(
        "{ id: audit, kind: prompt, runner: planner, prompt: \"look\", agent: reviewer }",
    );
    let config = config_with_runner("planner", 1);

    let errors = check_against(
        &wf,
        &config,
        &|_| facts(yunta_core::Capabilities::default()),
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CapabilityUnsupported { capability, .. }
                if *capability == yunta_core::Capability::CustomAgents
        )),
        "an agent the adapter cannot select is refused before a run: {errors:?}"
    );

    let allowed = check_against(&wf, &config, &|_| {
        facts(yunta_core::Capabilities {
            stop_refusals: true,
            ..only(yunta_core::Capability::CustomAgents)
        })
    });
    assert!(allowed.is_empty(), "{allowed:?}");
}

/// A prompt node runs a session whose stop the engine can refuse. An adapter
/// whose CLI does not keep that session going past the refusal cannot serve
/// the node, and one that does can.
#[test]
fn a_prompt_node_is_refused_by_an_adapter_that_cannot_keep_a_refused_stop_going() {
    let wf = asking_node("{ id: audit, kind: prompt, runner: planner, prompt: \"look\" }");
    let config = config_with_runner("planner", 1);

    let errors = check_against(
        &wf,
        &config,
        &|_| facts(yunta_core::Capabilities::default()),
    );
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CapabilityUnsupported { capability, .. }
                if *capability == yunta_core::Capability::StopRefusals
        )),
        "an adapter that cannot keep a refused stop going cannot run a prompt: {errors:?}"
    );

    let allowed = check_against(&wf, &config, &|_| {
        facts(only(yunta_core::Capability::StopRefusals))
    });
    assert!(
        allowed.is_empty(),
        "an adapter that keeps the session going runs the same workflow: {allowed:?}"
    );
}

/// A binary that does not build the adapter judges nothing: a capability
/// it cannot see is not one it can call absent.
#[test]
fn an_adapter_this_binary_does_not_build_refuses_nothing() {
    let wf = asking_node("{ id: audit, kind: prompt, runner: planner, prompt: \"look\", permissions: read-only, agent: reviewer }");
    let errors = check_against(&wf, &config_with_runner("planner", 1), &|_| None);
    assert!(errors.is_empty(), "{errors:?}");
}

/// A runner that fans out is refused only when not one of its adapters
/// can do what the node asks: the run takes the first available
/// candidate, so one that cannot is not a workflow that cannot run.
#[test]
fn a_fan_out_is_refused_only_when_no_candidate_can_do_it() {
    let wf = asking_node(
        "{ id: audit, kind: prompt, runner: planner, prompt: \"look\", permissions: read-only }",
    );
    let config = ConfigLayer {
        runners: Some(BTreeMap::from([(
            "planner".into(),
            vec![
                RunnerCandidate {
                    adapter: "plain".into(),
                    model: Some("m".into()),
                    agent: None,
                    effort: None,
                },
                RunnerCandidate {
                    adapter: "fancy".into(),
                    model: Some("m".into()),
                    agent: None,
                    effort: None,
                },
            ],
        )])),
        ..Default::default()
    };

    let one_can = check_against(&wf, &config, &|adapter| {
        facts(if adapter.as_str() == "fancy" {
            yunta_core::Capabilities {
                stop_refusals: true,
                ..only(yunta_core::Capability::PermissionProfiles)
            }
        } else {
            yunta_core::Capabilities::default()
        })
    });
    assert!(
        one_can.is_empty(),
        "one candidate can, so the run can: {one_can:?}"
    );

    let neither_can = check_against(&wf, &config, &|_| {
        facts(yunta_core::Capabilities {
            stop_refusals: true,
            ..Default::default()
        })
    });
    assert_eq!(neither_can.len(), 1, "{neither_can:?}");
}

/// A group inside a group. Every surface draws a group's children one
/// step under it and the scheduler pairs each node with the group that
/// holds it — both are exact at one level and false at two.
#[test]
fn a_parallel_inside_a_parallel_is_refused() {
    let nested = r#"
name: nested
nodes:
  - id: outer
    kind: parallel
    nodes:
      - id: inner
        kind: parallel
        nodes:
          - { id: work, kind: bash, run: "true" }
"#;
    let wf: Workflow = yunta_core::yaml::parse(nested).unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::ParallelInsideParallel { node, group }
                if node.as_str() == "inner" && group.as_str() == "outer"
        )),
        "got: {errors:?}"
    );

    let flat = r#"
name: flat
nodes:
  - id: outer
    kind: parallel
    nodes:
      - { id: a, kind: bash, run: "true" }
      - { id: b, kind: bash, run: "true" }
"#;
    let wf: Workflow = yunta_core::yaml::parse(flat).unwrap();
    assert!(
        !check(&wf, &ConfigLayer::default())
            .iter()
            .any(|e| matches!(e, CheckError::ParallelInsideParallel { .. })),
        "one level of grouping is what the whole surface is exact about"
    );
}

// --- the config keys a node cannot run without -----------------------------

/// The unset keys `check` refuses a workflow for under `config`, by node.
fn unset_keys(yaml: &str, config: &str) -> Vec<(String, yunta_core::ConfigKey)> {
    let wf: Workflow = yunta_core::yaml::parse(yaml).expect("the fixture parses");
    let config: ConfigLayer = yunta_core::yaml::parse(config).expect("the config parses");
    check(&wf, &config)
        .into_iter()
        .filter_map(|error| match error {
            CheckError::Unset { node, key, .. } => Some((node.to_string(), key)),
            _ => None,
        })
        .collect()
}

/// A coverage gate measures with `coverage.cmd`; with no `coverage` it
/// fails every time it runs, since a run cannot change its config.
#[test]
fn a_coverage_gate_needs_coverage_configured() {
    let yaml = "name: w\nnodes:\n  - { id: gate, kind: check, builtin: coverage_gate }\n";
    assert_eq!(
        unset_keys(yaml, "{}"),
        vec![("gate".to_string(), yunta_core::ConfigKey::Coverage)]
    );
    assert_eq!(
        unset_keys(yaml, "coverage: { cmd: \"make cov\", threshold: 80 }"),
        Vec::new()
    );
}

#[test]
fn an_executor_node_needs_its_executor_registered() {
    let yaml = "name: w\nnodes:\n  - { id: lint, kind: executor, executor: linter }\n";
    assert_eq!(
        unset_keys(yaml, "{}"),
        vec![(
            "lint".to_string(),
            yunta_core::ConfigKey::Executor {
                executor: "linter".parse().unwrap()
            }
        )]
    );
    assert_eq!(
        unset_keys(
            yaml,
            "skills: { executors: [{ name: other, kind: binary, path: bin/other }] }"
        ),
        vec![(
            "lint".to_string(),
            yunta_core::ConfigKey::Executor {
                executor: "linter".parse().unwrap()
            }
        )],
        "another executor's registration is not this one's"
    );
    assert_eq!(
        unset_keys(
            yaml,
            "skills: { executors: [{ name: linter, kind: binary, path: bin/linter }] }"
        ),
        Vec::new()
    );
}

/// A session opens on the node's runner or on `defaults.runner`; a node
/// with neither has nothing to open on. A parallel child is a node like
/// any other, and a bash node opens no session at all.
#[test]
fn a_session_needs_a_runner_from_the_node_or_the_defaults() {
    let yaml = r#"
name: w
nodes:
  - { id: plan, kind: prompt, prompt: "plan it" }
  - { id: build, kind: bash, run: "true" }
  - id: group
    kind: parallel
    nodes:
      - { id: review, kind: prompt, prompt: "review it" }
"#;
    let runners = "runners: { executor: [{ adapter: mock, model: mock-model }] }";
    assert_eq!(
        unset_keys(yaml, runners),
        vec![
            ("plan".to_string(), yunta_core::ConfigKey::Runner),
            ("review".to_string(), yunta_core::ConfigKey::Runner),
        ]
    );
    assert_eq!(
        unset_keys(
            yaml,
            &format!("{runners}\ndefaults: {{ runner: executor }}")
        ),
        Vec::new()
    );

    let own = r#"
name: w
nodes:
  - { id: plan, kind: prompt, runner: executor, prompt: "plan it" }
  - { id: review, kind: prompt, runners: [executor], prompt: "review it" }
"#;
    assert_eq!(unset_keys(own, runners), Vec::new());
}

#[test]
fn the_refusal_names_the_node_and_what_to_declare() {
    let wf: Workflow = yunta_core::yaml::parse(
        "name: w\nnodes:\n  - { id: gate, kind: check, builtin: coverage_gate }\n",
    )
    .unwrap();
    let errors = check(&wf, &ConfigLayer::default());
    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::Unset { node, key: yunta_core::ConfigKey::Coverage, .. }
                if node.as_str() == "gate"
        )),
        "got: {errors:?}"
    );
}

// --- where what a node reads comes from ------------------------------------

/// The runner every session in this section opens on, so the only
/// refusals left are the ones under test.
const SOURCES_CONFIG: &str = "runners: { r: [{ adapter: mock, model: mock-model }] }";

fn source_errors(yaml: &str) -> Vec<CheckError> {
    source_errors_mounted(yaml, &[])
}

fn source_errors_mounted(yaml: &str, mounts: &[yunta_core::MountSpec]) -> Vec<CheckError> {
    let wf: Workflow = yunta_core::yaml::parse(yaml).expect("the fixture parses");
    let config: ConfigLayer = yunta_core::yaml::parse(SOURCES_CONFIG).unwrap();
    yunta_engine::check_mounted(&wf, &config, &|_| None, mounts)
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                CheckError::Unanswerable(Unanswerable::LoopWithoutTasks { .. })
                    | CheckError::Unanswerable(Unanswerable::ArtifactNotDeclared { .. })
                    | CheckError::Unanswerable(Unanswerable::ArtifactFromNowhere { .. })
                    | CheckError::Unanswerable(Unanswerable::NodeOutputOfNonBash { .. })
            )
        })
        .collect()
}

const LOOP: &str =
    "  - { id: build, kind: loop, runner: r, until: all_tasks_complete, prompt: work";

/// A loop reads the run's tasks document before its first session; with
/// nothing to give it one, it stops there every time.
#[test]
fn a_loop_with_nothing_to_give_it_tasks_is_refused() {
    let errors = source_errors(&format!("name: w\nnodes:\n{LOOP} }}\n"));
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(Unanswerable::LoopWithoutTasks { node, mode: None })] if node.as_str() == "build"
        ),
        "got: {errors:?}"
    );
}

/// What the loop declares lands at its close, after it needed it.
#[test]
fn a_loop_is_not_its_own_source_of_tasks() {
    let errors = source_errors(&format!(
        "name: w\nnodes:\n{LOOP}, artifacts: {{ produces: [tasks] }} }}\n"
    ));
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(
                Unanswerable::LoopWithoutTasks { .. }
            )]
        ),
        "got: {errors:?}"
    );
}

#[test]
fn a_loop_takes_its_tasks_from_a_producer_an_input_a_mount_or_a_child() {
    let producer = format!(
        "name: w\nnodes:\n  - {{ id: plan, kind: prompt, runner: r, prompt: p, artifacts: {{ produces: [tasks] }} }}\n{LOOP}, depends_on: [plan] }}\n"
    );
    assert_eq!(source_errors(&producer), Vec::new(), "a node produces it");

    let input =
        format!("name: w\ninputs:\n  plan: {{ type: document, kind: tasks }}\nnodes:\n{LOOP} }}\n");
    assert_eq!(source_errors(&input), Vec::new(), "an input brings it");

    let child = format!(
        "name: w\nnodes:\n  - {{ id: plan, kind: workflow, use: planner }}\n{LOOP}, depends_on: [plan] }}\n"
    );
    assert_eq!(
        source_errors(&child),
        Vec::new(),
        "a composed workflow may hand one over"
    );

    let mount: yunta_core::MountSpec =
        yunta_core::yaml::parse("artifact: { node: plan, kind: tasks }").unwrap();
    assert_eq!(
        source_errors_mounted(&format!("name: w\nnodes:\n{LOOP} }}\n"), &[mount]),
        Vec::new(),
        "the parent mounts it"
    );
}

/// A mode is a graph a run can be: one that keeps the loop and leaves
/// out every producer stops at the loop, whatever the other modes do.
#[test]
fn a_mode_that_keeps_the_loop_and_drops_its_producer_is_refused() {
    let yaml = format!(
        r#"name: w
modes:
  alpha: {{ include: [build] }}
  beta: {{ include: all }}
nodes:
  - {{ id: plan, kind: prompt, runner: r, prompt: p, artifacts: {{ produces: [tasks] }} }}
{LOOP}, depends_on: [plan] }}
"#
    );
    let errors = source_errors(&yaml);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(Unanswerable::LoopWithoutTasks { node, mode: Some(mode) })]
                if node.as_str() == "build" && mode.as_str() == "alpha"
        ),
        "got: {errors:?}"
    );
}

/// A reference that names its node reaches that node's artifacts and
/// nothing else.
#[test]
fn a_reference_to_an_artifact_its_node_does_not_declare_is_refused() {
    let yaml = r#"
name: w
nodes:
  - { id: a, kind: prompt, runner: r, prompt: p }
  - id: b
    kind: prompt
    runner: r
    prompt: p
    context: [{ artifact: { node: a, kind: tasks } }]
"#;
    let errors = source_errors(yaml);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(Unanswerable::ArtifactNotDeclared { node, .. })] if node.as_str() == "a"
        ),
        "got: {errors:?}"
    );

    let declared = yaml.replace(
        "- { id: a, kind: prompt, runner: r, prompt: p }",
        "- { id: a, kind: prompt, runner: r, prompt: p, artifacts: { produces: [tasks] } }",
    );
    assert_eq!(source_errors(&declared), Vec::new());

    let composed = yaml.replace(
        "- { id: a, kind: prompt, runner: r, prompt: p }",
        "- { id: a, kind: workflow, use: planner }",
    );
    assert_eq!(
        source_errors(&composed),
        Vec::new(),
        "a composed workflow's artifacts are its child's, which check does not read"
    );
}

#[test]
fn a_mount_of_an_artifact_its_node_does_not_declare_is_refused() {
    let yaml = r#"
name: w
nodes:
  - { id: a, kind: prompt, runner: r, prompt: p }
  - id: cons
    kind: workflow
    use: consumer
    depends_on: [a]
    mounts:
      - artifact: { node: a, name: report.md }
"#;
    let errors = source_errors(yaml);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(Unanswerable::ArtifactNotDeclared { place: Place::Read { read: ReadSite::Mount, .. }, node, .. })]
                if node.as_str() == "a"
        ),
        "got: {errors:?}"
    );
}

#[test]
fn a_gate_that_shows_an_artifact_its_node_does_not_declare_is_refused() {
    let yaml = r#"
name: w
nodes:
  - { id: a, kind: prompt, runner: r, prompt: p }
  - { id: approve, kind: gate, assignee: lead, shows: [{ node: a, kind: tasks }] }
"#;
    let errors = source_errors(yaml);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(Unanswerable::ArtifactNotDeclared { place: Place::Read { read: ReadSite::Shows, .. }, node, .. })]
                if node.as_str() == "a"
        ),
        "got: {errors:?}"
    );
}

#[test]
fn an_external_gate_shows_nothing_here() {
    let mut node = gate("review", &[]);
    let NodeKind::Gate { shows, .. } = &mut node.kind else {
        unreachable!()
    };
    shows.push(yunta_core::ArtifactContextRef {
        node: None,
        id: yunta_core::ArtifactRefId::Kind {
            kind: yunta_core::ArtifactKind::Tasks,
        },
    });
    let errors = check(&workflow(vec![node]), &config_with_forge());
    assert!(
        errors.contains(&CheckError::ShowsOnExternalGate {
            node: "review".into()
        }),
        "got: {errors:?}"
    );
}

/// A name only the run renders cannot be compared with one written out.
#[test]
fn a_templated_name_is_left_to_the_run() {
    let yaml = r#"
name: w
nodes:
  - id: a
    kind: prompt
    runner: r
    prompt: p
    artifacts: { produces: ["report-{{run.id}}.md"] }
  - id: b
    kind: prompt
    runner: r
    prompt: p
    context: [{ artifact: { node: a, name: report-x.md } }]
"#;
    assert_eq!(source_errors(yaml), Vec::new());
}

/// Asked of the run, an artifact is answered by whichever node produced
/// it — and with no node, input or mount to produce one, by nothing.
#[test]
fn a_run_artifact_nothing_can_hold_is_refused() {
    let yaml = r#"
name: w
nodes:
  - id: b
    kind: prompt
    runner: r
    prompt: p
    context: [{ artifact: { kind: findings } }]
"#;
    let errors = source_errors(yaml);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(
                Unanswerable::ArtifactFromNowhere { mode: None, .. }
            )]
        ),
        "got: {errors:?}"
    );

    let produced = yaml.replace(
        "nodes:\n",
        "nodes:\n  - { id: review, kind: prompt, runner: r, prompt: p, artifacts: { produces: [findings] } }\n",
    );
    assert_eq!(source_errors(&produced), Vec::new());
}

#[test]
fn an_external_gate_publishing_what_nothing_produces_is_refused() {
    let yaml = r#"
name: w
nodes:
  - id: ship
    kind: gate
    assignee: lead
    external: { kind: pull_request, branch: "review/x", artifacts: [tasks] }
"#;
    let errors = source_errors(yaml);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(
                Unanswerable::ArtifactFromNowhere {
                    place: Place::ExternalGate { .. },
                    ..
                }
            )]
        ),
        "got: {errors:?}"
    );
}

/// Only a `kind: bash` node captures the output `node-output:` reads.
#[test]
fn node_output_reads_a_bash_node_and_nothing_else() {
    let reading = |kind_lines: &str| {
        source_errors(&format!(
            r#"
name: w
nodes:
  - id: a
{kind_lines}
  - id: b
    kind: prompt
    runner: r
    prompt: p
    context: [{{ node-output: {{ node: a }} }}]
"#
        ))
    };
    assert_eq!(reading("    kind: bash\n    run: \"true\""), Vec::new());
    let errors = reading("    kind: prompt\n    runner: r\n    prompt: p");
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Unanswerable(Unanswerable::NodeOutputOfNonBash { referenced, kind: Some("prompt"), .. })]
                if referenced.as_str() == "a"
        ),
        "got: {errors:?}"
    );
}

// --- the composition, checked before the parent spends ---------------------

fn refs_errors(parent: &str, catalog: &[(&str, &str)], config: &str) -> Vec<CheckError> {
    let root = catalog_root(catalog);
    let wf: Workflow = yunta_core::yaml::parse(parent).unwrap();
    let config: ConfigLayer = yunta_core::yaml::parse(config).unwrap();
    yunta_engine::check_workflow_refs(
        &wf,
        &config,
        root.path(),
        None,
        &yunta_engine::WorkflowOrigin::Repo,
        &|_| None,
    )
    .errors
}

const COMPARES: &str =
    "name: a\nnodes:\n  - { id: no-regressions, kind: check, builtin: baseline_compare }\n";

/// The lineage measures once, before its first node, and only the suite
/// the config names: a comparison under a config with none has nothing
/// to compare against, and says what to declare.
#[test]
fn a_comparison_with_no_suite_to_measure_is_refused() {
    let errors = refs_errors(COMPARES, &[], "{}");
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::BaselineWithoutSuite { sites }] if sites == "node `no-regressions`"
        ),
        "got: {errors:?}"
    );

    assert_eq!(
        refs_errors(COMPARES, &[], "baseline: { suite: \"make test\" }"),
        Vec::new()
    );
}

#[test]
fn a_comparison_a_composed_workflow_makes_needs_the_suite_too() {
    let errors = refs_errors(&uses("parent", "a"), &[("a", COMPARES)], "{}");
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::BaselineWithoutSuite { sites }]
                if sites == "node `no-regressions` of `a`"
        ),
        "got: {errors:?}"
    );
}

/// A child is checked at birth against the parent's config; the same
/// question asked before the parent starts costs nothing.
#[test]
fn a_composed_workflow_its_birth_would_refuse_is_refused_before_the_parent_runs() {
    let broken = "name: a\nnodes:\n  - { id: gate, kind: check, builtin: coverage_gate }\n";
    let errors = refs_errors(&uses("parent", "a"), &[("a", broken)], "{}");
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Composition(Composition::Fails { node, name, problems })]
                if node.as_str() == "sub"
                    && name == "a"
                    && matches!(
                        problems.as_slice(),
                        [CheckError::Unset { node: inner, key: yunta_core::ConfigKey::Coverage, .. }]
                            if inner.as_str() == "gate"
                    )
        ),
        "got: {errors:?}"
    );
}

/// What the parent mounts is what the child is born holding.
#[test]
fn a_composed_loop_given_its_tasks_by_a_mount_passes() {
    let child = "name: a\nnodes:\n  - { id: build, kind: loop, runner: r, until: all_tasks_complete, prompt: work }\n";
    let parent = r#"
name: parent
nodes:
  - { id: plan, kind: prompt, runner: r, prompt: p, artifacts: { produces: [tasks] } }
  - id: sub
    kind: workflow
    use: a
    depends_on: [plan]
    mounts:
      - artifact: { node: plan, kind: tasks }
"#;
    let config = "runners: { r: [{ adapter: mock, model: mock-model }] }";
    assert_eq!(refs_errors(parent, &[("a", child)], config), Vec::new());

    let unmounted = parent.replace(
        "    mounts:\n      - artifact: { node: plan, kind: tasks }\n",
        "",
    );
    let errors = refs_errors(&unmounted, &[("a", child)], config);
    assert!(
        matches!(
            errors.as_slice(),
            [CheckError::Composition(Composition::Fails { problems, .. })]
                if matches!(
                    problems.as_slice(),
                    [CheckError::Unanswerable(Unanswerable::LoopWithoutTasks { node, .. })]
                        if node.as_str() == "build"
                )
        ),
        "got: {errors:?}"
    );
}

/// A document a session hands over reaches the engine through the run
/// tools and nowhere else: an adapter that cannot mount them cannot run
/// the node, and that is known before the run.
#[test]
fn check_refuses_a_document_or_a_loop_on_an_adapter_without_run_tools() {
    for (node, declaration) in [
        (
            "{ id: plan, kind: prompt, runner: planner, prompt: p, artifacts: { produces: [tasks] } }",
            "artifacts.produces: [tasks]",
        ),
        (
            "{ id: build, kind: loop, runner: planner, until: all_tasks_complete, prompt: p }",
            "kind: loop",
        ),
    ] {
        let wf = asking_node(node);
        let config = config_with_runner("planner", 1);
        let refused: Vec<CheckError> = check_against(&wf, &config, &|_| {
            facts(yunta_core::Capabilities {
                stop_refusals: true,
                ..Default::default()
            })
        })
        .into_iter()
        .filter(|e| matches!(e, CheckError::CapabilityUnsupported { .. }))
        .collect();
        assert!(
            matches!(
                refused.as_slice(),
                [CheckError::CapabilityUnsupported { capability, field, .. }]
                    if *capability == yunta_core::Capability::RunTools && field == declaration
            ),
            "`{node}`: {refused:?}"
        );

        let allowed = check_against(&wf, &config, &|_| {
            facts(yunta_core::Capabilities {
                stop_refusals: true,
                ..only(yunta_core::Capability::RunTools)
            })
        });
        assert!(
            !allowed
                .iter()
                .any(|e| matches!(e, CheckError::CapabilityUnsupported { .. })),
            "{allowed:?}"
        );
    }
}

/// A run promoted into a later mode is born holding what the earlier
/// mode's nodes made. A read only that answers is a warning for the
/// workflow, which may well be meant that way, and a refusal for a run
/// started in the mode, which holds nothing of it.
#[test]
fn a_read_only_a_promotion_answers_warns_and_refuses_a_fresh_start_in_that_mode() {
    let yaml = format!(
        r#"name: w
modes:
  beta: {{ include: all }}
  followup: {{ include: [build, fix] }}
nodes:
  - {{ id: plan, kind: prompt, runner: r, prompt: p, artifacts: {{ produces: [tasks] }} }}
{LOOP}, depends_on: [plan] }}
  - {{ id: lint, kind: bash, run: "true", artifacts: {{ produces: [report.md] }} }}
  - id: fix
    kind: prompt
    runner: r
    prompt: p
    context: [{{ artifact: {{ node: lint, name: report.md }} }}]
"#
    );
    assert_eq!(
        source_errors(&yaml),
        Vec::new(),
        "the workflow is not refused"
    );

    let wf: Workflow = yunta_core::workflow::read::read(&yaml, std::path::Path::new("w.yaml"))
        .expect("a mode may read what an earlier mode keeps");
    assert_read_only_is_warned(&wf);
    assert_fresh_start_refused(&wf);
    assert_eq!(
        yunta_engine::check_mode_start(&wf, &"beta".parse().unwrap()),
        Vec::new()
    );
}

/// The two warnings a run promoted into `followup` carries: the loop `build`
/// reads the tasks an earlier mode made, and `fix` reads the artifact `lint`
/// made there.
fn assert_read_only_is_warned(wf: &Workflow) {
    let config: ConfigLayer = yunta_core::yaml::parse(SOURCES_CONFIG).unwrap();
    let warned: Vec<Caution> = check_warnings(wf, &config)
        .into_iter()
        .filter(|w| matches!(w, Caution::ReadOnlyThroughPromotion { .. }))
        .collect();
    assert!(
        matches!(
            warned.as_slice(),
            [
                Caution::ReadOnlyThroughPromotion {
                    place: Place::LoopTasks { node: looped },
                    mode: first_mode,
                    ..
                },
                Caution::ReadOnlyThroughPromotion {
                    place: Place::Field { node: reader, field },
                    mode: second_mode,
                    ..
                },
            ] if looped.as_str() == "build"
                && first_mode.as_str() == "followup"
                && reader.as_str() == "fix"
                && field == "context: artifact"
                && second_mode.as_str() == "followup"
        ),
        "{warned:?}"
    );
}

/// A run started in `followup` holds nothing an earlier mode made, so its loop
/// has no tasks and the source it reads is left out.
fn assert_fresh_start_refused(wf: &Workflow) {
    let refused = yunta_engine::check_mode_start(wf, &"followup".parse().unwrap());
    assert!(
        matches!(
            refused.as_slice(),
            [
                CheckError::Unanswerable(Unanswerable::LoopWithoutTasks { .. }),
                CheckError::Unanswerable(Unanswerable::SourceLeftOut { .. }),
            ]
        ),
        "{refused:?}"
    );
}

/// A `format:` rule whose command the project does not declare would leave
/// every write it covers unformatted, with nobody told: `check` says so,
/// with the declared command it most likely meant.
#[test]
fn a_format_rule_naming_an_undeclared_command_is_refused() {
    let wf: Workflow =
        yunta_core::yaml::parse("name: w\nnodes:\n  - { id: a, kind: bash, run: \"true\" }\n")
            .unwrap();
    let config: ConfigLayer = yunta_core::yaml::parse(
        "commands:\n  format: \"rustfmt\"\nformat:\n  - { paths: [\"**/*.rs\"], run: formt }\n",
    )
    .unwrap();

    let errors = check(&wf, &config);

    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CommandUnsetIn { field: "format", command, near }
                if command.as_str() == "formt" && near.as_deref() == Some("format")
        )),
        "{errors:?}"
    );
    let declared: ConfigLayer = yunta_core::yaml::parse(
        "commands:\n  format: \"rustfmt\"\nformat:\n  - { paths: [\"**/*.rs\"], run: format }\n",
    )
    .unwrap();
    assert!(!check(&wf, &declared)
        .iter()
        .any(|e| matches!(e, CheckError::CommandUnsetIn { .. })));
}

/// A command `baseline.held` names must be one the project declares, or
/// no task would ever be held to it.
#[test]
fn a_held_command_the_project_does_not_declare_is_refused() {
    let wf: Workflow =
        yunta_core::yaml::parse("name: w\nnodes:\n  - { id: a, kind: bash, run: \"true\" }\n")
            .unwrap();
    let config: ConfigLayer = yunta_core::yaml::parse(
        "commands:\n  lint: \"cargo clippy\"\nbaseline:\n  suite: \"cargo test\"\n  held: [lnt]\n",
    )
    .unwrap();

    let errors = check(&wf, &config);

    assert!(
        errors.iter().any(|e| matches!(
            e,
            CheckError::CommandUnsetIn { field: "baseline.held", command, near }
                if command.as_str() == "lnt" && near.as_deref() == Some("lint")
        )),
        "{errors:?}"
    );
}
