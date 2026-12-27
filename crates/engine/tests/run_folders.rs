//! Several runs of one ticket, in projects that name the folder and the branch of a run after it.
//!
//! The first visit of `fix` leaves a draft it did not commit and fails, so its run waits for an
//! answer with that draft in its folder. The next visit finishes only over a draft.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::event::{Actor, EventBody, RunStatus, Surface};
use yunta_domain::id::{OptionId, RunId, Timestamp};
use yunta_domain::naming::{NamingContext, WorkspaceNamingConfig};
use yunta_engine::engine::{Engine, PruneRunOwner};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionResolveParams, RunDeleteParams, RunPruneParams, RunRequest, WorkspacePreviewParams,
};
use yunta_protocol::views::RunView;
use yunta_testkit::agent_double::ProtocolTestProvider;
use yunta_workspace::git::HermeticGit;

const FIX: &str = "version: 1
defaults: {runner: builder, on_failure: {\"*\": ask}}
nodes:
  fix: {kind: command, permissions: edit, scope: tree, script: \"if test -f draft.txt; then mv draft.txt fix.txt; else echo draft > draft.txt; exit 1; fi\"}
";

struct Daemon {
    tmp: TempDir,
    git: HermeticGit,
    shop: Engine,
}

impl Daemon {
    fn open(folder: &str, branch: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let git =
            HermeticGit::new(tmp.path().join("git"), &yunta_testkit::host::path_var()).unwrap();
        let shop = repository(tmp.path(), &git, "shop", folder, branch);
        Self::over(tmp, git, shop)
    }

    /// The same daemon once it stopped and started again, so that no run holds a lease.
    fn restarted(self) -> Self {
        let Self { tmp, git, shop } = self;
        let root = shop.project_root().to_path_buf();
        drop(shop);
        Self::over(tmp, git, root)
    }

    fn over(tmp: TempDir, git: HermeticGit, shop: PathBuf) -> Self {
        let shop = Engine::open(
            shop,
            tmp.path().join("person"),
            tmp.path().join("data"),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_700_000_000_000)),
            true,
            yunta_testkit::host::host_paths(tmp.path().join("home")),
        )
        .unwrap();
        shop.set_provider_factory(ProtocolTestProvider::auto_fulfill_factory());
        Self { tmp, git, shop }
    }

    /// Another project of the same daemon.
    fn project(&self, name: &str, folder: &str, branch: &str) -> Engine {
        let root = repository(self.tmp.path(), &self.git, name, folder, branch);
        self.shop.for_project_root(root).unwrap()
    }
}

fn repository(parent: &Path, git: &HermeticGit, name: &str, folder: &str, branch: &str) -> PathBuf {
    let repo = parent.join(name);
    std::fs::create_dir_all(repo.join(".yunta/workflows")).unwrap();
    std::fs::write(repo.join("README.md"), format!("{name}\n")).unwrap();
    std::fs::write(
        repo.join(".yunta/config.yaml"),
        format!(
            "version: 1\nrunners: {{builder: {{provider: codex}}}}\nworkspace:\n  worktree: \"{folder}\"\n  branch: {{template: \"{branch}\"}}\n"
        ),
    )
    .unwrap();
    std::fs::write(repo.join(".yunta/workflows/fix.yaml"), FIX).unwrap();
    git.run(&repo, &["init", "-b", "main"]).unwrap();
    git.commit_all(&repo, "initial").unwrap();
    repo
}

fn alice() -> Actor {
    Actor::person("alice", Surface::Cli)
}

/// Starts a run of the ticket, which waits for an answer with a draft of its own in its folder.
async fn draft(project: &Engine) -> Result<Drafted, ProtocolError> {
    let ticket = [
        ("work_item_id", "PAY-42"),
        ("work_item_title", "Fix the cart"),
    ];
    let request = RunRequest {
        workflow: "fix".into(),
        inputs: ticket
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .into(),
        ..RunRequest::default()
    };
    let run = project.start_run(&request, alice()).await?;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let (folder, branch) = place(project, &run.id);
    let words = format!("draft of {}", run.id);
    std::fs::write(folder.join("draft.txt"), &words).unwrap();
    Ok(Drafted {
        run,
        folder,
        branch,
        words,
    })
}

/// A run that waits, and what it did not commit.
#[derive(Debug)]
struct Drafted {
    run: RunView,
    folder: PathBuf,
    branch: String,
    words: String,
}

impl Drafted {
    #[track_caller]
    fn assert_keeps_its_draft(&self) {
        let draft = std::fs::read_to_string(self.folder.join("draft.txt"));
        assert_eq!(
            draft.ok().as_ref(),
            Some(&self.words),
            "{}",
            self.folder.display()
        );
    }

    /// Answers the failure with another try.
    async fn try_again(&self, project: &Engine) -> RunView {
        let run = project.get_run(&self.run.id).unwrap();
        let open = run.decisions.iter().find(|decision| decision.open).unwrap();
        let again = DecisionResolveParams {
            run_id: run.id.clone(),
            decision_id: open.id.clone(),
            option: OptionId::parse("retry").unwrap(),
            text: None,
            notes: Vec::new(),
            model: None,
            answers: BTreeMap::new(),
            delegated_actor: None,
            expected_revision: Some(run.revision),
        };
        project.resolve_decision(&again, alice()).await.unwrap()
    }

    /// Its next visit finds its own draft, in the folder it always had.
    async fn assert_finishes(&self, project: &Engine) {
        let done = self.try_again(project).await;
        assert_eq!(done.status, RunStatus::Finished, "{done:#?}");
        let (folder, branch) = place(project, &self.run.id);
        assert_eq!((&folder, &branch), (&self.folder, &self.branch));
        let fix = std::fs::read_to_string(folder.join("fix.txt"));
        assert_eq!(fix.ok().as_ref(), Some(&self.words));
    }
}

/// The last folder and the last branch the log of `run` gives it.
fn place(project: &Engine, run: &RunId) -> (PathBuf, String) {
    let events = project.events_for_run(run).unwrap();
    let folder = events.iter().rev().find_map(|event| match &event.body {
        EventBody::TreeLeased { tree, .. } => Some(PathBuf::from(tree)),
        _ => None,
    });
    let branch = events.iter().rev().find_map(|event| match &event.body {
        EventBody::BranchBound { branch_name, .. } => Some(branch_name.clone()),
        _ => None,
    });
    (folder.unwrap(), branch.unwrap())
}

const FOLDER: &str = "tickets/${work_item.key}";
const BRANCH: &str = "${work_item.key}";

#[tokio::test]
async fn two_runs_of_a_ticket_in_a_project_work_apart() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;

    let first = draft(shop).await.unwrap();
    assert!(first.folder.ends_with("tickets/PAY-42"));
    assert_eq!(first.branch, "PAY-42");

    let second = draft(shop).await;
    first.assert_keeps_its_draft();
    let second = second.unwrap();
    assert_ne!(first.folder, second.folder);
    assert_ne!(first.branch, second.branch);

    first.assert_finishes(shop).await;
    second.assert_finishes(shop).await;
}

#[tokio::test]
async fn runs_of_a_ticket_in_two_projects_work_apart() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;
    let mobile = daemon.project("mobile", FOLDER, BRANCH);

    let first = draft(shop).await.unwrap();
    let second = draft(&mobile).await;
    first.assert_keeps_its_draft();
    let second = second.unwrap();
    assert_ne!(first.folder, second.folder);
    assert_eq!(
        (first.branch.as_str(), second.branch.as_str()),
        ("PAY-42", "PAY-42"),
        "each repository has branches of its own",
    );

    for (project, drafted, name) in [(shop, &first, "shop"), (&mobile, &second, "mobile")] {
        drafted.assert_finishes(project).await;
        let readme = std::fs::read_to_string(drafted.folder.join("README.md"));
        assert_eq!(readme.unwrap(), format!("{name}\n"));
    }
}

#[tokio::test]
async fn a_run_leaves_the_folder_of_a_run_that_is_over_alone() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;
    let first = draft(shop).await.unwrap();
    first.assert_finishes(shop).await;
    let kept = first.folder.join("kept by hand.txt");
    std::fs::write(&kept, "mine").unwrap();

    let second = draft(shop).await.unwrap();
    assert_ne!(first.folder, second.folder);
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "mine");
}

/// The log of the first run names the folder the second one works in.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn deleting_a_run_leaves_the_folder_that_a_later_run_made_in_its_place() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;
    let first = draft(shop).await.unwrap();
    first.assert_finishes(shop).await;
    assert_eq!(shop.gc(false).unwrap().removed_trees.len(), 1);

    let second = draft(shop).await.unwrap();
    assert_eq!(first.folder, second.folder, "the name is free again");
    let delete = RunDeleteParams {
        run_id: first.run.id.clone(),
        force: false,
    };
    shop.delete_run(&delete).await.unwrap();
    second.assert_keeps_its_draft();
    second.assert_finishes(shop).await;
}

/// Its folder is made once the runs are listed, and nobody works in it yet.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_prune_leaves_the_folder_of_a_run_that_starts_meanwhile() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;
    let over = draft(shop).await.unwrap();
    over.assert_finishes(shop).await;

    let mut started = None;
    let everything = RunPruneParams {
        include_finished: true,
        dry_run: false,
    };
    let pruned = shop.prune_runs_with_resolver(
        &everything,
        None,
        |_| {
            started.get_or_insert_with(|| {
                let context = NamingContext {
                    project_slug: "shop".into(),
                    workflow_name: "fix".into(),
                    run_id: RunId::example().to_string(),
                    ..NamingContext::default()
                };
                let shop = shop.workspace();
                let base = shop.resolve_base(None).unwrap();
                shop.claim_run_tree(&WorkspaceNamingConfig::default(), &context, &base)
                    .unwrap()
            });
            Ok(Some(("shop".into(), PruneRunOwner::DefaultRepo)))
        },
        None,
        |_, _| {},
    );
    assert_eq!(pruned.unwrap().deleted_runs, [over.run.id]);
    assert!(!over.folder.exists());
    assert!(started.unwrap().path.join("README.md").is_file());
}

/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_that_goes_away_frees_a_branch_that_another_project_has_too() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;
    let mobile = daemon.project("mobile", FOLDER, BRANCH);
    let of_mobile = draft(&mobile).await.unwrap();
    let closed = draft(shop).await.unwrap();
    assert_eq!(closed.branch, of_mobile.branch);
    shop.close_run(&closed.run.id, alice()).await.unwrap();

    let deleted = draft(shop).await.unwrap();
    assert_eq!(deleted.branch, closed.branch, "the name is free again");
    deleted.assert_finishes(shop).await;
    let delete = RunDeleteParams {
        run_id: deleted.run.id.clone(),
        force: false,
    };
    let gone = shop.delete_run(&delete).await.unwrap();
    assert_eq!(gone.removed_branch.as_ref(), Some(&deleted.branch));

    of_mobile.assert_finishes(&mobile).await;
}

/// Somebody deletes the folder of a run by hand, and once the daemon started again a run of another
/// project makes it.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_that_lost_its_folder_goes_on_in_another_one() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let first = draft(&daemon.shop).await.unwrap();
    std::fs::remove_dir_all(&first.folder).unwrap();
    let daemon = daemon.restarted();
    let shop = &daemon.shop;
    let mobile = daemon.project("mobile", FOLDER, BRANCH);
    let second = draft(&mobile).await.unwrap();
    assert_eq!(first.folder, second.folder, "the name is free again");

    let waits = first.try_again(shop).await;
    second.assert_keeps_its_draft();
    assert_eq!(waits.status, RunStatus::Waiting, "its own draft is gone");
    assert_ne!(place(shop, &first.run.id).0, second.folder);
    second.assert_finishes(&mobile).await;
    assert_eq!(first.try_again(shop).await.status, RunStatus::Finished);
}

/// Somebody deletes the folder of a run by hand, and a run of another project works below that name.
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_run_that_goes_away_leaves_what_stands_below_the_folder_it_had() {
    let daemon = Daemon::open(FOLDER, BRANCH);
    let shop = &daemon.shop;
    let mobile = daemon.project("mobile", &format!("{FOLDER}/mobile"), BRANCH);
    let first = draft(shop).await.unwrap();
    std::fs::remove_dir_all(&first.folder).unwrap();
    let second = draft(&mobile).await.unwrap();
    assert!(second.folder.starts_with(&first.folder), "{second:#?}");

    shop.close_run(&first.run.id, alice()).await.unwrap();
    second.assert_keeps_its_draft();
    second.assert_finishes(&mobile).await;
}

#[tokio::test]
async fn a_preview_says_the_names_the_next_run_gets() {
    let folder = "${project.slug}/${work_item.key}";
    let daemon = Daemon::open(folder, BRANCH);
    let shop = &daemon.shop;
    let mobile = daemon.project("mobile", folder, BRANCH);
    let of_mobile = draft(&mobile).await.unwrap();
    let preview = || {
        let names = shop.preview_workspace(&WorkspacePreviewParams {
            context: NamingContext {
                run_id: RunId::example().to_string(),
                workflow_name: "fix".into(),
                work_item_key: Some("PAY-42".into()),
                ..NamingContext::default()
            },
            ..WorkspacePreviewParams::default()
        });
        names.unwrap()
    };

    let names = preview();
    let first = draft(shop).await.unwrap();
    assert!(first.folder.ends_with(&names.worktree_rel_path));
    assert_eq!(first.branch, names.branch_name);
    assert_eq!(
        first.branch, of_mobile.branch,
        "each repository has its own"
    );

    let next = preview();
    assert_ne!(names.worktree_rel_path, next.worktree_rel_path);
    assert_ne!(names.branch_name, next.branch_name);
}
