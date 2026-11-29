//! What `pack remove` answers with: that the pack is out of the store it was removed from,
//! this project's or the user's.

use surco::components::Headline;
use surco::doc::Doc;
use surco::glyphs::Mark;
use surco::look::Look;
use yunta_core::PackRef;

use crate::page::Page;

/// A pack taken out of its store, as the person who asked for it reads it.
pub struct Removed<'a> {
    pub pack: &'a PackRef,
}

impl Page for Removed<'_> {
    fn document(&self, _look: &Look) -> Doc {
        Doc::new().with(Headline::new(
            Mark::Done,
            format!("pack {}", self.pack),
            "removed",
        ))
    }
}
