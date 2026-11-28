//! See [`super`]. The packs installed in one store, as `yunta pack list` lists
//! them, with one pointed at and moved through with `j` and `k`: this project's
//! first, and `g` turns to the user's, which every project reads, and back, as
//! `--global` does at a shell. What the keys do, they do to the store shown. `a`
//! audits the one pointed at, its own cases run on it, as `yunta pack audit` does;
//! `x` removes it once a person confirmed, and the packs are read again; `n` asks
//! for a new pack's publisher and name and writes it as `yunta pack new` does. `i`
//! asks where a pack is and `u` the ref the one pointed at moves to: the pack is
//! fetched, its copy held under the fetch's ticket, and its inventory read; Enter
//! installs that copy, never fetched again, a confirmation naming what it executes
//! first where that waits on a person, and Escape lets the copy go. An update that
//! ships no executor installs as soon as it is fetched, as `yunta pack update`
//! does. Each page stands in the listing's place until Escape takes the person
//! back to it. The listing and its keys are `listing`; installing is `install`; what
//! the work on the packs came to is `answered`.

mod answered;
mod install;
mod listing;

use std::mem::{discriminant, Discriminant};
use std::sync::Arc;

use surco::components::{Legend, Note};
use surco::doc::Doc;
use surco::look::Look;
use yunta_api::{AuditedPack, Remark};
use yunta_core::{CommitSha, PackRef, PackScope};
use yunta_render::page::pack::{Inventory, Listed, NewPack};
use yunta_render::page::Page;

use super::Next;
use crate::prompt::{Answerable, LineAsked, Press, Stroke};
use crate::{Operation, PackFetched, PackInstalled, PackOperation, PackScaffolded, Ticket};
use install::{installing_screen, PackAsked};

/// The packs installed in one store, one pointed at, and the page standing in
/// their place.
#[derive(Debug, Clone)]
pub(super) struct PacksView {
    /// Whose packs the listing shows, and the store what is done here acts on.
    scope: PackScope,
    /// The packs, once read.
    listed: Option<Arc<Listed>>,
    /// Whether they are being read: from the packs opening, and from a pack removed, until
    /// what reading them came to lands, read or refused.
    reading: bool,
    /// The pack the pointer stands on.
    pointed: Option<PackRef>,
    shown: PacksShown,
    /// The pack removed last, said over the listing until the next stroke.
    removed: Option<PackRef>,
    /// What the work under way said while it worked: a pack's cases, run.
    remarked: Vec<Remark>,
    /// What refused or failed, where something did.
    said: Option<String>,
}

/// What stands where the packs are, by its kind alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PacksStanding(Discriminant<PacksShown>);

/// What stands where the packs are.
#[derive(Debug, Clone)]
enum PacksShown {
    /// The listing, pointed at.
    Listing,
    /// The pack being audited.
    Auditing { pack: PackRef },
    /// A pack's audit, and what its own cases did.
    Audited {
        pack: PackRef,
        audited: Arc<AuditedPack>,
    },
    /// A new pack's publisher and name, being typed.
    Naming(LineAsked),
    /// The new pack, as typed, being written and checked.
    Scaffolding { pack: String },
    /// What writing a new pack came to.
    Scaffolded(Arc<PackScaffolded>),
    /// Where a pack to install is, or the ref an installed one moves to, being
    /// typed.
    Asking(PackAsked),
    /// A pack being fetched by `work`, `what` it is as the person named it.
    Fetching { work: PackOperation, what: String },
    /// A pack fetched, its copy held, its inventory read.
    Fetched(Arc<PackFetched>),
    /// The pack being installed from its copy, by `install`.
    Installing {
        pack: PackRef,
        install: PackOperation,
    },
    /// What installing a pack new to the repository came to.
    Installed(Arc<PackInstalled>),
    /// What updating an installed pack came to.
    Updated {
        pack: PackRef,
        to: String,
        commit: CommitSha,
    },
}

impl PacksView {
    /// This project's packs, being read, and the work that reads them.
    pub(super) fn reading() -> (Self, Operation) {
        let view = PacksView {
            scope: PackScope::Project,
            listed: None,
            reading: true,
            pointed: None,
            shown: PacksShown::Listing,
            removed: None,
            remarked: Vec::new(),
            said: None,
        };
        let read = view.read_again();
        (view, read)
    }

    /// The listing, an audit, a new pack's question or its page, what the work
    /// under way said, and what refused or failed; with the keys, a new run among them where
    /// one `asks_for_a_run` here.
    pub(super) fn screen(&self, look: &Look, asks_for_a_run: bool) -> (Doc, Legend) {
        let (mut doc, legend) = match &self.shown {
            PacksShown::Listing => {
                let legend = yunta_render::screen::packs_legend(self.scope);
                (self.listing(look), legend)
            }
            PacksShown::Auditing { pack } => {
                let auditing = Note(yunta_render::screen::auditing(&pack.to_string()));
                (Doc::new().with(auditing), super::screen::working_legend())
            }
            PacksShown::Audited { pack, audited } => {
                let inventory = Inventory::Audited {
                    audit: &audited.audit,
                    pack,
                    cases: &audited.cases,
                };
                let legend = yunta_render::screen::page_legend(
                    yunta_render::screen::PageRead::Whole,
                    Legend::new(),
                    asks_for_a_run,
                );
                (inventory.document(look), legend)
            }
            PacksShown::Naming(line) => (
                Doc::new().with(line.block(look)),
                yunta_render::screen::pack_naming_legend(),
            ),
            PacksShown::Scaffolding { pack } => {
                let writing = Note(yunta_render::screen::scaffolding(pack));
                (Doc::new().with(writing), Legend::new())
            }
            PacksShown::Scaffolded(scaffolded) => (
                scaffolded_page(scaffolded, look),
                yunta_render::screen::page_legend(
                    yunta_render::screen::PageRead::Whole,
                    Legend::new(),
                    asks_for_a_run,
                ),
            ),
            other => installing_screen(other, self.scope, look, asks_for_a_run),
        };
        for remark in &self.remarked {
            doc = doc.with(Note(crate::remark::said(remark, look.glyphs).words));
        }
        if let Some(said) = &self.said {
            doc = doc.with(Note(said.clone()));
        }
        (doc, legend)
    }

    /// Where the trail goes on past the packs: the pack an audit is of, or a new
    /// pack.
    pub(super) fn trail(&self) -> Option<String> {
        match &self.shown {
            PacksShown::Listing => None,
            PacksShown::Auditing { pack } | PacksShown::Audited { pack, .. } => {
                Some(pack.to_string())
            }
            PacksShown::Naming(_) | PacksShown::Scaffolding { .. } | PacksShown::Scaffolded(_) => {
                Some(yunta_render::screen::NEW_PACK.to_string())
            }
            PacksShown::Asking(asked) => Some(asked.trail()),
            PacksShown::Fetching { .. } => Some(yunta_render::screen::INSTALL.to_string()),
            PacksShown::Installing { pack, .. } | PacksShown::Updated { pack, .. } => {
                Some(pack.to_string())
            }
            PacksShown::Fetched(fetched) => Some(fetched.pack.to_string()),
            PacksShown::Installed(installed) => Some(installed.manifest.reference().to_string()),
        }
    }

    /// The work its screen says is under way: the packs listed, one audited, written, fetched
    /// or installed, until it ends.
    pub(super) fn shown_under_way(&self) -> Option<Operation> {
        let work = match &self.shown {
            PacksShown::Listing if self.listed.is_none() && self.reading => {
                return Some(self.read_again());
            }
            PacksShown::Auditing { pack } => PackOperation::Audit {
                pack: pack.clone(),
                scope: self.scope,
            },
            PacksShown::Scaffolding { pack } => PackOperation::Scaffold { pack: pack.clone() },
            PacksShown::Fetching { work, .. } => work.clone(),
            PacksShown::Installing { install, .. } => install.clone(),
            PacksShown::Listing
            | PacksShown::Audited { .. }
            | PacksShown::Naming(_)
            | PacksShown::Scaffolded(_)
            | PacksShown::Asking(_)
            | PacksShown::Fetched(_)
            | PacksShown::Installed(_)
            | PacksShown::Updated { .. } => return None,
        };
        Some(Operation::Pack(work))
    }

    /// The ticket the performer holds a fetched pack's copy under, while its
    /// install is asked.
    pub(super) fn held(&self) -> Option<Ticket> {
        match &self.shown {
            PacksShown::Fetched(fetched) => Some(fetched.held),
            _ => None,
        }
    }

    /// What `stroke` does here: the listing's keys, or what the page in its place
    /// makes of it.
    pub(super) fn pressed(&mut self, stroke: Stroke) -> Next {
        match &mut self.shown {
            PacksShown::Listing => self.pressed_on_the_listing(stroke),
            PacksShown::Auditing { pack } => match stroke {
                Stroke::Decline => {
                    let (pack, scope) = (pack.clone(), self.scope);
                    let audit = PackOperation::Audit { pack, scope };
                    self.shown = PacksShown::Listing;
                    Next::LetGo(Operation::Pack(audit))
                }
                Stroke::Interrupt => Next::Leave,
                _ => Next::Stays,
            },
            PacksShown::Naming(line) => match line.press(stroke) {
                Press::Answer(typed) => {
                    let pack = typed.value;
                    self.shown = PacksShown::Scaffolding { pack: pack.clone() };
                    self.remarked.clear();
                    Next::Work(Operation::Pack(PackOperation::Scaffold { pack }))
                }
                Press::Decline => {
                    self.shown = PacksShown::Listing;
                    Next::Stays
                }
                Press::Interrupt => Next::Leave,
                Press::Stay | Press::Moved => Next::Stays,
            },
            PacksShown::Scaffolding { .. } => match stroke {
                Stroke::Interrupt => Next::Leave,
                _ => Next::Stays,
            },
            PacksShown::Audited { .. } | PacksShown::Scaffolded(_) => match stroke {
                Stroke::Decline | Stroke::Enter => {
                    self.shown = PacksShown::Listing;
                    self.remarked.clear();
                    Next::Stays
                }
                Stroke::Interrupt => Next::Leave,
                _ => Next::Stays,
            },
            _ => self.pressed_installing(stroke),
        }
    }

    /// Whether a page stands where the packs are, which scrolls: an audit, what a new pack
    /// came to, a fetched pack's inventory, what installing or updating one came to.
    pub(super) fn shows_a_page(&self) -> bool {
        matches!(
            self.shown,
            PacksShown::Audited { .. }
                | PacksShown::Scaffolded(_)
                | PacksShown::Fetched(_)
                | PacksShown::Installed(_)
                | PacksShown::Updated { .. }
        )
    }

    /// Whether a page stands where Enter goes back to the listing, as Escape does: an audit,
    /// what a new pack came to, what installing or updating one came to.
    pub(super) fn enter_goes_back(&self) -> bool {
        matches!(
            self.shown,
            PacksShown::Audited { .. }
                | PacksShown::Scaffolded(_)
                | PacksShown::Installed(_)
                | PacksShown::Updated { .. }
        )
    }

    /// Whether the listing stands, where `a` audits the pack pointed at and `n` asks for a new
    /// pack.
    pub(super) fn on_the_listing(&self) -> bool {
        matches!(self.shown, PacksShown::Listing)
    }

    /// What stands where the packs are, by its kind: what a page standing for another
    /// starts from its first line again by.
    pub(super) fn standing(&self) -> PacksStanding {
        PacksStanding(discriminant(&self.shown))
    }

    /// Whether a new pack's name is being typed.
    pub(super) fn typing(&self) -> bool {
        match &self.shown {
            PacksShown::Naming(line) => line.typing(),
            PacksShown::Asking(asked) => asked.line().typing(),
            PacksShown::Fetched(_)
            | PacksShown::Fetching { .. }
            | PacksShown::Installing { .. }
            | PacksShown::Installed(_)
            | PacksShown::Updated { .. }
            | PacksShown::Listing
            | PacksShown::Auditing { .. }
            | PacksShown::Audited { .. }
            | PacksShown::Scaffolding { .. }
            | PacksShown::Scaffolded(_) => false,
        }
    }
}

/// The page `yunta pack new` prints of `scaffolded`, and what stopped its check
/// where something did.
fn scaffolded_page(scaffolded: &PackScaffolded, look: &Look) -> Doc {
    let page = NewPack {
        pack: &scaffolded.pack,
        at: &scaffolded.at,
        checked: scaffolded.checked.as_ref().ok(),
    };
    let doc = page.document(look);
    match &scaffolded.checked {
        Ok(_) => doc,
        Err(unchecked) => doc.with(Note(unchecked.clone())),
    }
}
