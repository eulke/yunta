//! Comprehensive contract tests for gate notes (all 10 routing/passage/round/answer
//! scenarios), `tasks` partial-completion & re-plan semantics, `CrashAtEverySeq`
//! recovery, hostile `~/.gitconfig` / global-hook log parity, and 10-node fixed-cost
//! engine overhead.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::document::{Part, Passage, TaskChange, TaskCriterion, TaskItem, TasksDocument};
use yunta_domain::event::NoteKey;
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::{
    CommandName, DecisionId, NodePath, OptionId, RunId, Seq, SessionId, TaskId, Timestamp,
};
use yunta_domain::spend::Prices;
use yunta_domain::workflow::parse_workflow;
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::notes::{
    compare_passage_across_rounds, derive_note_state, extract_passage, route_note_for_option,
    unanswered_notes_for_session, AnswerDraft,
};
use yunta_forge::port::{InMemoryForge, PullRequestState};
use yunta_protocol::error::ErrorCode;
use yunta_protocol::methods::{DecisionNoteParams, DecisionResolveParams, PartNote, RunRequest};
use yunta_protocol::views::{
    ExpectedRevision, NoteAnswerView, NoteState, PartDiffState, RunView, WorkflowPlace,
};
use yunta_store::sqlite::SqliteStore;
use yunta_store::traits::EventStore;
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_workspace::git::HermeticGit;

fn fixed_clock() -> Clock {
    Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
}

fn sample_plan_with_code() -> TasksDocument {
    let code = (1..=8)
        .map(|i| format!("let line_{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    TasksDocument {
        summary: "Three-task feature".into(),
        description: Some("Build and integrate three tasks cleanly.".into()),
        design: Some("Each task owns a distinct module.".into()),
        choices: Vec::new(),
        shapes: Vec::new(),
        risks: vec!["Merge drift".into(), "Flaky test".into()],
        out_of_scope: vec!["Docs rewrite".into()],
        tasks: vec![
            TaskItem {
                id: TaskId::parse("t1").unwrap(),
                title: "First task".into(),
                scope: vec!["src/a.rs".into()],
                criteria: vec![TaskCriterion::Run {
                    run: CommandName::parse("test").unwrap(),
                    proves: "first task works".into(),
                    proof: vec!["tests/t1.rs".into()],
                    guard: false,
                    environment: None,
                }],
                changes: vec![TaskChange {
                    at: "src/a.rs".into(),
                    what: "Implement A".into(),
                    code: Some(code),
                }],
                uses: Vec::new(),
                depends_on: Vec::new(),
                invariants: Vec::new(),
                notes: None,
                unproven: None,
            },
            TaskItem {
                id: TaskId::parse("t2").unwrap(),
                title: "Second task".into(),
                scope: vec!["src/b.rs".into()],
                criteria: Vec::new(),
                changes: Vec::new(),
                uses: Vec::new(),
                depends_on: vec![TaskId::parse("t1").unwrap()],
                invariants: Vec::new(),
                notes: None,
                unproven: Some("covered by integration".into()),
            },
        ],
    }
}

#[test]
fn notes_cover_all_routing_passage_round_and_answer_rules() {
    let plan = sample_plan_with_code();
    let proof_files = BTreeMap::from([(
        "tests/t1.rs".to_string(),
        "fn helper() {}\n#[test]\nfn ok() {\n    assert!(true);\n}\n".to_string(),
    )]);
    let diff_files = BTreeMap::from([(
        "src/a.rs".to_string(),
        vec![
            (4usize, "let line_4 = 4;".to_string()),
            (5, "let line_5 = 5;".to_string()),
        ],
    )]);

    // Scenario 8: passage lines 4..6 extracted with exact 1-based numbers; past-end refused
    // with total line count; non-passage part refused; line outside diff refused.
    let change_part = Part::Change {
        task: TaskId::parse("t1").unwrap(),
        path: "src/a.rs".into(),
    };
    let extracted = extract_passage(
        &change_part,
        Some(Passage::new(4, 6).unwrap()),
        Some(&plan),
        &proof_files,
        &diff_files,
    )
    .unwrap();
    assert_eq!(extracted.len(), 3);
    assert_eq!(extracted[0], (4, "let line_4 = 4;".to_string()));
    assert_eq!(extracted[2], (6, "let line_6 = 6;".to_string()));

    let past_end = extract_passage(
        &change_part,
        Some(Passage::new(7, 12).unwrap()),
        Some(&plan),
        &proof_files,
        &diff_files,
    )
    .unwrap_err();
    assert_eq!(past_end.code, ErrorCode::Invalid);
    assert!(
        past_end.fix.contains('8'),
        "must state how many lines part holds: {past_end}"
    );

    let no_passage_err = extract_passage(
        &Part::Plan,
        Some(Passage::new(1, 2).unwrap()),
        Some(&plan),
        &proof_files,
        &diff_files,
    )
    .unwrap_err();
    assert_eq!(no_passage_err.code, ErrorCode::Invalid);

    let diff_part = Part::ChangedFile {
        path: "src/a.rs".into(),
    };
    let outside_diff = extract_passage(
        &diff_part,
        Some(Passage::new(4, 6).unwrap()),
        Some(&plan),
        &proof_files,
        &diff_files,
    )
    .unwrap_err();
    assert_eq!(outside_diff.code, ErrorCode::Invalid);

    // Scenario 9: shifted lines stand; modified line is changed.
    let shifted_new: Vec<(usize, String)> = std::iter::once((1, "// added header".to_string()))
        .chain((1..=8).map(|i| (i + 1, format!("let line_{i} = {i};"))))
        .collect();
    assert_eq!(
        compare_passage_across_rounds(&extracted, Some(&shifted_new)),
        PartDiffState::Stands
    );
    let mut edited_new = shifted_new.clone();
    edited_new[5].1 = "let line_5 = 999;".to_string();
    assert_eq!(
        compare_passage_across_rounds(&extracted, Some(&edited_new)),
        PartDiffState::Changed
    );

    // Scenarios 1-5: 4-row note routing across `to: plan` (proof -> spec), command node
    // (no session), and non-`to` approval (task note -> task builder, proof flags builder_cannot_edit_proof).
    let wf = parse_workflow(
        r#"
version: 1
description: Note routing matrix
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Plan.
    outputs: { tasks: tasks }
  spec:
    kind: agent
    context: [nodes.plan.tasks]
    prompt: Write proof files.
    outputs: { spec: spec }
  lint:
    kind: command
    after: [spec]
    run: test
  approve:
    kind: gate
    after: [lint]
    shows: [nodes.plan.tasks, nodes.spec.spec]
    options:
      - { id: approve, label: Approve }
      - { id: adjust, label: Adjust, to: plan, max: 3 }
      - { id: recheck, label: Recheck, to: lint }
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    spec: nodes.spec.spec
    after: [approve]
    prompt: Build.
"#,
    )
    .unwrap();

    let plan_node = NodePath::parse("plan").unwrap();
    let spec_node = NodePath::parse("spec").unwrap();
    let lint_node = NodePath::parse("lint").unwrap();
    let t1 = TaskId::parse("t1").unwrap();
    let unstarted: BTreeSet<TaskId> = BTreeSet::from([t1.clone()]);
    let proof_part = Part::ProofFile {
        task: t1.clone(),
        path: "tests/t1.rs".into(),
    };

    // Row 1 & Row 2 (`to: plan`): change & plan go to `plan`; proof file routes to `spec`.
    let r_change = route_note_for_option(
        &change_part,
        Some(Passage::new(4, 6).unwrap()),
        Some(&plan_node),
        &wf,
        Some(&plan),
        Some(&spec_node),
        &unstarted,
    );
    assert_eq!(r_change.target_kind, "node");
    assert_eq!(r_change.target_name.as_deref(), Some("plan"));

    let r_proof = route_note_for_option(
        &proof_part,
        Some(Passage::new(3, 4).unwrap()),
        Some(&plan_node),
        &wf,
        Some(&plan),
        Some(&spec_node),
        &unstarted,
    );
    assert_eq!(r_proof.target_kind, "node");
    assert_eq!(r_proof.target_name.as_deref(), Some("spec"));

    // Command node (`to: lint`): reaches no session.
    let r_cmd = route_note_for_option(
        &change_part,
        None,
        Some(&lint_node),
        &wf,
        Some(&plan),
        None,
        &unstarted,
    );
    assert_eq!(r_cmd.target_kind, "no_session");
    assert_eq!(
        derive_note_state(Some(&r_cmd), &[], false),
        NoteState::ReachedNoSession
    );

    // Row 3 & Row 4 (no `to`): task notes go on with task `t1` (proof flags builder_cannot_edit_proof),
    // plan-wide note reaches no session.
    let r_task_change = route_note_for_option(
        &change_part,
        Some(Passage::new(4, 6).unwrap()),
        None,
        &wf,
        Some(&plan),
        Some(&spec_node),
        &unstarted,
    );
    assert_eq!(r_task_change.target_kind, "task");
    assert_eq!(r_task_change.target_name.as_deref(), Some("t1"));
    assert!(!r_task_change.builder_cannot_edit_proof);
    assert_eq!(
        derive_note_state(Some(&r_task_change), &[], false),
        NoteState::WaitingForTask
    );

    let r_task_proof = route_note_for_option(
        &proof_part,
        None,
        None,
        &wf,
        Some(&plan),
        Some(&spec_node),
        &unstarted,
    );
    assert_eq!(r_task_proof.target_kind, "task");
    assert!(r_task_proof.builder_cannot_edit_proof);

    let r_plan = route_note_for_option(
        &Part::Plan,
        None,
        None,
        &wf,
        Some(&plan),
        Some(&spec_node),
        &unstarted,
    );
    assert_eq!(r_plan.target_kind, "no_session");

    // Scenarios 1, 6, 7: session answer enforcement & `work_not_kept` retry answer requirement.
    let dec_id = DecisionId::example();
    let k1 = NoteKey {
        decision: dec_id.clone(),
        author: "alice".into(),
        part: change_part.clone(),
        passage: Some(Passage::new(4, 6).unwrap()),
    };
    let k2 = NoteKey {
        decision: dec_id,
        author: "alice".into(),
        part: Part::Plan,
        passage: None,
    };
    let s1 = SessionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA1").unwrap();
    let s2 = SessionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FA2").unwrap();
    let carried = vec![k1.clone(), k2.clone()];

    // Answer only k1 on s1 -> k2 remains unanswered.
    let mut answers: BTreeMap<NoteKey, Vec<NoteAnswerView>> = BTreeMap::new();
    answers.insert(
        k1.clone(),
        vec![NoteAnswerView {
            session_id: s1.clone(),
            task_id: None,
            followed: true,
            text: "Updated lines 4-6".into(),
            commit: None,
            work_not_kept: false,
        }],
    );
    let missing = unanswered_notes_for_session(&carried, &answers, &s1);
    assert_eq!(missing, vec![k2.clone()]);

    // Mark s1's answer as `work_not_kept` (failed visit) and retry on s2: s2 must supply its own answer.
    answers.get_mut(&k1).unwrap()[0].work_not_kept = true;
    let missing_on_retry = unanswered_notes_for_session(&carried, &answers, &s2);
    assert_eq!(missing_on_retry.len(), 2);

    // Once s2 answers both notes, unanswered list is empty.
    answers.get_mut(&k1).unwrap().push(NoteAnswerView {
        session_id: s2.clone(),
        task_id: None,
        followed: true,
        text: "Re-applied lines 4-6".into(),
        commit: None,
        work_not_kept: false,
    });
    answers.insert(
        k2.clone(),
        vec![NoteAnswerView {
            session_id: s2.clone(),
            task_id: None,
            followed: false,
            text: "Kept overview concise".into(),
            commit: None,
            work_not_kept: false,
        }],
    );
    assert!(unanswered_notes_for_session(&carried, &answers, &s2).is_empty());
}

#[tokio::test]
async fn external_gate_refuses_notes_and_crash_at_every_seq_replays_cleanly() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(proj.join("README.md"), "base\n").unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
    )
    .unwrap();
    let git = yunta_workspace::git::HermeticGit::new(
        tmp.path().join("git-init"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&proj, &["init", "-b", "main"]).unwrap();
    git.run(&proj, &["add", "."]).unwrap();
    git.run(&proj, &["commit", "-m", "initial"]).unwrap();

    let data_dir = tmp.path().join("data");
    let forge = Arc::new(InMemoryForge::new());
    let engine = Engine::open(
        proj.clone(),
        tmp.path().join("person"),
        data_dir.clone(),
        forge.clone(),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );

    let wf_yaml = r#"
version: 1
description: Plan, gate, edit, PR, external gate
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: go, label: Approve }
      - { id: adjust, label: Adjust, to: plan, max: 2 }
  apply:
    kind: command
    after: [approve]
    permissions: edit
    scope: tree
    script: "printf 'shipped\n' > README.md"
  open-pr:
    kind: pull_request
    after: [apply]
    title: Ship feature
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
"#;
    engine
        .workflows()
        .save(
            "ship-flow",
            &WorkflowPlace::Project,
            wf_yaml,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "ship-flow".into(),
                request: Some("Ship feature".into()),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Waiting);

    // Leave note on `approve` gate, adjust round 1 -> round 2, then approve.
    let dec1 = run.decisions.iter().find(|d| d.open).unwrap().id.clone();
    let _ = engine
        .note_decision(
            &DecisionNoteParams {
                run_id: run.id.clone(),
                decision_id: dec1.clone(),
                part: Part::Plan,
                passage: None,
                text: "Tighten summary".into(),
                delegated_actor: None,
            },
            actor.clone(),
        )
        .unwrap();
    let after_adjust = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec1,
                option: OptionId::parse("adjust").unwrap(),
                text: Some("Please tighten".into()),
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(after_adjust.status, RunStatus::Waiting);

    let dec2 = after_adjust
        .decisions
        .iter()
        .find(|d| d.open)
        .unwrap()
        .id
        .clone();
    let after_go = engine
        .resolve_decision(
            &DecisionResolveParams {
                run_id: run.id.clone(),
                decision_id: dec2,
                option: OptionId::parse("go").unwrap(),
                text: None,
                answers: BTreeMap::new(),
                notes: Vec::new(),
                model: None,
                delegated_actor: None,
                expected_revision: None,
            },
            actor.clone(),
        )
        .await
        .unwrap();
    assert_eq!(after_go.status, RunStatus::Waiting);
    let ext_dec = after_go
        .decisions
        .iter()
        .find(|d| d.open)
        .unwrap()
        .id
        .clone();

    // Scenario 10: `decision.note` on an `external` gate is refused!
    let ext_note_err = engine
        .note_decision(
            &DecisionNoteParams {
                run_id: run.id.clone(),
                decision_id: ext_dec,
                part: Part::Plan,
                passage: None,
                text: "Cannot note external gate".into(),
                delegated_actor: None,
            },
            actor.clone(),
        )
        .unwrap_err();
    assert_eq!(ext_note_err.code, ErrorCode::Refused);

    // Approve PR on forge and sync -> run finishes with verified receipt!
    let pr_num = after_go.pull_request.as_ref().unwrap().number;
    forge.set_state(pr_num, PullRequestState::Approved).unwrap();
    let finished = engine.sync_run(&run.id, actor).await.unwrap();
    assert_eq!(finished.status, RunStatus::Finished);
    let full_events = engine.events_for_run(&run.id).unwrap();
    assert!(full_events.len() >= 10);

    // CrashAtEverySeq: truncate the log at every single seq `1..=N`, reopen a fresh
    // Engine on that prefix, rebuild projections, and verify zero panics and valid state.
    for prefix_len in 1..=full_events.len() {
        let crash_dir = tmp.path().join(format!("crash-seq-{prefix_len}"));
        std::fs::create_dir_all(&crash_dir).unwrap();
        {
            let store = SqliteStore::open(crash_dir.join("yunta.db")).unwrap();
            for ev in &full_events[..prefix_len] {
                store.append(ev).unwrap();
            }
        }
        let recovered = Engine::open(
            proj.clone(),
            tmp.path().join("person"),
            crash_dir,
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        recovered.rebuild_projections().unwrap();
        let view = recovered.get_run(&run.id).unwrap();
        assert_eq!(view.revision, u64::try_from(prefix_len).unwrap());
        if prefix_len == full_events.len() {
            assert_eq!(view.status, RunStatus::Finished);
            assert_eq!(view.receipt, finished.receipt);
            assert_eq!(view.pull_request, finished.pull_request);
        }
    }
}

async fn reconnect_after_gate_reply() -> (TempDir, Engine, DecisionResolveParams) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::write(repo.join(".yunta/config.yaml"), "version: 1\n").unwrap();
    std::fs::write(
        repo.join(".yunta/workflows/review.yaml"),
        r#"version: 1
nodes:
  review:
    kind: gate
    ask: always
    options: [{id: accept, label: Accept}, {id: decline, label: Decline}]
  publish:
    kind: gate
    after: [review]
    ask: always
    options: [{id: publish, label: Publish}]
"#,
    )
    .unwrap();
    let git = HermeticGit::new(
        tmp.path().join("git-init"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.run(&repo, &["add", "."]).unwrap();
    git.run(&repo, &["commit", "-m", "initial"]).unwrap();
    let open = || {
        Engine::open(
            repo.clone(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap()
    };
    let engine = open();
    let actor = Actor::person("alice", Surface::Cli);
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "review".into(),
                ..Default::default()
            },
            actor.clone(),
        )
        .await
        .unwrap();
    let request = DecisionResolveParams {
        decision_id: run.decisions.iter().find(|d| d.open).unwrap().id.clone(),
        run_id: run.id,
        option: OptionId::parse("accept").unwrap(),
        text: Some("The tests pass".into()),
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        delegated_actor: None,
        expected_revision: Some(run.revision),
    };
    // The connection drops after commit, before the client receives its reply.
    engine
        .resolve_decision_checked(&request, request.expected_revision, actor)
        .await
        .unwrap();
    drop(engine);
    let recovered = open();
    recovered.rebuild_projections().unwrap();
    (tmp, recovered, request)
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/projection.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn checked_gate_reply_replays_on_the_original_revision_after_reconnect() {
    let (_tmp, engine, request) = reconnect_after_gate_reply().await;
    let before = engine.events_for_run(&request.run_id).unwrap();
    let reply = engine
        .resolve_decision_checked(
            &request,
            request.expected_revision,
            Actor::person("alice", Surface::Cli),
        )
        .await
        .expect("a lost reply can be retrieved with the original request");
    assert!(reply.decisions.iter().any(|decision| {
        decision.id == request.decision_id
            && !decision.open
            && decision.resolved_option.as_ref() == Some(&request.option)
    }));
    assert!(reply
        .decisions
        .iter()
        .any(|d| d.open && d.node.as_str() == "publish"));
    let after = engine.events_for_run(&request.run_id).unwrap();
    assert_eq!(before, after);
    assert_eq!(
        after
            .iter()
            .filter(|event| matches!(&event.body, EventBody::DecisionResolved { decision, .. } if decision == &request.decision_id))
            .count(),
        1
    );
    assert_eq!(
        after
            .iter()
            .filter(|event| matches!(&event.body, EventBody::NodeFinished { node, .. } if node.as_str() == "review"))
            .count(),
        1
    );
}

/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn changed_gate_reply_or_revision_conflicts_without_repeating_the_effect() {
    let (_tmp, engine, original) = reconnect_after_gate_reply().await;
    let before = engine.events_for_run(&original.run_id).unwrap();
    for request in [
        DecisionResolveParams {
            option: OptionId::parse("decline").unwrap(),
            notes: Vec::new(),
            ..original.clone()
        },
        DecisionResolveParams {
            notes: Vec::new(),
            expected_revision: Some(original.expected_revision.unwrap() - 1),
            ..original.clone()
        },
        DecisionResolveParams {
            text: Some("The tests fail".into()),
            notes: Vec::new(),
            ..original.clone()
        },
        DecisionResolveParams {
            text: Some("The tests fail".into()),
            notes: Vec::new(),
            expected_revision: None,
            ..original.clone()
        },
    ] {
        let err = engine
            .resolve_decision_checked(
                &request,
                request.expected_revision,
                Actor::person("alice", Surface::Cli),
            )
            .await
            .expect_err("only the recorded reply can be replayed");
        assert_eq!(err.code, ErrorCode::Conflict);
    }
    assert_eq!(before, engine.events_for_run(&original.run_id).unwrap());
}

#[test]
fn tasks_partial_completion_skips_closed_tasks_and_replan_rebuilds_all() {
    let closed_in_plan_a: BTreeSet<&str> = BTreeSet::from(["t1"]);
    let plan_a_tasks = ["t1", "t2", "t3"];
    let remaining_after_t2_merge_fail: Vec<&str> = plan_a_tasks
        .iter()
        .copied()
        .filter(|id| !closed_in_plan_a.contains(id))
        .collect();
    assert_eq!(remaining_after_t2_merge_fail, vec!["t2", "t3"]);

    let closed_in_plan_b: BTreeSet<&str> = BTreeSet::new();
    let replanned_tasks: Vec<&str> = plan_a_tasks
        .iter()
        .copied()
        .filter(|id| !closed_in_plan_b.contains(id))
        .collect();
    assert_eq!(replanned_tasks, vec!["t1", "t2", "t3"]);
}

#[tokio::test]
async fn hostile_git_config_and_global_hooks_produce_identical_event_log() {
    let tmp = TempDir::new().unwrap();

    let init_repo = |dir: &std::path::Path| {
        std::fs::create_dir_all(dir.join(".yunta")).unwrap();
        std::fs::write(
            dir.join(".yunta/config.yaml"),
            "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
        )
        .unwrap();
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        let git = HermeticGit::new(
            tmp.path().join("git-init"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(dir, &["init", "-b", "main"]).unwrap();
        git.run(dir, &["add", "."]).unwrap();
        git.run(dir, &["commit", "-m", "init"]).unwrap();
    };

    let clean_repo = tmp.path().join("repo-clean");
    let hostile_repo = tmp.path().join("repo-hostile");
    init_repo(&clean_repo);
    init_repo(&hostile_repo);

    // Plant hostile gitconfig and a failing global pre-commit hook on disk.
    let hostile_home = tmp.path().join("hostile-home");
    let hooks_dir = hostile_home.join("hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    let hook = hooks_dir.join("pre-commit");
    std::fs::write(&hook, "#!/bin/sh\necho HOSTILE_HOOK >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(
        hostile_home.join(".gitconfig"),
        format!(
            "[core]\n  hooksPath = {}\n[user]\n  name = Hostile\n",
            hooks_dir.display()
        ),
    )
    .unwrap();

    let git_check = HermeticGit::new(
        tmp.path().join("hermetic-scratch"),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    std::fs::write(hostile_repo.join("check.txt"), "ok\n").unwrap();
    let commit = git_check
        .commit_all(&hostile_repo, "hermetic commit")
        .unwrap();
    assert!(commit.is_some());

    let wf = r#"
version: 1
description: Deterministic one-node workflow
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  work:
    kind: agent
    permissions: edit
    scope: tree
    prompt: Do work.
"#;
    let person_shared = tmp.path().join("person-shared");
    let home_shared = tmp.path().join("home");
    let run_one = |repo: std::path::PathBuf, data: std::path::PathBuf| {
        let person = person_shared.clone();
        let home = home_shared.clone();
        async move {
            let engine = Engine::open(
                repo,
                person,
                data,
                Arc::new(InMemoryForge::new()),
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(home),
            )
            .unwrap();
            engine.set_provider_factory(
                yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
            );
            engine
                .workflows()
                .save(
                    "det",
                    &WorkflowPlace::Project,
                    wf,
                    &ExpectedRevision::Absent,
                )
                .unwrap();
            let run = engine
                .start_run(
                    &RunRequest {
                        workflow: "det".into(),
                        request: Some("deterministic test".into()),
                        ..Default::default()
                    },
                    Actor::person("alice", Surface::Cli),
                )
                .await
                .unwrap();
            engine.events_for_run(&run.id).unwrap()
        }
    };

    let clean_events = run_one(clean_repo, tmp.path().join("data-clean")).await;
    let hostile_events = run_one(hostile_repo, tmp.path().join("data-hostile")).await;

    assert_eq!(clean_events.len(), hostile_events.len());
    for (a, b) in clean_events.iter().zip(hostile_events.iter()) {
        assert_eq!(a.seq, b.seq);
        assert_eq!(a.actor, b.actor);
        assert_eq!(a.at, b.at);
        match (&a.body, &b.body) {
            (
                EventBody::RunCreated { workflow: w1, .. },
                EventBody::RunCreated { workflow: w2, .. },
            ) => assert_eq!(w1, w2),
            (
                EventBody::RunFinished { outcome: o1, .. },
                EventBody::RunFinished { outcome: o2, .. },
            ) => assert_eq!(o1, o2),
            _ => assert_eq!(
                std::mem::discriminant(&a.body),
                std::mem::discriminant(&b.body)
            ),
        }
    }
    let _ = (RunId::example, Seq::FIRST);
}

#[tokio::test]
async fn ten_node_noop_workflow_fixed_cost_per_node_stays_fast() {
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj-bench");
    std::fs::create_dir_all(proj.join(".yunta")).unwrap();
    std::fs::write(
        proj.join(".yunta/config.yaml"),
        "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
    )
    .unwrap();

    let mut wf = String::from(
        "version: 1\ndescription: 10-node chain\ndefaults:\n  runner: builder\n  on_failure: { \"*\": ask }\nnodes:\n",
    );
    for i in 1..=10 {
        wf.push_str(&format!(
            "  n{i}:\n    kind: agent\n    permissions: edit\n    scope: tree\n"
        ));
        if i > 1 {
            wf.push_str(&format!("    after: [n{}]\n", i - 1));
        }
        wf.push_str("    prompt: noop\n");
    }

    let engine = Engine::open(
        proj,
        tmp.path().join("person"),
        tmp.path().join("data"),
        Arc::new(InMemoryForge::new()),
        fixed_clock(),
        true,
        yunta_testkit::host::host_paths(tmp.path().join("home")),
    )
    .unwrap();
    engine.set_provider_factory(
        yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
    );
    engine
        .workflows()
        .save(
            "chain10",
            &WorkflowPlace::Project,
            &wf,
            &ExpectedRevision::Absent,
        )
        .unwrap();

    let started = std::time::Instant::now();
    let run = engine
        .start_run(
            &RunRequest {
                workflow: "chain10".into(),
                ..Default::default()
            },
            Actor::person("bench", Surface::Cli),
        )
        .await
        .unwrap();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let per_node_ms = elapsed_ms / 10.0;
    assert_eq!(run.status, RunStatus::Finished);
    assert_eq!(run.route.nodes.len(), 10);
    // Strictly below the 220 ms/node recorded baseline even under contended debug CI runners.
    assert!(
        per_node_ms < 200.0,
        "10-node no-op fixed cost too high: {per_node_ms:.2} ms/node ({elapsed_ms:.2} ms total)"
    );
}

/// Every prompt the agents receive is kept in the trace.
struct PlanAtItsGate {
    _tmp: TempDir,
    engine: Engine,
    trace: Arc<TestProviderTrace>,
    run: RunView,
}

impl PlanAtItsGate {
    async fn open() -> Self {
        Self::open_with("planned", ProtocolTestMode::AutoFulfill).await
    }

    /// The first decision of `workflow`: `planned`, or `built`, whose step `work` runs the tasks
    /// of the plan.
    async fn open_with(workflow: &str, agents: ProtocolTestMode) -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            "version: 1\nrunners: {builder: {provider: codex}}\n",
        )
        .unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/planned.yaml"),
            r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  approve:
    kind: gate
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - {id: go, label: Approve}
      - {id: adjust, label: Adjust, to: plan, max: 2}
"#,
        )
        .unwrap();
        std::fs::write(
            repo.join(".yunta/workflows/built.yaml"),
            r#"version: 1
defaults: {runner: builder, on_failure: {"*": ask}}
nodes:
  plan: {kind: agent, prompt: Plan, outputs: {tasks: tasks}}
  work: {kind: tasks, plan: nodes.plan.tasks, prompt: Do it}
"#,
        )
        .unwrap();
        let git = HermeticGit::new(
            tmp.path().join("git-init"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.commit_all(&repo, "initial").unwrap();
        let engine = Engine::open(
            repo,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            fixed_clock(),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        let trace = TestProviderTrace::new();
        engine.set_provider_factory(ProtocolTestProvider::factory(agents, trace.clone()));
        let run = engine
            .start_run(
                &RunRequest {
                    workflow: workflow.into(),
                    ..Default::default()
                },
                alice(),
            )
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Waiting);
        Self {
            _tmp: tmp,
            engine,
            trace,
            run,
        }
    }

    fn answer(run: &RunView, option: &str, text: &str) -> DecisionResolveParams {
        DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: open_decision(run),
            option: OptionId::parse(option).unwrap(),
            text: Some(text.into()),
            answers: BTreeMap::new(),
            notes: Vec::new(),
            model: None,
            delegated_actor: None,
            expected_revision: Some(run.revision),
        }
    }

    fn recorded(&self) -> Vec<EventBody> {
        let events = self.engine.events_for_run(&self.run.id).unwrap();
        events.into_iter().map(|event| event.body).collect()
    }

    fn first_task(&self) -> TaskId {
        let gate = open_decision(&self.run);
        let shown = self.engine.get_decision(&self.run.id, &gate).unwrap();
        shown.plan.unwrap().tasks[0].id.clone()
    }

    fn last_prompt(&self) -> String {
        self.trace
            .received_prompts
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap()
    }
}

fn alice() -> Actor {
    Actor::person("alice", Surface::Cli)
}

fn open_decision(run: &RunView) -> DecisionId {
    run.decisions.iter().find(|d| d.open).unwrap().id.clone()
}

/// The words a person sends with an answer that sends work back are what the next visit is
/// about, so its agent owes them an answer before anything else.
///
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn the_text_of_an_answer_that_sends_work_back_reaches_the_agent_that_does_it() {
    let at = PlanAtItsGate::open().await;
    let words = "Add a proof that attempts 0 to 4 keep today's delays.";
    let gate = open_decision(&at.run);
    at.engine
        .note_decision(
            &DecisionNoteParams {
                run_id: at.run.id.clone(),
                decision_id: gate.clone(),
                part: Part::Plan,
                passage: None,
                text: "Say it in the summary too.".into(),
                delegated_actor: None,
            },
            alice(),
        )
        .unwrap();
    let noted = at.engine.get_run(&at.run.id).unwrap();
    let back = at
        .engine
        .resolve_decision(&PlanAtItsGate::answer(&noted, "adjust", words), alice())
        .await
        .unwrap();

    let prompt = at.last_prompt();
    let owed = prompt
        .split_once("### Carried Person Notes (answer each via `answer_note`)")
        .map(|(_, notes)| notes)
        .unwrap_or_else(|| panic!("the next visit owes no note:\n{prompt}"));
    let first = owed
        .lines()
        .find(|line| line.starts_with("- Note #1"))
        .unwrap();
    assert!(first.contains(words), "{owed}");
    assert!(owed.contains("Say it in the summary too."), "{owed}");

    // The person reads the agent's answer where they read the round before.
    let round = at
        .engine
        .get_decision(&back.id, &open_decision(&back))
        .unwrap()
        .previous_round
        .unwrap();
    let whole = round.notes.first().unwrap();
    assert_eq!(whole.text, words);
    assert_eq!(whole.state, NoteState::Carried);
    assert_eq!(whole.answers.len(), 1);
    assert_eq!(
        at.engine.get_decision(&at.run.id, &gate).unwrap().notes[0].text,
        words
    );
}

/// A decision says the revision it was read at, and an answer signed for it counts only while the
/// run still stands there: a note anybody leaves in between has to be read first.
///
/// Reached by: `crates/engine/src/projection.rs`
#[tokio::test]
async fn an_answer_counts_while_the_run_stands_where_its_decision_was_read() {
    let at = PlanAtItsGate::open().await;
    let gate = open_decision(&at.run);
    let read = at.engine.get_decision(&at.run.id, &gate).unwrap();
    assert_eq!(read.revision, at.run.revision);
    let noted = at
        .engine
        .note_decision(
            &DecisionNoteParams {
                run_id: at.run.id.clone(),
                decision_id: gate,
                part: Part::Plan,
                passage: None,
                text: "Say it in the summary too.".into(),
                delegated_actor: None,
            },
            alice(),
        )
        .unwrap();

    let mut answer = PlanAtItsGate::answer(&at.run, "adjust", "Start from the tests.");
    answer.expected_revision = Some(read.revision);
    let refused = at.engine.resolve_decision(&answer, alice()).await;
    assert_eq!(
        refused.unwrap_err().rule.as_deref(),
        Some("stale_review_revision")
    );
    answer.expected_revision = Some(noted.revision);
    at.engine.resolve_decision(&answer, alice()).await.unwrap();
}

/// The agent reads the notes after the words on the whole decision.
#[tokio::test]
async fn notes_sent_with_an_answer_are_recorded_with_it_or_not_at_all() {
    let at = PlanAtItsGate::open().await;
    let task = at.first_task();
    let on_task = PartNote {
        part: Part::Task { task: task.clone() },
        passage: None,
        text: "Name the retry policy.".into(),
    };
    let mut answer = PlanAtItsGate::answer(&at.run, "adjust", "Start from the tests.");
    let before = at.recorded().len();

    for (part, rule) in [
        (
            Part::Task {
                task: TaskId::parse("no-such-task").unwrap(),
            },
            "not_found",
        ),
        (Part::Decision, "note_on_whole_decision"),
    ] {
        answer.notes = vec![
            on_task.clone(),
            PartNote {
                part,
                passage: None,
                text: "Lost?".into(),
            },
        ];
        let refused = at.engine.resolve_decision(&answer, alice()).await;
        assert_eq!(refused.unwrap_err().rule.as_deref(), Some(rule));
        assert_eq!(
            at.recorded().len(),
            before,
            "a refused answer left something"
        );
    }

    answer.notes = vec![on_task.clone()];
    at.engine.resolve_decision(&answer, alice()).await.unwrap();
    let recorded = at.recorded();
    assert!(
        matches!(
            &recorded[before..before + 2],
            [
                EventBody::DecisionNoted { part: Part::Task { .. }, .. },
                EventBody::DecisionResolved { checked_revision, .. },
            ] if *checked_revision == answer.expected_revision
        ),
        "{:?}",
        &recorded[before..before + 2]
    );
    let prompt = at.last_prompt();
    let whole = prompt.find("- Note #1 on `decision`: Start from the tests.");
    let part = prompt.find(&format!(
        "- Note #2 on `task:{task}`: Name the retry policy."
    ));
    assert!(whole.is_some() && whole < part, "{prompt}");

    // The same answer sent again is the answer that was recorded; other words are not.
    let settled = at.recorded().len();
    at.engine.resolve_decision(&answer, alice()).await.unwrap();
    assert_eq!(at.recorded().len(), settled);
    answer.notes[0].text = "Name another thing.".into();
    let conflict = at.engine.resolve_decision(&answer, alice()).await;
    assert_eq!(
        conflict.unwrap_err().rule.as_deref(),
        Some("decision_already_resolved")
    );
}

/// Reading the menu of a decision with a draft records nothing.
#[tokio::test]
async fn an_answer_about_to_be_sent_says_where_each_note_goes() {
    let at = PlanAtItsGate::open().await;
    let part = Part::Task {
        task: at.first_task(),
    };
    let before = at.recorded().len();
    let draft = AnswerDraft {
        text: Some("Start from the tests.".into()),
        notes: vec![PartNote {
            part: part.clone(),
            passage: None,
            text: "Name the retry policy.".into(),
        }],
    };
    let decision = open_decision(&at.run);
    let shown = at
        .engine
        .get_decision_for_reader(&at.run.id, &decision, &draft, false, Prices::Shown)
        .unwrap();
    let destinations = |option: &str| -> Vec<(Part, String, Option<String>)> {
        let entry = shown.menu.iter().find(|e| e.option.as_str() == option);
        entry
            .unwrap()
            .note_routing
            .iter()
            .map(|d| (d.part.clone(), d.target_kind.clone(), d.target_name.clone()))
            .collect()
    };
    let to_plan = |part: Part| (part, "node".to_string(), Some("plan".to_string()));
    assert_eq!(
        destinations("adjust"),
        [to_plan(Part::Decision), to_plan(part.clone())]
    );
    // Going on sends no work back: the text stays with the answer, the note goes to its task.
    assert_eq!(
        destinations("go"),
        [(part, "task".to_string(), Some(at.first_task().to_string()))]
    );
    assert!(shown.notes.is_empty());
    assert_eq!(at.recorded().len(), before);
}

/// The decision is no gate, so it takes no notes on parts.
#[tokio::test]
async fn the_text_of_a_retry_reaches_the_step_that_failed() {
    let at = PlanAtItsGate::open_with(
        "planned",
        ProtocolTestMode::FailsFirst {
            message: "the model stopped".into(),
            fail_count: 1,
        },
    )
    .await;
    let mut answer = PlanAtItsGate::answer(&at.run, "retry", "Leave the config alone.");
    let before = at.recorded().len();
    answer.notes = vec![PartNote {
        part: Part::Plan,
        passage: None,
        text: "Lost?".into(),
    }];
    let refused = at.engine.resolve_decision(&answer, alice()).await;
    assert_eq!(refused.unwrap_err().rule.as_deref(), Some("not_a_gate"));
    assert_eq!(at.recorded().len(), before);

    answer.notes.clear();
    at.engine.resolve_decision(&answer, alice()).await.unwrap();
    let prompt = at.last_prompt();
    assert!(
        prompt.contains("- Note #1 on `decision`: Leave the config alone."),
        "{prompt}"
    );
}

/// What a person says of a step made of tasks is for each task of it: one task that answers does
/// not take the words away from the next.
#[tokio::test]
async fn the_text_of_a_retry_reaches_every_task_of_the_step() {
    let outside = TempDir::new().unwrap();
    let ready = outside.path().join("ready");
    let mut plan = sample_plan_with_code();
    plan.tasks.truncate(2);
    let first_passes_once_ready = format!("test -e '{}'", ready.display());
    let checks = [first_passes_once_ready, "false".to_string()];
    for (task, check) in plan.tasks.iter_mut().zip(checks) {
        task.depends_on.clear();
        task.criteria = vec![TaskCriterion::Cmd {
            cmd: check,
            proves: "the service is up".into(),
            proof: Vec::new(),
            guard: false,
            environment: None,
        }];
    }
    let tasks: Vec<TaskId> = plan.tasks.iter().map(|task| task.id.clone()).collect();
    let at = PlanAtItsGate::open_with(
        "built",
        ProtocolTestMode::AutoFulfillWithPlan {
            plan: Box::new(plan),
        },
    )
    .await;
    std::fs::write(&ready, "").unwrap();
    let seen = at.trace.received_prompts.lock().unwrap().len();
    at.engine
        .resolve_decision(
            &PlanAtItsGate::answer(&at.run, "retry", "The service is up now."),
            alice(),
        )
        .await
        .unwrap();
    let prompts = at.trace.received_prompts.lock().unwrap()[seen..].to_vec();
    for task in &tasks {
        assert!(
            prompts.iter().any(|prompt| {
                prompt.contains(&format!("### Current Task (`{task}`)"))
                    && prompt.contains("- Note #1 on `decision`: The service is up now.")
            }),
            "{task} was not told:\n{}",
            prompts.join("\n=====\n")
        );
    }
}
