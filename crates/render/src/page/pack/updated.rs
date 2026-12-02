//! What `pack update` answers with: the target the pack moved to, and the
//! verified origin it resolved to.

use surco::components::Headline;
use surco::doc::Doc;
use surco::glyphs::Mark;
use surco::look::Look;
use yunta_core::{PackOrigin, PackRef};

use crate::page::Page;

/// A pack moved to a new target, as the person who asked for it reads it: the
/// target it is at now, and the verified origin it resolved to.
pub struct Updated<'a> {
    pub pack: &'a PackRef,
    /// The target ref or source it moved to.
    pub to: &'a str,
    /// The verified origin it resolved to.
    pub origin: &'a PackOrigin,
}

impl Page for Updated<'_> {
    fn document(&self, _look: &Look) -> Doc {
        let origin = match self.origin {
            PackOrigin::Git { commit, .. } => commit.abbreviated().to_string(),
            PackOrigin::Archive { archive_sha256, .. } => {
                format!("archive {}", archive_sha256.abbreviated())
            }
            PackOrigin::Directory { .. } => "directory".to_string(),
        };
        let headline = Headline::new(Mark::Done, format!("pack {}", self.pack), "updated")
            .fact(format!("to {}", self.to))
            .fact(origin);
        Doc::new().with(headline)
    }
}
