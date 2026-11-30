//! Verification gates: baseline and coverage compares, findings gates, how a node's end is recorded, the executor, command-permission denials, and events.jsonl.

use yunta_core::events::{
    BaselineOrigin, CommandOrigin, EngineFact, EventPayload, Failure, FindingSeverity, NodeEvent,
    NodeOutcome, NodeState, PauseReason, RedCheck, RunEvent, Timed,
};
use yunta_core::{ConfigKey, NodeId};
use yunta_engine::{RunReport, RunTerminal};
use yunta_testkit::{baselines, ApproveEverything, Bench, MOCK_CONFIG};

use crate::common;
use common::*;

#[path = "run_checks/typed.rs"]
mod typed;

/// A claude-code fixture that scripts no session, so a run reaches only its gates.
const NO_SESSIONS: &str = "dialect: claude-code\nsessions: []";

/// The node a pause stopped on, and the failure it stopped on. Any other
/// pause fails the test that asked for one.
fn failed(reason: PauseReason) -> (NodeId, Failure) {
    match reason {
        PauseReason::NodeFailed { node, failure } => (node, failure),
        other => panic!("expected a node to fail, got {other:?}"),
    }
}

/// The node a pause stopped on, and the sentence its failure is told in.
fn failed_in_a_sentence(reason: PauseReason) -> (NodeId, String) {
    let (node, failure) = failed(reason);
    (node, yunta_render::failure::sentence(&failure))
}

#[tokio::test]
async fn a_run_born_and_not_yet_woken_holds_no_baseline() {
    let bench = Bench::new();
    tokio::fs::write(bench.worktree.join("marker.txt"), "ok\n")
        .await
        .unwrap();

    let workflow = r#"
name: baseline-at-first-wake
nodes:
  - id: work
    kind: bash
    run: "true"
"#;

    // A birth states what the run is and what it holds. What its tree
    // already did is a measurement, and measuring is something an
    // invocation does — so a run that nobody has woken has none.
    bench
        .create(workflow, NO_SESSIONS, CONFIG_WITH_BASELINE)
        .await;

    assert!(
        bench.events().iter().all(|event| !matches!(
            event.payload(),
            Some(EventPayload::Run(RunEvent::BaselineCaptured(_)))
        )),
        "a birth measures nothing: {:#?}",
        bench.events()
    );
}

/// The workflow every baseline test drives: one node and the comparison
/// that reads the measurement, so what a log holds before the node is
/// what the wake itself did.
const ONE_NODE: &str = r#"
name: baseline-at-first-wake
nodes:
  - id: work
    kind: bash
    run: "true"
  - id: regressions
    kind: check
    builtin: baseline_compare
    depends_on: [work]
"#;

#[tokio::test]
async fn the_first_wake_measures_the_baseline_before_any_node() {
    let bench = Bench::new();
    tokio::fs::write(bench.worktree.join("marker.txt"), "ok\n")
        .await
        .unwrap();
    bench
        .create(ONE_NODE, NO_SESSIONS, CONFIG_WITH_BASELINE)
        .await;
    bench.wake().await;

    let events = bench.events();
    let measured = baselines(&events);
    assert_eq!(measured.len(), 1, "one measurement: {events:#?}");
    assert_eq!(measured[0].command, "cat marker.txt");
    assert_eq!(measured[0].results.exit_code, 0);
    assert_eq!(
        measured[0].origin,
        BaselineOrigin::Measured,
        "this run took the measurement itself"
    );

    let at = position_of(&events, |payload| {
        matches!(payload, EventPayload::Run(RunEvent::BaselineCaptured(_)))
    })
    .expect("the measurement is on the log");
    assert_eq!(
        events[at].node_id, None,
        "the measurement is the run's own fact, under no node"
    );
    assert!(
        position_of(&events, |payload| matches!(
            payload,
            EventPayload::Node(NodeEvent::Started(_))
        ))
        .is_some_and(|started| at < started),
        "the suite runs before the first node of the run: {events:#?}"
    );
    assert!(
        position_of(&events, |payload| matches!(
            payload,
            EventPayload::Run(RunEvent::Resumed(_))
        ))
        .is_none(),
        "a first wake is not a resume: {events:#?}"
    );
}

/// A suite is measured for what reads it: a run with no comparison, no
/// loop and nothing composed measures nothing, however the config names
/// one.
#[tokio::test]
async fn a_run_that_reads_no_measurement_measures_nothing() {
    let bench = Bench::new();
    let only_work = "name: only-work\nnodes:\n  - { id: work, kind: bash, run: \"true\" }\n";
    bench
        .create(only_work, NO_SESSIONS, CONFIG_WITH_BASELINE)
        .await;
    let RunReport { terminal, .. } = bench.wake().await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert!(baselines(&bench.events()).is_empty());
}

/// The log carries the tail of what the suite said; the bytes it hashes
/// stay with the run that measured, for a reader of a comparison.
#[tokio::test]
async fn the_measuring_run_keeps_everything_the_suite_wrote() {
    let bench = Bench::new();
    tokio::fs::write(bench.worktree.join("marker.txt"), "ok\n")
        .await
        .unwrap();
    let run_dir = bench
        .create(ONE_NODE, NO_SESSIONS, CONFIG_WITH_BASELINE)
        .await;
    bench.wake().await;

    let kept = tokio::fs::read(yunta_engine::run_dir::baseline_capture(&run_dir))
        .await
        .expect("the run keeps everything the suite wrote");
    assert_eq!(kept, b"ok\n");
    assert_eq!(
        baselines(&bench.events())[0].hash,
        yunta_core::sha256_hex(&kept),
        "the hash on the log names the bytes the run kept"
    );
}

/// What `node` closed with, as the sentence its `node_finished` states.
fn outcome_of(events: &[yunta_core::events::StoredEvent], node: &str) -> String {
    events
        .iter()
        .find_map(|event| match event.payload() {
            Some(EventPayload::Node(NodeEvent::Finished(payload)))
                if event.node_id.as_ref().is_some_and(|id| id.as_str() == node) =>
            {
                Some(yunta_render::outcome::sentence(&payload.outcome))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("`{node}` closed: {events:#?}"))
}

/// Where the first event whose payload satisfies `is` sits in `events`.
fn position_of(
    events: &[yunta_core::events::StoredEvent],
    is: impl Fn(&EventPayload) -> bool,
) -> Option<usize> {
    events
        .iter()
        .position(|event| event.payload().is_some_and(&is))
}

#[tokio::test]
async fn a_run_born_holding_documents_is_not_resumed_on_its_first_wake() {
    let bench = Bench::new();

    let workflow = r#"
name: born-holding
inputs:
  brief: { type: document, kind: findings }
nodes:
  - id: work
    kind: bash
    run: "true"
"#;
    let brief = bench.worktree.join("brief.yaml");
    tokio::fs::write(&brief, "findings: []\n").await.unwrap();

    let bench = bench.with_inputs(&[("brief", brief.to_str().expect("a utf-8 path"))]);
    bench.create(workflow, NO_SESSIONS, MOCK_CONFIG).await;
    bench.wake().await;

    assert!(
        bench.events().iter().all(|event| !matches!(
            event.payload(),
            Some(EventPayload::Run(RunEvent::Resumed(_)))
        )),
        "a birth writes as many events as the run was born holding, and none of them is a wake: {:#?}",
        bench.events()
    );
}

/// One measurement per lineage means one per run, however many times an
/// invocation picks the run back up.
/// A comparison the first wake waits for the measurement at, a gate it
/// stops at, then work and a second comparison. The first comparison
/// puts the measurement on the log before the gate: a measurement taken
/// aside that the pause stops records nothing, and the next wake takes it
/// for the first time.
const GATED_THEN_COMPARED: &str = r#"
name: measured-once
nodes:
  - id: measured
    kind: check
    builtin: baseline_compare
  - id: approve
    kind: gate
    assignee: lead
    depends_on: [measured]
  - id: work
    kind: bash
    depends_on: [approve]
    run: "true"
  - id: regressions
    kind: check
    builtin: baseline_compare
    depends_on: [work]
"#;

#[tokio::test]
async fn a_resumed_run_measures_nothing_again() {
    // An environment of its own, as a real run has: a wake takes in what
    // an earlier invocation answered only when its commands run the same.
    let bench = Bench::new().with_subprocess_vars(Vec::new());
    let (config, suite_runs) = counting_suite(&bench);

    // The gate has nobody to answer it on the first wake, so the run
    // pauses there; the second wake brings a surface that answers.
    let RunReport { terminal, .. } = bench
        .run_with_config(GATED_THEN_COMPARED, NO_SESSIONS, &config)
        .await;
    assert!(matches!(terminal, RunTerminal::Paused { .. }));
    assert_eq!(
        baselines(&bench.events()).len(),
        1,
        "the first wake measured before it paused: {:#?}",
        bench.events()
    );
    let RunReport { terminal, .. } = bench.wake_answering(&ApproveEverything::new("test")).await;
    assert_eq!(terminal, RunTerminal::Finished);

    let events = bench.events();
    assert_eq!(
        baselines(&events).len(),
        1,
        "the second wake finds the measurement held"
    );
    assert_eq!(
        outcome_of(&events, "regressions"),
        "no regression vs baseline (exit 0, reused: the suite already ran on this same tree)"
    );
    let ran = tokio::fs::read_to_string(&suite_runs)
        .await
        .expect("the suite ran at least once");
    assert_eq!(
        ran.lines().count(),
        1,
        "measured once, and each comparison on the same tree takes that answer"
    );
}

/// A run whose suite appends a line to a file outside the tree, so a
/// test can count how many times it ran.
fn counting_suite(bench: &Bench) -> (String, std::path::PathBuf) {
    let suite_runs = bench
        .worktree
        .parent()
        .expect("the worktree sits in the bench's world")
        .join("suite-runs");
    let config = format!(
        "{MOCK_CONFIG}baseline:\n  suite: \"echo . >> {}\"\n",
        suite_runs.display()
    );
    (config, suite_runs)
}

/// The suite a comparison runs is the invocation's to reuse: two
/// comparisons with nothing between them ask once, and the second says
/// where its answer came from.
#[tokio::test]
async fn two_baseline_compares_on_one_tree_run_the_suite_once_and_the_second_says_so() {
    let bench = Bench::new();
    let (config, suite_runs) = counting_suite(&bench);

    let workflow = r#"
name: compared-twice
nodes:
  - id: change
    kind: bash
    run: "echo changed > changed.txt"
  - id: first
    kind: check
    builtin: baseline_compare
    depends_on: [change]
  - id: second
    kind: check
    builtin: baseline_compare
    depends_on: [first]
"#;

    let RunReport { terminal, .. } = bench.run_with_config(workflow, NO_SESSIONS, &config).await;
    assert_eq!(terminal, RunTerminal::Finished);

    let events = bench.events();
    assert_eq!(
        outcome_of(&events, "first"),
        "no regression vs baseline (exit 0)"
    );
    assert_eq!(
        outcome_of(&events, "second"),
        "no regression vs baseline (exit 0, reused: the suite already ran on this same tree)"
    );

    let ran = tokio::fs::read_to_string(&suite_runs)
        .await
        .expect("the suite ran");
    assert_eq!(
        ran.lines().count(),
        2,
        "the measurement on the first wake, and one comparison the two nodes share"
    );
}

/// The measurement is the suite's answer on the tree the run opens on:
/// a comparison asked while nothing changed it runs no suite of its own.
#[tokio::test]
async fn a_compare_on_the_tree_the_run_measured_takes_the_measurement_s_answer() {
    let bench = Bench::new();
    let (config, suite_runs) = counting_suite(&bench);
    let workflow = r#"
name: compared-at-once
nodes:
  - id: compare
    kind: check
    builtin: baseline_compare
"#;

    let RunReport { terminal, .. } = bench.run_with_config(workflow, NO_SESSIONS, &config).await;
    assert_eq!(terminal, RunTerminal::Finished);

    assert_eq!(
        outcome_of(&bench.events(), "compare"),
        "no regression vs baseline (exit 0, reused: the suite already ran on this same tree)"
    );
    let ran = tokio::fs::read_to_string(&suite_runs)
        .await
        .expect("the suite ran");
    assert_eq!(ran.lines().count(), 1, "the measurement alone");
}

/// A suite that fails on the tree the run opens on gives a comparison
/// nothing that passed: the comparison says so, and running the suite
/// again could not change that answer.
#[tokio::test]
async fn a_comparison_under_a_red_measurement_says_nothing_could_be_compared_and_runs_nothing() {
    let bench = Bench::new();
    let suite_runs = bench
        .worktree
        .parent()
        .expect("the worktree sits in the bench's world")
        .join("suite-runs");
    let suite = format!("echo . >> {}; cat missing.txt", suite_runs.display());
    let config = format!("{MOCK_CONFIG}baseline:\n  suite: \"{suite}\"\n");

    let workflow = r#"
name: compared-against-red
nodes:
  - id: compare
    kind: check
    builtin: baseline_compare
"#;

    let RunReport { terminal, .. } = bench.run_with_config(workflow, NO_SESSIONS, &config).await;
    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        outcome_of(&bench.events(), "compare"),
        format!(
            "nothing to compare: `{suite}` was already red when the lineage measured it (exit 1)"
        )
    );
    let ran = tokio::fs::read_to_string(&suite_runs)
        .await
        .expect("the measurement ran the suite");
    assert_eq!(ran.lines().count(), 1, "only the measurement ran it");
}

#[tokio::test]
async fn baseline_compare_passes_while_the_suite_keeps_passing() {
    let bench = Bench::new();
    tokio::fs::write(bench.worktree.join("marker.txt"), "ok\n")
        .await
        .unwrap();

    let workflow = r#"
name: baseline-green
nodes:
  - id: no-regressions
    kind: check
    builtin: baseline_compare
"#;

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_BASELINE)
        .await;
    assert_eq!(terminal, RunTerminal::Finished);
}

#[tokio::test]
async fn coverage_gate_passes_when_measured_coverage_meets_the_threshold() {
    let bench = Bench::new();
    std::fs::write(bench.worktree.join("coverage.txt"), "lines: 92.5%\n").unwrap();

    let workflow = r#"
name: coverage-ok
nodes:
  - id: coverage
    kind: check
    builtin: coverage_gate
"#;

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_COVERAGE)
        .await;
    assert_eq!(terminal, RunTerminal::Finished);
}

#[tokio::test]
async fn findings_gate_fails_when_a_posted_finding_meets_max_severity() {
    let bench = Bench::new();

    let workflow = r#"
name: findings-gate
nodes:
  - id: review
    kind: prompt
    runner: executor
    prompt: "Review the changes."
    artifacts:
      produces: [findings]
  - id: gate
    kind: check
    builtin: findings_gate
    max_severity: major
    depends_on: [review]
"#;

    let fixture = review_session(&[(
        "f1",
        "blocking",
        "Unchecked error",
        "src/lib.rs:10",
        "The Result is discarded.",
    )]);

    let RunReport { terminal, state: _ } = bench.run(workflow, &fixture).await;
    match terminal {
        RunTerminal::Paused { reason } => {
            let (node, failure) = failed(reason);
            assert_eq!(node.as_str(), "gate");
            assert_eq!(
                failure,
                Failure::FindingsOpen {
                    at_or_above: FindingSeverity::Major,
                    open_findings: vec!["f1".into()],
                }
            );
            assert_eq!(
                yunta_render::failure::sentence(&failure),
                "1 finding at or above major: f1"
            );
        }
        other => panic!("expected the gate to pause the run, got {other:?}"),
    }
}

#[tokio::test]
async fn findings_gate_passes_when_no_finding_meets_max_severity() {
    let bench = Bench::new();

    let workflow = r#"
name: findings-gate-clean
nodes:
  - id: review
    kind: prompt
    runner: executor
    prompt: "Review the changes."
    artifacts:
      produces: [findings]
  - id: gate
    kind: check
    builtin: findings_gate
    max_severity: blocking
    depends_on: [review]
"#;

    let fixture = review_session(&[("f1", "minor", "Style nit", "src/lib.rs:10", "Naming.")]);

    let RunReport { terminal, state: _ } = bench.run(workflow, &fixture).await;
    assert_eq!(terminal, RunTerminal::Finished);
}

#[tokio::test]
async fn each_node_s_end_is_on_the_log_the_moment_it_ends() {
    let bench = Bench::new();

    let workflow = r#"
name: two-nodes
nodes:
  - id: write
    kind: bash
    run: "touch out.txt"
    description: "Writes the output file"
  - id: verify
    kind: bash
    run: "test -f out.txt"
    depends_on: [write]
"#;

    let RunReport { terminal, state } = bench.run(workflow, NO_SESSIONS).await;
    assert_eq!(terminal, RunTerminal::Finished);
    for node in ["write", "verify"] {
        assert!(
            matches!(
                state.nodes.state(node),
                Some(yunta_core::events::NodeState::Finished { outcome, .. })
                    if *outcome == NodeOutcome::Fact(EngineFact::ExitStatus { code: 0 })
            ),
            "{node}: {:?}",
            state.nodes.state(node)
        );
    }
}

#[tokio::test]
async fn an_executor_node_completes_the_full_cycle_with_a_dependency_free_python_script() {
    let bench = Bench::new();
    write_executable_script(
        &bench.worktree.join("probe.py"),
        r#"#!/bin/sh
input=$(cat)
threshold=$(printf '%s' "$input" | sed -n 's/.*"threshold":\([0-9]*\).*/\1/p')
run_dir=$(printf '%s' "$input" | sed -n 's/.*"run":{"dir":"\([^"]*\)".*/\1/p')
if [ -z "$run_dir" ]; then
    printf '%s\n' 'run.dir must be present in stdin' >&2
    exit 1
fi
printf '{"summary": "threshold was %s"}\n' "$threshold"
exit 0
"#,
    );

    let workflow = r#"
name: executor-happy-path
nodes:
  - id: probe
    kind: executor
    executor: probe
    with:
      threshold: 80
"#;

    let RunReport { terminal, state } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_EXECUTOR)
        .await;
    assert_eq!(terminal, RunTerminal::Finished);
    match state.nodes.state("probe") {
        Some(NodeState::Finished { outcome, .. }) => {
            assert_eq!(outcome, &NodeOutcome::Summary("threshold was 80".into()));
        }
        other => panic!("expected probe to finish, got {other:?}"),
    }
}

#[tokio::test]
async fn an_executor_node_that_exits_non_zero_fails_the_node_with_its_stderr() {
    let bench = Bench::new();
    write_executable_script(
        &bench.worktree.join("probe.py"),
        r#"#!/bin/sh
printf '%s\n' 'threshold not met' >&2
exit 1
"#,
    );

    let workflow = r#"
name: executor-failure
nodes:
  - id: probe
    kind: executor
    executor: probe
"#;

    let RunReport { terminal, state } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_EXECUTOR)
        .await;
    match terminal {
        RunTerminal::Paused {
            reason:
                PauseReason::NodeFailed {
                    node,
                    failure: Failure::Exited { exited },
                },
        } => {
            assert_eq!(node.as_str(), "probe");
            assert_eq!(exited.code, 1);
            assert_eq!(
                exited.origin,
                Some(CommandOrigin::Executor {
                    executor: "probe".into(),
                })
            );
        }
        other => panic!("expected the run to pause, got {other:?}"),
    }
    let Some(yunta_core::events::NodeState::Failed { failure, .. }) = state.nodes.state("probe")
    else {
        panic!("`probe` failed: {state:?}");
    };
    assert_eq!(
        failure.tail(),
        ["threshold not met"],
        "what it printed is its evidence"
    );
}

#[tokio::test]
async fn an_executor_node_that_exits_non_zero_saying_nothing_is_named_by_its_code_alone() {
    // A probe that signals only through its exit code is the ordinary
    // case; the node's failure names the code and stops there, with no
    // colon promising a reason the executor never gave.
    let bench = Bench::new();
    write_executable_script(
        &bench.worktree.join("probe.py"),
        r#"#!/bin/sh
exit 3
"#,
    );

    let workflow = r#"
name: executor-silent-failure
nodes:
  - id: probe
    kind: executor
    executor: probe
"#;

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_EXECUTOR)
        .await;
    match terminal {
        RunTerminal::Paused {
            reason:
                PauseReason::NodeFailed {
                    node,
                    failure: Failure::Exited { exited },
                },
        } => {
            assert_eq!(node.as_str(), "probe");
            assert_eq!(exited.code, 3);
            assert_eq!(
                exited.origin,
                Some(CommandOrigin::Executor {
                    executor: "probe".into(),
                })
            );
        }
        other => panic!("expected the run to pause, got {other:?}"),
    }
}

#[tokio::test]
async fn an_executor_node_that_exceeds_its_timeout_fails_with_a_diagnostic() {
    let bench = Bench::new();
    write_executable_script(
        &bench.worktree.join("probe.py"),
        r#"#!/bin/sh
exec tail -f /dev/null
"#,
    );

    let workflow = r#"
name: executor-timeout
nodes:
  - id: probe
    kind: executor
    executor: probe
    timeout_seconds: 1
"#;

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_EXECUTOR)
        .await;
    match terminal {
        RunTerminal::Paused { reason } => {
            let (node, failure) = failed(reason);
            assert_eq!(node.as_str(), "probe");
            assert_eq!(
                failure,
                Failure::TimedOut {
                    after_ms: 1000,
                    timed: Timed::Executor {
                        executor: "probe".into(),
                    },
                }
            );
            assert_eq!(
                yunta_render::failure::sentence(&failure),
                "executor `probe` exceeded its 1s timeout"
            );
        }
        other => panic!("expected the run to pause, got {other:?}"),
    }
}

#[tokio::test]
async fn an_executor_node_referencing_an_unregistered_name_fails_with_a_diagnostic() {
    let bench = Bench::new();

    let workflow = r#"
name: executor-unregistered
nodes:
  - id: probe
    kind: executor
    executor: does-not-exist
"#;

    let RunReport { terminal, state: _ } = bench.run(workflow, NO_SESSIONS).await;
    match terminal {
        RunTerminal::Paused {
            reason:
                PauseReason::NodeFailed {
                    failure:
                        Failure::Unset {
                            unset: ConfigKey::Executor { executor },
                        },
                    ..
                },
        } => assert_eq!(executor.as_str(), "does-not-exist"),
        other => panic!("expected the run to pause, got {other:?}"),
    }
}

#[tokio::test]
async fn a_template_built_command_that_violates_at_runtime_fails_the_node_citing_the_rule() {
    // The YAML text alone never matches the denied pattern — the
    // violation only exists after {{run.worktree}} renders. The static
    // scan can't see it; the runtime moment must.
    let bench = Bench::new();
    let marked = bench.worktree.join("forbidden-marker");
    std::fs::create_dir_all(&marked).unwrap();

    let workflow = r#"
name: runtime-violation
nodes:
  - id: sneaky
    kind: bash
    run: "ls {{run.worktree}}/forbidden-marker"
"#;

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_DENY)
        .await;
    match terminal {
        RunTerminal::Paused { reason } => {
            let (node, outcome) = failed_in_a_sentence(reason);
            assert_eq!(node.as_str(), "sneaky");
            assert!(
                outcome.contains("forbidden-marker") && outcome.contains("denied"),
                "must cite the rule: {outcome}"
            );
        }
        other => panic!("expected the run to pause on the violation, got {other:?}"),
    }
}

#[tokio::test]
async fn a_denied_hook_command_fails_the_node_even_with_on_failure_warn() {
    // Governance is not a hook outcome: `on_failure: warn` downgrades a
    // hook's own failure, never a permission violation — otherwise any
    // hook could opt out of the permission model.
    let bench = Bench::new();

    let workflow = r#"
name: hook-violation
nodes:
  - id: build
    kind: bash
    run: "true"
    hooks:
      before:
        - run: "echo forbidden-marker"
          on_failure: warn
"#;

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, NO_SESSIONS, CONFIG_WITH_DENY)
        .await;
    match terminal {
        RunTerminal::Paused { reason } => {
            let (node, outcome) = failed_in_a_sentence(reason);
            assert_eq!(node.as_str(), "build");
            assert_eq!(
                outcome,
                "command `echo forbidden-marker` matches denied pattern `*forbidden-marker*` (permissions.commands.deny)"
            );
        }
        other => panic!("expected the run to pause, got {other:?}"),
    }
}

#[tokio::test]
async fn a_denied_task_criterion_blocks_the_task_citing_the_rule() {
    let bench = Bench::new();

    let workflow = r#"
name: criterion-violation
nodes:
  - id: plan
    kind: prompt
    runner: planner
    prompt: "Write the tasks document."
    artifacts:
      produces: [tasks]
  - id: implement
    kind: loop
    runner: executor
    depends_on: [plan]
    until: all_tasks_complete
    prompt: "Do the task."
"#;

    let fixture = plan_session(&format!(
        "tasks:\n{}",
        task_yaml("T001", "Task", "out.txt", "test -f forbidden-marker")
    ));

    let RunReport { terminal, state: _ } = bench
        .run_with_config(workflow, &fixture, CONFIG_WITH_DENY)
        .await;
    match terminal {
        RunTerminal::Paused { reason } => {
            let words = yunta_render::pause::sentence(&reason);
            assert!(
                words.contains("denied"),
                "the blocked task must cite the rule: {words}"
            );
        }
        other => panic!("expected the run to pause, got {other:?}"),
    }
}

#[tokio::test]
async fn a_node_with_network_false_is_never_blocked_by_the_engine() {
    // A test that documents the limit, not a bug:
    // `network: false` is declarative; the engine runs the command anyway.
    let bench = Bench::new();

    let workflow = r#"
name: network-declarative
nodes:
  - id: declared-offline
    kind: bash
    run: "echo simulating-a-network-call"
    network: false
"#;

    let RunReport { terminal, state: _ } = bench.run(workflow, NO_SESSIONS).await;
    assert_eq!(
        terminal,
        RunTerminal::Finished,
        "network: false activates no sandbox — policy, not capability"
    );
}

#[tokio::test]
async fn a_denied_executor_path_fails_the_node_citing_the_rule() {
    let bench = Bench::new();
    write_executable_script(
        &bench.worktree.join("probe.py"),
        "#!/bin/sh\nprintf '%s\\n' '{}'\n",
    );

    let workflow = r#"
name: executor-denied
nodes:
  - id: probe
    kind: executor
    executor: probe
"#;

    let config = r#"
runners:
  executor:
    - { adapter: mock, model: mock-model }
skills:
  executors:
    - { name: probe, kind: binary, path: probe.py }
permissions:
  commands:
    deny: ["*probe.py"]
"#;

    let RunReport { terminal, state: _ } =
        bench.run_with_config(workflow, NO_SESSIONS, config).await;
    match terminal {
        RunTerminal::Paused { reason } => {
            let (node, outcome) = failed_in_a_sentence(reason);
            assert_eq!(node.as_str(), "probe");
            assert_eq!(
                outcome,
                format!(
                    "command `{}` matches denied pattern `*probe.py` (permissions.commands.deny)",
                    bench.worktree.join("probe.py").display()
                )
            );
        }
        other => panic!("expected the run to pause, got {other:?}"),
    }
}

#[tokio::test]
async fn events_jsonl_is_written_at_run_dir_when_the_run_finishes() {
    let bench = Bench::new();

    let workflow = r#"
name: single-node
nodes:
  - id: only
    kind: bash
    run: "true"
"#;

    let RunReport { terminal, state } = bench.run(workflow, NO_SESSIONS).await;
    assert_eq!(terminal, RunTerminal::Finished);

    let jsonl = std::fs::read_to_string(bench.run_dir().join("events.jsonl")).unwrap();
    let round_tripped: Vec<yunta_core::events::StoredEvent> = jsonl
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // The export carries the run's own close, which the report the run
    // hands back was taken just before: what has to round-trip is every
    // node's state, and then the close on top of it.
    let exported = yunta_replay::RunState::replay(&round_tripped);
    let states = |ledger: &yunta_core::events::NodeLedger| {
        ledger
            .iter()
            .map(|(id, record)| (id.clone(), record.state.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(states(&exported.nodes), states(&state.nodes));
    assert_eq!(
        exported.run.finished().map(|finished| finished.terminal),
        Some(yunta_core::events::TerminalState::Done)
    );
    assert!(
        jsonl.contains("\"kind\":\"run_finished\""),
        "the closing event itself must be included in the export"
    );
}

#[tokio::test]
async fn events_jsonl_is_also_written_when_the_run_pauses() {
    let bench = Bench::new();

    let workflow = r#"
name: no-runner
nodes:
  - id: plan
    kind: prompt
    prompt: "plan it"
"#;

    let RunReport { terminal, state: _ } = bench.run(workflow, NO_SESSIONS).await;
    match terminal {
        RunTerminal::Paused { .. } => {}
        other => panic!("expected the run to pause, got {other:?}"),
    }

    let jsonl = std::fs::read_to_string(bench.run_dir().join("events.jsonl")).unwrap();
    assert!(
        jsonl.contains("\"kind\":\"run_paused\""),
        "a paused run's export must include the pause itself"
    );
}
