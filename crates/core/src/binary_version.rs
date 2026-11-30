//! The version of the Yunta binary at work, handed to whatever asks for it
//! ([`BinaryVersion`]). The binary's shell reads it from its package definition once and
//! hands it down; a library crate never reads its own, so what a setup fetches follows the
//! binary that does the work, and a test hands in a version of its own that a release
//! leaves as it is.

/// The version of the Yunta binary at work, as its package definition names it: what
/// names the tag a setup fetches its pack at.
///
/// Not a pack's version, which its own manifest names, and not a document's
/// `schema_version`, which says the shape it is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryVersion(&'static str);

impl BinaryVersion {
    /// The version `version` names, bare, as the package definition writes it.
    pub const fn from_static(version: &'static str) -> Self {
        BinaryVersion(version)
    }

    /// `v` and the version: the tag the Yunta repository marks the release with.
    pub fn tag(&self) -> String {
        format!("v{}", self.0)
    }
}
