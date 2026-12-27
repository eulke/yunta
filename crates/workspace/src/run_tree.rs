//! The folder and the branch each run works in, which no other run has.
//!
//! The projects of a daemon keep their folders under one root, and a project can name them after the
//! ticket, so several runs can ask for one name. [`WorktreeManager::claim_run_tree`] gives a run
//! the first names of its chain that it is the first to make: `mkdir` makes the folder and
//! `git branch` the branch, and both fail over what is already there. Not a list of the names in
//! use: two runs that start together read it before either of them is on it.
//!
//! A name is free again once its folder is gone, so the log of a run can name a folder that a later
//! run works in, or one above the folders of several. The id of the run that made a folder stands
//! inside git's own directory for that checkout, and goes away with it. Until it is there, the daemon
//! holds the folder in its `BusyFolders`. Whoever opens a folder because a log names it asks
//! [`WorktreeManager::is_tree_of`] first.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use thiserror::Error;
use yunta_domain::naming::{
    resolve_workspace_names, NamingContext, NamingError, WorkspaceNamingConfig,
};

use crate::busy_folders::BusyFolder;
use crate::git::WorkspaceError;
use crate::manager::WorktreeManager;

/// The file with the id of the run that made a checkout, inside git's own directory for it.
const RUN_FILE: &str = "yunta-run";

/// A folder and the branch checked out in it, both of one run alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTree {
    pub path: PathBuf,
    pub branch: String,
}

/// Why a run got no folder and branch of its own.
#[derive(Debug, Error)]
pub enum ClaimError {
    #[error(transparent)]
    Naming(#[from] NamingError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

impl From<std::io::Error> for ClaimError {
    fn from(err: std::io::Error) -> Self {
        Self::Workspace(err.into())
    }
}

impl WorktreeManager {
    /// Gives the run of `context` a folder and a branch at `commit` that nobody else has, under the
    /// first names of the chain of `naming` that are free. A folder of anybody else stays as it is.
    ///
    /// A daemon can die before the log of the run names its folder. The run then finds that folder
    /// here and goes on in it, or takes the next names when git did not get to make it.
    pub fn claim_run_tree(
        &self,
        naming: &WorkspaceNamingConfig,
        context: &NamingContext,
        commit: &str,
    ) -> Result<RunTree, ClaimError> {
        let run = context.run_id.as_str();
        let mut branches = self.taken_branches()?;
        let mut folders = BTreeSet::new();
        let mut refused = None;
        loop {
            let names = match resolve_workspace_names(naming, context, &branches, &folders) {
                Ok(names) => names,
                // Every name was refused, and git says why better than the last name does.
                Err(NamingError::BranchCollision(name)) => {
                    let taken = NamingError::BranchCollision(name).into();
                    return Err(refused.map_or(taken, ClaimError::Workspace));
                }
                Err(err) => return Err(err.into()),
            };
            let (folder, branch) = (names.worktree_rel_path, names.branch_name);
            let path = self.worktrees_root().join(&folder);
            let Some(_making) = self.make_folder(&path)? else {
                if let Some(own) = self.left_behind(&path, run) {
                    return Ok(own);
                }
                folders.insert(folder);
                continue;
            };
            if let Err(err) = self.git().create_branch(self.repo_root(), &branch, commit) {
                // best-effort: free the name of a folder that has nothing in it.
                let _ = std::fs::remove_dir(&path);
                refused = Some(err);
                branches.insert(branch);
                continue;
            }
            let added = self
                .git()
                .add_unfilled_worktree(self.repo_root(), &path, &branch);
            if let Err(err) = added {
                // best-effort: free the name of a folder that has nothing in it.
                let _ = std::fs::remove_dir(&path);
                self.forget_branch(&branch);
                return Err(err.into());
            }
            if let Err(err) = self.sign_and_fill(&path, run) {
                self.git().remove_worktree(self.repo_root(), &path)?;
                self.forget_branch(&branch);
                return Err(err.into());
            }
            return Ok(RunTree { path, branch });
        }
    }

    /// The branch names no run can take: those of this repository and those its remotes have. A
    /// pull request keeps its branch there after its run goes away with the one here, and git
    /// refuses what another run pushes over it.
    pub fn taken_branches(&self) -> Result<BTreeSet<String>, WorkspaceError> {
        let list = [
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ];
        let refs = self.git().run(self.repo_root(), &list)?.stdout;
        let name = |full: &str| match full.strip_prefix("refs/remotes/") {
            Some(of_remote) => Some(of_remote.split_once('/')?.1.to_string()),
            None => full.strip_prefix("refs/heads/").map(String::from),
        };
        Ok(refs.lines().filter_map(name).collect())
    }

    /// Whether a run can still make a folder at `rel_path`, relative to the root of all of them.
    #[must_use]
    pub fn is_free_for_a_run(&self, rel_path: &str) -> bool {
        let path = self.worktrees_root().join(rel_path);
        path.symlink_metadata().is_err()
            && !self.is_held(&path)
            && !self.busy_folders().overlap(&path)
    }

    /// Whether the folder `tree`, which the log of `run` names, is `run`'s: a checkout that no other
    /// run made or is making. One that says nothing of its run is `run`'s too.
    #[must_use]
    pub fn is_tree_of(&self, tree: &Path, run: &str) -> bool {
        if !is_checkout(tree) {
            return false;
        }
        // Read before the id, which is there by the time the folder is busy no more.
        let busy = self.busy_folders().overlap(tree);
        run_of(tree).map_or(!busy, |owner| owner == run)
    }

    /// Makes the empty folder `path`, busy until the answer is dropped, or returns `None` when that
    /// name is taken.
    fn make_folder(&self, path: &Path) -> Result<Option<BusyFolder>, WorkspaceError> {
        let Some(busy) = self.busy_folders().take(path) else {
            return Ok(None);
        };
        if self.is_held(path) {
            return Ok(None);
        }
        let parent = path.parent().unwrap_or_else(|| self.worktrees_root());
        loop {
            let made = std::fs::create_dir_all(parent).and_then(|()| std::fs::create_dir(path));
            match made {
                Ok(()) => return Ok(Some(busy)),
                Err(err) => match err.kind() {
                    ErrorKind::AlreadyExists | ErrorKind::NotADirectory => return Ok(None),
                    // A run that ends removes the empty folders above its own, this parent too.
                    ErrorKind::NotFound if self.worktrees_root().is_dir() => {}
                    _ => return Err(err.into()),
                },
            }
        }
    }

    /// Whether a run holds the name `path` with no folder there: its own is above, and it would
    /// commit what stands in `path`, or somebody deleted it while the run holds its lease.
    fn is_held(&self, path: &Path) -> bool {
        let inside_a_checkout = path
            .ancestors()
            .skip(1)
            .take_while(|above| *above != self.worktrees_root())
            .any(is_checkout);
        inside_a_checkout || self.leases().active_count(path) > 0
    }

    /// The folder at `path` when `run` itself made it, with its files checked out.
    fn left_behind(&self, path: &Path, run: &str) -> Option<RunTree> {
        if run_of(path)? != run {
            return None;
        }
        let branch = self.git().current_branch(path).ok()??;
        // Git writes the index last, so without one nobody has worked here yet.
        if !git_dir_of(path)?.join("index").exists() {
            self.git().fill_worktree(path).ok()?;
        }
        let path = path.to_path_buf();
        Some(RunTree { path, branch })
    }

    /// Writes in the checkout `tree` that it is `run`'s, and then checks out its files.
    fn sign_and_fill(&self, tree: &Path, run: &str) -> Result<(), WorkspaceError> {
        let git_dir = git_dir_of(tree).ok_or_else(|| {
            WorkspaceError::InvalidInput(format!("`{}` is no checkout", tree.display()))
        })?;
        std::fs::write(git_dir.join(RUN_FILE), run)?;
        self.git().fill_worktree(tree)
    }

    fn forget_branch(&self, branch: &str) {
        // best-effort: a branch without a commit of its own holds no work.
        let _ = self.delete_local_branch(branch);
    }
}

/// Whether git checked files out in `tree` itself. Not a folder above the checkouts of runs.
pub(crate) fn is_checkout(tree: &Path) -> bool {
    tree.join(".git").symlink_metadata().is_ok()
}

/// The run that made the checkout `tree`, when it says.
pub(crate) fn run_of(tree: &Path) -> Option<String> {
    let run = std::fs::read_to_string(git_dir_of(tree)?.join(RUN_FILE)).ok()?;
    Some(run).filter(|run| !run.is_empty())
}

/// Git's own directory for the checkout `tree` alone. Not
/// [`WorktreeManager::shared_git_dir`], which all checkouts of a repository have in common.
fn git_dir_of(tree: &Path) -> Option<PathBuf> {
    let link = std::fs::read_to_string(tree.join(".git")).ok()?;
    Some(tree.join(link.strip_prefix("gitdir:")?.trim()))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Barrier;

    use tempfile::TempDir;
    use yunta_domain::id::LeaseId;
    use yunta_domain::naming::{BranchNamingConfig, WorktreeNamingConfig};

    use super::*;
    use crate::lease::LeaseKind;
    use crate::manager::tests::{collect, init_temp_repo};

    /// The manager of a project whose folders stand under the `trees` of `daemon`.
    fn manager(daemon: &TempDir, repo: PathBuf) -> WorktreeManager {
        let path_var = yunta_testkit::host::path_var();
        WorktreeManager::new(repo, daemon.path().join("trees"), &path_var).unwrap()
    }

    fn try_claim(
        wm: &WorktreeManager,
        run: &str,
        folder: &str,
        branch: &str,
    ) -> Result<RunTree, ClaimError> {
        let naming = WorkspaceNamingConfig {
            branch: BranchNamingConfig {
                template: branch.into(),
                ..BranchNamingConfig::default()
            },
            worktree: WorktreeNamingConfig {
                rel_path: folder.into(),
                ..WorktreeNamingConfig::default()
            },
            ..WorkspaceNamingConfig::default()
        };
        let context = NamingContext {
            project_slug: "shop".into(),
            workflow_name: "fix".into(),
            run_id: run.into(),
            ..NamingContext::default()
        };
        let base = wm.resolve_base(None).unwrap();
        wm.claim_run_tree(&naming, &context, &base)
    }

    pub(crate) fn claim(wm: &WorktreeManager, run: &str, folder: &str, branch: &str) -> RunTree {
        try_claim(wm, run, folder, branch).unwrap()
    }

    fn folder_of(tree: &RunTree) -> String {
        let name = tree.path.file_name().unwrap();
        name.to_string_lossy().into_owned()
    }

    /// Two projects of one daemon, with as many runs of one ticket each.
    #[test]
    fn runs_that_ask_for_one_name_together_all_get_their_own() {
        let (daemon, shop) = init_temp_repo();
        let (_elsewhere, mobile) = init_temp_repo();
        let shop = manager(&daemon, shop);
        let projects = [shop.for_repo(mobile), shop];
        let runs = 0..8;
        let start = Barrier::new(projects.len() * runs.len());
        let claims: Vec<(usize, RunTree)> = std::thread::scope(|scope| {
            let mut at_once = Vec::new();
            for (project, wm) in projects.iter().enumerate() {
                for run in runs.clone() {
                    let start = &start;
                    at_once.push(scope.spawn(move || {
                        start.wait();
                        let id = format!("project{project}run{run:04}");
                        (project, claim(wm, &id, "tickets/PAY-42", "PAY-42"))
                    }));
                }
            }
            at_once.into_iter().map(|run| run.join().unwrap()).collect()
        });

        let folders: BTreeSet<_> = claims.iter().map(|(_, tree)| &tree.path).collect();
        assert_eq!(folders.len(), claims.len(), "{claims:#?}");
        let branches: BTreeSet<_> = claims
            .iter()
            .map(|(project, tree)| (project, &tree.branch))
            .collect();
        assert_eq!(branches.len(), claims.len(), "{claims:#?}");
        for project in 0..projects.len() {
            let first = (&project, &"PAY-42".to_string());
            assert!(branches.contains(&first), "{claims:#?}");
        }
        for (project, tree) in &claims {
            let git = projects[*project].git();
            let branch = git.current_branch(&tree.path).unwrap();
            assert_eq!(branch.as_ref(), Some(&tree.branch));
            assert!(!git.is_dirty(&tree.path).unwrap());
        }
    }

    /// Git hides most of what two runs that make one folder do to each other, so this asks for the
    /// folder alone, in enough rounds for two of them to meet.
    #[test]
    fn one_run_alone_makes_a_folder() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo);
        let start = Barrier::new(8);
        let made = std::thread::scope(|scope| {
            let make = || {
                let mut made = Vec::new();
                for round in 0..200 {
                    let path = wm.worktrees_root().join(format!("tickets-{round}/PAY-42"));
                    start.wait();
                    if wm.make_folder(&path).unwrap().is_some() {
                        made.push(round);
                    }
                }
                made
            };
            let runs = [(); 8].map(|()| scope.spawn(make));
            runs.map(|run| run.join().unwrap()).concat()
        });
        assert_eq!(made.len(), 200);
        assert_eq!(BTreeSet::from_iter(made).len(), 200);
    }

    #[test]
    fn a_name_that_anybody_has_is_not_taken_from_them() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo.clone());
        let by_hand = wm.worktrees_root().join("PAY-42");
        std::fs::create_dir_all(&by_hand).unwrap();
        std::fs::write(by_hand.join("notes.txt"), "mine").unwrap();
        // A disk that takes `PAY-42` and `pay-42` for one name gives the branch to its first owner.
        let base = wm.resolve_base(None).unwrap();
        wm.git().create_branch(&repo, "pay-42", &base).unwrap();
        assert!(!wm.is_free_for_a_run("PAY-42"));

        let tree = claim(&wm, "run00001", "PAY-42", "PAY-42");
        assert_eq!(folder_of(&tree), "run00001-wt");
        let notes = std::fs::read_to_string(by_hand.join("notes.txt"));
        assert_eq!(notes.unwrap(), "mine");
        assert_eq!(wm.git().rev_parse(&repo, "pay-42").unwrap(), base);
    }

    /// Closing a finished run deletes its branch here, and its pull request keeps the one it pushed.
    #[test]
    fn a_run_takes_no_branch_that_a_remote_still_has() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo.clone());
        let origin = daemon.path().join("origin.git");
        std::fs::create_dir(&origin).unwrap();
        wm.git().run(&origin, &["init", "--bare"]).unwrap();
        let add = ["remote", "add", "origin", origin.to_str().unwrap()];
        wm.git().run(&repo, &add).unwrap();

        let deliver = |run: &str| {
            let tree = claim(&wm, run, run, "PAY-42");
            std::fs::write(tree.path.join("hello.txt"), run).unwrap();
            wm.git().commit_all(&tree.path, "Fix the cart").unwrap();
            let pushed = wm.git().push_branch(&tree.path, "origin", &tree.branch);
            pushed.unwrap();
            assert!(wm.remove_run_tree(&tree.path, Some(run)).unwrap());
            assert!(wm.delete_local_branch(&tree.branch).unwrap());
            tree.branch
        };
        assert_eq!(deliver("run00001"), "PAY-42");
        assert_eq!(deliver("run00002"), "run00002-fix");
    }

    /// The templates of two projects can put the folder of one run inside that of another, which
    /// would commit it as its own.
    #[test]
    fn a_run_does_not_work_inside_the_folder_of_another() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo);
        claim(&wm, "run00001", "PAY-42", "one");
        assert!(!wm.is_free_for_a_run("PAY-42/shop"));
        let second = claim(&wm, "run00002", "PAY-42/shop", "two");
        assert_eq!(folder_of(&second), "run00002-wt");

        let third = claim(&wm, "run00003", "PAY-43/shop", "three");
        assert_eq!(folder_of(&third), "shop");
        let fourth = claim(&wm, "run00004", "PAY-43", "four");
        assert_eq!(folder_of(&fourth), "run00004-wt");
    }

    /// The projects of a daemon see each other's leases, also when somebody deletes the folder by
    /// hand.
    #[test]
    fn a_folder_somebody_works_in_is_left_alone_by_every_project() {
        let (daemon, shop) = init_temp_repo();
        let (_elsewhere, mobile) = init_temp_repo();
        let shop = manager(&daemon, shop);
        let mobile = shop.for_repo(mobile);
        let tree = claim(&shop, "run00001", "PAY-42", "PAY-42");
        let id = LeaseId::from_parts(0, 1);
        let at_work = LeaseKind::Exclusive;
        let leases = shop.leases();
        let lease = leases.acquire(tree.path.clone(), id, "run00001", at_work);
        let lease = lease.unwrap();
        // The first run is newer than the list of those to keep.
        let removed = collect(&mobile, &BTreeSet::new(), false);
        assert!(removed.is_empty(), "{removed:?}");

        std::fs::remove_dir_all(&tree.path).unwrap();
        let other = claim(&mobile, "run00002", "PAY-42", "PAY-42");
        assert_eq!(folder_of(&other), "run00002-wt");
        drop(lease);
        let later = claim(&mobile, "run00003", "PAY-42", "later");
        assert_eq!(folder_of(&later), "PAY-42");
    }

    /// Somebody deletes the folder of a run by hand, and a run of another project works below that
    /// name.
    #[test]
    fn a_folder_above_those_of_other_runs_is_nobodys_to_remove() {
        let (daemon, shop) = init_temp_repo();
        let (_elsewhere, mobile) = init_temp_repo();
        let shop = manager(&daemon, shop);
        let mobile = shop.for_repo(mobile);
        let gone = claim(&shop, "run00001", "tickets/PAY-42", "PAY-42");
        std::fs::remove_dir_all(&gone.path).unwrap();
        let inside = claim(&mobile, "run00002", "tickets/PAY-42/mobile", "PAY-42");
        std::fs::write(inside.path.join("draft.txt"), "wip").unwrap();

        let run = "run00001";
        assert!(!shop.is_tree_of(&gone.path, run));
        assert!(!shop.remove_run_tree(&gone.path, Some(run)).unwrap());
        assert!(!shop
            .remove_orphaned_run_tree(&gone.path, Some(run))
            .unwrap());
        let draft = std::fs::read_to_string(inside.path.join("draft.txt"));
        assert_eq!(draft.unwrap(), "wip");
    }

    /// A git that stops before and after it does one thing to the folder of one name. Once this is
    /// dropped it stops no more, also when the test failed.
    #[cfg(unix)]
    struct PausedGit {
        path_var: String,
        before: PathBuf,
        after: PathBuf,
    }

    #[cfg(unix)]
    impl PausedGit {
        fn at(command: &str, folder: &str, daemon: &TempDir) -> Self {
            use std::os::unix::fs::PermissionsExt as _;

            let bin = daemon.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let [before, after] = ["before", "after"].map(|name| {
                let pipe = bin.join(name);
                let made = std::process::Command::new("mkfifo").arg(&pipe).status();
                assert!(made.unwrap().success());
                pipe
            });
            let git = format!(
                "#!/bin/sh
PATH=\"${{PATH#*:}}\"
case \"$* \" in
*' {command} '*'/{folder} '*) ;;
*) exec git \"$@\" ;;
esac
read _ < '{}'
git \"$@\"
code=$?
read _ < '{}'
exit $code
",
                before.display(),
                after.display(),
            );
            std::fs::write(bin.join("git"), git).unwrap();
            let executable = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(bin.join("git"), executable).unwrap();
            let path_var = format!("{}:{}", bin.display(), yunta_testkit::host::path_var());
            Self {
                path_var,
                before,
                after,
            }
        }

        /// The manager of `repo`, as [`manager`] with this git.
        fn manager(&self, daemon: &TempDir, repo: PathBuf) -> WorktreeManager {
            WorktreeManager::new(repo, daemon.path().join("trees"), &self.path_var).unwrap()
        }

        /// Waits for git to stop at `pipe`. It goes on once the answer is dropped.
        fn stops_at(pipe: &Path) -> std::fs::File {
            let reached = std::fs::OpenOptions::new().write(true).open(pipe);
            reached.unwrap()
        }
    }

    #[cfg(unix)]
    impl Drop for PausedGit {
        fn drop(&mut self) {
            for pipe in [&self.before, &self.after] {
                // Opened both ways it waits for nobody, and whoever waits at it finds it open.
                let both_ways = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(pipe);
                std::fs::remove_file(pipe).unwrap();
                drop(both_ways);
            }
        }
    }

    /// Git made the checkout and nothing says yet whose it is, while the log of a run that is over
    /// names that folder.
    #[cfg(unix)]
    #[test]
    fn a_folder_in_the_making_is_not_that_of_an_older_run() {
        let (daemon, repo) = init_temp_repo();
        let git = PausedGit::at("worktree add", "PAY-42", &daemon);
        let wm = git.manager(&daemon, repo);
        let older = wm.worktrees_root().join("PAY-42");
        std::thread::scope(|scope| {
            let git = git;
            let made = scope.spawn(|| claim(&wm, "run00002", "PAY-42", "PAY-42"));
            drop(PausedGit::stops_at(&git.before));
            let unsigned = PausedGit::stops_at(&git.after);
            assert!(is_checkout(&older));
            assert!(!wm.is_tree_of(&older, "run00001"));
            assert!(!wm.remove_run_tree(&older, Some("run00001")).unwrap());
            drop(unsigned);
            assert_eq!(made.join().unwrap().path, older);
        });
        assert!(older.join("hello.txt").is_file());
        assert!(!wm.is_tree_of(&older, "run00001"));
        assert!(wm.is_tree_of(&older, "run00002"));
    }

    /// Git has not begun, so nothing in the folder says that a run of another project would work
    /// inside a checkout.
    #[cfg(unix)]
    #[test]
    fn a_folder_in_the_making_keeps_the_names_inside_it() {
        let (daemon, shop) = init_temp_repo();
        let (_elsewhere, mobile) = init_temp_repo();
        let git = PausedGit::at("worktree add", "PAY-42", &daemon);
        let shop = git.manager(&daemon, shop);
        let mobile = shop.for_repo(mobile);
        std::thread::scope(|scope| {
            let git = git;
            let made = scope.spawn(|| claim(&shop, "run00001", "PAY-42", "PAY-42"));
            let not_begun = PausedGit::stops_at(&git.before);
            assert!(!mobile.is_free_for_a_run("PAY-42/mobile"));
            let other = claim(&mobile, "run00002", "PAY-42/mobile", "PAY-42");
            assert_eq!(folder_of(&other), "run00002-wt");
            drop(not_begun);
            drop(PausedGit::stops_at(&git.after));
            assert_eq!(folder_of(&made.join().unwrap()), "PAY-42");
        });
    }

    /// Git took the folder away, and whoever asked for that has not looked yet for what it left.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_goes_away_takes_no_later_one_with_it() {
        let (daemon, repo) = init_temp_repo();
        let git = PausedGit::at("worktree remove", "PAY-42", &daemon);
        let wm = git.manager(&daemon, repo);
        let over = claim(&wm, "run00001", "PAY-42", "one");
        std::thread::scope(|scope| {
            let git = git;
            let removed = scope.spawn(|| wm.remove_run_tree(&over.path, Some("run00001")));
            drop(PausedGit::stops_at(&git.before));
            let gone = PausedGit::stops_at(&git.after);
            assert!(!over.path.exists());
            let next = claim(&wm, "run00002", "PAY-42", "two");
            drop(gone);
            assert!(removed.join().unwrap().unwrap());
            assert!(next.path.join("hello.txt").is_file());
        });
    }

    /// The daemon dies after the claim and before the log of the run names its folder.
    #[test]
    fn a_run_finds_the_folder_it_claimed_before_the_daemon_died() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo.clone());
        let before = claim(&wm, "run00001", "PAY-42", "PAY-42");
        std::fs::write(before.path.join("draft.txt"), "wip").unwrap();
        assert_eq!(claim(&wm, "run00001", "PAY-42", "PAY-42"), before);
        let draft = std::fs::read_to_string(before.path.join("draft.txt"));
        assert_eq!(draft.unwrap(), "wip");

        // Git was still checking out the files.
        std::fs::remove_file(before.path.join("hello.txt")).unwrap();
        std::fs::remove_file(git_dir_of(&before.path).unwrap().join("index")).unwrap();
        assert_eq!(claim(&wm, "run00001", "PAY-42", "PAY-42"), before);
        assert!(before.path.join("hello.txt").is_file());

        // Git had not begun, and an empty folder does not say whose it is.
        std::fs::create_dir(wm.worktrees_root().join("PAY-43")).unwrap();
        wm.git().run(&repo, &["branch", "PAY-43"]).unwrap();
        let next = claim(&wm, "run00002", "PAY-43", "PAY-43");
        assert_eq!(folder_of(&next), "run00002-wt");
        assert_eq!(next.branch, "run00002-fix");
    }

    #[test]
    fn a_run_that_cannot_have_a_folder_leaves_no_name_taken() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo.clone());
        // Git keeps its list of checkouts here, and cannot add to it.
        std::fs::write(repo.join(".git/worktrees"), "no directory").unwrap();
        let refused = try_claim(&wm, "run00001", "PAY-42", "PAY-42").unwrap_err();
        assert!(matches!(refused, ClaimError::Workspace(_)), "{refused}");

        std::fs::remove_file(repo.join(".git/worktrees")).unwrap();
        let tree = claim(&wm, "run00001", "PAY-42", "PAY-42");
        assert_eq!(
            (folder_of(&tree), tree.branch),
            ("PAY-42".into(), "PAY-42".into())
        );
    }

    /// A project's `gc` walks the folders of all of them.
    #[test]
    fn gc_keeps_the_folder_of_a_live_run_whatever_its_name() {
        let (daemon, shop) = init_temp_repo();
        let (_elsewhere, mobile) = init_temp_repo();
        let shop = manager(&daemon, shop);
        let mobile = shop.for_repo(mobile);
        let live = claim(&mobile, "run00001", "tickets/PAY-42", "PAY-42");
        let over = claim(&shop, "run00002", "tickets/PAY-43", "PAY-43");

        let keep = BTreeSet::from(["run00001".to_string()]);
        assert_eq!(collect(&shop, &keep, false), [over.path]);
        assert!(live.path.join("hello.txt").is_file());

        // Once the run is over another one makes that folder again, which is not the first one's.
        assert_eq!(collect(&shop, &BTreeSet::new(), false), [&*live.path]);
        let later = claim(&mobile, "run00003", "tickets/PAY-42", "PAY-42-again");
        assert_eq!(later.path, live.path);
        assert!(!mobile.is_tree_of(&later.path, "run00001"));
        assert!(mobile.is_tree_of(&later.path, "run00003"));
        for older in [Some("run00001"), None] {
            assert!(!mobile.remove_run_tree(&later.path, older).unwrap());
            assert!(!mobile.remove_orphaned_run_tree(&later.path, older).unwrap());
        }
        assert!(later.path.join("hello.txt").is_file());
    }

    /// One run makes a folder of its own and another one the folder that a run left, and neither is
    /// in the list of runs to keep.
    /// Reached by: `crates/engine/src/engine.rs`
    #[test]
    fn gc_leaves_what_runs_made_since_the_folders_were_listed() {
        let (daemon, repo) = init_temp_repo();
        let wm = manager(&daemon, repo);
        let over = claim(&wm, "run00001", "PAY-42", "one");
        let trees = wm.list_trees().unwrap();
        assert!(wm.remove_run_tree(&over.path, Some("run00001")).unwrap());
        let again = claim(&wm, "run00002", "PAY-42", "two");
        assert_eq!(again.path, over.path, "the name is free again");
        let new = claim(&wm, "run00003", "PAY-43", "three");

        let removed = wm.gc(trees, &BTreeSet::new(), false).unwrap();
        assert!(removed.is_empty(), "{removed:?}");
        for tree in [again, new] {
            assert!(tree.path.join("hello.txt").is_file(), "{tree:?}");
        }
    }
}
