//! The folder git works from in a project, for the boxes of its runs to read.
//!
//! An ordinary checkout has it as its `.git`. In a linked tree, in a submodule and in a repository
//! made with `--separate-git-dir`, `.git` is a file that says where the folder is, and git is asked
//! which one. The question is about that file alone: for a project with no repository of its own,
//! git goes on to the folders above, and a box shows nothing of theirs.
//!
//! A folder called `.git` is git's alone. One with another name can have more in it: many people
//! keep the checkouts of a bare repository in its folder, next to git's files. So whatever has a
//! name that git does not read there is told apart, and a box goes on hiding it. Showing only the
//! names of git would fail on Linux: a box there holds each file as it was when it started, so it
//! would keep the old `packed-refs` after git replaces it. The price is that a box sees what
//! somebody adds to that folder while it runs.

use std::path::{Path, PathBuf};

use crate::manager::WorktreeManager;

/// The names git reads in the folder of a repository, and `lfs`, where Git LFS keeps its files.
/// Anything with another name is hidden from git as well.
const READ_BY_GIT: [&str; 19] = [
    "HEAD",
    "branches",
    "config",
    "config.worktree",
    "description",
    "hooks",
    "index",
    "info",
    "lfs",
    "logs",
    "modules",
    "objects",
    "packed-refs",
    "refs",
    "reftable",
    "remotes",
    "rr-cache",
    "shallow",
    "worktrees",
];

/// The folder git works from in a project and in every tree of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitFolder {
    /// The `.git` folder of the project.
    Own(PathBuf),
    /// Where the `.git` of the project leads, which can be any place of the machine.
    Apart {
        path: PathBuf,
        /// What is in it and is none of git's.
        others: Vec<PathBuf>,
    },
}

impl WorktreeManager {
    /// `None` where the project has no `.git`, or git finds no repository behind it. Not
    /// [`Self::shared_git_dir`], which finds the one of a folder above too.
    #[must_use]
    pub fn git_folder(&self) -> Option<GitFolder> {
        let own = self.repo_root().join(".git");
        if own.symlink_metadata().ok()?.is_dir() {
            return Some(GitFolder::Own(own));
        }
        let question = ["--git-dir=.git", "rev-parse", "--git-common-dir"];
        let answer = self.git().run(self.repo_root(), &question).ok()?;
        let shared = answer.stdout.strip_suffix('\n')?;
        let path = self.repo_root().join(shared).canonicalize().ok()?;
        let others = if path.iter().any(|part| part == ".git") {
            Vec::new()
        } else {
            others_in(&path).ok()?
        };
        Some(GitFolder::Apart { path, others })
    }
}

/// What is in the folder of a repository and is none of git's, without the links. A box hides the
/// place that a link leads to, which can be the programs of the machine.
fn others_in(repository: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut others = Vec::new();
    for entry in std::fs::read_dir(repository)? {
        let entry = entry?;
        let name = entry.file_name();
        if !READ_BY_GIT.iter().any(|read| name == *read) && !entry.file_type()?.is_symlink() {
            others.push(entry.path());
        }
    }
    Ok(others)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::manager::tests::init_temp_repo;

    #[test]
    fn the_repository_of_a_folder_above_is_not_the_one_of_the_project() {
        let (dir, above) = init_temp_repo();
        let papers = dir.path().join("papers");
        let project = above.join("docs");
        std::fs::create_dir_all(&papers).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let path_var = yunta_testkit::host::path_var();
        let trees = dir.path().join("trees");
        let project = WorktreeManager::new(project, trees, &path_var).unwrap();
        let own = project.repo_root().join(".git");

        assert!(project.shared_git_dir().unwrap().ends_with("repo/.git"));
        assert_eq!(project.git_folder(), None);
        std::fs::write(&own, format!("gitdir: {}\n", papers.display())).unwrap();
        assert_eq!(project.git_folder(), None);
        std::fs::remove_file(&own).unwrap();
        std::os::unix::fs::symlink(&papers, &own).unwrap();
        assert_eq!(project.git_folder(), None);
    }
}
