//! Giving a checkout back to the pool: its use recorded, the build it
//! leaves recorded, and its hold let go.

use std::path::Path;

use tokio_util::sync::CancellationToken;
use yunta_core::protected::Pathspecs;

use super::{slot, space, CheckoutPool, Lease};
use crate::git::{self, Effect};
use crate::process::Supervision;
use crate::worktree::capture::clean_covered;
use crate::worktree::WorktreeError;

impl CheckoutPool {
    /// Gives back the checkout `lease` holds, its user done with it: its
    /// record says it was used until now, what its build leaves is recorded
    /// while the hold still stands — and counted out of the caller's way,
    /// so the next user, who takes a checkout holding a build first, knows —
    /// and only then the hold goes. A build that cannot be listed stops the
    /// give-back before anything is recorded, and the hold goes with it.
    pub async fn give_back(
        &self,
        lease: Lease,
        supervision: Supervision<'_>,
    ) -> Result<(), WorktreeError> {
        let (home, number) = (lease.home.clone(), lease.number);
        let now = supervision.clock.now();
        let checkout = lease.checkout();
        let roots = space::ignored(&checkout, supervision).await?;
        super::slot::used(&home, number, self.holder.as_deref(), now).await;
        space::given_back(&home, number, roots, now, &self.walking);
        drop(lease);
        Ok(())
    }

    /// Puts the checkout `lease` holds back to the commit it is on, with
    /// nothing a probe wrote left in it but what git ignores outside the
    /// protected paths, and gives it back. One that cannot be put back stays
    /// out of the pool.
    ///
    /// No stop reaches it: its caller has often just been stopped, and a git
    /// killed mid-way would leave its lock for whoever takes the checkout next.
    pub async fn put_back(&self, lease: Lease, supervision: Supervision<'_>) {
        let whole = CancellationToken::new();
        let supervision = Supervision {
            cancel: &whole,
            ..supervision
        };
        let checkout = lease.checkout();
        match clear_work(&checkout, &self.pathspecs(), supervision).await {
            Ok(()) => {
                if let Err(error) = self.give_back(lease, supervision).await {
                    tracing::debug!(%error, "a checkout's use and build went unrecorded");
                }
            }
            Err(error) => tracing::debug!(%error, "a probe's checkout stays out of the pool"),
        }
    }
}

impl Lease {
    /// Leaves the hold standing once this lease is gone: the checkout's lock
    /// stays in this engine's name, and the pool's take rule keeps the checkout
    /// while a process group its run registered still runs. A session the
    /// engine could not stop may still write in the checkout, so nothing lets
    /// it go.
    pub fn keep(mut self) {
        self.owner = None;
    }

    /// Whether a process group registered by the run that held this checkout
    /// last still runs: the groups the take rule keeps the checkout by.
    pub async fn groups_running(&self) -> bool {
        match slot::last_held(&self.home, self.number).await {
            // blocking: one small registry, read whole, as the take rule reads it.
            Some(held) => slot::groups_at_work(&held.by),
            None => false,
        }
    }
}

/// Clears what a probe wrote in `checkout`: back to the commit it is on,
/// with nothing left in it but what git ignores outside the protected
/// paths `covered` reaches.
pub async fn clear_work(
    checkout: &Path,
    covered: &Pathspecs,
    supervision: Supervision<'_>,
) -> Result<(), WorktreeError> {
    git::change(
        checkout,
        Effect::Checkout,
        &["reset", "-q", "--hard"],
        supervision,
    )
    .await?;
    git::change(
        checkout,
        Effect::Checkout,
        &["clean", "-q", "-ffd"],
        supervision,
    )
    .await?;
    clean_covered(checkout, covered, supervision).await?;
    super::prepared::remove_request_file(checkout).await?;
    Ok(())
}
