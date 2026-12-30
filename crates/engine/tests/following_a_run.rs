//! Where a run that follows an earlier one starts, one test per state the earlier run can be in,
//! over a real repository, a remote of it and an in-memory forge.
//!
//! Most runs append one line to `work.txt`, so the line count of what a run delivers says whose
//! changes it holds.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::event::{Actor, RunFollows, RunOutcome, RunStatus, Surface};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{OptionId, RunId, Timestamp};
use yunta_engine::engine::{Admission, Clock, Engine};
use yunta_engine::thread::RunReader;
use yunta_forge::port::{ForgePort, InMemoryForge, PullRequestState};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{
    DecisionResolveParams, PreflightMode, RunDeleteParams, RunRequest, RunStartParams,
};
use yunta_protocol::thread::AddresseeKind;
use yunta_protocol::views::{DecisionView, PreflightIssueKind, PreflightReport, RunView};
use yunta_testkit::agent_double::ProtocolTestProvider;
use yunta_workspace::git::HermeticGit;

const PROJECT: &str = "shop";

/// Appends one line and keeps the change on the run's branch.
const EDIT: &str = "version: 1
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"echo line >> work.txt\"}
";

/// Appends one line and opens a pull request with it.
const SHIP: &str = "version: 1
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"echo line >> work.txt\"}
  publish: {kind: pull_request, after: [edit], title: Ship}
";

/// Changes nothing.
const LOOK: &str = "version: 1
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  look: {kind: command, script: \"true\"}
";

/// Adds a file, and changes nothing once it is there.
const ONCE: &str = "version: 1
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"test -f once.txt || echo line > once.txt\"}
";

/// Adds a file named after how many there are, and shows it at a gate.
const REVIEWED: &str = "version: 1
defaults: {role: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"echo line > work-$(ls | wc -l | tr -d ' ').txt\"}
  approve: {kind: gate, after: [edit], shows: [changes], ask: always, options: [{id: ok, label: Approve}]}
";

struct Shop {
    tmp: TempDir,
    repo: PathBuf,
    git: HermeticGit,
    engine: Arc<Engine>,
    forge: Arc<InMemoryForge>,
    /// The time, which passes only when a test says so.
    now: Arc<AtomicI64>,
}

impl Shop {
    fn open() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("shop");
        std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
        std::fs::write(repo.join("README.md"), "shop\n").unwrap();
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            "version: 1\nagent_profiles: {builder: {provider: codex}}\n",
        )
        .unwrap();
        for (name, source) in [
            ("edit", EDIT),
            ("ship", SHIP),
            ("look", LOOK),
            ("once", ONCE),
            ("reviewed", REVIEWED),
        ] {
            std::fs::write(repo.join(format!(".yunta/workflows/{name}.yaml")), source).unwrap();
        }
        let git =
            HermeticGit::new(tmp.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.commit_all(&repo, "initial").unwrap();
        let forge = Arc::new(InMemoryForge::new());
        let now = Arc::new(AtomicI64::new(1_700_000_000_000));
        let clock: Clock = {
            let now = Arc::clone(&now);
            Arc::new(move || Timestamp::from_millis(now.load(Ordering::SeqCst)))
        };
        let engine = Engine::open(
            repo.clone(),
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::clone(&forge) as Arc<dyn ForgePort>,
            clock,
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        engine.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        Self {
            tmp,
            repo,
            git,
            engine: Arc::new(engine),
            forge,
            now,
        }
    }

    fn request(workflow: &str) -> RunRequest {
        RunRequest {
            workflow: workflow.into(),
            project: Some(PROJECT.into()),
            ..RunRequest::default()
        }
    }

    async fn run(&self, workflow: &str) -> RunView {
        self.start(None, Self::request(workflow)).await.unwrap()
    }

    /// The window of `earlier` has to say where the new run started.
    async fn after(&self, earlier: &RunView) -> Result<RunView, ProtocolError> {
        let later = self
            .start(Some(&earlier.id), Self::request(&earlier.workflow))
            .await?;
        let includes = later.follows.as_ref().unwrap().includes.as_ref();
        let (from, included) = self.next_start_of(&earlier.id);
        assert_eq!(included.as_ref(), includes, "{from}");
        let from_the_base = from == "From a fresh base" || from.starts_with("From main, which");
        assert_eq!(from_the_base, includes.is_none(), "{from}");
        Ok(later)
    }

    /// Where the window of `run` says that the next one starts, and whose change that brings.
    fn next_start_of(&self, run: &RunId) -> (String, Option<RunId>) {
        let alice = RunReader {
            may_start: true,
            ..RunReader::default()
        };
        let thread = self.engine.run_thread(run, &alice).unwrap();
        let next = thread
            .addressees
            .into_iter()
            .find_map(|takes| match takes.to {
                AddresseeKind::NextRun { includes } => Some((takes.note.unwrap(), includes)),
                _ => None,
            });
        next.expect("the box starts the next run")
    }

    async fn start(
        &self,
        follows: Option<&RunId>,
        run: RunRequest,
    ) -> Result<RunView, ProtocolError> {
        let alice = Actor::person("alice", Surface::Cli);
        let params = RunStartParams {
            follows: follows.cloned(),
            run,
            return_after_commit: false,
        };
        let admission = self
            .engine
            .admit_run_for_project_scoped(&params, Some(PROJECT), alice.clone(), true, None, |_| {
                std::future::ready(Ok(()))
            })
            .await?;
        match admission {
            Admission::AlreadyStarted(run) => Ok(*run),
            Admission::Created(run) => {
                self.engine.drive_run(&run, alice).await?;
                self.engine.get_run(&run)
            }
        }
    }

    async fn report_after(&self, earlier: &RunView) -> PreflightReport {
        let request = Self::request(&earlier.workflow);
        let followed = self
            .engine
            .followed_run(&earlier.id, &request, PROJECT)
            .await
            .unwrap();
        self.engine
            .preflight_dialing_gateways(
                &request,
                Some(&followed),
                PreflightMode::Launch,
                true,
                false,
                Some(PROJECT),
            )
            .await
            .unwrap()
            .report
    }

    fn main(&self) -> String {
        self.git.rev_parse(&self.repo, "main").unwrap()
    }

    /// Gives the repository a remote with its `main`, and returns the clone somebody else works
    /// in: what they push reaches this repository only when it is fetched.
    fn share(&self) -> PathBuf {
        let [origin, other] = ["origin.git", "other"].map(|name| self.tmp.path().join(name));
        let (origin, clone) = (origin.to_str().unwrap(), other.to_str().unwrap());
        let git = |args: &[&str]| self.git.run(&self.repo, args).unwrap();
        git(&["init", "--bare", "-b", "main", origin]);
        git(&["remote", "add", "origin", origin]);
        git(&["push", "origin", "main"]);
        git(&["clone", origin, clone]);
        other
    }

    /// Squashes the pull request of `run` into `branch` of the remote from `other`, and returns
    /// the commit that leaves there.
    fn merge_elsewhere(&self, other: &Path, run: &RunView, branch: &str) -> String {
        std::fs::write(other.join("work.txt"), "line\n").unwrap();
        self.git.commit_all(other, "Ship (#1)").unwrap();
        let target = format!("HEAD:refs/heads/{branch}");
        self.git.run(other, &["push", "origin", &target]).unwrap();
        let merge = self.git.rev_parse(other, "HEAD").unwrap();
        self.forge.set_base_branch(number(run), branch).unwrap();
        self.merged_as(run, Some(merge.clone()));
        merge
    }

    fn merged_as(&self, run: &RunView, commit: Option<String>) {
        let merged = PullRequestState::Merged;
        self.forge.set_state(number(run), merged).unwrap();
        self.forge
            .set_merge_commit_sha(number(run), commit)
            .unwrap();
    }

    async fn stop(&self, run: &RunView) -> RunView {
        let alice = Actor::person("alice", Surface::Cli);
        self.engine.stop_run(&run.id, alice).await.unwrap()
    }

    /// Somebody reads `run`: whether that asked the forge, and what the pull request shows after
    /// the answer.
    async fn read(&self, run: &RunId) -> (bool, String) {
        let state = || {
            self.engine
                .get_run(run)
                .unwrap()
                .pull_request
                .unwrap()
                .state
        };
        let shown = self.engine.get_run(run).unwrap();
        match self.engine.follow_pull_request(&shown) {
            Some(question) => {
                question.await.unwrap();
                (true, state())
            }
            None => (false, state()),
        }
    }

    fn gate(&self, run: &RunView) -> DecisionView {
        let open = run.decisions.iter().find(|decision| decision.open).unwrap();
        self.engine.get_decision(&run.id, &open.id).unwrap()
    }

    async fn approve(&self, run: &RunView) -> RunView {
        let approve = DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: self.gate(run).id,
            option: OptionId::parse("ok").unwrap(),
            text: None,
            notes: Vec::new(),
            model: None,
            answers: Default::default(),
            expected_revision: Some(run.revision),
            outside_plan: None,
        };
        let alice = Actor::person("alice", Surface::Cli);
        self.engine.resolve_decision(&approve, alice).await.unwrap()
    }

    fn lines(&self, run: &RunView) -> usize {
        let file = format!("{}:work.txt", run.head_commit);
        let shown = self.git.run(&self.repo, &["show", &file]).unwrap();
        shown.stdout.lines().count()
    }

    /// The log of `later` alone has to say all of it.
    fn assert_starts(
        &self,
        later: &RunView,
        earlier: &RunView,
        base: &str,
        includes: Option<&RunView>,
    ) {
        let follows = RunFollows {
            run: earlier.id.clone(),
            includes: includes.map(|run| run.id.clone()),
        };
        assert!(later.failures.is_empty(), "{later:#?}");
        assert_eq!(later.base_sha, base);
        assert_eq!(later.follows.as_ref(), Some(&follows));
        let events = self.engine.events_for_run(&later.id).unwrap();
        let told = events.iter().fold(RunState::default(), fold);
        assert_eq!(told.follows, Some(follows));
    }
}

fn number(run: &RunView) -> u64 {
    run.pull_request.as_ref().expect("a pull request").number
}

/// A stopped run left work nobody accepted, so its correction starts from what the project has.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_that_follows_a_stopped_one_starts_from_the_project_base() {
    let shop = Shop::open();
    let waiting = shop.run("reviewed").await;
    assert_eq!(waiting.status, RunStatus::Waiting);
    let refused = shop.after(&waiting).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("followed_run"));
    let stopped = shop.stop(&waiting).await;
    std::fs::write(shop.repo.join("fix.txt"), "fix\n").unwrap();
    shop.git.commit_all(&shop.repo, "fix").unwrap();
    let later = shop.after(&stopped).await.unwrap();
    shop.assert_starts(&later, &stopped, &shop.main(), None);
}

/// A follow-up asks for something about the change it starts from, so starting it over keeps
/// that change. The gate names the run that made it, not the stopped one, whose work is left out.
#[tokio::test]
async fn starting_a_stopped_follow_up_over_keeps_the_change_it_was_about() {
    let shop = Shop::open();
    let first = shop.run("reviewed").await;
    let first = shop.approve(&first).await;
    let second = shop.after(&first).await.unwrap();
    let stopped = shop.stop(&second).await;
    let third = shop.after(&stopped).await.unwrap();
    shop.assert_starts(&third, &stopped, &first.head_commit, Some(&first));
    let includes = format!("Includes the change of {}.", first.id.short_id());
    let question = shop.gate(&third).question;
    assert!(question.ends_with(&includes), "{question}");
}

#[tokio::test]
async fn a_run_that_follows_one_that_changed_nothing_starts_from_the_project_base() {
    let shop = Shop::open();
    let earlier = shop.run("look").await;
    assert_eq!(earlier.outcome, Some(RunOutcome::NoChanges));
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), None);
}

/// Nothing says that a change is missing when a run that made none passes it on, so the run
/// after it starts from it too, also once the run that made it was deleted.
#[tokio::test]
async fn a_follow_up_that_changed_nothing_passes_on_the_change_it_started_from() {
    let shop = Shop::open();
    let first = shop.run("once").await;
    let second = shop.after(&first).await.unwrap();
    assert_eq!(second.outcome, Some(RunOutcome::NoChanges));
    let third = shop.after(&second).await.unwrap();
    shop.assert_starts(&third, &second, &first.head_commit, Some(&first));
    let delete = RunDeleteParams {
        run_id: first.id.clone(),
        force: true,
    };
    shop.engine.delete_run(&delete).await.unwrap();
    let fourth = shop.after(&second).await.unwrap();
    shop.assert_starts(&fourth, &second, &first.head_commit, Some(&first));
}

#[tokio::test]
async fn a_run_that_follows_a_change_kept_on_its_branch_starts_from_that_change() {
    let shop = Shop::open();
    let earlier = shop.run("edit").await;
    assert_eq!(earlier.outcome, Some(RunOutcome::Delivered));
    let report = shop.report_after(&earlier).await;
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &earlier.head_commit, Some(&earlier));
    assert_eq!(shop.lines(&later), 2, "it delivers both changes");
    assert_eq!(
        (report.base_sha, report.follows),
        (Some(later.base_sha), later.follows),
        "the launch report says where the run starts"
    );
}

#[tokio::test]
async fn a_run_that_follows_an_open_or_closed_pull_request_starts_from_its_change() {
    for state in [PullRequestState::Open, PullRequestState::Closed] {
        let shop = Shop::open();
        let earlier = shop.run("ship").await;
        shop.forge.set_state(number(&earlier), state).unwrap();
        let later = shop.after(&earlier).await.unwrap();
        shop.assert_starts(&later, &earlier, &earlier.head_commit, Some(&earlier));
        let opened = shop.forge.get_pull_request(number(&later)).unwrap();
        assert_eq!(opened.base_branch, "main", "{state:?}");
        let includes = format!("Includes the change of {}.", earlier.id.short_id());
        assert!(opened.body.contains(&includes), "{}", opened.body);
    }
}

/// A squash leaves the change in the base under another commit, so git alone would say the base
/// does not have it: the forge says which commit that is.
#[tokio::test]
async fn a_run_that_follows_a_squash_merged_pull_request_starts_from_the_project_base() {
    let shop = Shop::open();
    let earlier = shop.run("ship").await;
    std::fs::write(shop.repo.join("work.txt"), "line\n").unwrap();
    shop.git.commit_all(&shop.repo, "Ship (#1)").unwrap();
    shop.merged_as(&earlier, Some(shop.main()));
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), None);
    let body = shop.forge.get_pull_request(number(&later)).unwrap().body;
    assert!(!body.contains("Includes the change of"), "{body}");
}

/// The usual way a pull request merges leaves the person's own branch behind. The change is on
/// the branch of the remote, and the person's stays theirs to move.
#[tokio::test]
async fn a_run_that_follows_a_change_merged_on_the_remote_starts_from_the_remote_branch() {
    let shop = Shop::open();
    let other = shop.share();
    let earlier = shop.run("ship").await;
    let merge = shop.merge_elsewhere(&other, &earlier, "main");
    let before = shop.main();
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &merge, None);
    assert_eq!(shop.lines(&later), 2);
    assert_eq!(shop.main(), before);
}

/// Starting from the project's base would drop the change, and starting from the remote's branch
/// would drop work of the person's own or land on a branch that is not the project's. The run
/// says that it holds the change also when the remote's branch has that very commit: a run that
/// starts it over reads it there.
#[tokio::test]
async fn a_merge_no_run_can_start_from_leaves_the_change_itself() {
    for obstacle in [
        "main has work of its own",
        "main has work of its own and the merge kept the commit",
        "the remote cannot be read",
        "another branch took it",
        "the forge names no commit",
    ] {
        let shop = Shop::open();
        let other = shop.share();
        let earlier = shop.run("ship").await;
        let branch = match obstacle {
            "another branch took it" => "next",
            _ => "main",
        };
        shop.merge_elsewhere(&other, &earlier, branch);
        if obstacle.ends_with("the merge kept the commit") {
            let kept = format!("+{}:refs/heads/main", earlier.head_commit);
            shop.git
                .run(&shop.repo, &["push", "origin", &kept])
                .unwrap();
            shop.merged_as(&earlier, Some(earlier.head_commit.clone()));
        }
        match obstacle {
            "main has work of its own"
            | "main has work of its own and the merge kept the commit" => {
                std::fs::write(shop.repo.join("mine.txt"), "mine\n").unwrap();
                shop.git.commit_all(&shop.repo, "mine").unwrap();
            }
            "the remote cannot be read" => {
                std::fs::remove_dir_all(shop.tmp.path().join("origin.git")).unwrap();
            }
            "the forge names no commit" => shop.merged_as(&earlier, None),
            _ => {}
        }
        let report = shop.report_after(&earlier).await;
        let follows = RunFollows {
            run: earlier.id.clone(),
            includes: Some(earlier.id.clone()),
        };
        assert_eq!(
            (report.base_sha, report.follows),
            (Some(earlier.head_commit), Some(follows)),
            "{obstacle}"
        );
        // Only the start learns these two: it reads the remote, and asks the forge for the commit.
        let known_later = ["the remote cannot be read", "the forge names no commit"];
        if !known_later.contains(&obstacle) {
            let (from, _) = shop.next_start_of(&earlier.id);
            assert_eq!(from, "From this run's branch", "{obstacle}");
        }
    }
}

/// The state the log last recorded stands while the forge does not answer: here an open pull
/// request.
#[tokio::test]
async fn a_forge_that_does_not_answer_leaves_the_last_known_state() {
    let shop = Shop::open();
    let earlier = shop.run("ship").await;
    shop.merged_as(&earlier, None);
    shop.forge
        .fail_next_get_pr_with_transport(number(&earlier), "timed out");
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &earlier.head_commit, Some(&earlier));
}

#[tokio::test]
async fn a_run_that_follows_a_change_already_in_the_base_starts_from_the_project_base() {
    let shop = Shop::open();
    let earlier = shop.run("edit").await;
    shop.git
        .run(&shop.repo, &["merge", "--ff-only", &earlier.head_commit])
        .unwrap();
    std::fs::write(shop.repo.join("next.txt"), "next\n").unwrap();
    shop.git.commit_all(&shop.repo, "next").unwrap();
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), None);
}

/// Starting from the project's base instead would drop a change the person counts on, so the
/// start is refused, by the launch report too, until they name where to start.
#[tokio::test]
async fn a_run_that_follows_a_change_that_is_gone_is_refused() {
    let shop = Shop::open();
    let earlier = shop.run("edit").await;
    let branch = earlier.branch.clone().unwrap();
    for args in [
        &["worktree", "remove", "--force", branch.as_str()][..],
        &["branch", "-D", branch.as_str()],
        &["reflog", "expire", "--expire=now", "--all"],
        &["gc", "--prune=now", "--quiet"],
    ] {
        shop.git.run(&shop.repo, args).unwrap();
    }
    let gone = "The change of that run is no longer in this repository.";
    let fix = "Start from a branch or from the project's base.";
    let report = shop.report_after(&earlier).await;
    let [issue] = &report.issues[..] else {
        panic!("{report:#?}");
    };
    assert_eq!(issue.kind, PreflightIssueKind::BaseRefInvalid);
    assert_eq!((issue.message.as_str(), issue.fix.as_str()), (gone, fix));
    let refused = shop.after(&earlier).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Invalid);
    assert_eq!(refused.problem, format!("{gone} {fix}"));
    assert_eq!(shop.engine.list_runs().unwrap().len(), 1);
    let named = RunRequest {
        base: Some("main".into()),
        ..Shop::request("edit")
    };
    let later = shop.start(Some(&earlier.id), named).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), None);
}

/// The forge is not asked either: nothing it says moves a start whose base is named.
#[tokio::test]
async fn a_base_the_person_names_wins_over_the_change_of_the_earlier_run() {
    let shop = Shop::open();
    let earlier = shop.run("ship").await;
    let asked = shop.forge.get_pull_request_calls(number(&earlier));
    let named = RunRequest {
        base: Some("main".into()),
        ..Shop::request("ship")
    };
    let later = shop.start(Some(&earlier.id), named).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), None);
    assert_eq!(shop.lines(&later), 1);
    let asked_since = shop.forge.get_pull_request_calls(number(&earlier));
    assert_eq!(asked_since, asked);
}

/// What a run delivers besides its own change follows from the commit it starts at, not from who
/// chose that commit, so a person who names the branch of the earlier run reads it too.
#[tokio::test]
async fn a_named_base_that_holds_the_change_of_the_earlier_run_says_so() {
    let shop = Shop::open();
    let earlier = shop.run("ship").await;
    let named = RunRequest {
        base: earlier.branch.clone(),
        ..Shop::request("ship")
    };
    let later = shop.start(Some(&earlier.id), named).await.unwrap();
    shop.assert_starts(&later, &earlier, &earlier.head_commit, Some(&earlier));
    let body = shop.forge.get_pull_request(number(&later)).unwrap().body;
    let includes = format!("Includes the change of {}.", earlier.id.short_id());
    assert!(body.contains(&includes), "{body}");
}

/// Work in a workspace belongs to its members, so a run in one is followed there and nowhere
/// else, and neither does a workspace take in the change of a run that was in none.
#[tokio::test]
async fn a_run_is_followed_in_its_own_workspace_only() {
    let shop = Shop::open();
    let inside = |workspace: Option<&str>| RunRequest {
        workspace: workspace.map(str::to_string),
        ..Shop::request("edit")
    };
    for own in [None, Some("checkout")] {
        let earlier = shop.start(None, inside(own)).await.unwrap();
        for other in [None, Some("checkout"), Some("returns")] {
            let later = shop.start(Some(&earlier.id), inside(other)).await;
            if own == other {
                assert_eq!(later.unwrap().follows.unwrap().run, earlier.id);
            } else {
                let refused = later.unwrap_err();
                assert_eq!(refused.rule.as_deref(), Some("followed_run"), "{own:?}");
            }
        }
    }
}

/// A start sent twice is one run, and the change it starts from is the one the first answer
/// found, whatever happened to it since. The key does not start a run after another one.
#[tokio::test]
async fn a_request_key_used_twice_gives_one_run() {
    let shop = Shop::open();
    let earlier = shop.run("edit").await;
    let other = shop.run("edit").await;
    let keyed = || RunRequest {
        idempotency_key: Some("next-request".into()),
        ..Shop::request("edit")
    };
    let later = shop.start(Some(&earlier.id), keyed()).await.unwrap();
    shop.git
        .run(&shop.repo, &["merge", "--ff-only", &earlier.head_commit])
        .unwrap();
    let again = shop.start(Some(&earlier.id), keyed()).await.unwrap();
    assert_eq!((&again.id, &again.follows), (&later.id, &later.follows));
    for follows in [None, Some(&other.id)] {
        let refused = shop.start(follows, keyed()).await.unwrap_err();
        assert_eq!(refused.rule.as_deref(), Some("followed_run"));
    }
    assert_eq!(shop.engine.list_runs().unwrap().len(), 3);
}

/// The diff at the gate is against the change the run started from, so the gate says that
/// approving it delivers that one too.
/// Reached by: `crates/engine/src/projection.rs`
#[tokio::test]
async fn the_gate_that_shows_the_changes_says_whose_else_they_include() {
    let shop = Shop::open();
    let first = shop.run("reviewed").await;
    let shown = shop.gate(&first);
    assert!(!shown.question.contains("Includes"), "{}", shown.question);
    let earlier = shop.approve(&first).await;
    assert_eq!(earlier.status, RunStatus::Finished);
    let later = shop.after(&earlier).await.unwrap();
    let shown = shop.gate(&later);
    let includes = format!("Includes the change of {}.", earlier.id.short_id());
    assert!(shown.question.ends_with(&includes), "{}", shown.question);
    let changed: Vec<_> = shown.diff_files.keys().collect();
    assert_eq!(changed, ["work-2.txt"]);
}

/// However many readers a finished run has, the forge hears one question every `forge.poll`, and
/// none once the pull request merged, which is its end.
/// Reached by: `crates/server/src/dispatch.rs`
#[tokio::test]
async fn whoever_reads_a_finished_run_learns_what_became_of_its_pull_request() {
    let shop = Shop::open();
    let finished = shop.run("ship").await;
    for (seconds, says, read) in [
        (0, PullRequestState::Approved, (true, "approved")),
        (59, PullRequestState::Closed, (false, "approved")),
        (1, PullRequestState::Closed, (true, "closed")),
        (60, PullRequestState::Merged, (true, "merged")),
        (60, PullRequestState::Merged, (false, "merged")),
    ] {
        shop.now.fetch_add(seconds * 1_000, Ordering::SeqCst);
        shop.forge.set_state(number(&finished), says).unwrap();
        let (asked, state) = shop.read(&finished.id).await;
        assert_eq!((asked, state.as_str()), read, "{says:?} after {seconds}s");
    }
}

#[tokio::test]
async fn a_project_that_never_polls_its_forge_asks_nothing_when_a_run_is_read() {
    let shop = Shop::open();
    let finished = shop.run("ship").await;
    let config = shop.repo.join(".yunta/config.yaml");
    let quiet = "version: 1\nagent_profiles: {builder: {provider: codex}}\nforge: {poll: 0s}\n";
    std::fs::write(config, quiet).unwrap();
    assert_eq!(shop.read(&finished.id).await, (false, "open".to_string()));
}

/// The log of a run that ended is closed and its receipt vouches for it as it stands, so what
/// the forge says afterwards shows in the run's view and writes nothing.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_finished_run_says_what_became_of_its_pull_request() {
    let shop = Shop::open();
    let finished = shop.run("ship").await;
    let log = shop.engine.events_for_run(&finished.id).unwrap();
    let merge = shop.main();
    shop.merged_as(&finished, Some(merge.clone()));
    let read = |run: RunView| {
        let shown = run.pull_request.unwrap();
        (run.revision, shown.state, shown.merge_commit)
    };
    let said = |state: &str, commit: Option<String>| (finished.revision, state.to_string(), commit);
    assert_eq!(read(finished.clone()), said("open", None));
    let alice = Actor::person("alice", Surface::Cli);
    let synced = shop.engine.sync_run(&finished.id, alice.clone()).await;
    assert_eq!(read(synced.unwrap()), said("merged", Some(merge.clone())));
    assert_eq!(shop.engine.events_for_run(&finished.id).unwrap(), log);
    shop.forge
        .fail_next_get_pr_with_transport(number(&finished), "timed out");
    shop.engine.sync_run(&finished.id, alice).await.unwrap_err();
    let shown = shop.engine.get_run(&finished.id).unwrap();
    assert_eq!(read(shown), said("merged", Some(merge)));
}
