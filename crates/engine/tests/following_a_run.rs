//! Where a run that follows an earlier one starts, one test per state the earlier run can be in,
//! over a real repository and an in-memory forge.
//!
//! Every run appends one line to `work.txt`, so the line count of what a run delivers says whose
//! changes it holds.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::PathBuf;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::event::{Actor, RunFollows, RunOutcome, RunStatus, Surface};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{RunId, Timestamp};
use yunta_engine::engine::{Admission, Clock, Engine};
use yunta_forge::port::{ForgePort, InMemoryForge, PullRequestState};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{PreflightMode, RunRequest, RunStartParams};
use yunta_protocol::views::{PreflightIssueKind, PreflightReport, RunView};
use yunta_testkit::agent_double::ProtocolTestProvider;
use yunta_workspace::git::HermeticGit;

/// The project every request names.
const PROJECT: &str = "shop";

/// Appends one line and keeps the change on the run's branch.
const EDIT: &str = "version: 1
defaults: {runner: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"echo line >> work.txt\"}
";

/// Appends one line and opens a pull request with it.
const SHIP: &str = "version: 1
defaults: {runner: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"echo line >> work.txt\"}
  publish: {kind: pull_request, after: [edit], title: Ship}
";

/// Changes nothing.
const LOOK: &str = "version: 1
defaults: {runner: builder, on_failure: {\"*\": ask}}
nodes:
  look: {kind: command, script: \"true\"}
";

/// Adds a file named after how many there are, and shows it at a gate.
const REVIEWED: &str = "version: 1
defaults: {runner: builder, on_failure: {\"*\": ask}}
nodes:
  edit: {kind: command, permissions: edit, scope: tree, script: \"echo line > work-$(ls | wc -l | tr -d ' ').txt\"}
  approve: {kind: gate, after: [edit], shows: [changes], ask: always, options: [{id: ok, label: Approve}]}
";

/// A repository with one commit on `main`, its daemon's engine and its forge.
struct Shop {
    _tmp: TempDir,
    repo: PathBuf,
    git: HermeticGit,
    engine: Engine,
    forge: Arc<InMemoryForge>,
}

impl Shop {
    fn open() -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("shop");
        std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
        std::fs::write(repo.join("README.md"), "shop\n").unwrap();
        std::fs::write(
            repo.join(".yunta/config.yaml"),
            "version: 1\nrunners: {builder: {provider: codex}}\n",
        )
        .unwrap();
        for (name, source) in [
            ("edit", EDIT),
            ("ship", SHIP),
            ("look", LOOK),
            ("reviewed", REVIEWED),
        ] {
            std::fs::write(repo.join(format!(".yunta/workflows/{name}.yaml")), source).unwrap();
        }
        let git =
            HermeticGit::new(tmp.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
        git.run(&repo, &["init", "-b", "main"]).unwrap();
        git.commit_all(&repo, "initial").unwrap();
        let forge = Arc::new(InMemoryForge::new());
        let clock: Clock = Arc::new(|| Timestamp::from_millis(1_700_000_000_000));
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
            _tmp: tmp,
            repo,
            git,
            engine,
            forge,
        }
    }

    fn request(workflow: &str) -> RunRequest {
        RunRequest {
            workflow: workflow.into(),
            project: Some(PROJECT.into()),
            ..RunRequest::default()
        }
    }

    /// The run `workflow` leaves, driven until it finishes or waits.
    async fn run(&self, workflow: &str) -> RunView {
        self.start(None, Self::request(workflow)).await.unwrap()
    }

    /// The run that follows `earlier`, with the same workflow and nothing else named.
    async fn after(&self, earlier: &RunView) -> Result<RunView, ProtocolError> {
        self.start(Some(&earlier.id), Self::request(&earlier.workflow))
            .await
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

    /// What the launch report says of the run that would follow `earlier`.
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

    /// The lines of `work.txt` in the commit `run` delivered.
    fn lines(&self, run: &RunView) -> usize {
        let file = format!("{}:work.txt", run.head_commit);
        let shown = self.git.run(&self.repo, &["show", &file]).unwrap();
        shown.stdout.lines().count()
    }

    /// Asserts that `later` starts at `base`, whether it carries the change of `earlier`, and
    /// that its log alone says both.
    fn assert_starts(&self, later: &RunView, earlier: &RunView, base: &str, continues: bool) {
        let follows = RunFollows {
            run: earlier.id.clone(),
            continues,
        };
        assert_eq!(later.status, RunStatus::Finished, "{later:#?}");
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
    let alice = Actor::person("alice", Surface::Cli);
    let stopped = shop.engine.stop_run(&waiting.id, alice).await.unwrap();
    std::fs::write(shop.repo.join("fix.txt"), "fix\n").unwrap();
    shop.git.commit_all(&shop.repo, "fix").unwrap();
    let later = shop.after(&stopped).await.unwrap();
    assert_eq!(later.base_sha, shop.main());
    let follows = RunFollows {
        run: stopped.id,
        continues: false,
    };
    assert_eq!(later.follows, Some(follows));
}

#[tokio::test]
async fn a_run_that_follows_one_that_changed_nothing_starts_from_the_project_base() {
    let shop = Shop::open();
    let earlier = shop.run("look").await;
    assert_eq!(earlier.outcome, Some(RunOutcome::NoChanges));
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), false);
}

#[tokio::test]
async fn a_run_that_follows_a_change_kept_on_its_branch_starts_from_that_change() {
    let shop = Shop::open();
    let earlier = shop.run("edit").await;
    assert_eq!(earlier.outcome, Some(RunOutcome::Delivered));
    let report = shop.report_after(&earlier).await;
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &earlier.head_commit, true);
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
        shop.assert_starts(&later, &earlier, &earlier.head_commit, true);
        let opened = shop.forge.get_pull_request(number(&later)).unwrap();
        assert_eq!(opened.base_branch, "main", "{state:?}");
        let includes = format!("Includes the change of {}.", earlier.id.short_id());
        assert!(opened.body.contains(&includes), "{}", opened.body);
    }
}

/// A squash leaves the change in the base under another commit, so git alone would say the base
/// does not have it: the forge's word counts.
#[tokio::test]
async fn a_run_that_follows_a_squash_merged_pull_request_starts_from_the_project_base() {
    let shop = Shop::open();
    let earlier = shop.run("ship").await;
    std::fs::write(shop.repo.join("work.txt"), "line\n").unwrap();
    shop.git.commit_all(&shop.repo, "Ship (#1)").unwrap();
    let merged = PullRequestState::Merged;
    shop.forge.set_state(number(&earlier), merged).unwrap();
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), false);
    let body = shop.forge.get_pull_request(number(&later)).unwrap().body;
    assert!(!body.contains("Includes the change of"), "{body}");
}

/// The state the log last recorded stands while the forge does not answer: here an open pull
/// request.
#[tokio::test]
async fn a_forge_that_does_not_answer_leaves_the_last_known_state() {
    let shop = Shop::open();
    let earlier = shop.run("ship").await;
    let merged = PullRequestState::Merged;
    shop.forge.set_state(number(&earlier), merged).unwrap();
    shop.forge
        .fail_next_get_pr_with_transport(number(&earlier), "timed out");
    let later = shop.after(&earlier).await.unwrap();
    shop.assert_starts(&later, &earlier, &earlier.head_commit, true);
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
    shop.assert_starts(&later, &earlier, &shop.main(), false);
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
    assert_eq!(refused.fix, format!("{gone} {fix}"));
    assert_eq!(shop.engine.list_runs().unwrap().len(), 1);
    let named = RunRequest {
        base: Some("main".into()),
        ..Shop::request("edit")
    };
    let later = shop.start(Some(&earlier.id), named).await.unwrap();
    shop.assert_starts(&later, &earlier, &shop.main(), false);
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
    shop.assert_starts(&later, &earlier, &shop.main(), false);
    assert_eq!(shop.lines(&later), 1);
    let asked_since = shop.forge.get_pull_request_calls(number(&earlier));
    assert_eq!(asked_since, asked);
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
    let question = |run: &RunView| {
        let open = run.decisions.iter().find(|decision| decision.open).unwrap();
        let view = shop.engine.get_decision(&run.id, &open.id).unwrap();
        (open.id.clone(), view)
    };
    let (decision, shown) = question(&first);
    assert!(!shown.question.contains("Includes"), "{}", shown.question);
    let approve = yunta_protocol::methods::DecisionResolveParams {
        run_id: first.id.clone(),
        decision_id: decision,
        option: yunta_domain::id::OptionId::parse("ok").unwrap(),
        text: None,
        notes: Vec::new(),
        answers: Default::default(),
        delegated_actor: None,
        expected_revision: Some(first.revision),
    };
    let alice = Actor::person("alice", Surface::Cli);
    let earlier = shop.engine.resolve_decision(&approve, alice).await.unwrap();
    assert_eq!(earlier.status, RunStatus::Finished);
    let later = shop.after(&earlier).await.unwrap();
    let (_, shown) = question(&later);
    let includes = format!("Includes the change of {}.", earlier.id.short_id());
    assert!(shown.question.ends_with(&includes), "{}", shown.question);
    let changed: Vec<_> = shown.diff_files.keys().collect();
    assert_eq!(changed, ["work-2.txt"]);
}
