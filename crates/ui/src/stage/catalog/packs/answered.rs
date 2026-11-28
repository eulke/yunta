//! See [`super`]. What work on the packs came to, on the page that waited on it: the listing
//! read and a pack removed, as `listing` takes them, an audit, a new pack's page, a pack
//! fetched, installed or updated; what the work under way remarks; and what refused or failed,
//! said over the listing.

use std::sync::Arc;

use yunta_api::{AuditedPack, Remark};
use yunta_core::PackRef;

use super::{Next, PacksShown, PacksView};
use crate::{PackOperation, PackOutcome, PackScaffolded};

impl PacksView {
    /// What work on the packs came to: the listing read, an audit, a pack removed
    /// (said, and the listing read again), or a new pack's page.
    pub(in crate::stage::catalog) fn answered(&mut self, outcome: PackOutcome) -> Next {
        match outcome {
            PackOutcome::Listed(listed) => self.listed(listed),
            PackOutcome::Audited { pack, audited } => self.audited(pack, audited),
            PackOutcome::Removed { pack } => return self.removed(pack),
            PackOutcome::Scaffolded(scaffolded) => self.scaffolded(scaffolded),
            PackOutcome::Fetched(fetched) => return self.fetched(fetched),
            PackOutcome::Installed(installed) => {
                if self.awaits_the_install() {
                    self.shown = PacksShown::Installed(installed);
                }
            }
            PackOutcome::Updated { pack, to, commit } => {
                if self.awaits_the_install() {
                    self.shown = PacksShown::Updated { pack, to, commit };
                }
            }
        }
        Next::Stays
    }

    /// `pack`'s audit, where it was being audited.
    fn audited(&mut self, pack: PackRef, audited: Arc<AuditedPack>) {
        if matches!(&self.shown, PacksShown::Auditing { pack: auditing } if *auditing == pack) {
            self.shown = PacksShown::Audited { pack, audited };
        }
    }

    /// What writing a new pack came to, where one was being written.
    fn scaffolded(&mut self, scaffolded: Arc<PackScaffolded>) {
        if let PacksShown::Scaffolding { .. } = self.shown {
            self.shown = PacksShown::Scaffolded(scaffolded);
        }
    }

    /// What the work under way says while it works.
    pub(in crate::stage::catalog) fn remarked(&mut self, remark: Remark) {
        self.remarked.push(remark);
    }

    /// `said`, what `work` refused or failed on, said over the listing; where it was the
    /// listing's own reading, the packs are no longer said to be read. A reading of the other
    /// store's packs, asked before the listing turned, is dropped, as what it read would be.
    pub(in crate::stage::catalog) fn unanswered(&mut self, work: &PackOperation, said: String) {
        match work {
            PackOperation::List { scope } if *scope != self.scope => return,
            PackOperation::List { .. } => self.reading = false,
            _ => {}
        }
        self.said = Some(said);
        self.shown = PacksShown::Listing;
    }
}
