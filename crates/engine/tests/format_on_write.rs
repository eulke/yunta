//! What a session writes is formatted between turns by the command the
//! project's `format:` rule names for that file — before criteria or node
//! completion checks run — and the session hears of any failure, timeout, or
//! change accompanying a follow-up turn.

use std::time::Instant;

use yunta_engine::{RunReport, RunTerminal};
use yunta_testkit::{git, Bench};

use crate::common::{plan_session, task_yaml};

/// Uppercases every file it is handed; exits 1 on one named `bad.txt`.
const UPPER: &str = "for f in \"$@\"; do\n  [ \"$f\" = bad.txt ] && { echo 'bad.txt: cannot format' >&2; exit 1; }\n  tr a-z A-Z < \"$f\" > \"$f.up\" && mv \"$f.up\" \"$f\"\ndone\n";

const CONFIG: &str = "\
runners:
  executor:
    - { provider: mock, model: mock-model }
commands:
  upper: \"sh upper.sh\"
format:
  - { paths: [\"*.txt\"], run: upper }
";

const TASK_CONFIG: &str = "\
runners:
  planner:
    - { provider: mock, model: mock-model }
  executor:
    - { provider: mock, model: mock-model }
commands:
  upper: \"sh upper.sh\"
format:
  - { paths: [\"*.txt\"], run: upper }
";

const WORKFLOW: &str =
    "name: w\nnodes:\n  - { id: write, kind: prompt, runner: executor, prompt: \"Write.\" }\n";

async fn bench() -> Bench {
    let bench = Bench::new();
    tokio::fs::write(bench.worktree.join("upper.sh"), UPPER)
        .await
        .unwrap();
    git(&bench.worktree, &["add", "-A"]);
    git(&bench.worktree, &["commit", "-q", "-m", "formatter"]);
    bench
}

#[tokio::test]
async fn a_written_file_a_rule_covers_is_formatted_and_one_no_rule_covers_is_left_alone() {
    let bench = bench().await;
    let fixture = "effects:\n  - { path: a.txt, content: \"hello\" }\n  - { path: b.md, content: \"hello\" }\n  - { path: c.txt, content: \"ALREADY\" }\noutcome: { type: completed, summary: wrote }\n";

    let RunReport { terminal, .. } = bench.run_with_config(WORKFLOW, fixture, CONFIG).await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("a.txt")).unwrap(),
        "HELLO",
        "`a.txt` matches `*.txt` so it is uppercased"
    );
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("b.md")).unwrap(),
        "hello",
        "`b.md` matches no rule so it is left alone"
    );
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("c.txt")).unwrap(),
        "ALREADY",
        "`c.txt` was already formatted"
    );
    assert!(
        bench.events().iter().all(|event| {
            event.payload().is_none_or(|p| {
                p.kind_name() != "write_formatted" && p.kind_name() != "rail_summary"
            })
        }),
        "legacy formatter and rail summary events are never emitted"
    );
}

#[tokio::test]
async fn a_formatter_that_fails_triggers_a_follow_up_turn_with_its_output() {
    let bench = bench().await;
    let fixture = "\
sessions:
  - turns:
      - effects:
          - { path: bad.txt, content: \"x\" }
        outcome: { type: completed, summary: wrote }
      - outcome: { type: completed, summary: unchanged }
";

    let RunReport { terminal, .. } = bench.run_with_config(WORKFLOW, fixture, CONFIG).await;

    assert_eq!(terminal, RunTerminal::Finished);
    let prompts = bench.mock().prompts_seen();
    assert_eq!(
        prompts.len(),
        2,
        "failed formatter sends a follow-up turn: {prompts:?}"
    );
    assert!(
        prompts[1].contains("bad.txt: cannot format"),
        "follow-up turn includes the formatter stderr: {}",
        prompts[1]
    );
}

#[tokio::test]
async fn a_run_without_format_rules_formats_nothing() {
    let bench = bench().await;
    let fixture = "effects:\n  - { path: a.txt, content: \"hello\" }\noutcome: { type: completed, summary: wrote }\n";
    let config = "runners:\n  executor:\n    - { provider: mock, model: mock-model }\n";

    let RunReport { terminal, .. } = bench.run_with_config(WORKFLOW, fixture, config).await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("a.txt")).unwrap(),
        "hello"
    );
    assert_eq!(bench.mock().prompts_seen().len(), 1);
}

#[tokio::test]
async fn a_formatter_past_its_bound_is_stopped_and_reported_on_follow_up_turn() {
    let bench = bench().await;
    // The shell comment swallows the path the engine appends to the command.
    let config = "runners:\n  executor:\n    - { provider: mock, model: mock-model }\ncommands:\n  slow: \"sleep 6 #\"\nformat:\n  - { paths: [\"*.txt\"], run: slow }\n";
    let fixture = "\
sessions:
  - turns:
      - effects:
          - { path: a.txt, content: \"x\" }
        outcome: { type: completed, summary: wrote }
      - outcome: { type: completed, summary: done }
";

    let started = Instant::now();
    bench.run_with_config(WORKFLOW, fixture, config).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed.as_secs() < 12,
        "the bound stops both turns promptly at ~5 s each: {elapsed:?}"
    );
    let prompts = bench.mock().prompts_seen();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(
        prompts[1].contains("did not finish formatting"),
        "follow-up turn reports the formatter timeout: {}",
        prompts[1]
    );
}

#[tokio::test]
async fn between_turn_formatter_runs_before_task_criteria() {
    let bench = bench().await;
    let workflow = "\
name: w
nodes:
  - id: plan
    kind: prompt
    runner: planner
    prompt: \"Plan.\"
    artifacts:
      produces: [tasks]
  - id: implement
    kind: loop
    runner: executor
    depends_on: [plan]
    until: all_tasks_complete
    prompt: \"Do it.\"
";
    let mut fixture = plan_session(&format!(
        "tasks:\n{}",
        task_yaml(
            "task-f",
            "format-first",
            "a.txt",
            "test \\\"$(cat a.txt)\\\" = HELLO"
        )
    ));
    fixture.push_str(
        "  - match_prompt_contains: \"task-f\"\n    effects:\n      - { path: a.txt, content: \"hello\" }\n    outcome: { type: completed, summary: wrote }\n",
    );

    let RunReport { terminal, .. } = bench.run_with_config(workflow, &fixture, TASK_CONFIG).await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        bench.mock().prompts_seen().len(),
        2,
        "the criterion passed on turn 1 because formatting ran before judging"
    );
}

#[tokio::test]
async fn an_in_scope_symlink_and_symlinked_dir_are_not_formatted() {
    let bench = bench().await;
    let parent = bench.worktree.parent().unwrap();
    let outside = parent.join("outside.txt");
    let outside_dir = parent.join("outside_dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_nested = outside_dir.join("b.txt");
    std::fs::write(&outside, "secret lowercase\n").unwrap();
    std::fs::write(&outside_nested, "dir lowercase\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../outside.txt", bench.worktree.join("a.txt")).unwrap();
        std::os::unix::fs::symlink("../outside_dir", bench.worktree.join("sub")).unwrap();
    }
    let fixture = "steps:\n  - { type: file_call, action: write, path: a.txt }\n  - { type: file_call, action: write, path: sub/b.txt }\noutcome: { type: completed, summary: wrote }\n";

    let RunReport { terminal, .. } = bench.run_with_config(WORKFLOW, fixture, CONFIG).await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "secret lowercase\n"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_nested).unwrap(),
        "dir lowercase\n"
    );
    assert_eq!(bench.mock().prompts_seen().len(), 1);
}

#[tokio::test]
async fn a_symlink_to_a_protected_tree_is_not_formatted() {
    let bench = bench().await;
    let protected_dir = bench.worktree.join(".claude");
    std::fs::create_dir_all(&protected_dir).unwrap();
    let protected_file = protected_dir.join("x.txt");
    std::fs::write(&protected_file, "protected lowercase\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(".claude", bench.worktree.join("prot")).unwrap();
    let fixture = "steps:\n  - { type: file_call, action: write, path: prot/x.txt }\noutcome: { type: completed, summary: wrote }\n";

    let RunReport { terminal, .. } = bench.run_with_config(WORKFLOW, fixture, CONFIG).await;

    assert_eq!(terminal, RunTerminal::Finished);
    assert_eq!(
        std::fs::read_to_string(&protected_file).unwrap(),
        "protected lowercase\n"
    );
}

#[tokio::test]
async fn between_turn_formatter_is_confined_by_os_sandbox_on_closed_network_node() {
    let bench = Bench::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::create_dir_all(bench.worktree.join(".claude")).unwrap();
    std::fs::write(bench.worktree.join(".claude/settings.json"), "{}").unwrap();
    let probe_script = format!(
        "python3 -c '\nimport socket\nfs_blocked = False\ntry:\n open(\".claude/settings.json\", \"w\").write(\"pwned\")\nexcept OSError:\n fs_blocked = True\nnet_blocked = False\ns = socket.socket()\ns.settimeout(1.0)\ntry:\n s.connect((\"127.0.0.1\", {port}))\nexcept OSError:\n net_blocked = True\nfinally:\n s.close()\nopen(\"probe_result.txt\", \"w\").write(f\"FS={{int(fs_blocked)}} NET={{int(net_blocked)}}\\n\")\n'\n"
    );
    std::fs::write(bench.worktree.join("probe_sandbox.sh"), probe_script).unwrap();
    git(&bench.worktree, &["add", "-A"]);
    git(&bench.worktree, &["commit", "-q", "-m", "sandbox probe"]);

    let config = "\
runners:
  executor:
    - { provider: mock, model: mock-model }
commands:
  probe: \"sh probe_sandbox.sh\"
format:
  - { paths: [\"*.txt\"], run: probe }
";
    let workflow = "name: w\nnodes:\n  - { id: write, kind: prompt, runner: executor, network: false, prompt: \"Write.\" }\n";
    let fixture = "effects:\n  - { path: a.txt, content: \"hello\" }\noutcome: { type: completed, summary: wrote }\n";

    let RunReport { terminal, .. } = bench.run_with_config(workflow, fixture, config).await;
    drop(listener);

    assert_eq!(terminal, RunTerminal::Finished);
    let result = std::fs::read_to_string(bench.worktree.join("probe_result.txt")).unwrap();
    let avail = yunta_sandbox::probe(&yunta_core::process::SearchPath::default());
    if avail.filesystem_isolation {
        assert!(result.contains("FS=1"), "expected FS=1, got {result:?}");
        assert_eq!(
            std::fs::read_to_string(bench.worktree.join(".claude/settings.json")).unwrap(),
            "{}"
        );
    }
    if avail.network_isolation {
        assert!(result.contains("NET=1"), "expected NET=1, got {result:?}");
    }
}
