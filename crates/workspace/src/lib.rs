//! Hermetic git workspaces, readers-writer worktree leases, change auditing,
//! engine commits, task integration, and garbage collection.
//!
//! Its map:
//!
//! - `diff`: Canonical unified git diff parser backed by `unidiff` and `gix-quote`.
//! - `git`: Hermetic [`git::HermeticGit`] wrapper immune to ambient `~/.gitconfig` and global hooks.
//! - `lease`: Readers-writer [`lease::LeaseTable`] and [`lease::TreeLease`] guard.
//! - `manager`: [`manager::WorkspaceManager`] for run trees, task trees, judgment trees, `--with-changes`, engine commits, and `gc`.

pub mod diff;
pub mod git;
pub mod lease;
pub mod manager;
