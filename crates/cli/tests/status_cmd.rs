//! `yunta status` on a node that failed to close its declared documents.
//!
//! A node can declare more than one document, and each one fails on its
//! own terms. The log records every problem together with the document
//! it came from, so both surfaces say which file a problem belongs to:
//! the text a person reads lays out one block per document, and the JSON
//! a program reads carries the attribution as data.

use std::path::Path;

use yunta_testkit::{git, init_repo, run_id_from, stdout, write, yunta_in};

/// One node declaring two interpreted documents and writing both with
/// every entry left blank — two documents, each breaking several of its
/// own rules, from one attempt.
const TWO_DOCUMENTS: &str = r#"
name: two-documents
nodes:
  - id: draft
    kind: bash
    run: |
      printf 'tasks:\n  - id: T001\n    title: ""\n    scope: []\n    criteria: []\n' > {{node.artifacts}}/tasks.yaml
      printf 'findings:\n  - id: F1\n    severity: minor\n    title: ""\n    location: src/lib.rs\n    detail: ""\n' > {{node.artifacts}}/findings.yaml
    artifacts:
      produces: [tasks, findings]
"#;

/// Runs [`TWO_DOCUMENTS`] and hands back the run id the follow-up
/// `status` needs. The run fails: that is the point of the fixture.
fn run_two_documents(repo: &Path, home: &Path) -> String {
    init_repo(repo);
    write(&repo.join("wf.yaml"), TWO_DOCUMENTS);
    let run = yunta_in!(repo, home, &["run", "wf.yaml"]);
    assert!(
        !run.status.success(),
        "the node must fail on its documents: {}",
        stdout(&run)
    );
    run_id_from(&run)
}

/// How deep a line is indented — what separates a document's heading
/// from the problems that hang under it.
fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// How a diagnostic names one of `draft`'s declared documents: the
/// directory that node writes in, which is where the close reads them.
fn staged(name: &str) -> String {
    format!("scratch/staging/draft/{name}")
}

/// The block one document contributes: its heading line and the problem
/// lines indented under it, both trimmed.
fn document_block(text: &str, path: &str) -> (String, Vec<String>) {
    let prefix = format!("{path}: ");
    let mut lines = text
        .lines()
        .skip_while(|line| !line.trim_start().starts_with(&prefix));
    let heading = lines
        .next()
        .unwrap_or_else(|| panic!("no block for `{path}` in:\n{text}"));
    let depth = indent_of(heading);
    let problems = lines
        .take_while(|line| indent_of(line) > depth)
        .map(|line| line.trim().to_string())
        .collect();
    (heading.trim().to_string(), problems)
}

#[test]
fn status_attributes_each_problem_to_the_document_it_came_from() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let home = root.path().join("state");
    let run_id = run_two_documents(&repo, &home);

    let status = yunta_in!(&repo, &home, &["status", &run_id]);
    let text = stdout(&status);
    assert!(
        text.lines().any(|line| line.trim() == "✗ draft"),
        "the failing node heads its own detail: {text}"
    );

    // The node's evidence, under its id: the claim above it names the
    // same documents, in one sentence.
    let evidence = &text[text.find("✗ draft").unwrap_or_default()..];
    let (tasks_heading, tasks_problems) = document_block(evidence, &staged("tasks.yaml"));
    let (findings_heading, findings_problems) = document_block(evidence, &staged("findings.yaml"));

    // The problems block counts what it lists, and says `errors` for more
    // than one — never the `error(s)` hedge.
    for heading in [&tasks_heading, &findings_heading] {
        assert!(
            !heading.contains("error(s)"),
            "the block pluralises properly: {heading}"
        );
    }
    assert_eq!(
        tasks_heading,
        format!("{}: {} errors", staged("tasks.yaml"), tasks_problems.len()),
        "the heading counts the problems under it: {text}"
    );
    assert_eq!(
        findings_heading,
        format!(
            "{}: {} errors",
            staged("findings.yaml"),
            findings_problems.len()
        ),
        "the heading counts the problems under it: {text}"
    );

    // Attribution: the tasks document's problems are about its task, the
    // findings artifact's are about its finding, and neither block
    // carries the other's.
    assert!(
        tasks_problems.iter().all(|p| p.contains("`T001`")),
        "the tasks document's block carries only the tasks document's problems: {tasks_problems:?}"
    );
    assert!(
        findings_problems.iter().all(|p| p.contains("`F1`")),
        "the findings block carries only its own problems: {findings_problems:?}"
    );
    assert!(
        tasks_problems.iter().any(|p| p.contains("title")),
        "a task with an empty `title` says so: {tasks_problems:?}"
    );
    assert!(
        findings_problems.iter().any(|p| p.contains("detail")),
        "a finding with an empty `detail` says so: {findings_problems:?}"
    );

    // The table of nodes the whole story draws keeps one line per node,
    // cut to the line: it opens with the first document, and the block
    // under the node names every one.
    let story = stdout(&yunta_in!(&repo, &home, &["status", &run_id, "--full"]));
    let node_line = story
        .lines()
        .find(|line| line.contains("failed") && line.split_whitespace().any(|word| word == "draft"))
        .unwrap_or_else(|| panic!("no one-line verdict for `draft` in:\n{story}"));
    assert!(
        node_line.contains(&staged("tasks.yaml")),
        "the collapsed line names the first document: {node_line}"
    );
}

#[test]
fn every_level_of_a_failure_block_hangs_one_step_under_the_line_above_it() {
    // Three levels deep: the node that failed, each document that node
    // named, and each problem of that document. The steps come from one value, so a
    // reader follows the nesting by eye instead of measuring it — and a
    // level that started spelling its own margin would show up here as a
    // ladder with an uneven rung.
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let home = root.path().join("state");
    let run_id = run_two_documents(&repo, &home);

    let text = stdout(&yunta_in!(&repo, &home, &["status", &run_id]));
    let mut lines = text.lines().skip_while(|line| line.trim() != "✗ draft");
    let node = lines.next().expect("the node that failed heads its detail");
    let named = staged("tasks.yaml");
    let document = lines
        .find(|line| line.trim_start().starts_with(&named))
        .expect("a document the node did not close");
    let problem = lines.next().expect("the document's problems");

    let step = indent_of(node);
    assert!(step > 0, "the node hangs under the page: {text}");
    assert_eq!(indent_of(document), step * 2, "{text}");
    assert_eq!(
        indent_of(problem),
        step * 3,
        "one step per level, the same step every time: {text}"
    );
}

#[test]
fn status_json_carries_the_document_each_problem_belongs_to() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let home = root.path().join("state");
    let run_id = run_two_documents(&repo, &home);

    let status = yunta_in!(&repo, &home, &["status", &run_id, "--json"]);
    let state: serde_json::Value = serde_json::from_slice(&status.stdout)
        .unwrap_or_else(|e| panic!("status --json emits JSON: {e}\n{}", stdout(&status)));

    let documents = state["diagnostics"]["draft"]
        .as_array()
        .unwrap_or_else(|| panic!("the failed node's documents are data: {state:#}"));
    assert_eq!(
        documents.len(),
        2,
        "one entry per document that did not close: {state:#}"
    );

    let tasks = documents
        .iter()
        .find(|d| d["path"] == staged("tasks.yaml"))
        .unwrap_or_else(|| panic!("the tasks document is named by its path: {state:#}"));
    let findings = documents
        .iter()
        .find(|d| d["path"] == staged("findings.yaml"))
        .unwrap_or_else(|| panic!("the findings artifact is named by its path: {state:#}"));

    // The kind a consumer needs to know which shape the file had to meet.
    assert_eq!(tasks["kind"], "tasks", "{state:#}");
    assert_eq!(findings["kind"], "findings", "{state:#}");

    // And the attribution itself: a problem is reachable only through
    // the document it came from, so no consumer has to guess.
    let tasks_problems = tasks["diagnostics"].as_array().expect("tasks problems");
    let findings_problems = findings["diagnostics"]
        .as_array()
        .expect("findings problems");
    assert!(
        !tasks_problems.is_empty() && !findings_problems.is_empty(),
        "{state:#}"
    );
    assert!(
        tasks_problems.iter().all(|d| d["id"] == "T001"),
        "every tasks problem names the tasks document's own task: {state:#}"
    );
    assert!(
        findings_problems.iter().all(|d| d["id"] == "F1"),
        "every findings problem names the findings artifact's own finding: {state:#}"
    );
    assert!(
        tasks_problems
            .iter()
            .any(|d| d["problem"] == "rule" && d["code"] == "empty-title"),
        "the tasks document's task has an empty `title`: {state:#}"
    );
    assert!(
        findings_problems
            .iter()
            .any(|d| d["problem"] == "rule" && d["code"] == "empty-detail"),
        "the finding has an empty `detail`: {state:#}"
    );
}

/// A `kind: workflow` node whose child run produces nothing, declaring
/// an artifact of that child — the composition's two ends disagreeing
/// about what comes back.
const UNHELD_PARENT: &str = r#"
name: unheld-parent
nodes:
  - id: compose
    kind: workflow
    use: producer
    artifacts: { produces: [report.md] }
"#;

const UNHELD_CHILD: &str = r#"
name: producer
nodes:
  - id: work
    kind: bash
    run: "true"
"#;

/// Runs [`UNHELD_PARENT`] against a committed catalog holding
/// [`UNHELD_CHILD`], and hands back the run id the follow-up `status`
/// needs. The node fails: that is the point of the fixture.
fn run_unheld(repo: &Path, home: &Path) -> String {
    init_repo(repo);
    write(&repo.join(".yunta/workflows/producer.yaml"), UNHELD_CHILD);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "catalog"]);
    write(&repo.join("wf.yaml"), UNHELD_PARENT);
    let run = yunta_in!(repo, home, &["run", "wf.yaml"]);
    assert!(
        !run.status.success(),
        "the node must fail on what its child never produced: {}",
        stdout(&run)
    );
    run_id_from(&run)
}

#[test]
fn status_attributes_an_artifact_no_run_holds_to_that_artifact() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let home = root.path().join("state");
    let run_id = run_unheld(&repo, &home);

    let status = yunta_in!(&repo, &home, &["status", &run_id]);
    let text = stdout(&status);
    assert!(
        text.lines().any(|line| line.trim() == "✗ compose"),
        "the failing node heads its own detail: {text}"
    );
    assert!(
        text.contains("holds no artifact `report.md`"),
        "the block says which artifact did not close: {text}"
    );
}

#[test]
fn status_json_publishes_an_unheld_artifact_under_its_stable_code() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let home = root.path().join("state");
    let run_id = run_unheld(&repo, &home);

    let status = yunta_in!(&repo, &home, &["status", &run_id, "--json"]);
    let state: serde_json::Value = serde_json::from_slice(&status.stdout)
        .unwrap_or_else(|e| panic!("status --json emits JSON: {e}\n{}", stdout(&status)));

    let entries = state["diagnostics"]["compose"]
        .as_array()
        .unwrap_or_else(|| panic!("the failed node's artifacts are data: {state:#}"));
    assert_eq!(entries.len(), 1, "one artifact did not close: {state:#}");
    let entry = &entries[0];
    assert_eq!(entry["code"], "artifact-unheld", "{state:#}");
    assert_eq!(entry["artifact"]["name"], "report.md", "{state:#}");
    // The run a reader has to go look at is the child's, not this one's.
    let child = entry["run"].as_str().expect("the run it was missing from");
    assert_ne!(child, run_id, "{state:#}");
    assert!(!child.is_empty(), "{state:#}");
    // Nothing read a document, so the entry claims neither a path nor a
    // kind nor a problem inside a file.
    assert!(entry["path"].is_null(), "{state:#}");
    assert!(entry["kind"].is_null(), "{state:#}");
    assert!(entry["file"].is_null(), "{state:#}");
}

/// The workflow the one-document test drives: two nodes, the second
/// depending on the first, so a run of it reaches a stop with nodes and
/// tasks to report.
const TWO_NODES: &str = r#"
name: two-nodes
nodes:
  - id: touch
    kind: bash
    run: "echo made > made.txt"
  - id: verify
    kind: bash
    depends_on: [touch]
    run: "test -f made.txt"
"#;

#[test]
fn run_json_and_status_json_are_one_document() {
    // `yunta run --json` and `yunta status --json` answer the same
    // question about the same run, and answer it with the same document:
    // one derivation off the run's own log, so a program that learned to
    // read one reads the other.
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let home = root.path().join("state");
    write(&repo.join("wf.yaml"), TWO_NODES);

    let run = yunta_in!(&repo, &home, &["run", "wf.yaml", "--json"]);
    assert!(run.status.success(), "{}", stdout(&run));
    let from_run: serde_json::Value = serde_json::from_str(&stdout(&run))
        .unwrap_or_else(|e| panic!("run --json emits JSON: {e}\n{}", stdout(&run)));
    let run_id = from_run["run_id"].as_str().expect("the run's id");

    let status = yunta_in!(&repo, &home, &["status", run_id, "--json"]);
    let from_status: serde_json::Value = serde_json::from_str(&stdout(&status))
        .unwrap_or_else(|e| panic!("status --json emits JSON: {e}"));

    assert_eq!(
        from_run, from_status,
        "one document, two commands:\n{from_run:#}\n{from_status:#}"
    );
    assert_eq!(from_run["outcome"], "finished", "{from_run:#}");
}

// --- a session that never opened -----------------------------------------

/// A project whose one runner is a `codex` that refuses whatever it is
/// given: it writes the refusal on stderr and exits before its first
/// line, which is what a CLI rejecting the configuration this engine
/// writes it actually does.
fn run_a_dying_session(root: &Path, repo: &Path, home: &Path) -> String {
    let said = root.join("stderr.txt");
    write(&said, "url is not supported for stdio\n");
    write(
        &repo.join(".yunta/config.yaml"),
        &format!(
            "runners:\n  executor:\n    - {{ provider: codex, model: codex-model }}\nproviders:\n  \
             codex:\n    command: {stub}\nsecrets: [CODEX_STUB_STDERR_FILE]\n",
            stub = yunta_testkit_core::stubs::codex().display()
        ),
    );
    write(
        &repo.join("wf.yaml"),
        "name: dying\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \
         \"Do the thing.\"\n",
    );
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "project"]);

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_yunta"));
    yunta_testkit::hermetic(&mut command, repo, home);
    let run = command
        .args(["run", "wf.yaml"])
        .env("CODEX_STUB_STDERR_FILE", &said)
        .env("CODEX_STUB_EXIT", "2")
        .output()
        .expect("the yunta binary runs");
    run_id_from(&run)
}

#[test]
fn status_prints_the_stderr_a_dead_session_left() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let home = root.path().join("state");
    let run_id = run_a_dying_session(root.path(), &repo, &home);

    let text = stdout(&yunta_in!(&repo, &home, &["status", &run_id]));
    // What the page says, read without the breaks a wrapped sentence takes.
    let said = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        said.contains("session `codex` exited with code 2 before any terminal event"),
        "the node's own line says how the process went: {text}"
    );
    assert!(
        text.contains("url is not supported for stdio"),
        "and the page shows what the CLI said on its way out: {text}"
    );
}

#[test]
fn status_json_publishes_a_session_death_on_its_node() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    let home = root.path().join("state");
    let run_id = run_a_dying_session(root.path(), &repo, &home);

    let document: serde_json::Value = serde_json::from_str(&stdout(&yunta_in!(
        &repo,
        &home,
        &["status", &run_id, "--json"]
    )))
    .expect("a JSON document");
    let node = document["nodes"]
        .as_array()
        .and_then(|nodes| nodes.first())
        .expect("the one node");
    assert_eq!(node["session_death"]["adapter"], "codex", "{document:#}");
    assert_eq!(node["session_death"]["exit"]["end"], "code", "{document:#}");
    assert_eq!(node["session_death"]["exit"]["code"], 2, "{document:#}");
    assert_eq!(
        node["session_death"]["exit"]["stderr_tail"][0], "url is not supported for stdio",
        "{document:#}"
    );
    // A dead session names no document, so it is not a diagnostic.
    assert!(document.get("diagnostics").is_none(), "{document:#}");
}

/// A node allowed only `src/**` that writes two files outside it.
const WRITES_OUTSIDE: &str = r#"
name: writes-outside
nodes:
  - id: fix
    kind: bash
    scope: ["src/**"]
    run: "echo a > Cargo.toml && echo b > clippy.toml"
"#;

#[test]
fn status_lists_each_path_a_node_wrote_outside_its_scope() {
    let root = tempfile::tempdir().unwrap();
    let (repo, home) = (root.path().join("repo"), root.path().join("state"));
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    write(&repo.join("wf.yaml"), WRITES_OUTSIDE);
    let run_id = run_id_from(&yunta_in!(&repo, &home, &["run", "wf.yaml"]));

    let text = stdout(&yunta_in!(&repo, &home, &["status", &run_id]));
    let block: Vec<&str> = text
        .lines()
        .skip_while(|line| line.trim() != "✗ fix")
        .collect();
    for path in ["Cargo.toml", "clippy.toml"] {
        assert!(
            block.iter().any(|line| line.trim() == path),
            "every path outside the scope on a line of its own: {text}"
        );
    }
}
