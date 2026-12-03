//! Pre-session `CheckoutDrift` attribution in unit checkouts, loop tasks, and
//! child workflow openings: records `Failure::CheckoutDrift` with exact files
//! and reason, zero tokens, zero sessions opened, and `retry(OutsideTreeChanged)` + `abort`.

use std::path::Path;

use yunta_core::events::{EventPayload, Failure, Menu, NodeEvent, Precondition, TokenUsage};
use yunta_engine::{current_escalation, BirthArtifact, BirthOrigin, RunTerminal};
use yunta_testkit::{git, Bench, MOCK_CONFIG};

fn commit_eol_crlf_drift(repo: &Path) {
    std::fs::write(repo.join("f.txt"), b"hello\r\nworld\r\n").unwrap();
    git(repo, &["add", "f.txt"]);
    git(repo, &["commit", "-q", "-m", "crlf blob"]);
    std::fs::write(repo.join(".gitattributes"), "* eol=lf\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "eol=lf"]);
}

fn commit_broken_clean_filter_drift(repo: &Path) {
    std::fs::write(repo.join("g.txt"), b"lowercase\n").unwrap();
    git(repo, &["add", "g.txt"]);
    git(repo, &["commit", "-q", "-m", "blob"]);
    std::fs::write(repo.join(".gitattributes"), "g.txt filter=up\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "filter attr"]);
    git(repo, &["config", "filter.up.clean", "tr a-z A-Z"]);
}

fn commit_failing_required_clean_filter_drift(repo: &Path) {
    std::fs::write(repo.join("config.secret"), b"secret-value\n").unwrap();
    git(repo, &["add", "config.secret"]);
    git(repo, &["commit", "-q", "-m", "secret blob"]);
    std::fs::write(repo.join(".gitattributes"), "*.secret filter=broken\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "required filter attr"]);
    git(repo, &["config", "filter.broken.clean", "sh -c 'exit 1'"]);
    git(repo, &["config", "filter.broken.smudge", "cat"]);
    git(repo, &["config", "filter.broken.required", "true"]);
}

fn commit_smudge_filter_drift(repo: &Path) {
    std::fs::write(repo.join("g.txt"), b"lowercase\n").unwrap();
    git(repo, &["add", "g.txt"]);
    git(repo, &["commit", "-q", "-m", "blob"]);
    std::fs::write(repo.join(".gitattributes"), "g.txt filter=up\n").unwrap();
    git(repo, &["add", ".gitattributes"]);
    git(repo, &["commit", "-q", "-m", "filter attr"]);
    git(repo, &["config", "filter.up.smudge", "tr a-z A-Z"]);
}

fn assert_drift_events(bench: &Bench, expected_file: &str, expected_reason: &str) {
    assert!(bench.mock().requests_seen().is_empty());
    let events = bench.events();
    let failed = events
        .iter()
        .find_map(|event| match event.payload() {
            Some(EventPayload::Node(NodeEvent::Failed(p))) => Some(p),
            _ => None,
        })
        .expect("node_failed recorded");
    assert_eq!(failed.tokens_used, TokenUsage::default());
    let Failure::CheckoutDrift { checkout_drift } = &failed.failure else {
        panic!("expected CheckoutDrift, got {:?}", failed.failure);
    };
    assert!(
        checkout_drift
            .files
            .iter()
            .any(|p| p == Path::new(expected_file)),
        "{:?}",
        checkout_drift.files
    );
    assert!(
        checkout_drift.reason.contains(expected_reason),
        "{}",
        checkout_drift.reason
    );
}

async fn assert_drift_escalation(bench: &Bench) {
    let state = yunta_replay::RunState::replay(&bench.events());
    let (_, escalation) = current_escalation(&bench.manifest(), &bench.run_dir(), &state)
        .await
        .unwrap()
        .expect("paused run has escalation");
    let ids: Vec<&str> = escalation.options().iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, vec!["retry", "abort"]);
    let Some(Menu::Failure(menu)) = escalation.menu() else {
        panic!("expected Failure menu");
    };
    assert_eq!(menu.stuck, None);
    assert_eq!(
        menu.remedies[0].precondition,
        Some(Precondition::OutsideTreeChanged)
    );
}

#[tokio::test]
async fn checkout_drift_in_scoped_unit_records_failure_without_tokens() {
    let bench = Bench::new();
    commit_smudge_filter_drift(&bench.worktree);
    let workflow = "name: drift\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .run(workflow, "dialect: claude-code\nsessions: []\n")
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "g.txt", "clean filter");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn checkout_drift_in_read_only_unit_records_failure_without_tokens() {
    let bench = Bench::new();
    commit_smudge_filter_drift(&bench.worktree);
    let workflow = "name: drift\nnodes:\n  - { id: grill, kind: prompt, runner: executor, permissions: read-only, prompt: \"Check.\" }\n";
    let report = bench
        .run(workflow, "dialect: claude-code\nsessions: []\n")
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "g.txt", "clean filter");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn checkout_drift_in_loop_unit_records_failure_without_tokens() {
    let tasks_yaml = "tasks:\n  - id: T1\n    title: One\n    scope: [g.txt]\n    criteria:\n      - cmd: test -f done.txt\n";
    let tasks: yunta_core::TasksFile =
        yunta_core::shape::read(tasks_yaml.as_bytes(), "tasks").unwrap();
    let born = vec![BirthArtifact {
        artifact: yunta_core::events::ArtifactId::Interpreted {
            kind: yunta_core::ArtifactKind::Tasks,
        },
        origin: BirthOrigin::Input {
            input: "tasks".into(),
        },
        bytes: yunta_core::shape::render(&tasks).unwrap().into_bytes(),
    }];
    let bench = Bench::new().born_holding(born);
    commit_broken_clean_filter_drift(&bench.worktree);
    let config = format!("{MOCK_CONFIG}defaults:\n  isolation: none\n");
    let workflow = "name: loop-drift\nnodes:\n  - { id: work, kind: loop, runner: executor, until: all_tasks_complete, prompt: \"Do it.\" }\n";
    let report = bench
        .run_with_config(workflow, "dialect: claude-code\nsessions: []\n", &config)
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "g.txt", "clean filter");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn checkout_drift_in_child_workflow_records_failure_without_tokens() {
    let bench = Bench::new();
    std::fs::create_dir_all(bench.worktree.join(".yunta/workflows")).unwrap();
    std::fs::write(
        bench.worktree.join(".yunta/workflows/sub.yaml"),
        "name: sub\nnodes:\n  - { id: inner, kind: bash, run: \"true\" }\n",
    )
    .unwrap();
    git(&bench.worktree, &["add", ".yunta/workflows/sub.yaml"]);
    git(&bench.worktree, &["commit", "-q", "-m", "sub workflow"]);
    commit_eol_crlf_drift(&bench.worktree);

    let config = format!("{MOCK_CONFIG}defaults:\n  isolation: none\n");
    let workflow =
        "name: parent\nnodes:\n  - { id: child, kind: workflow, use: sub, isolation: worktree }\n";
    let report = bench
        .run_with_config(workflow, "dialect: claude-code\nsessions: []\n", &config)
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "f.txt", "line ending");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn pooled_worktree_crlf_drift_records_failure_and_pauses_with_retry() {
    let bench = Bench::new().pooled();
    commit_eol_crlf_drift(&bench.worktree);
    let workflow = "name: pooled-crlf\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .run(workflow, "dialect: claude-code\nsessions: []\n")
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "f.txt", "line ending");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn pooled_worktree_failing_clean_filter_records_failure_without_crashing_close() {
    let bench = Bench::new().pooled();
    commit_failing_required_clean_filter_drift(&bench.worktree);
    let workflow = "name: pooled-filter\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .run(workflow, "dialect: claude-code\nsessions: []\n")
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "config.secret", "clean filter");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn pooled_worktree_bash_before_loop_detects_crlf_drift_before_normalizing() {
    let bench = Bench::new().pooled();
    std::fs::create_dir_all(bench.worktree.join("data")).unwrap();
    std::fs::write(bench.worktree.join("data/crlf.txt"), b"hello\r\nworld\r\n").unwrap();
    git(&bench.worktree, &["add", "data/crlf.txt"]);
    git(&bench.worktree, &["commit", "-q", "-m", "crlf blob"]);
    std::fs::write(bench.worktree.join(".gitattributes"), "* eol=lf\n").unwrap();
    git(&bench.worktree, &["add", ".gitattributes"]);
    git(&bench.worktree, &["commit", "-q", "-m", "eol=lf"]);

    let workflow = "name: bash-then-loop\nnodes:\n  - id: plan\n    kind: bash\n    run: |\n      mkdir -p \"{{node.artifacts}}\"\n      cat > \"{{node.artifacts}}/tasks.yaml\" <<'EOF'\n      tasks:\n        - id: T1\n          title: One\n          scope: [\"src/**\"]\n          criteria:\n            - cmd: \"test -f src/a.txt\"\n      EOF\n    artifacts:\n      produces: [tasks]\n  - id: build\n    kind: loop\n    runner: executor\n    depends_on: [plan]\n    until: all_tasks_complete\n    prompt: \"Do it.\"\n";
    let report = bench
        .run(workflow, "dialect: claude-code\nsessions: []\n")
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "data/crlf.txt", "line ending");
    assert_drift_escalation(&bench).await;
}

#[cfg(target_os = "macos")]
fn commit_case_collision(repo: &Path) {
    use yunta_testkit::git_output;

    let scratch = repo.parent().unwrap();
    std::fs::write(scratch.join("b1"), b"one\n").unwrap();
    std::fs::write(scratch.join("b2"), b"two\n").unwrap();
    let o1 = git_output(
        repo,
        &["hash-object", "-w", scratch.join("b1").to_str().unwrap()],
    );
    let o2 = git_output(
        repo,
        &["hash-object", "-w", scratch.join("b2").to_str().unwrap()],
    );
    let idx1 = format!("100644,{o1},Dup.txt");
    let idx2 = format!("100644,{o2},dup.txt");
    git(repo, &["update-index", "--add", "--cacheinfo", &idx1]);
    git(repo, &["update-index", "--add", "--cacheinfo", &idx2]);
    let tree = git_output(repo, &["write-tree"]);
    let head = git_output(repo, &["rev-parse", "HEAD"]);
    let commit = git_output(
        repo,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            head.trim(),
            "-m",
            "collision",
        ],
    );
    git(repo, &["update-ref", "HEAD", commit.trim()]);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pooled_worktree_apfs_case_collision_records_failure_and_pauses_with_retry() {
    let bench = Bench::new().pooled();
    let scratch = bench.worktree.parent().unwrap();
    std::fs::write(scratch.join("case_probe_ABC"), "1").unwrap();
    if !scratch.join("case_probe_abc").exists() {
        return;
    }
    commit_case_collision(&bench.worktree);

    let workflow = "name: pooled-case\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .run(workflow, "dialect: claude-code\nsessions: []\n")
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "Dup.txt", "case collision");
    assert_drift_escalation(&bench).await;
}

#[tokio::test]
async fn scoped_unit_with_failing_required_smudge_filter_records_checkout_drift_zero_tokens() {
    let bench = Bench::new();
    std::fs::write(bench.worktree.join("config.secret"), b"secret-value\n").unwrap();
    git(&bench.worktree, &["add", "config.secret"]);
    git(&bench.worktree, &["commit", "-q", "-m", "secret blob"]);
    std::fs::write(
        bench.worktree.join(".gitattributes"),
        "*.secret filter=secret\n",
    )
    .unwrap();
    git(&bench.worktree, &["add", ".gitattributes"]);
    git(&bench.worktree, &["commit", "-q", "-m", "smudge attr"]);
    git(&bench.worktree, &["config", "filter.secret.clean", "cat"]);
    git(
        &bench.worktree,
        &["config", "filter.secret.smudge", "sh -c 'exit 1'"],
    );
    git(
        &bench.worktree,
        &["config", "filter.secret.required", "true"],
    );

    let config = format!("{MOCK_CONFIG}defaults:\n  isolation: none\n");
    let workflow = "name: smudge-unit\nnodes:\n  - { id: ask, kind: prompt, runner: executor, scope: [\"*\"], prompt: \"Edit.\" }\n";
    let report = bench
        .run_with_config(workflow, "dialect: claude-code\nsessions: []\n", &config)
        .await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_drift_events(&bench, "config.secret", "smudge filter");
    assert_drift_escalation(&bench).await;
}
