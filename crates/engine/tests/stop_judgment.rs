//! A session that ends a turn with unfinished work is kept alive and sent
//! another turn with what stands in the way — so the same session fixes it
//! instead of closing and handing the work to another. Repeating the same
//! failing state ends the retry loop, and an accepted scope expansion widens
//! the live session in place and continues on it.

use yunta_core::events::{
    Decider, EventPayload, NodeEvent, NodeState, Phase, ScopeEvent, SessionEvent, TaskStatus,
};
use yunta_engine::{RunReport, RunTerminal};
use yunta_testkit::Bench;

use crate::common;
use common::*;

/// Count of `SessionOpened` events recorded in the log.
fn sessions_opened(bench: &Bench) -> usize {
    bench
        .events()
        .iter()
        .filter(|event| {
            matches!(
                event.payload(),
                Some(EventPayload::Session(SessionEvent::Opened(_)))
            )
        })
        .count()
}

/// The loop's fixture: the planner hands over `task-a`, which must write
/// `a.txt`, and the sessions after it follow in dispatch order.
fn fixture(sessions: &str) -> String {
    let mut fixture = plan_session(&format!(
        "tasks:\n{}",
        task_yaml("task-a", "a", "a.txt", "test -f a.txt")
    ));
    fixture.push_str(sessions);
    fixture
}

#[tokio::test]
async fn a_red_turn_is_retried_once_and_the_same_session_closes_its_task() {
    let bench = Bench::new();
    let fixture = fixture(
        "  - match_prompt_contains: \"task-a\"\n    turns:\n      - outcome: { type: completed, summary: incomplete }\n      - effects:\n          - { path: a.txt, content: \"a\" }\n        outcome: { type: completed, summary: did-a }\n",
    );

    let RunReport { terminal, state } = bench
        .run(&scope_expansion_workflow("deny", None), &fixture)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(state.tasks.status("task-a"), Some(TaskStatus::Done));
    assert_eq!(sessions_opened(&bench), 2);
    assert_eq!(bench.mock().requests_seen().len(), 2);
    let prompts = bench.mock().prompts_seen();
    assert_eq!(prompts.len(), 3, "planner + 2 task turns: {prompts:?}");
    assert!(prompts[2].contains("criteria") || prompts[2].contains("test -f a.txt"));
    assert!(bench
        .events()
        .iter()
        .all(|e| e.payload().is_none_or(|p| p.kind_name() != "stop_refused")));
    let closing = bench
        .events()
        .into_iter()
        .rev()
        .find_map(|e| match e.payload() {
            Some(EventPayload::Node(NodeEvent::CriteriaChecked(c))) if c.phase == Phase::Post => {
                Some(c.clone())
            }
            _ => None,
        })
        .expect("the close checked the task");
    assert!(
        closing.results.iter().all(|result| result.exit_code == 0),
        "{closing:?}"
    );
}

#[tokio::test]
async fn a_turn_on_the_same_failing_state_is_retried_only_once() {
    let bench = Bench::new();
    let fixture = fixture(
        "  - match_prompt_contains: \"task-a\"\n    turns:\n      - outcome: { type: completed, summary: gave-up-1 }\n      - outcome: { type: completed, summary: gave-up-2 }\n",
    );

    let RunReport { terminal, state } = bench
        .run(&scope_expansion_workflow("deny", None), &fixture)
        .await;

    assert!(
        matches!(terminal, RunTerminal::Paused { .. }),
        "{terminal:?}"
    );
    assert_eq!(state.tasks.status("task-a"), Some(TaskStatus::Blocked));
    assert_eq!(sessions_opened(&bench), 2);
    assert_eq!(
        bench.mock().prompts_seen().len(),
        3,
        "a session that ends again unchanged is not sent a third turn"
    );
}

#[tokio::test]
async fn a_session_that_asked_for_scope_receives_its_grant_on_the_same_session() {
    let bench = Bench::new();
    tokio::fs::write(bench.worktree.join("check.sh"), "test -f b.txt\n")
        .await
        .unwrap();
    yunta_testkit::git(&bench.worktree, &["add", "-A"]);
    yunta_testkit::git(&bench.worktree, &["commit", "-q", "-m", "check"]);
    let mut fixture = plan_session(&format!(
        "tasks:\n{}",
        task_yaml("task-b", "b", "a.txt", "sh check.sh")
    ));
    fixture.push_str(&format!(
        "  - match_prompt_contains: \"task-b\"\n    turns:\n      - {}\n        outcome: {{ type: completed, summary: asked }}\n      - effects:\n          - {{ path: b.txt, content: \"b\" }}\n        outcome: {{ type: completed, summary: did-b }}\n",
        request_step(serde_json::json!({
            "paths": ["b.txt"],
            "reason": "the check reads b.txt",
            "proposed_criterion": { "cmd": "test -f b.txt" },
        })).trim(),
    ));

    let RunReport { terminal, state } = bench
        .run(&scope_expansion_workflow("rules", None), &fixture)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(state.tasks.status("task-b"), Some(TaskStatus::Done));
    assert_eq!(
        sessions_opened(&bench),
        2,
        "turn 2 reuses the live task session after widening its scope in place"
    );
    let prompts = bench.mock().prompts_seen();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(
        prompts[2].contains("was granted"),
        "turn 2 receives the grant continuation notice: {}",
        prompts[2]
    );
}

#[tokio::test]
async fn a_node_session_without_its_document_is_sent_back_to_hand_it_over() {
    let bench = Bench::new();
    let workflow = "name: w\nnodes:\n  - id: plan\n    kind: prompt\n    runner: planner\n    prompt: \"Hand over the tasks document.\"\n    artifacts:\n      produces: [tasks]\n";
    let handed = tasks_session(
        &format!(
            "tasks:\n{}",
            task_yaml("task-a", "a", "a.txt", "test -f a.txt")
        ),
        "planned",
    );
    let steps: String = handed
        .split_once("  - steps:\n")
        .and_then(|(_, rest)| rest.split_once("    outcome:"))
        .map(|(steps, _)| {
            steps
                .lines()
                .map(|line| format!("      {line}\n"))
                .collect()
        })
        .unwrap();
    let fixture = format!(
        "dialect: claude-code\nsessions:\n  - turns:\n      - outcome: {{ type: completed, summary: forgot }}\n      - steps:\n{steps}        outcome: {{ type: completed, summary: planned }}\n"
    );

    let RunReport { terminal, state } = bench.run(workflow, &fixture).await;

    assert_eq!(terminal, RunTerminal::Finished, "{fixture}");
    assert!(matches!(
        state.nodes.state("plan"),
        Some(NodeState::Finished { .. })
    ));
    assert_eq!(sessions_opened(&bench), 1);
    let prompts = bench.mock().prompts_seen();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].contains("tasks"),
        "turn 2 asks for the missing document: {}",
        prompts[1]
    );
}

#[tokio::test]
async fn a_session_whose_refused_write_its_red_output_locates_gets_granted_and_continues() {
    let bench = Bench::new();
    let check = "test -f b.rs && exit 0\necho '  --> b.rs:3:9'\nexit 1\n";
    tokio::fs::write(bench.worktree.join("check.sh"), check)
        .await
        .unwrap();
    yunta_testkit::git(&bench.worktree, &["add", "-A"]);
    yunta_testkit::git(&bench.worktree, &["commit", "-q", "-m", "check"]);
    let mut fixture = plan_session(&format!(
        "tasks:\n{}",
        task_yaml("task-h", "h", "a.rs", "sh check.sh")
    ));
    fixture.push_str(
        "  - match_prompt_contains: \"task-h\"\n    turns:\n      - effects:\n          - { path: a.rs, content: \"a\" }\n          - { path: b.rs, content: \"b\" }\n        outcome: { type: completed, summary: did-h }\n      - effects:\n          - { path: b.rs, content: \"b\" }\n        outcome: { type: completed, summary: did-b }\n",
    );

    let RunReport { terminal, state } = bench
        .run(&scope_expansion_workflow("ask", None), &fixture)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(state.tasks.status("task-h"), Some(TaskStatus::Done));
    assert_eq!(
        sessions_opened(&bench),
        2,
        "granted by evidence and continued on the live session"
    );
    let prompts = bench.mock().prompts_seen();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[2].contains("was granted"), "{}", prompts[2]);
}

#[tokio::test]
async fn a_denied_request_does_not_exempt_the_turn_from_the_path_it_wrote() {
    let bench = Bench::new();
    // The tool answers the request in its call, under deny, and writes no
    // file. The request file is left on disk by a shell command all the
    // same, and b.txt, written by a shell command too, is outside scope.
    let sessions = format!(
        "  - match_prompt_contains: \"task-a\"\n    turns:\n      - effects:\n          - {{ path: {file:?}, content: \"paths: [b.txt]\\nreason: x\\n\", via: command }}\n          - {{ path: b.txt, content: \"b\", via: command }}\n          - {{ path: a.txt, content: \"a\" }}\n        {}\n        outcome: {{ type: completed, summary: did-a }}\n      - outcome: {{ type: completed, summary: unchanged }}\n",
        request_step(serde_json::json!({ "paths": ["b.txt"], "reason": "x" })).trim(),
        file = yunta_engine::scope_expansion::SCOPE_EXPANSION_REQUEST_FILE,
    );

    let RunReport { state, .. } = bench
        .run(&scope_expansion_workflow("deny", None), &fixture(&sessions))
        .await;

    assert_eq!(state.tasks.status("task-a"), Some(TaskStatus::Blocked));
    let prompts = bench.mock().prompts_seen();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(
        prompts[2].contains("b.txt") && prompts[2].contains("scope"),
        "turn 2 reports the out-of-scope edit: {}",
        prompts[2]
    );
}

#[tokio::test]
async fn a_grant_within_cap_widens_the_live_session_and_continues_on_it() {
    let bench = Bench::new();
    let sessions = format!(
        "  - match_prompt_contains: \"task-a\"\n    turns:\n      - effects:\n          - {{ path: a.txt, content: \"a\" }}\n        {}\n        outcome: {{ type: completed, summary: asked }}\n      - effects:\n          - {{ path: b.txt, content: \"b\" }}\n        outcome: {{ type: completed, summary: did-b }}\n",
        request_step(serde_json::json!({
            "paths": ["b.txt"],
            "reason": "x",
            "proposed_criterion": { "cmd": "test -f b.txt" },
        })).trim(),
    );
    let fixture = fixture(&sessions);

    let RunReport { terminal, state } = bench
        .run(&scope_expansion_workflow("rules", Some(1)), &fixture)
        .await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(state.tasks.status("task-a"), Some(TaskStatus::Done));
    assert_eq!(sessions_opened(&bench), 2);
    let granted: Vec<Decider> = bench
        .events()
        .iter()
        .filter_map(|event| match event.payload() {
            Some(EventPayload::Scope(ScopeEvent::Granted(p))) => Some(p.decided_by.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(granted, vec![Decider::Rule]);
}
