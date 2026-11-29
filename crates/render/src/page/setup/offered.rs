//! See [`super`]. The pack a setup installs, as its `workflow` row says it: in reach, to
//! install into this project or for every project, installed already, among the user's
//! packs, or out of reach; and, where the row offers where the pack goes, the stores it is
//! changed among in place.

use surco::components::WordChoice;
use surco::glyphs::Mark;
use yunta_core::{PackRef, PackScope};

use super::{Fact, FactRow, Setup};

/// The pack a setup installs, as fetching it went: in reach, to install into the store
/// chosen; installed in the repository already; among the user's packs; or out of reach, with
/// what fetching it said.
#[derive(Debug, Clone, Copy)]
pub enum OfferedPack<'a> {
    /// Fetched, or to fetch for a copy of the project's own: writing the setup installs it
    /// into the store `goes` names, this project's or the user's, which every project reads.
    InReach { pack: &'a PackRef, goes: PackScope },
    /// Vendored in the repository already: writing the setup installs nothing, and the
    /// roles proposed are the installed pack's.
    Installed(&'a PackRef),
    /// Among the user's packs, which every project reads, at `version`, and not in the
    /// repository: writing the setup installs nothing, and the roles proposed are the user's
    /// copy's.
    AmongTheUsers { pack: &'a PackRef, version: &'a str },
    /// Not fetched: why, whose first line its row says.
    OutOfReach { pack: &'a PackRef, why: &'a str },
}

impl OfferedPack<'_> {
    /// Its row: the pack, to install as a pack or for every project, installed as one
    /// already, at the version it holds among the user's packs, or out of reach with the first
    /// line of what fetching it said. The row is one a person changes where it offers where
    /// the pack goes: in reach, or among the user's packs.
    pub(super) fn fact(self) -> Fact {
        let (mark, said) = match self {
            OfferedPack::InReach {
                pack,
                goes: PackScope::Project,
            } => (Mark::Done, format!("{pack}, to install as a pack")),
            OfferedPack::InReach {
                pack,
                goes: PackScope::User,
            } => (
                Mark::Done,
                format!("{pack}, to install {FOR_EVERY_PROJECT}"),
            ),
            OfferedPack::Installed(pack) => (Mark::Done, format!("{pack}, installed as a pack")),
            OfferedPack::AmongTheUsers { pack, version } => (
                Mark::Done,
                format!(
                    "{pack} {version}, {}",
                    crate::page::pack::AMONG_THE_USERS_PACKS
                ),
            ),
            OfferedPack::OutOfReach { pack, why } => (
                Mark::Caution,
                format!(
                    "{pack}, out of reach: {}",
                    why.lines().next().unwrap_or_default()
                ),
            ),
        };
        let row = match self {
            OfferedPack::InReach { .. } | OfferedPack::AmongTheUsers { .. } => {
                Some(FactRow::Workflow)
            }
            OfferedPack::Installed(_) | OfferedPack::OutOfReach { .. } => None,
        };
        Fact {
            mark,
            label: Setup::WORKFLOW,
            said,
            row,
        }
    }
}

/// Where the pack a setup installs can go, as its row offers them while it is changed: this
/// project's store, then the user's, which every project reads, `goes` the one chosen.
pub(super) fn where_it_goes(goes: PackScope) -> WordChoice {
    WordChoice {
        words: vec![THIS_PROJECT.to_string(), EVERY_PROJECT.to_string()],
        chosen: match goes {
            PackScope::Project => 0,
            PackScope::User => 1,
        },
        focused: true,
    }
}

/// The store of the project set up, as the pack's row offers it.
const THIS_PROJECT: &str = "this project";

/// The user's store, which every project reads, as the pack's row offers it.
const EVERY_PROJECT: &str = "every project";

/// What the pack's row and the row that writes say after the pack where it goes among the
/// user's packs.
pub(super) const FOR_EVERY_PROJECT: &str = "for every project";
