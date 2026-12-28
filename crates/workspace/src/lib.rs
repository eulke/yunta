//! Hermetic git workspaces, readers-writer worktree leases, change auditing,
//! engine commits, task integration, and garbage collection.
//!
//! Its map:
//!
//! - `busy_folders`: The folders of runs that somebody is making or removing at this moment.
//! - `diff`: Canonical unified git diff parser backed by `unidiff` and `gix-quote`.
//! - `git`: Hermetic [`git::HermeticGit`] wrapper immune to ambient `~/.gitconfig` and global hooks.
//! - `git_folder`: The folder git works from in a project, for the boxes of its runs to read.
//! - `lease`: Readers-writer [`lease::LeaseTable`] and [`lease::TreeLease`] guard.
//! - `manager`: [`manager::WorktreeManager`] for task trees, judgment trees, `--with-changes`, engine commits, and `gc`.
//! - `run_tree`: The folder and the branch each run works in, claimed so that no other run has them.

mod busy_folders;
pub mod diff;
pub mod git;
pub mod git_folder;
pub mod lease;
pub mod manager;
pub mod run_tree;
