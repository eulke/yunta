//! What a run changed against its base, file by file: the one answer behind `run.changes` and
//! every count of changed lines.
//!
//! It is git's diff between the commit the run started from and its last commit, read once and
//! kept in memory. When the repository no longer holds those commits, the diff a gate stored
//! when it opened stands in for it, if the run committed nothing after. What an agent edits and
//! has not committed is not a change of the run yet.
//!
//! A run with a plan also writes down which files changed
//! ([`Engine::with_its_change_kept`]), without their lines: it tells what differs from the plan long
//! after its branch is gone. The driver does it before it starts each step, so whoever works next,
//! or is asked, finds it there.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use yunta_domain::document::DocumentKind;
use yunta_domain::event::{Actor, Event, EventBody};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{RunId, Seq};
use yunta_domain::run_change::RunChange;
use yunta_domain::test_files::is_test;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::thread::{ChangedLine, ChangedLineKind, FileChange, RunChanges};
use yunta_store::traits::BlobStore;
use yunta_workspace::diff::{parse_unified_diff, DiffLine, FileDiff};

use crate::engine::Engine;
use crate::projection::{gate_diffs, ReadBlob};
use crate::recent::Recent;

/// Most lines of one file: past them a person reads the file itself, and an answer stays well
/// under what a client accepts in one message.
const FILE_LINES: usize = 5_000;

/// The diffs of a few dozen runs, or of a couple with thousands of changed lines (32 MiB).
const KEPT_DIFF_BYTES: usize = 32 * 1024 * 1024;

/// The files changed between two commits, by those commits.
pub(crate) type RecentDiffs = Recent<(String, String), Vec<FileDiff>>;

pub(crate) fn recent_diffs() -> RecentDiffs {
    Recent::within(KEPT_DIFF_BYTES)
}

/// The names of the files of a few large repositories, or of one of a hundred thousand (16 MiB).
const KEPT_NAMES_BYTES: usize = 16 * 1024 * 1024;

/// What a run found when it started.
#[derive(Debug, Default)]
pub(crate) struct Found {
    pub(crate) files: BTreeSet<String>,
    pub(crate) tests: BTreeSet<String>,
}

/// What each commit holds, by where its project keeps its tests.
pub(crate) type RecentlyFound = Recent<(String, Vec<String>), Found>;

pub(crate) fn recently_found() -> RecentlyFound {
    Recent::within(KEPT_NAMES_BYTES)
}

/// A few hundred test files of the usual size (4 MiB), more than the plans that people read in a
/// day write again.
const KEPT_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// What a file says at a commit, by the commit and its path.
pub(crate) type RecentTexts = Recent<(String, String), String>;

pub(crate) fn recent_texts() -> RecentTexts {
    Recent::within(KEPT_TEXT_BYTES)
}

/// The last change the run kept, with the event that says so. One that committed nothing has none
/// to keep, and all its log says that it changed nothing.
pub(crate) fn kept_change(
    events: &[Event],
    state: &RunState,
    read: ReadBlob<'_>,
) -> Option<(Seq, RunChange)> {
    if state.head_commit == state.base_sha && !state.base_sha.is_empty() {
        return Some((events.last()?.seq, RunChange::default()));
    }
    events.iter().rev().find_map(|event| match &event.body {
        EventBody::ChangeRecorded { change, .. } => {
            Some((event.seq, serde_json::from_slice(&read(change)?).ok()?))
        }
        _ => None,
    })
}

/// Why nobody can say what a run changed.
pub(crate) enum Unread {
    /// For the person who asked.
    Gone(&'static str),
    Failed(ProtocolError),
}

impl Engine {
    /// Only the file at `path` comes with its lines.
    pub fn run_changes(
        &self,
        run_id: &RunId,
        path: Option<&str>,
    ) -> Result<RunChanges, ProtocolError> {
        let events = self.events_for_run(run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        let state = events.iter().fold(RunState::default(), fold);
        let (files, unavailable) = match self.run_diff(run_id, &state, &events) {
            Ok(diff) => (diff, None),
            Err(Unread::Gone(why)) => (Arc::default(), Some(why.to_string())),
            Err(Unread::Failed(err)) => return Err(err),
        };
        if let Some(path) = path.filter(|_| unavailable.is_none()) {
            if files.iter().all(|file| file.path != path) {
                return Err(ProtocolError::not_found("changed file", path));
            }
        }
        Ok(RunChanges {
            base: state.base_sha,
            head: state.head_commit,
            files: files
                .iter()
                .map(|file| file_change(file, path == Some(file.path.as_str())))
                .collect(),
            unavailable,
        })
    }

    /// What the run found when it started. `None` when no repository here holds that commit.
    pub(crate) fn found_by(&self, run_id: &RunId, state: &RunState) -> Option<Arc<Found>> {
        let gone = || ProtocolError::not_found("commit", &state.base_sha);
        let tree = || self.tree_that_holds(run_id, &[&state.base_sha]);
        self.found_in(state, || tree().ok_or_else(gone)).ok()
    }

    /// The same, from the tree `within` gives. Nobody asks for it while what it holds is at hand.
    pub(crate) fn found_in(
        &self,
        state: &RunState,
        within: impl FnOnce() -> Result<PathBuf, ProtocolError>,
    ) -> Result<Arc<Found>, ProtocolError> {
        let test_paths = &state.config.workspace.test_paths;
        let named = (state.base_sha.clone(), test_paths.clone());
        self.recently_found.get(named, |(base, test_paths)| {
            let files = self.workspace().git().files_at(&within()?, base);
            let files = files.map_err(|err| ProtocolError::internal(err.to_string()))?;
            let size = files.iter().map(String::len).sum();
            let tests = files.iter().filter(|file| is_test(file, test_paths));
            let found = Found {
                tests: tests.cloned().collect(),
                files: files.into_iter().collect(),
            };
            Ok((found, size))
        })
    }

    /// What the file at `path` said when the run started. `None` when no repository here holds it.
    pub(crate) fn text_found_by(
        &self,
        run_id: &RunId,
        state: &RunState,
        path: &str,
    ) -> Option<Arc<String>> {
        let named = (state.base_sha.clone(), path.to_owned());
        let text = self.recent_texts.get(named, |(base, path)| {
            let git = self.workspace().git();
            let mut trees = self.trees_of(run_id);
            let text = trees.find_map(|tree| git.show_file_at_rev(&tree, base, path).ok());
            let sized = |text: String| {
                let size = text.len();
                (text, size)
            };
            text.map(sized).ok_or(())
        });
        text.ok()
    }

    /// The run as its log leaves it, once the log says which files it changed: what the driver
    /// starts each step from.
    pub(crate) fn with_its_change_kept(&self, run_id: &RunId) -> Result<RunState, ProtocolError> {
        let state = self.fold_run_state(run_id)?;
        if !state.goes_on() {
            return Ok(state);
        }
        let Some(kept) = self.change_to_keep(run_id, &state)? else {
            return Ok(state);
        };
        self.append_next_event(run_id, Actor::engine(), kept)?;
        self.fold_run_state(run_id)
    }

    /// Which files the run changed, when it has a plan and its head moved since it last said so. A
    /// repository git cannot read stops nobody: what the steps asked for still tells it.
    fn change_to_keep(
        &self,
        run_id: &RunId,
        state: &RunState,
    ) -> Result<Option<EventBody>, ProtocolError> {
        if state.base_sha == state.head_commit {
            return Ok(None);
        }
        let events = self.events_for_run(run_id)?;
        let has_a_plan = events.iter().any(|event| {
            matches!(
                event.body,
                EventBody::DocumentAccepted {
                    doc_kind: DocumentKind::Tasks,
                    ..
                }
            )
        });
        let kept = events.iter().rev().find_map(|event| match &event.body {
            EventBody::ChangeRecorded { commit, .. } => Some(commit),
            _ => None,
        });
        if !has_a_plan || kept == Some(&state.head_commit) {
            return Ok(None);
        }
        let (base, head) = (state.base_sha.as_str(), state.head_commit.as_str());
        let Some(tree) = self.tree_that_holds(run_id, &[base, head]) else {
            return Ok(None);
        };
        let changes = match self.workspace().git().changes_between(&tree, base, head) {
            Ok(changes) => changes,
            Err(error) => {
                tracing::warn!(run = %run_id, %error, "git cannot tell what the run changed");
                return Ok(None);
            }
        };
        let change = RunChange::of(changes, &state.config.workspace.test_paths);
        let change =
            serde_json::to_vec(&change).map_err(|err| ProtocolError::internal(err.to_string()))?;
        let change = self.blobs().put(&change, u64::MAX);
        let change = change.map_err(|err| ProtocolError::internal(err.to_string()))?;
        let commit = state.head_commit.clone();
        Ok(Some(EventBody::ChangeRecorded { commit, change }))
    }

    /// The worktree of the run, or its project, when git reads every one of `commits` there.
    fn tree_that_holds(&self, run_id: &RunId, commits: &[&str]) -> Option<PathBuf> {
        let git = self.workspace().git();
        // A repository git cannot read holds none.
        self.trees_of(run_id).find(|tree| {
            let mut commits = commits.iter();
            commits.all(|commit| git.commit_exists(tree, commit).unwrap_or(false))
        })
    }

    /// Where the commits of a run can be: its worktree, and its project once that is gone.
    fn trees_of(&self, run_id: &RunId) -> impl Iterator<Item = PathBuf> {
        let trees = [
            self.run_worktree_path(run_id),
            Some(self.project_root().to_path_buf()),
        ];
        trees.into_iter().flatten()
    }

    pub(crate) fn run_diff(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
    ) -> Result<Arc<Vec<FileDiff>>, Unread> {
        if state.base_sha == state.head_commit {
            return Ok(Arc::default());
        }
        let commits = (state.base_sha.clone(), state.head_commit.clone());
        self.recent_diffs.get(commits, |(base, head)| {
            let unified = self.unified_diff(run_id, base, head, events)?;
            let diff = parse_unified_diff(&unified, FILE_LINES);
            Ok((diff, unified.len()))
        })
    }

    fn unified_diff(
        &self,
        run_id: &RunId,
        base: &str,
        head: &str,
        events: &[Event],
    ) -> Result<String, Unread> {
        let git = self.workspace().git();
        if let Some(tree) = self.tree_that_holds(run_id, &[base, head]) {
            return git
                .diff_unified(&tree, base, Some(head))
                .map_err(|err| Unread::Failed(ProtocolError::internal(err.to_string())));
        }
        gate_diffs(events)
            .iter()
            .rfind(|gate| gate.commit == Some(head))
            .and_then(|gate| self.blobs().get(gate.diff).ok())
            .map(|unified| String::from_utf8_lossy(&unified).into_owned())
            .ok_or(Unread::Gone(
                "The commits of this run are no longer in its repository, and no step kept a copy of the change.",
            ))
    }
}

/// `shown` is whether the reader asked for its lines.
fn file_change(file: &FileDiff, shown: bool) -> FileChange {
    FileChange {
        path: file.path.clone(),
        previous_path: file.previous_path.clone(),
        added: file.added,
        removed: file.removed,
        lines: if shown {
            file.lines.iter().map(changed_line).collect()
        } else {
            Vec::new()
        },
        cut: if shown { file.cut } else { 0 },
    }
}

fn changed_line(line: &DiffLine) -> ChangedLine {
    let (kind, old, new, text) = match line {
        DiffLine::Context { old, new, text } => {
            (ChangedLineKind::Context, Some(*old), Some(*new), text)
        }
        DiffLine::Added { new, text } => (ChangedLineKind::Added, None, Some(*new), text),
        DiffLine::Removed { old, text } => (ChangedLineKind::Removed, Some(*old), None, text),
    };
    ChangedLine {
        kind,
        old,
        new,
        text: text.clone(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::path::Path;

    use serde_json::json;
    use tempfile::TempDir;
    use yunta_domain::config::RunConfig;
    use yunta_domain::event::{Actor, EventBody};
    use yunta_domain::id::{DecisionId, Digest, ProjectId, Seq, Timestamp};
    use yunta_forge::port::InMemoryForge;
    use yunta_store::traits::EventStore as _;
    use yunta_workspace::git::HermeticGit;

    use super::*;

    struct Project {
        root: PathBuf,
        git: HermeticGit,
        engine: Engine,
        base: String,
        _tmp: TempDir,
    }

    impl Project {
        fn holding(files: &[(&str, &[u8])]) -> Self {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("project");
            std::fs::create_dir_all(&root).unwrap();
            let git =
                HermeticGit::new(tmp.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
            git.run(&root, &["init", "-b", "main"]).unwrap();
            for (path, content) in files {
                std::fs::write(root.join(path), content).unwrap();
            }
            let base = committed(&git, &root);
            let engine = Engine::open(
                root.clone(),
                tmp.path().join("person"),
                tmp.path().join("data"),
                Arc::new(InMemoryForge::new()),
                Arc::new(|| Timestamp::from_millis(1_750_000_000_000)),
                true,
                yunta_testkit::host::host_paths(tmp.path().join("home")),
            )
            .unwrap();
            Self {
                root,
                git,
                engine,
                base,
                _tmp: tmp,
            }
        }

        fn write(&self, path: &str, content: &[u8]) {
            std::fs::write(self.root.join(path), content).unwrap();
        }

        fn commit(&self) -> String {
            committed(&self.git, &self.root)
        }

        fn run(&self, base: &str, steps: Vec<EventBody>) -> RunId {
            let run = RunId::example();
            let created = body(json!({
                "kind": "run_created", "project": ProjectId::from_origin("example.com/acme/ledger"), "workflow": "fix",
                "workflow_digest": Digest::of_bytes(b"workflow"),
                "config": RunConfig::default(), "base_sha": base,
            }));
            for (body, seq) in std::iter::once(created).chain(steps).zip(1..) {
                let event = Event {
                    run: run.clone(),
                    seq: Seq::new(seq).unwrap(),
                    at: Timestamp::from_millis(0),
                    actor: Actor::engine(),
                    body,
                };
                self.engine.store_arc().append(&event).unwrap();
            }
            run
        }
    }

    fn committed(git: &HermeticGit, root: &Path) -> String {
        git.run(root, &["add", "."]).unwrap();
        git.run(root, &["commit", "-m", "work"]).unwrap();
        git.rev_parse(root, "HEAD").unwrap()
    }

    fn body(raw: serde_json::Value) -> EventBody {
        serde_json::from_value(raw).unwrap()
    }

    fn works_up_to(sha: &str) -> EventBody {
        body(
            json!({ "kind": "commit_recorded", "sha": sha, "node": "fix", "step": "01J00000000000000000000021" }),
        )
    }

    fn gate_over(project: &Project, commit: &str, unified: &str) -> [EventBody; 2] {
        let stored = project.engine.blobs().put(unified.as_bytes(), u64::MAX);
        [
            body(json!({
                "kind": "node_started", "node": "ship", "visit": 1, "base_commit": commit,
                "run_changed_digest": stored.unwrap(),
            })),
            body(json!({
                "kind": "decision_opened", "decision": DecisionId::example(), "decision_kind": "gate",
                "node": "ship", "menu": [], "commit": commit,
            })),
        ]
    }

    const UNIFIED: &str = "diff --git a/src/retry.rs b/src/retry.rs
--- a/src/retry.rs
+++ b/src/retry.rs
@@ -1,2 +1,2 @@
 fn wait() {
-    sleep(1)
+    sleep(2)
";

    #[test]
    fn each_kind_of_change_reads_as_what_it_is() {
        let lines = |n: usize| (1..=n).map(|i| format!("line {i}\n")).collect::<String>();
        let project = Project::holding(&[
            ("gone.txt", b"one\ntwo\n"),
            ("kept.txt", b"same\nbefore\n"),
            ("logo.png", b"\x89PNG\x00\x01"),
            ("old_name.txt", lines(20).as_bytes()),
        ]);
        std::fs::remove_file(project.root.join("gone.txt")).unwrap();
        std::fs::remove_file(project.root.join("old_name.txt")).unwrap();
        project.write("kept.txt", b"same\nafter\n");
        project.write("logo.png", b"\x89PNG\x00\x02");
        project.write("name.txt", format!("{}line 21\n", lines(20)).as_bytes());
        project.write("table.txt", lines(FILE_LINES + 3).as_bytes());
        let head = project.commit();
        let run = project.run(&project.base, vec![works_up_to(&head)]);

        let all = project.engine.run_changes(&run, None).unwrap();
        assert_eq!((&all.base, &all.head), (&project.base, &head));
        assert_eq!(all.unavailable, None);
        assert!(all.files.iter().all(|file| file.lines.is_empty()));
        assert!(all.files.iter().all(|file| file.cut == 0));
        let counts: Vec<_> = all
            .files
            .iter()
            .map(|file| {
                let before = file.previous_path.as_deref();
                (file.path.as_str(), before, file.added, file.removed)
            })
            .collect();
        assert_eq!(
            counts,
            [
                ("gone.txt", None, 0, 2),
                ("kept.txt", None, 1, 1),
                ("logo.png", None, 0, 0),
                ("name.txt", Some("old_name.txt"), 1, 0),
                ("table.txt", None, FILE_LINES + 3, 0),
            ]
        );

        let shown = |path: &str| {
            let changes = project.engine.run_changes(&run, Some(path)).unwrap();
            let others = changes.files.iter().filter(|file| file.path != path);
            assert!(others.into_iter().all(|file| file.lines.is_empty()));
            changes
                .files
                .into_iter()
                .find(|file| file.path == path)
                .unwrap()
        };
        let read = |file: &FileChange| -> Vec<(ChangedLineKind, Option<usize>, Option<usize>)> {
            let lines = file.lines.iter();
            lines.map(|line| (line.kind, line.old, line.new)).collect()
        };
        use ChangedLineKind::{Added, Context, Removed};
        assert_eq!(
            read(&shown("gone.txt")),
            [(Removed, Some(1), None), (Removed, Some(2), None)]
        );
        assert_eq!(
            read(&shown("kept.txt")),
            [
                (Context, Some(1), Some(1)),
                (Removed, Some(2), None),
                (Added, None, Some(2)),
            ]
        );
        assert!(shown("logo.png").lines.is_empty());
        let long = shown("table.txt");
        assert_eq!((long.lines.len(), long.cut), (FILE_LINES, 3));

        let unchanged = project.engine.run_changes(&run, Some("README.md"));
        assert_eq!(
            unchanged.unwrap_err().code,
            yunta_protocol::error::ErrorCode::NotFound
        );
    }

    #[test]
    fn a_change_whose_commits_are_gone_is_the_one_its_last_gate_kept() {
        let project = Project::holding(&[("kept.txt", b"same\n")]);
        let (base, head) = ("1".repeat(40), "2".repeat(40));
        let mut steps = vec![works_up_to(&head)];
        steps.extend(gate_over(&project, &head, UNIFIED));
        let run = project.run(&base, steps);

        let changes = project
            .engine
            .run_changes(&run, Some("src/retry.rs"))
            .unwrap();
        assert_eq!(changes.unavailable, None);
        assert_eq!((&changes.base, &changes.head), (&base, &head));
        let [file] = changes.files.as_slice() else {
            panic!("{:?}", changes.files);
        };
        assert_eq!((file.added, file.removed, file.lines.len()), (1, 1, 3));
    }

    #[test]
    fn a_change_nobody_kept_says_why_it_cannot_be_read() {
        let (base, head, later) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        let without_a_gate = |_: &Project| vec![works_up_to(&head)];
        let committed_after_its_gate = |project: &Project| {
            let mut steps = vec![works_up_to(&head)];
            steps.extend(gate_over(project, &head, UNIFIED));
            steps.push(works_up_to(&later));
            steps
        };
        type Steps<'a> = &'a dyn Fn(&Project) -> Vec<EventBody>;
        for steps in [&without_a_gate as Steps, &committed_after_its_gate] {
            let project = Project::holding(&[("kept.txt", b"same\n")]);
            let run = project.run(&base, steps(&project));
            let changes = project.engine.run_changes(&run, Some("kept.txt")).unwrap();
            assert!(changes.files.is_empty());
            let why = changes.unavailable.unwrap();
            assert!(why.contains("no longer in its repository"), "{why}");
        }
    }

    #[test]
    fn the_change_of_a_head_is_read_from_the_repository_once() {
        let project = Project::holding(&[("kept.txt", b"before\n")]);
        project.write("kept.txt", b"after\n");
        let head = project.commit();
        let run = project.run(&project.base, vec![works_up_to(&head)]);
        let first = project.engine.run_changes(&run, None).unwrap();
        assert_eq!(first.files.len(), 1);

        std::fs::rename(project.root.join(".git"), project.root.join("moved")).unwrap();
        assert_eq!(project.engine.run_changes(&run, None).unwrap(), first);
    }

    /// The driver asks before every step, and most of them commit nothing. What it keeps is read
    /// long after git forgot the commits.
    #[test]
    fn a_run_with_a_plan_keeps_what_it_changed_once_for_each_commit() {
        let project = Project::holding(&[("kept.txt", b"before\n")]);
        project.write("kept.txt", b"after\n");
        let head = project.commit();
        let plan = body(json!({
            "kind": "document_accepted", "node": "plan", "visit": 1, "output": "tasks",
            "doc_kind": "tasks", "digest": Digest::of_bytes(b"a plan"),
        }));
        let run = project.run(&project.base, vec![works_up_to(&head), plan]);
        let engine = &project.engine;
        let kept = || {
            let events = engine.events_for_run(&run).unwrap();
            let kept = events.iter().filter_map(|event| match &event.body {
                EventBody::ChangeRecorded { commit, .. } => Some(commit.clone()),
                _ => None,
            });
            (kept.collect::<Vec<_>>(), events)
        };
        for _ in 0..2 {
            let state = engine.with_its_change_kept(&run).unwrap();
            assert_eq!(kept().0, [head.as_str()]);
            assert_eq!(state.last_seq, 4, "the state holds what was just kept");
        }

        // Git cannot tell this one, and the run goes on with what it kept before.
        let lost = Event {
            run: run.clone(),
            seq: Seq::new(5).unwrap(),
            at: Timestamp::from_millis(0),
            actor: Actor::engine(),
            body: works_up_to(&"9".repeat(40)),
        };
        engine.store_arc().append(&lost).unwrap();
        engine.with_its_change_kept(&run).unwrap();
        let (commits, events) = kept();
        assert_eq!(commits, [head.as_str()]);
        let read = |digest: &Digest| engine.blobs().get(digest).ok();
        let state = engine.fold_run_state(&run).unwrap();
        let (seq, change) = kept_change(&events, &state, &read).unwrap();
        assert_eq!(seq.get(), 4);
        let files: Vec<&str> = change.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(files, ["kept.txt"]);
    }

    #[test]
    fn a_run_with_no_plan_keeps_nothing_of_what_it_changed() {
        let project = Project::holding(&[("kept.txt", b"before\n")]);
        project.write("kept.txt", b"after\n");
        let run = project.run(&project.base, vec![works_up_to(&project.commit())]);
        assert_eq!(
            project.engine.with_its_change_kept(&run).unwrap().last_seq,
            2
        );
    }

    #[test]
    fn a_run_that_committed_nothing_changed_nothing() {
        let project = Project::holding(&[("kept.txt", b"same\n")]);
        let run = project.run(&project.base, Vec::new());
        let changes = project.engine.run_changes(&run, None).unwrap();
        assert!(changes.files.is_empty());
        assert_eq!(changes.unavailable, None);
    }
}
