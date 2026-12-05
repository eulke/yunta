//! `yunta check` against a file, from a world of its own: an empty
//! state root and an empty org layer, so what `check` refuses is what
//! the file says rather than what the machine running the suite carries.

use yunta_testkit::{stderr, stdout, unwrapped, yunta_at, Checkout};

#[test]
fn a_well_formed_workflow_checks_clean_with_no_runner_fields() {
    let project = Checkout::new().file(
        "workflow.yaml",
        r#"
name: fixture
nodes:
  - id: lint
    kind: bash
    run: "true"
"#,
    );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).starts_with("✓ workflow.yaml · can run here\n"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn an_unresolved_runner_fails_check_and_names_the_rule() {
    let project = Checkout::new().file(
        "workflow.yaml",
        r#"
name: fixture
nodes:
  - id: plan
    kind: prompt
    runner: planner
    prompt: "do the thing"
"#,
    );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let refusal = stderr(&output);
    assert!(
        unwrapped(&refusal).contains(
            "error node `plan` references runner `planner`, which `runners:` does not define"
        ),
        "check names the unresolved runner and the field that must define it: {refusal}"
    );
    let next: Vec<&str> = refusal.lines().skip_while(|line| *line != "next").collect();
    assert_eq!(
        next.get(1)
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ")),
        Some("yunta check workflow.yaml check the workflow, each broken rule named".to_string()),
        "check offers itself again for once the errors are fixed: {refusal}"
    );
}

/// `run` refuses what `check` refuses, saying it in the same words: a
/// workflow that one of them accepts and the other rejects would leave a
/// reader to work out which to believe.
#[test]
fn run_refuses_with_the_errors_check_lists() {
    let project = Checkout::new()
        .file(
            "workflow.yaml",
            r#"
name: fixture
nodes:
  - id: plan
    kind: prompt
    runner: planner
    prompt: "do the thing"
"#,
        )
        .committed();

    let check = yunta_at!(&project, &["check", "workflow.yaml"]);
    let run = yunta_at!(&project, &["run", "workflow.yaml"]);
    assert!(!check.status.success() && !run.status.success());
    let problem = "error node `plan` references runner `planner`, which `runners:` does not define";
    for (command, said) in [("check", stderr(&check)), ("run", stderr(&run))] {
        assert!(
            unwrapped(&said).contains(problem),
            "`{command}` names the problem in the words the other uses: {said}"
        );
    }
}

#[test]
fn a_config_file_resolves_the_runner() {
    let project = Checkout::new().file(
        "workflow.yaml",
        r#"
name: fixture
nodes:
  - id: plan
    kind: prompt
    runner: planner
    prompt: "do the thing"
"#,
    );
    let project = project.file(
        "config.yaml",
        "runners:\n  planner:\n    - { provider: mock, model: mock-model }\n",
    );

    let output = yunta_at!(
        project,
        &["check", "workflow.yaml", "--config", "config.yaml",]
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
}

#[test]
fn a_missing_workflow_file_is_a_clean_error_not_a_panic() {
    let project = Checkout::new();
    let output = yunta_at!(project, &["check", "/nonexistent/workflow.yaml"]);
    assert!(!output.status.success());
    let refusal = stderr(&output);
    assert!(
        refusal.starts_with("error: failed to read workflow at /nonexistent/workflow.yaml"),
        "a missing workflow file is one clean read error, not a panic: {refusal}"
    );
}

#[test]
fn malformed_yaml_is_a_clean_error_not_a_panic() {
    let project = Checkout::new().file("workflow.yaml", "not: [valid, workflow");

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let refusal = stderr(&output);
    assert!(
        refusal.contains("workflow.yaml: 1 error") && refusal.contains("does not parse"),
        "malformed YAML is one clean parse error, named at the file, not a panic: {refusal}"
    );
}

#[test]
fn a_repo_re_allowing_an_org_denied_pattern_fails_check_citing_the_layer() {
    // The org layer denies `sudo *`; the repo layer tries to
    // re-allow it. `yunta check` (no --config: the project's real layers)
    // must refuse, naming both layers and the pattern.
    let project = Checkout::new()
        .with_org_config("permissions:\n  commands:\n    deny: [\"sudo *\"]\n")
        .config("permissions:\n  commands:\n    allow: [\"sudo *\"]\n")
        .workflow(
            "workflow",
            "name: fixture\nnodes:\n  - id: lint\n    kind: bash\n    run: \"true\"\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);

    assert!(!output.status.success(), "check must refuse the re-allow");
    let refusal = stderr(&output);
    assert!(
        unwrapped(&refusal).contains(
            "error layer `repo` re-allows command pattern `sudo *` denied by layer `org`: \
             permissions only narrow"
        ),
        "the refusal cites both layers and the re-allowed pattern: {refusal}"
    );
}

#[test]
fn a_workflow_command_denied_by_the_org_layer_fails_check() {
    let project = Checkout::new()
        .with_org_config("permissions:\n  commands:\n    deny: [\"sudo *\"]\n")
        .workflow(
            "workflow",
            "name: fixture\nnodes:\n  - id: escalate\n    kind: bash\n    run: \"sudo make install\"\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);

    assert!(!output.status.success());
    let refusal = stderr(&output);
    assert!(
        unwrapped(&refusal).contains(
            "error node `escalate`: command `sudo make install` matches denied pattern `sudo *` \
             (permissions.commands.deny)"
        ),
        "the refusal cites the node, its command and the rule it matched: {refusal}"
    );
}

/// The page of a file's problems heads them with how many there are. It
/// counts, and it says `error` or `errors` accordingly: one home for the
/// count means every surface that lists a file's problems reads the same
/// way.
#[test]
fn the_error_block_counts_what_it_lists_and_pluralises_it() {
    // One node with a runner nothing defines: exactly one error.
    let project = Checkout::new().file(
        "one.yaml",
        "name: one\nnodes:\n  - id: plan\n    kind: prompt\n    runner: planner\n    prompt: hi\n",
    );
    let output = yunta_at!(project, &["check", "one.yaml"]);
    assert!(!output.status.success());
    let refusal = stderr(&output);
    assert!(
        refusal.lines().any(|l| l == "✗ one.yaml · 1 error"),
        "a single problem reads `1 error`: {refusal}"
    );

    // A second node with the same defect: two errors, plural.
    let project = project.file(
        "two.yaml",
        "name: two\nnodes:\n  - id: plan\n    kind: prompt\n    runner: planner\n    prompt: hi\n  \
         - id: build\n    kind: prompt\n    runner: builder\n    prompt: hi\n",
    );
    let output = yunta_at!(project, &["check", "two.yaml"]);
    assert!(!output.status.success());
    let refusal = stderr(&output);
    assert!(
        refusal.lines().any(|l| l == "✗ two.yaml · 2 errors"),
        "two problems read `2 errors`: {refusal}"
    );
    assert!(
        !refusal.contains("error(s)"),
        "the count is known, so the plural is not hedged: {refusal}"
    );
}

#[test]
fn check_warns_about_a_suite_nothing_compares() {
    let project = Checkout::new()
        .file(
            "workflow.yaml",
            r#"
name: fixture
nodes:
  - id: lint
    kind: bash
    run: "true"
  - id: child
    kind: workflow
    use: child
"#,
        )
        .file(
            ".yunta/workflows/child.yaml",
            "name: child\nnodes:\n  - { id: only, kind: bash, run: \"true\" }\n",
        )
        .file("config.yaml", "baseline:\n  suite: \"make test\"\n");

    let output = yunta_at!(
        project,
        &["check", "workflow.yaml", "--config", "config.yaml"]
    );
    assert!(output.status.success(), "a warning never refuses the run");
    assert!(
        stdout(&output).starts_with("✓ workflow.yaml · can run here · 1 warning\n"),
        "{}",
        stdout(&output)
    );
    let said = unwrapped(&format!("{}{}", stdout(&output), stderr(&output)));
    assert!(
        said.contains("config declares `baseline.suite` (`make test`)")
            && said.contains("nothing reads the measurement"),
        "check says the suite would be measured and never read: {said}"
    );
}

#[test]
fn check_points_at_the_line_and_column_of_an_unknown_runner() {
    let project = Checkout::new()
        .file(
            ".yunta/config.yaml",
            "runners:\n  implementer:\n    - { provider: mock, model: m }\n",
        )
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: fix\n    kind: prompt\n    prompt: p\n    runner: implementr\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let said = stderr(&output);
    assert!(
        unwrapped(&said).contains("which `runners:` does not define")
            && said
                .lines()
                .any(|line| line.trim() == "help: did you mean `implementer`?"),
        "the near miss is named under the problem: {said}"
    );
    let quoted: Vec<&str> = said
        .lines()
        .skip_while(|line| !line.contains("--> workflow.yaml:6:13"))
        .take(4)
        .map(str::trim_end)
        .collect();
    assert_eq!(
        quoted,
        [
            "   --> workflow.yaml:6:13",
            "    │",
            "  6 │     runner: implementr",
            "    │             ^^^^^^^^^^",
        ],
        "{said}"
    );
}

#[test]
fn check_names_the_command_an_unset_one_is_a_slip_from_under_its_place() {
    let project = Checkout::new()
        .file(".yunta/config.yaml", "commands:\n  lint: \"true\"\n")
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: lint\n    kind: bash\n    run: { command: lnt }\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let said = stderr(&output);
    assert!(
        unwrapped(&said).contains(
            "node `lint`: it runs the project's command `lnt`, and the config declares none"
        ) && said
            .lines()
            .any(|line| line.trim() == "help: did you mean `lint`?"),
        "the command it is a slip from is named under the problem: {said}"
    );
    assert!(
        said.contains("--> workflow.yaml:5:21"),
        "where the command is named: {said}"
    );
}

#[test]
fn three_unknown_keys_and_a_bad_runner_are_reported_together() {
    let project = Checkout::new()
        .file(
            ".yunta/config.yaml",
            "runners:\n  implementer:\n    - { provider: mock, model: m }\n",
        )
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: lint\n    kind: bash\n    rn: \"true\"\n    run: \"true\"\n  - id: fix\n    kind: prompt\n    promt: p\n    runner: implementr\n    descripton: d\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let said = stderr(&output);
    let placed: Vec<&str> = said
        .lines()
        .filter_map(|line| line.trim().strip_prefix("--> workflow.yaml:"))
        .collect();
    assert_eq!(placed, ["5:5", "9:5", "10:13", "11:5"], "{said}");
    assert!(said.starts_with("✗ workflow.yaml · 4 errors\n"), "{said}");
    assert!(
        !said.contains("implementr:\n"),
        "a typo of a declared runner is not offered as one to declare: {said}"
    );
}

#[test]
fn check_refuses_runner_referencing_undefined_provider() {
    let project = Checkout::new()
        .file(
            ".yunta/config.yaml",
            "runners:\n  executor:\n    - { provider: ghost-provider }\n",
        )
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: hi\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let said = unwrapped(&stderr(&output));
    assert!(
        said.contains("ghost-provider") && said.contains("neither built in nor defined"),
        "{said}"
    );
}

#[test]
fn check_refuses_unknown_setting_on_configured_provider() {
    let project = Checkout::new()
        .file(
            ".yunta/config.yaml",
            "providers:\n  custom-acp:\n    protocol: acp\n    command: /bin/true\n    settings:\n      bogus_key: true\nrunners:\n  executor:\n    - { provider: custom-acp }\n",
        )
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: hi\n",
        );

    let output = yunta_at!(project, &["check", "workflow.yaml"]);
    assert!(!output.status.success());
    let said = unwrapped(&stderr(&output));
    assert!(
        said.contains("unknown setting `bogus_key`") && said.contains("custom-acp"),
        "{said}"
    );
}

#[test]
fn run_refuses_unknown_provider_candidate_like_check() {
    let unknown = Checkout::new()
        .file(
            ".yunta/config.yaml",
            "runners:\n  executor:\n    - { provider: ghost-provider }\n",
        )
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: hi\n",
        )
        .committed();

    let check = yunta_at!(&unknown, &["check", "workflow.yaml"]);
    let run = yunta_at!(&unknown, &["run", "workflow.yaml"]);
    assert!(!check.status.success() && !run.status.success());
    for (command, said) in [("check", stderr(&check)), ("run", stderr(&run))] {
        let text = unwrapped(&said);
        assert!(
            text.contains("ghost-provider") && text.contains("neither built in nor defined"),
            "`{command}` reports unknown provider: {said}"
        );
    }
}

#[test]
fn run_refuses_invalid_provider_settings_like_check() {
    let bad_settings = Checkout::new()
        .file(
            ".yunta/config.yaml",
            "providers:\n  custom-acp:\n    protocol: acp\n    command: /bin/true\n    settings:\n      bogus_key: true\nrunners:\n  executor:\n    - { provider: custom-acp }\n",
        )
        .file(
            "workflow.yaml",
            "name: fixture\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: hi\n",
        )
        .committed();

    let check = yunta_at!(&bad_settings, &["check", "workflow.yaml"]);
    let run = yunta_at!(&bad_settings, &["run", "workflow.yaml"]);
    assert!(!check.status.success() && !run.status.success());
    for (command, said) in [("check", stderr(&check)), ("run", stderr(&run))] {
        let text = unwrapped(&said);
        assert!(
            text.contains("unknown setting `bogus_key`") && text.contains("custom-acp"),
            "`{command}` reports invalid provider setting: {said}"
        );
    }
}
