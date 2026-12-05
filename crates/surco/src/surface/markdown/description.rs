//! A forge's description page: the [`Markdown`] surface tuned for a page that
//! carries a title of its own and can leave out code lines or folds, delegating
//! [`Leaves`] to [`surco_markdown`].

pub use surco_markdown::Leaves;

use super::{drawn, Markdown, Page};
use crate::doc::Doc;
use crate::look::Look;
use crate::surface::Surface;

/// A forge's description page, carrying its own title outside the document and
/// leaving out `leaves` where a shorter summary is asked for.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Description {
    /// What this description leaves out of its blocks.
    pub leaves: Leaves,
}

impl Description {
    /// The look a document is built with for a forge's page: a Markdown
    /// file's, since the page is drawn as one.
    pub fn look(&self) -> Look {
        Markdown.look()
    }

    pub(super) const fn page(&self) -> Page {
        Page {
            description: true,
            leaves: self.leaves,
            folded: false,
        }
    }
}

impl Surface for Description {
    type Output = String;

    fn draw(&self, doc: &Doc) -> String {
        drawn(doc, self.page())
    }
}
